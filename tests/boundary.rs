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

fn isolated_package(text: &str) -> bool {
    let mut package = false;
    let mut disabled = false;
    for line in text.lines() {
        let active = line.split('#').next().unwrap().trim();
        if active.starts_with('[') {
            package = active == "[package]";
            if active.contains("dependencies")
                || active.starts_with("[patch")
                || active == "[replace]"
            {
                return false;
            }
        } else if let Some((key, value)) = active.split_once('=') {
            let key: Vec<_> = key
                .split('.')
                .map(|part| part.trim().trim_matches(['"', '\'']))
                .collect();
            if key.iter().any(|part| {
                matches!(
                    *part,
                    "dependencies"
                        | "dev-dependencies"
                        | "build-dependencies"
                        | "patch"
                        | "replace"
                )
            }) {
                return false;
            }
            if package && key == ["build"] {
                if disabled || value.trim() != "false" {
                    return false;
                }
                disabled = true;
            }
        }
    }
    disabled
}

#[test]
fn package_build_and_dependency_controls() {
    assert!(isolated_package(MANIFEST));
    let clean = "[package]\nbuild = false\n";
    assert!(isolated_package(&format!(
        "# dependencies.x = '1'\n{clean}"
    )));
    for bad in [
        "[package]",
        "[package]\nbuild = true",
        "[lib]\nbuild=false",
        "[package]\n[lib]\nbuild=false",
    ] {
        assert!(!isolated_package(bad));
    }
    for key in [
        "dependencies.x",
        "dependencies . x",
        "target.'cfg(unix)'.build-dependencies.x",
    ] {
        assert!(!isolated_package(&format!("{key} = '1'\n{clean}")));
    }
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
const SOURCES: [(&str, &str); 10] = [
    ("src/wire.rs", include_str!("../src/wire.rs")),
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

const TESTS: [(&str, &str); 9] = [
    (
        "tests/namespace_bounds.rs",
        include_str!("../tests/namespace_bounds.rs"),
    ),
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

fn discover_sources(directory: &std::path::Path, paths: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            discover_sources(&path, paths);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            paths.push(path);
        }
    }
}

#[test]
fn source_registries_match_disk() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (dir, entries) in [("src", SOURCES.as_slice()), ("tests", TESTS.as_slice())] {
        let mut files = Vec::new();
        discover_sources(&root.join(dir), &mut files);
        let mut registered = Vec::new();
        for &(name, contents) in entries {
            let path = root.join(name);
            let bytes = std::fs::read(&path).unwrap();
            assert!(bytes == contents.as_bytes(), "wrong source for {name}");
            registered.push(path);
        }
        // Sorting preserves duplicates so a repeated entry also fails.
        files.sort();
        registered.sort();
        assert_eq!(registered, files, "incomplete or repeated entries in {dir}");
    }
}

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

// Tokenize identifiers and import punctuation, skipping comments and literals.
fn code_tokens(mut text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    while !text.is_empty() {
        if text.starts_with("//") {
            text = text.split_once('\n').map_or("", |(_, tail)| tail);
        } else if text.starts_with("/*") {
            let mut depth = 1;
            text = &text[2..];
            while depth > 0 {
                if let Some(rest) = text.strip_prefix("/*") {
                    depth += 1;
                    text = rest;
                } else if let Some(rest) = text.strip_prefix("*/") {
                    depth -= 1;
                    text = rest;
                } else {
                    text = &text[text.chars().next().unwrap().len_utf8()..];
                }
            }
        } else if let Some(raw) = text.strip_prefix('r').or_else(|| text.strip_prefix("br"))
            && let Some((hashes, body)) = raw.split_once('"')
            && hashes.bytes().all(|c| c == b'#')
        {
            let end = format!("\"{hashes}");
            text = body.split_once(&end).unwrap().1;
        } else if let Some(body) = text.strip_prefix('"') {
            let mut chars = body.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => {
                        chars.next();
                    }
                    '"' => break,
                    _ => {}
                }
            }
            text = chars.as_str();
        } else {
            let mut chars = text.chars();
            let ch = chars.next().unwrap();
            if ch == '\'' {
                let mut literal = chars.clone();
                if literal.next() == Some('\\') {
                    literal.next();
                }
                if literal.next() == Some('\'') {
                    text = literal.as_str();
                    continue;
                }
            }
            if ch.is_alphanumeric() || ch == '_' {
                while chars
                    .as_str()
                    .starts_with(|c: char| c.is_alphanumeric() || c == '_')
                {
                    chars.next();
                }
            }
            if !ch.is_whitespace() {
                tokens.push(&text[..text.len() - chars.as_str().len()]);
            }
            text = chars.as_str();
        }
    }
    tokens
}

fn pure_code(text: &str) -> bool {
    let tokens = code_tokens(text);
    let mut standard_groups = Vec::new();
    for (i, &word) in tokens.iter().enumerate() {
        let standard = i >= 3 && tokens[i - 3..i] == ["std", ":", ":"];
        match word {
            "{" => standard_groups.push(standard || standard_groups.last() == Some(&true)),
            "}" => {
                standard_groups.pop();
            }
            "Instant" | "SystemTime" => return false,
            "env" | "fs" | "net" | "process"
                if standard || standard_groups.last() == Some(&true) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

#[test]
fn grouped_import_controls() {
    for module in ["env", "fs", "net", "process"] {
        assert!(!pure_code(&format!("use std :: {{ {module} }};")));
        assert!(!pure_code(&format!(
            "use std::{{collections::BTreeMap, {module}::{{self}}}};"
        )));
    }
    for bad in [
        "use std::{env, fs, net, process};",
        "use std::{time::{Duration, Instant}};",
        "use std :: time :: SystemTime;",
        "use std::{ /* gap */ fs };",
    ] {
        assert!(!pure_code(bad));
    }
    for good in [
        "use std::{collections::BTreeMap, time::Duration};",
        "// use std::{fs};",
        "/* Instant /* nested */ SystemTime */",
        r##"let s = r#"use std::{net};"#;"##,
        r#"let s = "use std::{process};";"#,
    ] {
        assert!(pure_code(good));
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
        assert!(
            pure_code(source),
            "{path} imports a forbidden module or clock"
        );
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
