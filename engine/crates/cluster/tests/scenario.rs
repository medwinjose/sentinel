//! The command as a user runs it, with a short scenario.

use std::process::Command;

#[test]
fn a_short_scenario_passes_every_check() {
    let out = Command::new(env!("CARGO_BIN_EXE_sentinel-cluster"))
        .args(["--events", "150", "--seed", "7"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}\n{errors}");
    assert!(said.contains("12 of 12 checks hold"), "{said}");
    assert!(!said.contains("FAIL"), "{said}");
}

#[test]
fn unknown_options_and_commands_are_refused() {
    for args in [
        &["--event", "5"][..],
        &["--events"],
        &["--events", "many"],
        &["sequencer"],
        &["node", "--id", "0"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_sentinel-cluster"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
}
