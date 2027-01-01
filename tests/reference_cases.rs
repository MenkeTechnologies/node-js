//! Programs whose stdout and exit status are pinned to what node prints.
//!
//! Each case is `tests/cases/<name>.js` beside `<name>.stdout`, the output of
//! `TZ=UTC node <name>.js` under node v26.15.1. A `.stdout` file is only ever
//! captured from node, never from this runtime, and CI needs no node to replay it.

use std::path::PathBuf;
use std::process::Command;

fn check(name: &str) {
    let dir: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "cases"]
        .iter()
        .collect();
    let out = Command::new(env!("CARGO_BIN_EXE_node"))
        .arg(dir.join(format!("{name}.js")))
        .env("TZ", "UTC")
        .env_remove("FORCE_COLOR")
        .output()
        .expect("spawn node binary");
    let expected =
        std::fs::read_to_string(dir.join(format!("{name}.stdout"))).expect("recorded case");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{name} failed:\n{stderr}");
    let got = String::from_utf8_lossy(&out.stdout);
    assert_eq!(got, expected, "{name} diverged; stderr:\n{stderr}");
}

macro_rules! cases {
    ($($name:ident)*) => { $(#[test] fn $name() { check(stringify!($name)); })* };
}

cases! {
    callback_errors
    destructure_nullish
    early_errors
    fs_arguments
    regexp_user_exec
    class_private_names
    byte_view_own_properties
    class_super_home
    class_fields_on_exotics
    own_methods_on_exotics
    rsa_known_answers
}

/// A case no `cases!` entry names would never run.
#[test]
fn every_recorded_case_is_listed() {
    let source = include_str!("reference_cases.rs");
    let dir: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "cases"]
        .iter()
        .collect();
    for entry in std::fs::read_dir(dir).expect("tests/cases") {
        let path = entry.expect("dir entry").path();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(
            source.lines().any(|l| l.trim() == stem),
            "{stem} is recorded but not listed"
        );
    }
}
