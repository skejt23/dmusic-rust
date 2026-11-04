use dmusic::{
    DirectoryResolver, LoadErrorKind, LoadLimits, Loader, MemoryResolver, ResolveError, Resolver,
};
use std::{cell::RefCell, collections::HashMap, error::Error, io, rc::Rc};

const SEGMENT: &[u8] = include_bytes!("../fixtures/synthetic/original.sgt");
const STYLE: &[u8] = include_bytes!("../fixtures/synthetic/original.sty");
const DLS: &[u8] = include_bytes!("../fixtures/synthetic/original.dls");

fn provider() -> MemoryResolver {
    let mut resolver = MemoryResolver::new();
    resolver.insert("original.sgt", SEGMENT);
    resolver.insert("original.sty", STYLE);
    resolver.insert("original.dls", DLS);
    resolver
}

#[test]
fn complete_preparation_cache_and_independent_lifetime() {
    let mut loader = Loader::new();
    loader.add_resolver(provider());
    let first = loader.load_segment("original.sgt").unwrap();
    let second = loader.load_segment("original.sgt").unwrap();
    assert_eq!(first.name(), Some("Original Segment"));
    assert_eq!(first.length_ticks(), 6144);
    assert_eq!(first.repeats(), 0);
    assert_eq!(first.duration(), std::time::Duration::from_secs(4));
    assert!(first.shares_assets_with(&second));
    assert_eq!(loader.cached_asset_count(), 3);
    let stored = loader.resource_bytes();
    assert!(stored > SEGMENT.len() + STYLE.len() + DLS.len());
    loader.clear_cache();
    assert_eq!(loader.cached_asset_count(), 0);
    assert_eq!(loader.resource_bytes(), 0);
    let third = loader.load_segment("original.sgt").unwrap();
    assert!(!first.shares_assets_with(&third));
    assert_eq!(loader.resource_bytes(), stored);
    drop(loader);
    assert_eq!(first.file().tracks.len(), 4);
    assert_eq!(third.name(), Some("Original Segment"));
}

#[test]
fn unsupported_controller_curves_are_diagnosed_during_preparation() {
    let mut style = include_bytes!("../fixtures/synthetic/decisions.sty").to_vec();
    let curve = style.windows(4).position(|bytes| bytes == b"crve").unwrap();
    // Chunk header, record-size field, then controller byte 26 of the record.
    style[curve + 8 + 4 + 26] = 64;
    let mut files = MemoryResolver::new();
    files.insert(
        "decisions.sgt",
        include_bytes!("../fixtures/synthetic/decisions.sgt").as_slice(),
    );
    files.insert("decisions.sty", style);
    files.insert("original.dls", DLS);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let segment = loader.load_segment("decisions.sgt").unwrap();
    assert!(segment.diagnostics().iter().any(|diagnostic| matches!(
        &diagnostic.kind,
        dmusic::DiagnosticKind::Unsupported(message) if message.contains("controller 64 curves")
    )));
}

#[test]
fn missing_optional_wave_names_prepare_and_render_safely() {
    let mut dls = DLS.to_vec();
    for offset in 0..dls.len() - 3 {
        if &dls[offset..offset + 4] == b"INAM" {
            dls[offset..offset + 4].copy_from_slice(b"JUNK");
        }
    }
    let mut files = provider();
    files.insert("original.dls", dls);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let segment = loader.load_segment("original.sgt").unwrap();
    let mut performance = dmusic::Performance::builder().build().unwrap();
    performance.play(segment, dmusic::Timing::Instant).unwrap();
    let mut samples = [0.0f32; 512];
    performance.render(&mut samples).unwrap();
    assert!(samples.iter().all(|sample| sample.is_finite()));
    assert!(samples.iter().any(|sample| *sample != 0.0));
}

