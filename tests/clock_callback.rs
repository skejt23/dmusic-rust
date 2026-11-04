//! Public render-callback checks for exact tempo-history resource paths.
//! Uses a silent in-memory tempo score; audio output is not checked.
use dmusic::{Frames, Loader, MemoryResolver, Performance, PlaybackError, Timing};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};
thread_local! { static COUNTS: Cell<Option<(usize,usize)>> = const { Cell::new(None) }; }
struct Measured;
fn count(a: usize, d: usize) {
    let _ = COUNTS.try_with(|c| {
        if let Some((x, y)) = c.get() {
            c.set(Some((x + a, y + d)));
        }
    });
}
// Safety: test-only observer forwards original pointer/Layout unchanged to System.
unsafe impl GlobalAlloc for Measured {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(1, 0);
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        count(1, 0);
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        count(1, 1);
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(0, 1);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOCATOR: Measured = Measured;
struct Measurement;
impl Drop for Measurement {
    fn drop(&mut self) {
        COUNTS.with(|c| c.set(None));
    }
}
fn begin() -> Measurement {
    COUNTS.with(|c| {
        assert!(c.get().is_none());
        c.set(Some((0, 0)));
    });
    Measurement
}
fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(id);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if !data.len().is_multiple_of(2) {
        out.push(0);
    }
    out
}
fn container(id: &[u8; 4], form: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    let mut data = form.to_vec();
    for child in children {
        data.extend_from_slice(child);
    }
    chunk(id, &data)
}
fn player(bits: usize) -> Performance {
    let mut head = Vec::new();
    for value in [0u32, 100000, 0, 0, 0, 0] {
        head.extend_from_slice(&value.to_le_bytes());
    }
    let mut tempo = 16u32.to_le_bytes().to_vec();
    for (tick, raw) in [
        (0i32, 0x3ff0000000000001u64),
        (16, 0x3ff0000000000003),
        (32, 0x3ff0000000000005),
        (48, 0x3ff0000000000001),
    ] {
        tempo.extend_from_slice(&tick.to_le_bytes());
        tempo.extend_from_slice(&0u32.to_le_bytes());
        tempo.extend_from_slice(&raw.to_le_bytes());
    }
    let bytes = container(
        b"RIFF",
        b"DMSG",
        &[
            chunk(b"segh", &head),
            container(
                b"LIST",
                b"trkl",
                &[container(b"RIFF", b"DMTK", &[chunk(b"tetr", &tempo)])],
            ),
        ],
    );
    let mut m = MemoryResolver::new();
    m.insert("clock.sgt", bytes);
    let mut l = Loader::new();
    l.add_resolver(m);
    let s = l.load_segment("clock.sgt").unwrap();
    let mut p = Performance::builder()
        .sample_rate(8192)
        .max_clock_bits(bits)
        .trace_capacity(0)
        .build()
        .unwrap();
    p.play(s, Timing::Instant).unwrap();
    p
}
fn empty(p: &mut Performance, integer: bool) -> Result<(), PlaybackError> {
    if integer {
        p.render_i16(&mut [])
    } else {
        p.render(&mut [])
    }
}
#[test]
fn exact_history_callback_zero_stop_and_capacity_fault_do_not_allocate_or_free() {
    for integer in [false, true] {
        for caller in [17usize, 256, 4096] {
            for bits in [128usize, 192] {
                let mut p = player(bits);
                let mut floats = [7f32; 8192];
                let mut shorts = [7i16; 8192];
                let measured = begin();
                let mut ok = empty(&mut p, integer).is_ok(); // Includes initial due-event flush.
                let initial = (p.position(), p.musical_position(), p.random_draws());
                ok &= empty(&mut p, integer).is_ok();
                ok &= initial == (p.position(), p.musical_position(), p.random_draws());
                let mut failure = None;
                while p.position().0 < 30721 {
                    let n = caller.min((30721 - p.position().0) as usize);
                    let result = if integer {
                        p.render_i16(&mut shorts[..n * 2])
                    } else {
                        p.render(&mut floats[..n * 2])
                    };
                    if let Err(error) = result {
                        failure = Some(error);
                        break;
                    }
                }
                let before = (p.position(), p.musical_position(), p.random_draws());
                if bits == 128 {
                    ok &= matches!(empty(&mut p, integer), Err(PlaybackError::Faulted));
                } else {
                    ok &= empty(&mut p, integer).is_ok();
                }
                ok &= before == (p.position(), p.musical_position(), p.random_draws());
                let counts = COUNTS.with(|c| c.get().unwrap());
                drop(measured);
                assert!(
                    ok,
                    "callback/zero/fault contract integer={integer} caller={caller} bits={bits}"
                );
                assert_eq!(
                    counts,
                    (0, 0),
                    "callback allocations integer={integer} caller={caller} bits={bits}"
                );
                assert!(p.trace().is_empty());
                if bits == 128 {
                    assert!(matches!(
                        failure,
                        Some(PlaybackError::CapacityExceeded("exact clock state"))
                    ));
                    assert_eq!(p.position(), Frames(30720));
                } else {
                    assert!(failure.is_none());
                    assert_eq!(p.position(), Frames(30721));
                    assert_eq!(p.musical_position().0, 48);
                    p.stop(Timing::Instant).unwrap(); // Control request outside measured callback.
                    let measured = begin();
                    let stopped = empty(&mut p, integer);
                    let stopped_again = empty(&mut p, integer);
                    let counts = COUNTS.with(|c| c.get().unwrap());
                    drop(measured);
                    assert!(stopped.is_ok() && stopped_again.is_ok());
                    assert_eq!(counts, (0, 0));
                    assert!(!p.is_playing());
                    p.release_stopped_assets().unwrap(); // Freeing on the control side is allowed.
                }
                println!(
                    "CLOCK_CALLBACK integer={integer} caller={caller} bits={bits} alloc={} free={} frames={}",
                    counts.0,
                    counts.1,
                    p.position().0
                );
            }
        }
    }
}
