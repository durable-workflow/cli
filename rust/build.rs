//! Embeds the repository's published JSON schemas (`schemas/`) so the
//! `schema:*` commands serve exactly the files 2.x bundles.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn collect(dir: &Path, root: &Path, files: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        // Never follow a symlink out of schemas/.
        let metadata = std::fs::symlink_metadata(&path)
            .unwrap_or_else(|error| panic!("cannot stat {}: {error}", path.display()));
        if metadata.file_type().is_symlink() {
            continue;
        }
        if path.is_dir() {
            collect(&path, root, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let relative = path.strip_prefix(root).expect("under the repository root");
            let relative = relative.to_string_lossy().replace('\\', "/");
            files.push((relative, path));
        }
    }
}

/// `[package.metadata.native-server] release`: the Native Server release the
/// embedded development Server is built from.
fn native_server_release(manifest: &Path) -> String {
    let text = std::fs::read_to_string(manifest)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", manifest.display()));
    let mut in_section = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_section = line == "[package.metadata.native-server]";
        } else if in_section {
            if let Some(value) = line.strip_prefix("release = \"") {
                let release = value.strip_suffix('"').unwrap_or_default();
                let parts: Vec<_> = release.split('.').collect();
                assert!(
                    parts.len() == 3
                        && parts.iter().all(|part| {
                            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                        }),
                    "[package.metadata.native-server] release must be a stable X.Y.Z Native release, not {release:?}"
                );
                return release.to_owned();
            }
        }
    }
    panic!("Cargo.toml must name the embedded Native Server in [package.metadata.native-server] release");
}

fn main() {
    println!(
        "cargo:rustc-env=DW_CLI_TARGET={}",
        std::env::var("TARGET").expect("set by cargo")
    );
    let crate_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let manifest = crate_dir.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let release = native_server_release(&manifest);
    // The embedded Native Server reports DW_SERVER_VERSION as its release
    // version. The repository's .cargo/config.toml sets it for every crate;
    // a build that does not see it, or sees another release, would report
    // the wrong version to SDKs (cli#202).
    println!("cargo:rerun-if-env-changed=DW_SERVER_VERSION");
    let reported = std::env::var("DW_SERVER_VERSION").unwrap_or_default();
    assert!(
        reported == release,
        "DW_SERVER_VERSION is {reported:?}, but the embedded Native Server is release {release:?}. \
         Build from inside the repository, whose .cargo/config.toml sets it, and keep its value \
         equal to [package.metadata.native-server] release in rust/Cargo.toml."
    );
    println!("cargo:rustc-env=DW_NATIVE_SERVER_RELEASE={release}");
    let root = crate_dir
        .parent()
        .expect("the crate lives in rust/")
        .to_path_buf();
    let schemas = root.join("schemas");
    println!("cargo:rerun-if-changed={}", schemas.display());
    let mut files = Vec::new();
    collect(&schemas, &root, &mut files);
    let mut generated = String::from("/// Every bundled schema file, by repository-relative path.\npub static SCHEMA_FILES: &[(&str, &str)] = &[\n");
    for (relative, path) in &files {
        println!("cargo:rerun-if-changed={}", path.display());
        writeln!(
            generated,
            "    ({relative:?}, include_str!({:?})),",
            path.to_string_lossy()
        )
        .expect("write to string");
    }
    generated.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("set by cargo")).join("schemas.rs");
    std::fs::write(out, generated).expect("write the generated schema table");
}
