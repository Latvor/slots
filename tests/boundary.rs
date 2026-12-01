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