#[test]
fn recursive_asset_names_return_a_dependency_cycle() {
    let mut style = STYLE.to_vec();
    let needle = "original.dls"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let replacement = "original.sty"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let position = style
        .windows(needle.len())
        .position(|bytes| bytes == needle)
        .unwrap();
    style[position..position + needle.len()].copy_from_slice(&replacement);
    let mut files = provider();
    files.insert("original.sty", style);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let error = loader.load_segment("original.sgt").unwrap_err();
    assert!(matches!(error.kind, LoadErrorKind::DependencyCycle));
    assert_eq!(
        error.chain,
        ["original.sgt", "original.sty", "original.sty"]
    );
}

#[test]
fn duration_integrates_tempo_changes_before_applying_them_and_excludes_repeats() {
    fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        if !data.len().is_multiple_of(2) {
            bytes.push(0);
        }
        bytes
    }
    fn container(id: &[u8; 4], form: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut value = form.to_vec();
        value.extend(data);
        chunk(id, &value)
    }
    let mut header = Vec::new();
    for value in [2u32, 6144, 768, 0, 0, 0] {
        header.extend(value.to_le_bytes());
    }
    let mut tempo = 16u32.to_le_bytes().to_vec();
    for (tick, bpm) in [(0u32, 120.0f64), (3072, 60.0)] {
        tempo.extend(tick.to_le_bytes());
        tempo.extend(0u32.to_le_bytes());
        tempo.extend(bpm.to_le_bytes());
    }
    let tracks = container(
        b"LIST",
        b"trkl",
        &container(b"RIFF", b"DMTK", &chunk(b"tetr", &tempo)),
    );
    let mut body = chunk(b"segh", &header);
    body.extend(tracks);
    let mut files = MemoryResolver::new();
    files.insert("tempo.sgt", container(b"RIFF", b"DMSG", &body));
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let segment = loader.load_segment("tempo.sgt").unwrap();
    assert_eq!(segment.repeats(), 2);
    assert_eq!(segment.duration(), std::time::Duration::from_millis(5500));
}

type SharedFiles = Rc<RefCell<HashMap<String, Vec<u8>>>>;
struct MutableResolver(SharedFiles);
impl Resolver for MutableResolver {
    fn resolve(&self, name: &str) -> Result<Option<Vec<u8>>, ResolveError> {
        Ok(self.0.borrow().get(name).cloned())
    }
}

#[test]
fn failed_dependency_is_contextual_and_retry_is_not_poisoned() {
    let files = Rc::new(RefCell::new(HashMap::from([
        ("original.sgt".to_owned(), SEGMENT.to_vec()),
        ("original.sty".to_owned(), STYLE.to_vec()),
    ])));
    let mut loader = Loader::new();
    loader.add_resolver(MutableResolver(Rc::clone(&files)));
    let error = loader.load_segment("original.sgt").unwrap_err();
    assert!(matches!(error.kind, LoadErrorKind::NotFound));
    assert_eq!(
        error.chain,
        ["original.sgt", "original.sty", "original.dls"]
    );
    assert_eq!(loader.cached_asset_count(), 0);
    assert_eq!(loader.resource_bytes(), 0);
    files
        .borrow_mut()
        .insert("original.dls".to_owned(), DLS.to_vec());
    assert_eq!(
        loader.load_segment("original.sgt").unwrap().name(),
        Some("Original Segment")
    );
}

struct FailingResolver;
impl Resolver for FailingResolver {
    fn resolve(&self, _: &str) -> Result<Option<Vec<u8>>, ResolveError> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "fixture access denied").into())
    }
}

#[test]
fn ordered_resolvers_distinguish_absence_from_operational_failure() {
    let mut loader = Loader::new();
    loader.add_resolver(MemoryResolver::new());
    loader.add_resolver(provider());
    assert!(loader.load_segment("original.sgt").is_ok());
    let mut failed = Loader::new();
    failed.add_resolver(FailingResolver);
    failed.add_resolver(provider());
    let error = failed.load_segment("original.sgt").unwrap_err();
    assert!(matches!(error.kind, LoadErrorKind::Resolver(_)));
    assert!(
        error
            .source()
            .unwrap()
            .to_string()
            .contains("fixture access denied")
    );
}

