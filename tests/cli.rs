//! The command line, as far as it goes without a key or a network.
use std::process::Command;

/// A scratch folder that removes itself when the test ends.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kodama-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
    fn write(&self, name: &str, text: &str) -> std::path::PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).expect("write temp file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

#[test]
fn render_takes_flags_in_either_order_and_defaults_root() {
    let dir = TempDir::new("render");
    dir.write("a.txt", "hello from a\n");
    let view = dir.write("view.json", r#"{"open": [{"path": "a.txt"}]}"#);
    let view = view.to_str().unwrap();
    let root = dir.0.to_str().unwrap();

    for args in [
        vec!["render", "--root", root, "--view", view],
        vec!["render", "--view", view, "--root", root],
    ] {
        let out = kodama(&args);
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("hello from a"), "{args:?} printed {text:?}");
    }

    // Without --root the current folder is used, as `kodama run` does.
    let out = Command::new(env!("CARGO_BIN_EXE_kodama"))
        .args(["render", "--view", view])
        .current_dir(&dir.0)
        .output()
        .expect("run kodama");
    assert!(out.status.success(), "default root failed: {out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("hello from a"), "printed {text:?}");
}

#[test]
fn render_reports_missing_and_unknown_flags() {
    let out = kodama(&["render", "--root", "."]);
    assert!(!out.status.success(), "missing --view should fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--view"), "error should mention --view: {err}");

    let out = kodama(&["render", "--view", "x", "--nope"]);
    assert!(!out.status.success(), "unknown flag should fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("--nope"),
        "error should mention the flag: {err}"
    );
}
