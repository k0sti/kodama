//! The command line, as far as it goes without a key or a network.
use std::process::Command;

fn kodama(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kodama"))
        .args(args)
        .output()
        .expect("run kodama")
}

#[test]
fn subcommand_help_prints_usage() {
    for args in [
        ["run", "--help"],
        ["run", "-h"],
        ["acp", "--help"],
        ["acp", "-h"],
    ] {
        let out = kodama(&args);
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("Usage:"), "{args:?} printed {text:?}");
    }
}

#[test]
fn max_usd_rejects_non_finite_and_negative() {
    for bad in ["nan", "-1", "inf", "-inf", "abc"] {
        let out = kodama(&["run", "--max-usd", bad, "hello"]);
        assert!(!out.status.success(), "--max-usd {bad} should fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("--max-usd"),
            "--max-usd {bad} error should mention the flag, got: {err}"
        );
    }
}

#[test]
fn rounds_must_be_a_positive_number() {
    for bad in ["0", "-1", "many"] {
        let out = kodama(&["run", "--rounds", bad, "hello"]);
        assert!(!out.status.success(), "--rounds {bad} should fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("invalid --rounds"), "{bad}: {err}");
    }
}