#[test]
fn resource_asset_depth_and_parse_limits_are_enforced() {
    let limits = [
        LoadLimits {
            max_assets: 2,
            ..LoadLimits::default()
        },
        LoadLimits {
            max_dependency_depth: 2,
            ..LoadLimits::default()
        },
        LoadLimits {
            max_resource_bytes: SEGMENT.len() + STYLE.len() + DLS.len() + 512,
            ..LoadLimits::default()
        },
    ];
    for limits in limits {
        let mut loader = Loader::with_limits(limits);
        loader.add_resolver(provider());
        let error = loader.load_segment("original.sgt").unwrap_err();
        assert!(matches!(error.kind, LoadErrorKind::Limit { .. }), "{error}");
        assert_eq!(loader.cached_asset_count(), 0);
        assert_eq!(loader.resource_bytes(), 0);
    }
    let mut limits = LoadLimits::default();
    limits.parse.max_records = 0;
    let mut loader = Loader::with_limits(limits);
    loader.add_resolver(provider());
    assert!(matches!(
        loader.load_segment("original.sgt").unwrap_err().kind,
        LoadErrorKind::Parse(_)
    ));
}

#[test]
fn cache_does_not_confuse_distinct_names_with_equal_guids() {
    let mut files = provider();
    files.insert("other.sgt", SEGMENT);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let first = loader.load_segment("original.sgt").unwrap();
    let other = loader.load_segment("other.sgt").unwrap();
    assert_eq!(first.guid(), other.guid());
    assert!(!first.shares_assets_with(&other));
    assert_eq!(loader.cached_asset_count(), 4);
}

#[test]
fn referenced_guid_mismatch_does_not_alias_a_cached_collection() {
    let mut corrupted = DLS.to_vec();
    let position = corrupted
        .windows(4)
        .position(|bytes| bytes == b"dlid")
        .unwrap();
    corrupted[position + 8] ^= 0x40;
    let mut files = provider();
    files.insert("original.dls", corrupted);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let error = loader.load_segment("original.sgt").unwrap_err();
    assert!(matches!(error.kind, LoadErrorKind::GuidMismatch { .. }));
    assert_eq!(error.chain.last().unwrap(), "original.dls");
}

#[test]
fn directory_provider_enforces_relative_names_and_byte_limit() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/synthetic");
    let resolver = DirectoryResolver::new(&root);
    assert_eq!(resolver.resolve("original.sgt").unwrap().unwrap(), SEGMENT);
    assert!(resolver.resolve("missing.sgt").unwrap().is_none());
    for path in [
        "../original.sgt",
        "/original.sgt",
        "C:/original.sgt",
        "..\\original.sgt",
        "",
    ] {
        assert!(resolver.resolve(path).is_err(), "{path}");
    }
    let limited = DirectoryResolver::new(root).with_max_file_bytes(8);
    assert!(limited.resolve("original.sgt").is_err());
}

#[test]
#[ignore = "requires DMUSIC_CORPUS pointing to local proprietary music assets"]
fn external_corpus_prepares_all_segments() {
    let root =
        std::path::PathBuf::from(std::env::var_os("DMUSIC_CORPUS").expect("set DMUSIC_CORPUS"));
    let mut directories = vec![root.clone()];
    let mut index = 0;
    while index < directories.len() {
        let children = std::fs::read_dir(&directories[index])
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        directories.extend(children);
        index += 1;
    }
    directories.sort();
    let mut completed = 0;
    for directory in &directories {
        let mut loader = Loader::new();
        loader.add_resolver(DirectoryResolver::new(directory));
        for fallback in &directories {
            if fallback != directory {
                loader.add_resolver(DirectoryResolver::new(fallback));
            }
        }
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("sgt"))
            {
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap();
            let segment = loader
                .load_segment(name)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            assert!(segment.length_ticks() > 0, "{}", path.display());
            completed += 1;
        }
    }
    assert!(completed > 0);
    println!("prepared {completed} real segments with complete dependency closures");
}
