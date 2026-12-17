//! Integration suites share one libtest process. See Cargo.toml for the
//! targets that run in their own processes; `every_test_file_is_compiled`
//! fails when a `tests/*.rs` file is in neither.

mod bounded_grain;
mod changelog;
mod ci_profile;
mod common;
mod corruption;
mod feature_gated_targets;
mod ffi_is_opt_in;
mod release_attestation;
mod salvage;
mod synthetic;
mod write;

/// `autotests = false` means cargo no longer finds `tests/*.rs` on its own:
/// a file that is neither a `mod` here nor a `[[test]]` in Cargo.toml would
/// compile into nothing and assert nothing.
#[test]
fn every_test_file_is_compiled() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let main = std::fs::read_to_string(dir.join("tests/main.rs")).unwrap();
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(dir.join("tests")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(stem) = name.strip_suffix(".rs") else {
            continue;
        };
        if stem == "main" {
            continue;
        }
        let as_mod = main.lines().any(|l| l.trim() == format!("mod {stem};"));
        let as_target = manifest.contains(&format!("path = \"tests/{name}\""));
        if !as_mod && !as_target {
            missing.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        "not compiled into any test program: {missing:?}"
    );
}
