//! The embedded development Server is one Native Server release: every
//! durable-workflow/server source in Cargo.toml and Cargo.lock is the same
//! commit, and Cargo.toml names the release that commit is tagged as.
//! scripts/ci/check-native-server-pin.sh checks the tag itself online.
use std::collections::BTreeSet;

const SERVER: &str = "https://github.com/durable-workflow/server";
/// The Server crate and the dependency patches it is reviewed with.
const SOURCES: [&str; 4] = [
    "durable-workflow-server",
    "apache-avro",
    "sqlx-mysql",
    "sqlx-postgres",
];

fn read(name: &str) -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(name)).unwrap()
}

fn is_commit(rev: &str) -> bool {
    rev.len() == 40
        && rev
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `(dependency, rev)` for every Cargo.toml entry sourced from the Server.
fn manifest_pins() -> Vec<(String, String)> {
    read("Cargo.toml")
        .lines()
        .filter(|line| line.contains(&format!("git = \"{SERVER}\"")))
        .map(|line| {
            let name = line.split_once(" = ").unwrap().0.trim().to_owned();
            let rev = line
                .split_once("rev = \"")
                .unwrap_or_else(|| panic!("{name} must pin an exact rev: {line}"))
                .1
                .split_once('"')
                .unwrap()
                .0
                .to_owned();
            (name, rev)
        })
        .collect()
}

fn pinned_rev() -> String {
    let pins = manifest_pins();
    let names: BTreeSet<_> = pins.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, BTreeSet::from(SOURCES), "{pins:?}");
    let revs: BTreeSet<_> = pins.iter().map(|(_, rev)| rev.clone()).collect();
    assert_eq!(
        revs.len(),
        1,
        "every Server source must pin one commit: {pins:?}"
    );
    let rev = revs.into_iter().next().unwrap();
    assert!(
        is_commit(&rev),
        "pin a full lowercase commit SHA, not {rev:?}"
    );
    rev
}

#[test]
fn every_server_source_pins_one_commit() {
    pinned_rev();
}

#[test]
fn lock_resolves_every_server_source_to_the_pinned_commit() {
    let rev = pinned_rev();
    let lock = read("Cargo.lock");
    let mut locked = BTreeSet::new();
    for package in lock.split("[[package]]").skip(1) {
        let field = |key: &str| {
            package
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{key} = \"")))
                .map(|value| value.trim_end_matches('"').to_owned())
        };
        let Some(source) = field("source") else {
            continue;
        };
        if !source.starts_with(&format!("git+{SERVER}")) {
            continue;
        }
        let name = field("name").unwrap();
        assert_eq!(
            source,
            format!("git+{SERVER}?rev={rev}#{rev}"),
            "{name} must resolve to the pinned Server commit"
        );
        locked.insert(name);
    }
    assert_eq!(
        locked,
        SOURCES.iter().map(|name| name.to_string()).collect(),
        "Cargo.lock must resolve exactly the pinned Server sources"
    );
}

#[test]
fn manifest_names_the_embedded_native_release() {
    let release = env!("DW_NATIVE_SERVER_RELEASE");
    let parts: Vec<_> = release.split('.').collect();
    assert_eq!(parts.len(), 3, "{release}");
    assert!(parts
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())));
    // The release must be one with replay clocks on query tasks (Native
    // 3.30.0), which current SDK workers require.
    let minor: u32 = parts[1].parse().unwrap();
    assert!(parts[0] != "3" || minor >= 30, "{release}");
}

/// The embedded Native Server reports DW_SERVER_VERSION as its release in
/// /api/cluster/info; the repository's Cargo config must set it to the pinned
/// release, for every crate (cli#202).
#[test]
fn cargo_config_builds_native_with_the_pinned_release_version() {
    let release = env!("DW_NATIVE_SERVER_RELEASE");
    assert_ne!(release, "0.0.0");
    let config = read("../.cargo/config.toml");
    let lines: Vec<_> = config
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(
        lines,
        [
            "[env]",
            &format!("DW_SERVER_VERSION = {{ value = \"{release}\", force = true }}") as &str,
        ],
        "{config}"
    );
}
