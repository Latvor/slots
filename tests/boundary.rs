// The crate stays a dependency-free policy candidate: no storage engine, bus client,
// model codec or other package may enter its build. Production storage, Membus and
// Codex integration belong to machine-tools `rust-slots-delivery`, not to this crate.

const MANIFEST: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
const LOCKFILE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"));

fn table_headers(toml: &str) -> Vec<&str> {
    toml.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('['))
        .collect()
}

#[test]
fn manifest_declares_no_dependency_table() {
    for header in table_headers(MANIFEST) {
        assert!(
            !header.contains("dependencies")
                && !header.starts_with("[patch")
                && header != "[replace]",
            "manifest selects external packages through {header}"
        );
    }
}

#[test]
fn lockfile_holds_only_this_package() {
    let packages = table_headers(LOCKFILE)
        .into_iter()
        .filter(|header| *header == "[[package]]")
        .count();
    let names: Vec<&str> = LOCKFILE
        .lines()
        .filter_map(|line| line.trim().strip_prefix("name = "))
        .collect();
    assert_eq!((packages, names), (1, vec!["\"slots-allocator\""]));
    for line in LOCKFILE.lines().map(str::trim) {
        assert!(
            !line.starts_with("source")
                && !line.starts_with("checksum")
                && !line.starts_with("dependencies"),
            "lockfile resolves an external package: {line}"
        );
    }
}

// The stage producer consumes already-read inputs at a supplied pass clock. Library
// sources must not open files, spawn processes, reach a network, read a clock or name
// an embedded database engine (FD-34: zero SQLite).
// The native binding decodes Membus v2 records the host already read; it holds no
// bus client either, so it is held to the same purity.
const SOURCES: [(&str, &str); 9] = [
    ("src/cache.rs", include_str!("../src/cache.rs")),
    ("src/deadline.rs", include_str!("../src/deadline.rs")),
    ("src/reservation.rs", include_str!("../src/reservation.rs")),
    (
        "src/lib.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")),
    ),
    (
        "src/stage.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/stage.rs")),
    ),
    (
        "src/native.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/native.rs")),
    ),
    (
        "src/grants.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/grants.rs")),
    ),
    (
        "src/json.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/json.rs")),
    ),
    (
        "src/sha256.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/sha256.rs")),
    ),
];

const TESTS: [(&str, &str); 8] = [
    (
        "tests/binding_provenance.rs",
        include_str!("../tests/binding_provenance.rs"),
    ),
    (
        "tests/passcache_recovery.rs",
        include_str!("../tests/passcache_recovery.rs"),
    ),
    (
        "tests/reservation.rs",
        include_str!("../tests/reservation.rs"),
    ),
    (
        "tests/boundary.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/boundary.rs")),
    ),
    (
        "tests/controls.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/controls.rs")),
    ),
    (
        "tests/stage.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stage.rs")),
    ),
    (
        "tests/native.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/native.rs")),
    ),
    (
        "tests/grants.rs",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/grants.rs")),
    ),
];

// Retired names must not return in library or test sources.
#[test]
fn sources_carry_no_retired_names() {
    let retired = [concat!("s", "eat"), concat!("work", "room")];
    for (path, source) in SOURCES.iter().chain(&TESTS) {
        let lower = source.to_lowercase();
        for name in retired {
            assert!(!lower.contains(name), "{path} names retired {name}");
        }
    }
}

#[test]
fn library_sources_stay_pure() {
    let forbidden = [
        concat!("std::", "fs"),
        concat!("std::", "process"),
        concat!("std::", "net"),
        concat!("std::", "env"),
        concat!("System", "Time"),
        concat!("Instant", "::"),
        concat!("sql", "ite"),
        concat!("unsafe", " "),
    ];
    for (path, source) in SOURCES {
        let lower = source.to_lowercase();
        for token in forbidden {
            assert!(
                !lower.contains(&token.to_lowercase()),
                "{path} uses forbidden {token}"
            );
        }
    }
}

// Brand names barred from every source, and the scheduler whose record
// contract the grant accounting reads: its schemas, key layout and states
// arrive through the caller's contract, so library code never names it.
#[test]
fn sources_name_no_barred_brand_or_bound_product() {
    let barred = [
        concat!("ost", "ina"),
        concat!("stanza", "turn"),
        concat!("head", "land"),
        concat!("lem", "nis"),
        concat!("tess", "aly"),
        concat!("vin", "cula"),
        concat!("tan", "zura"),
        concat!("a", "ws"),
    ];
    for (path, source) in SOURCES.iter().chain(&TESTS) {
        let lower = source.to_lowercase();
        for name in &barred[..7] {
            assert!(!lower.contains(name), "{path} names barred {name}");
        }
    }
    for (path, source) in SOURCES {
        let lower = source.to_lowercase();
        let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        assert!(!words.contains(&barred[7]), "{path} names a cloud provider");
        assert!(
            !lower.contains(concat!("line", "up")),
            "{path} names the bound scheduler"
        );
    }
}
