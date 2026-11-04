//! Test-only instrumentation. Production parsing, scheduling, and DSP forbid unsafe.
use dmusic::{Loader, MemoryResolver, Performance, Timing};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! { static MEASURE: Cell<bool> = const { Cell::new(false) }; }
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
struct MeasuredSystem;

fn measured() -> bool {
    MEASURE.try_with(Cell::get).unwrap_or(false)
}

// Safety: all operations forward the original pointer and Layout unchanged to
// System. The counters and constant-initialized thread-local flag never allocate.
unsafe impl GlobalAlloc for MeasuredSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if measured() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if measured() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if measured() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(pointer, layout, size) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        if measured() {
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(pointer, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: MeasuredSystem = MeasuredSystem;

#[test]
fn rendering_start_curves_stop_and_final_graph_retention_do_not_allocate_or_free() {
    for (integer, randomized) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut resolver = MemoryResolver::new();
        let assets = if randomized {
            [
                (
                    "tone.sgt",
                    include_bytes!("../fixtures/synthetic/dm-ranges-bounds.sgt").as_slice(),
                ),
                (
                    "tone.sty",
                    include_bytes!("../fixtures/synthetic/dm-ranges-bounds.sty").as_slice(),
                ),
                (
                    "tone.dls",
                    include_bytes!("../fixtures/synthetic/dm-ranges-tone.dls").as_slice(),
                ),
            ]
        } else {
            [
                (
                    "decisions.sgt",
                    include_bytes!("../fixtures/synthetic/decisions.sgt").as_slice(),
                ),
                (
                    "decisions.sty",
                    include_bytes!("../fixtures/synthetic/decisions.sty").as_slice(),
                ),
                (
                    "original.dls",
                    include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
                ),
            ]
        };
        for (name, bytes) in assets {
            resolver.insert(name, bytes);
        }
        let mut loader = Loader::new();
        loader.add_resolver(resolver);
        let segment = loader
            .load_segment(if randomized {
                "tone.sgt"
            } else {
                "decisions.sgt"
            })
            .unwrap();
        let mut performance = Performance::builder().sample_rate(48_000).build().unwrap();
        performance.play(segment, Timing::Instant).unwrap();
        drop(loader);
        let mut buffer = [0.0f32; 512];
        let mut integer_buffer = [0i16; 512];
        ALLOCATIONS.store(0, Ordering::Relaxed);
        DEALLOCATIONS.store(0, Ordering::Relaxed);
        MEASURE.with(|flag| flag.set(true));
        let mut result = Ok(());
        // Cross the complete score, including range/clamping paths,
        // and its final stop/release tail.
        for _ in 0..if randomized { 1700 } else { 1000 } {
            result = if integer {
                performance.render_i16(&mut integer_buffer)
            } else {
                performance.render(&mut buffer)
            };
            if result.is_err() {
                break;
            }
        }
        MEASURE.with(|flag| flag.set(false));
        result.unwrap();
        assert_eq!(
            ALLOCATIONS.load(Ordering::Relaxed),
            0,
            "rendering allocated"
        );
        assert_eq!(
            DEALLOCATIONS.load(Ordering::Relaxed),
            0,
            "rendering freed retained asset data"
        );
        assert!(!performance.is_playing());
        performance.release_stopped_assets().unwrap();
    }
    // Authored chord windows clone retained Arc graphs and reuse variation
    // history; neither integer nor float rendering may allocate during a change.
    for integer in [false, true] {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/synthetic/dm-chord-scheduler/scheduler-locks-1-shared0");
        let mut loader = Loader::new();
        loader.add_resolver(dmusic::DirectoryResolver::new(root));
        let segment = loader.load_segment("tone.sgt").unwrap();
        let mut performance = Performance::builder().sample_rate(48000).build().unwrap();
        performance.play(segment, Timing::Instant).unwrap();
        drop(loader);
        let mut floats = [0f32; 512];
        let mut shorts = [0i16; 512];
        ALLOCATIONS.store(0, Ordering::Relaxed);
        DEALLOCATIONS.store(0, Ordering::Relaxed);
        MEASURE.with(|flag| flag.set(true));
        let mut result = Ok(());
        for _ in 0..256 {
            result = if integer {
                performance.render_i16(&mut shorts)
            } else {
                performance.render(&mut floats)
            };
            if result.is_err() {
                break;
            }
        }
        MEASURE.with(|flag| flag.set(false));
        result.unwrap();
        assert_eq!(
            ALLOCATIONS.load(Ordering::Relaxed),
            0,
            "chord window allocated"
        );
        assert_eq!(
            DEALLOCATIONS.load(Ordering::Relaxed),
            0,
            "chord window freed retained data"
        );
    }
}
