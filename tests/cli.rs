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

#[test]
fn a_key_is_saved_for_this_user_only_and_a_missing_one_is_explained() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("key");
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kodama"))
            .args(args)
            .env("XDG_CONFIG_HOME", &dir.0)
            .env_remove("KODAMA_TOGETHER_KEY_FILE")
            .env_remove("KODAMA_MODEL")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // It may finish without reading.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let (ok, told) = run(&["run", "hello"], "");
    assert!(
        !ok && told.contains("kodama key") && told.contains("local/NAME"),
        "{told}"
    );
    assert!(!run(&["key"], "\n").0, "an empty key is refused");
    let (ok, told) = run(&["key"], "test-key-1\n");
    assert!(ok && !told.contains("test-key-1"), "{told}");
    let file = dir.0.join("kodama/secrets/together-api-key");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "test-key-1\n");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A model server on this computer, which says one thing and tells what it was asked.
fn local_model(reply: &str) -> (String, std::thread::JoinHandle<(String, String)>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]});
    let usage = serde_json::json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":5,"total_tokens":10}});
    let events = format!("data: {delta}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let served = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (mut head, mut length) = (String::new(), 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            head.push_str(&line);
            if line.trim().is_empty() {
                break;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        )
        .unwrap();
        (head, String::from_utf8(body).unwrap())
    });
    (url, served)
}

#[test]
fn a_local_model_works_without_a_key() {
    let dir = TempDir::new("local");
    let (url, served) =
        local_model("```echo\ncreate 'hello.md', 'made here'\nfinish 'All done'\n```");
    let out = Command::new(env!("CARGO_BIN_EXE_kodama"))
        .args(["run", "--no-commands", "--model", "local/tiny", "--root"])
        .args([dir.0.to_str().unwrap(), "Say hello"])
        .env("KODAMA_LOCAL_URL", url)
        .env("KODAMA_TOGETHER_KEY_FILE", dir.0.join("no-key"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("All done"));
    let made = std::fs::read_to_string(dir.0.join("hello.md")).unwrap();
    assert_eq!(made.trim(), "made here");
    let (head, body) = served.join().unwrap();
    assert!(head.starts_with("POST /v1/chat/completions"), "{head}");
    assert!(body.contains("\"model\":\"tiny\""), "{body}");
}
