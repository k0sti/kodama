use std::collections::VecDeque;
use std::fs;
use std::io::{BufReader, Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kodama::acp;
use kodama::budget::{Budget, Usage};
use kodama::echo::{EchoConfig, ToolEvent, ToolSink, extract_echo_blocks, run_echo_block};
use kodama::together::{ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("kodama-{prefix}-{pid}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MockClient {
    budget: Budget,
    replies: Mutex<VecDeque<String>>,
    delay: Duration,
    seen_messages: Mutex<Vec<Vec<ChatMessage>>>,
}

impl MockClient {
    fn new(replies: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            budget: Budget::with_logging(1.0, false),
            replies: Mutex::new(replies.into_iter().map(String::from).collect()),
            delay: Duration::ZERO,
            seen_messages: Mutex::new(Vec::new()),
        })
    }

    fn with_delay(mut replies: Vec<&str>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            budget: Budget::with_logging(1.0, false),
            replies: Mutex::new(replies.drain(..).map(String::from).collect()),
            delay,
            seen_messages: Mutex::new(Vec::new()),
        })
    }
}

impl ChatClient for MockClient {
    fn chat(
        &self,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.seen_messages.lock().unwrap().push(messages.to_vec());
        if !self.delay.is_zero() {
            let steps = 50;
            let step = self.delay / steps;
            for _ in 0..steps {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(ChatError::Cancelled);
                }
                thread::sleep(step);
            }
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err(ChatError::Cancelled);
        }
        self.budget.check_available().map_err(ChatError::Budget)?;

        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "done".to_string());
        on_event(ChatEvent::TextDelta(reply.clone()));
        let rec = self.budget.record(
            "deepseek-ai/DeepSeek-V4.1-Flash",
            Usage {
                prompt_tokens: 100,
                cached_tokens: 20,
                completion_tokens: 40,
            },
        );
        Ok(ChatResponse {
            cache_reported: true,
            truncated: reply.ends_with("[mock-length]"),
            text: reply,
            reasoning: String::new(),
            usage: rec.usage,
            cost_usd: rec.call_cost_usd,
            budget: rec.snapshot,
        })
    }

    fn model(&self) -> &str {
        "deepseek-ai/DeepSeek-V4.1-Flash"
    }

    fn context_window(&self) -> u64 {
        1_048_576
    }

    fn budget(&self) -> &Budget {
        &self.budget
    }
}

fn make_echo_cfg(
    dir: &TempDir,
    client: Arc<dyn ChatClient>,
) -> (EchoConfig, Arc<Mutex<Vec<ToolEvent>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    let on_tool: ToolSink = Arc::new(move |ev| {
        sink_events.lock().unwrap().push(ev);
    });
    let cfg = EchoConfig {
        workspace_root: dir.0.clone(),
        client,
        cancelled: Arc::new(AtomicBool::new(false)),
        call_counter: Arc::new(AtomicU64::new(0)),
        on_tool,
    };
    (cfg, events)
}

#[test]
fn echo_builtin_read_and_sandbox() {
    let dir = TempDir::new("read");
    fs::write(dir.0.join("hello.txt"), "line1\nline2\nline3\n").unwrap();

    let (cfg, events) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let out = run_echo_block(
        r#"
entries = read "."
part = read "hello.txt", 2, 3
print "entries={entries}"
part
"#,
        &cfg,
    );
    assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
    assert!(out.stdout.contains("hello.txt"));
    assert_eq!(out.return_value.as_deref(), Some("line2\nline3"));
    assert_eq!(events.lock().unwrap().len(), 4); // 2 starts + 2 finishes

    // Path traversal outside workspace must fail.
    let escape = run_echo_block(r#"read "../""#, &cfg);
    assert!(escape.error.is_some());

    // Host io/os modules must be stripped from Koto prelude.
    let no_os = run_echo_block(r#"os.name()"#, &cfg);
    assert!(no_os.error.is_some());
}

#[test]
fn echo_builtin_edit_exact_replace_with_raw_strings() {
    let dir = TempDir::new("edit");
    fs::write(
        dir.0.join("sample.rs"),
        "fn greet() {\n    println!(\"old\");\n}\n",
    )
    .unwrap();

    let (cfg, events) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let out = run_echo_block(
        r##"
edit "sample.rs", r#'fn greet() {
    println!("old");
}'#, r#'fn greet() {
    println!("new");
}'#
"##,
        &cfg,
    );
    assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
    let updated = fs::read_to_string(dir.0.join("sample.rs")).unwrap();
    assert!(updated.contains("println!(\"new\")"));

    {
        let evs = events.lock().unwrap();
        let has_diff = evs.iter().any(|e| {
            matches!(
                e,
                ToolEvent::Finish {
                    diff: Some(_),
                    ok: true,
                    ..
                }
            )
        });
        assert!(has_diff, "expected edit tool event to emit diff");
    }

    // Non-unique match must fail cleanly.
    fs::write(dir.0.join("dup.txt"), "foo\nfoo\n").unwrap();
    let dup = run_echo_block(r#"edit "dup.txt", "foo", "bar""#, &cfg);
    assert!(
        dup.error
            .as_deref()
            .unwrap_or("")
            .contains("matched 2 times")
    );
}

#[test]
fn echo_builtin_run_command() {
    let dir = TempDir::new("run");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let out = run_echo_block(
        r#"
res = run "printf 'hello-echo'"
print "ok={res.ok} status={res.status}"
res.stdout
"#,
        &cfg,
    );
    assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
    assert!(out.stdout.contains("ok=true status=0"));
    assert_eq!(out.return_value.as_deref(), Some("hello-echo"));
}

#[test]
fn echo_builtin_ask_and_budget() {
    let dir = TempDir::new("ask");
    let client = MockClient::new(vec!["helper-answer"]);
    let (cfg, _) = make_echo_cfg(&dir, client);
    let out = run_echo_block(
        r#"
ans = ask "summarize"
b = budget()
print "ans={ans} calls={b.calls} ok={b.ok}"
b.spent_usd > 0
"#,
        &cfg,
    );
    assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
    assert!(out.stdout.contains("ans=helper-answer calls=1 ok=true"));
    assert_eq!(out.return_value.as_deref(), Some("true"));
}

#[test]
fn echo_examples_are_literal_inside_other_fences() {
    for (open, close) in [("````markdown", "````"), ("~~~", "~~~"), ("````", "`````")] {
        let reply = format!(
            "{open}\n```echo\nprint 'example'\n```\n{close}\n```echo\nprint 'first'\n```\n```echo\nprint 'second'\n```"
        );
        assert_eq!(
            extract_echo_blocks(&reply),
            ["print 'first'\n", "print 'second'\n"]
        );
    }
    assert!(extract_echo_blocks("~~~md\n```echo\nprint 'example'\n```").is_empty());
    assert!(extract_echo_blocks("    ```echo\n    print 'example'\n    ```").is_empty());
    assert!(extract_echo_blocks("```echo\nprint 'unfinished'").is_empty());
}

#[test]
fn echo_example_does_not_edit_the_workspace_or_start_another_round() {
    use kodama::agent::{AgentSession, StopReason};
    let dir = TempDir::new("literal-echo");
    let file = dir.0.join("note.txt");
    fs::write(&file, "draft").unwrap();
    let mock = MockClient::new(vec![
        "````markdown\n```echo\nedit \"note.txt\", \"draft\", \"changed\"\n```\n````",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock).with_max_rounds(1);
    let result = session
        .run_turn(
            "Show an example",
            Arc::new(AtomicBool::new(false)),
            Arc::new(|_| {}),
        )
        .unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "draft");
    assert_eq!(result, StopReason::EndTurn);
}

#[test]
fn extract_echo_blocks_handles_nested_fences() {
    let reply = "Thinking...\n````echo\nx = 1\n````\nMore text\n```rust\nfn a() {}\n```\n```echo\nread \"a\"\n```";
    let blocks = extract_echo_blocks(reply);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].trim(), "x = 1");
    assert_eq!(blocks[1].trim(), "read \"a\"");
}

#[test]
fn acp_end_to_end_echo_edit_flow() {
    let dir = TempDir::new("acp-e2e");
    fs::write(dir.0.join("note.txt"), "status: draft\n").unwrap();

    let mock = MockClient::new(vec![
        concat!(
            "Checking and updating `note.txt`.\n```echo\n",
            "before = read \"note.txt\"\n",
            "edit \"note.txt\", \"status: draft\", \"status: ready\"\n",
            "res = run \"cat note.txt\"\n",
            "b = budget()\n",
            "print \"after={res.stdout} calls={b.calls}\"\n",
            "```\n",
        ),
        "Updated `note.txt` from draft to ready and verified the content.",
    ]);

    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.0.to_string_lossy(),"mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"kodama-session-1","prompt":[{"type":"text","text":"Mark note.txt as ready"}]}}),
    );

    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    acp::serve(
        BufReader::new(Cursor::new(input.into_bytes())),
        SharedWriter(out_buf.clone()),
        mock.clone(),
    )
    .unwrap();

    let raw = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
    let msgs: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json-rpc line"))
        .collect();

    // Initialize response
    assert_eq!(msgs[0]["id"], 1);
    assert_eq!(msgs[0]["result"]["protocolVersion"], 1);

    // session/new response
    assert_eq!(msgs[1]["id"], 2);
    assert_eq!(msgs[1]["result"]["sessionId"], "kodama-session-1");

    // Streamed updates + final prompt response
    let has_text_chunk = msgs.iter().any(|m| {
        m["method"] == "session/update"
            && m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
    });
    let has_tool_call = msgs.iter().any(|m| {
        m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == "tool_call"
    });
    let has_diff_update = msgs.iter().any(|m| {
        m["method"] == "session/update"
            && m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["content"]
                .as_array()
                .map(|arr| arr.iter().any(|c| c["type"] == "diff"))
                .unwrap_or(false)
    });
    let has_usage = msgs.iter().any(|m| {
        m["method"] == "session/update" && m["params"]["update"]["sessionUpdate"] == "usage_update"
    });
    let prompt_resp = msgs.iter().find(|m| m["id"] == 3).expect("prompt response");

    assert!(has_text_chunk);
    assert!(has_tool_call);
    assert!(has_diff_update);
    assert!(has_usage);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    // Verify file on disk was edited by Echo.
    assert_eq!(
        fs::read_to_string(dir.0.join("note.txt")).unwrap(),
        "status: ready\n"
    );
    // Verify second model call received Echo result feedback.
    let seen = mock.seen_messages.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].last().unwrap().content.contains("[Echo result]"));
    assert!(seen[1].last().unwrap().content.contains("status: ready"));
}

#[test]
fn acp_session_cancel_aborts_inflight_prompt() {
    let dir = TempDir::new("acp-cancel");
    let mock = MockClient::with_delay(vec!["too late"], Duration::from_secs(3));

    // Simple synchronous pipe between test driver and ACP server.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    struct ChannelReader {
        rx: std::sync::mpsc::Receiver<String>,
        buf: Vec<u8>,
        pos: usize,
    }
    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(line) => {
                        self.buf = line.into_bytes();
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.buf.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let out_clone = out_buf.clone();
    let server = thread::spawn(move || {
        let reader = BufReader::new(ChannelReader {
            rx,
            buf: Vec::new(),
            pos: 0,
        });
        acp::serve(reader, SharedWriter(out_clone), mock).unwrap();
    });

    tx.send(format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})
    ))
    .unwrap();
    tx.send(format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.0.to_string_lossy(),"mcpServers":[]}})
    ))
    .unwrap();
    tx.send(format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"kodama-session-1","prompt":[{"type":"text","text":"slow task"}]}})
    ))
    .unwrap();

    thread::sleep(Duration::from_millis(120));
    tx.send(format!(
        "{}\n",
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"kodama-session-1"}})
    ))
    .unwrap();
    drop(tx);
    server.join().unwrap();

    let raw = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
    let msgs: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json-rpc line"))
        .collect();
    let prompt_resp = msgs.iter().find(|m| m["id"] == 3).expect("prompt response");
    assert_eq!(prompt_resp["result"]["stopReason"], "cancelled");
}

#[test]
fn echo_context_persists_across_turns_and_stale_edits_fail() {
    use kodama::agent::{AgentSession, LoopEvent, StopReason};
    let dir = TempDir::new("context");
    let file = dir.0.join("Guide.md");
    fs::write(&file, "# Plan\ndraft\n# Other\nold").unwrap();
    let client = MockClient::new(vec![
        "```echo\nopen 'Guide.md#Plan'\nsay 'Reading'\n```",
        "```echo\nfinish 'Ready'\n```",
        "```echo\nedit 'Guide.md', 'draft', 'ready'\n```",
        "```echo\nfinish 'Conflict'\n```",
        "```echo\nopen 'Guide.md#Plan'\nedit 'Guide.md', 'draft', 'ready'\nclose 'Guide.md#Plan'\nfinish 'Updated'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), client).echo_only();
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut run = |prompt| {
        let out = output.clone();
        let result = session
            .run_turn(
                prompt,
                Arc::new(AtomicBool::new(false)),
                Arc::new(move |ev| {
                    if let LoopEvent::TextChunk(text) = ev {
                        out.lock().unwrap().push(text)
                    }
                }),
            )
            .unwrap();
        assert_eq!(result, StopReason::EndTurn);
        session
            .messages()
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let history = run("inspect");
    assert!(history.contains("# Plan\ndraft") && !history.contains("# Other"));
    fs::write(&file, "# Plan\ndraft\n# Other\nconcurrent").unwrap();
    assert!(run("edit").contains("stale"));
    assert!(fs::read_to_string(&file).unwrap().contains("draft"));
    run("retry");
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "# Plan\nready\n# Other\nconcurrent"
    );
    assert!(session.view().open.is_empty());
    assert_eq!(
        *output.lock().unwrap(),
        ["Reading", "Ready", "Conflict", "Updated"]
    );
}

#[test]
fn echo_only_rejects_unseen_edits_and_disables_the_shell() {
    use kodama::agent::{AgentSession, StopReason};
    let dir = TempDir::new("safe-actions");
    fs::write(dir.0.join("sample"), "initial").unwrap();
    let client = MockClient::new(vec![
        "```echo\nedit 'sample', 'initial', 'changed'\n```",
        "```echo\nrun 'touch forbidden'\n```",
        "```echo\nstart_run 'touch forbidden'\n```",
        "```echo\nfinish 'done'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), client).echo_only();
    let result = session
        .run_turn("test", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    assert_eq!(result, StopReason::EndTurn);
    assert_eq!(fs::read_to_string(dir.0.join("sample")).unwrap(), "initial");
    assert!(!dir.0.join("forbidden").exists());
    let errors = session
        .messages()
        .iter()
        .filter(|m| m.role == "user" && m.content.contains("error:"))
        .count();
    assert_eq!(errors, 3);
}

#[test]
fn a_host_can_let_an_echo_only_agent_run_commands() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("commands");
    let client = MockClient::new(vec!["```echo\nrun 'touch made'\nfinish 'done'\n```"]);
    let mut session = AgentSession::new(dir.0.clone(), client)
        .echo_only()
        .with_commands();
    session
        .run_turn("test", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    assert!(dir.0.join("made").exists());
}

#[test]
fn echo_create_is_exclusive_and_confined() {
    let dir = TempDir::new("create");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let out = run_echo_block("create 'note.md', 'original'", &cfg);
    assert!(out.error.is_none(), "{:?}", out.error);
    for name in ["note.md", "../note.md", "missing/file"] {
        assert!(
            run_echo_block(&format!("create '{name}', 'changed'"), &cfg)
                .error
                .is_some()
        );
    }
    assert_eq!(
        fs::read_to_string(dir.0.join("note.md")).unwrap(),
        "original"
    );
}

#[test]
fn long_threads_keep_latest_request_and_include_opened_text_once() {
    use kodama::agent::{AgentSession, StopReason};
    let dir = TempDir::new("long-thread");
    fs::write(
        dir.0.join("chunk"),
        format!("unique-marker{}", "界".repeat(9500)),
    )
    .unwrap();
    let mut replies = vec!["```echo\nopen 'chunk'\n```"; 6];
    replies.push("```echo\nfinish 'ok'\n```");
    replies
        .push("```echo\nopen 'chunk'\nopen 'chunk'\nopen 'chunk'\nopen 'chunk'\nopen 'chunk'\n```");
    replies.push("```echo\nfinish 'still here'\n```");
    let client = MockClient::new(replies);
    let mut session = AgentSession::new(dir.0.clone(), client.clone()).echo_only();
    for question in ["first task", "next task"] {
        assert_eq!(
            session
                .run_turn(question, Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
                .unwrap(),
            StopReason::EndTurn
        );
    }
    let history = client.seen_messages.lock().unwrap();
    assert_eq!(
        history[1]
            .last()
            .unwrap()
            .content
            .matches("unique-marker")
            .count(),
        1
    );
    for msgs in history.iter() {
        assert_eq!(msgs[0].role, "system");
        assert!(
            msgs.iter()
                .map(|m| m.content.len() + m.role.len() + 128)
                .sum::<usize>()
                <= 120 * 1024
        );
    }
    let last = history.last().unwrap();
    assert!(last.iter().any(|m| m.content == "next task"));
    // Repeated opens now collapse to one full snapshot instead of truncating copies.
    assert_eq!(
        last.iter()
            .map(|m| m.content.matches("unique-marker").count())
            .sum::<usize>(),
        1
    );
    assert!(last.iter().any(|m| m.content.contains(&"界".repeat(9500))));
    assert!(session.rebuilds() > 0);
}

#[test]
fn incremental_edits_are_atomic_and_anchored() {
    let dir = TempDir::new("incremental");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let run = |script| {
        let out = run_echo_block(script, &cfg);
        assert!(out.error.is_none(), "{script}: {:?}", out.error);
        out
    };
    run("create 'a.md', 'a'");
    run("append 'a.md', 'b'");
    run("insert_before 'a.md', 'a', '1'");
    run("insert_after 'a.md', 'b', '2'");
    run("edit 'a.md', 'a','b','b','a'");
    let file = dir.0.join("a.md");
    assert_eq!(fs::read_to_string(&file).unwrap(), "1ba2");
    for s in [
        "edit 'a.md','1','x','oops','y'",
        "edit 'a.md','1b','x','ba','y'",
        "replace 'a.md#L0','bad'",
        "append '../a.md', 'bad'",
    ] {
        assert!(run_echo_block(s, &cfg).error.is_some());
        assert_eq!(fs::read_to_string(&file).unwrap(), "1ba2");
    }
    fs::write(&file, "# Plan\r\nnow\r\n# Later\r\nnow\r\n").unwrap();
    run("replace 'a.md#L4', 'then'");
    run("replace 'a.md#Plan', \"# Plan\\r\\nready\"");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "# Plan\r\nready\r\n# Later\r\nthen\r\n"
    );
    let rust = dir.0.join("a.rs");
    fs::write(&rust, "// Å\nfn one() {}\nfn two() {}\n").unwrap();
    run("replace 'a.rs#fn one', r'fn updated() {}'");
    assert_eq!(
        fs::read_to_string(&rust).unwrap(),
        "// Å\nfn updated() {}\nfn two() {}\n"
    );
    assert!(
        run("find_lines 'a.rs', 'updated'")
            .return_value
            .unwrap()
            .contains("2: fn updated")
    );
}

#[test]
fn created_files_can_be_extended_and_concurrent_changes_survive() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("append");
    let mock = MockClient::new(vec![
        "```echo\ncreate 'x', 'first'\nappend 'x', ' second'\nfinish 'ok'\n```",
        "```echo\nappend 'x', ' lost'\n```",
        "```echo\nfinish 'stale'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock).echo_only();
    let mut run = || {
        session
            .run_turn("edit", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap()
    };
    run();
    let path = dir.0.join("x");
    assert_eq!(fs::read_to_string(&path).unwrap(), "first second");
    fs::write(&path, "concurrent").unwrap();
    run();
    assert_eq!(fs::read_to_string(&path).unwrap(), "concurrent");
    assert!(
        session
            .messages()
            .iter()
            .any(|m| m.content.contains("stale file"))
    );
}

#[test]
fn incomplete_scripts_do_not_loop_or_execute() {
    use kodama::agent::{AgentSession, StopReason};
    let dir = TempDir::new("unfinished");
    let mock = MockClient::new(vec!["```echo\ncreate 'x', 'bad'"; 3]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone()).echo_only();
    assert_eq!(
        session
            .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap(),
        StopReason::MaxTurnRequests
    );
    assert_eq!(mock.seen_messages.lock().unwrap().len(), 2);
    assert!(!dir.0.join("x").exists());
}

#[test]
fn incomplete_then_complete_script_recovers() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("recover");
    let mock = MockClient::new(vec![
        "```echo\ncreate 'x', 'bad'",
        "```echo\ncreate 'x', 'good'\nfinish 'ok'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone()).echo_only();
    session
        .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    assert_eq!(fs::read_to_string(dir.0.join("x")).unwrap(), "good");
    assert_eq!(mock.seen_messages.lock().unwrap().len(), 2);
}

#[test]
fn echo_peer_delivery_and_correlated_reply() {
    use kodama::{agent::AgentSession, mailbox::Mailboxes};
    let dir = TempDir::new("peer");
    let scope = Mailboxes::default();
    let a = scope.register("a").unwrap();
    let b = scope.register("b").unwrap();
    let run = |mail, script| {
        let mock = MockClient::new(vec![script]);
        let mut session = AgentSession::new(dir.0.clone(), mock.clone())
            .with_mailbox(mail)
            .echo_only();
        session
            .run_turn("test", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap();
        mock
    };
    run(
        a.clone(),
        "```echo\nsend 'b', 'question'\nfinish 'queued'\n```",
    );
    let client = run(
        b,
        "```echo\nms = inbox()\nreply ms[0].id, 'answer'\nfinish 'sent'\n```",
    );
    assert!(
        client.seen_messages.lock().unwrap()[0]
            .last()
            .unwrap()
            .content
            .contains("question")
    );
    let msg = a.drain().pop().unwrap();
    assert_eq!(msg.from, "b");
    assert_eq!(msg.reply_to, Some(1));
    assert_eq!(msg.text, "answer");
}

#[test]
fn acp_history_replays_before_load_and_continues_after_restart() {
    use kodama::stream::Streams;
    let dir = TempDir::new("history");
    let cwd = dir.0.to_str().unwrap();
    let agent = dir.0.join("scout");
    fs::create_dir(&agent).unwrap();
    fs::write(agent.join("agent.md"), "").unwrap();
    fs::write(dir.0.join("a.md"), "secret text").unwrap();
    let make = || {
        let log = kodama::agent_log::AgentLog::open(&agent, "zed").unwrap();
        Streams::new(&dir.0, "Kodama").with_agent(log)
    };
    let mut store = make();
    let sid = store.reserve(cwd).unwrap();
    let prompt = "remember Ω\n\n## Assistant\n\nliteral";
    store.start(&json!({"method":"session/prompt","id":9,"params":{"sessionId":sid,"prompt":[{"type":"text","text":prompt}]}})).unwrap();
    store.receive(&json!({"method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"saved!"}}}})).unwrap();
    store
        .receive(&json!({"id":9,"result":{"stopReason":"end_turn"}}))
        .unwrap();
    assert_eq!(make().load(&sid, cwd).unwrap().len(), 1);
    drop(store);
    assert!(make().load("../fake", cwd).is_err());
    assert!(
        make()
            .load("kodama-session-1", cwd)
            .unwrap_err()
            .to_string()
            .contains("temporary ID")
    );
    assert!(make().load(&sid, "/other").is_err());
    assert!(
        make().list(&json!({"cwd":"/other"})).unwrap()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let mock = MockClient::new(vec!["```echo\npin 'a.md'\nfinish 'continued'\n```"]);
    let requests = [
        json!({"id":1,"method":"initialize","params":{"protocolVersion":1}}),
        json!({"id":2,"method":"session/list","params":{"cwd":cwd}}),
        json!({"id":3,"method":"session/load","params":{"cwd":cwd,"sessionId":sid,"mcpServers":[]}}),
        json!({"id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"continue"}]}}),
    ];
    let input = requests
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let out = dir.0.join("responses");
    acp::serve_with_history(
        Cursor::new(input),
        fs::File::create(&out).unwrap(),
        mock.clone(),
        true,
        |p, _| Ok(p),
        Some(make()),
    )
    .unwrap();
    let rows = fs::read_to_string(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let caps = &rows[0]["result"]["agentCapabilities"];
    assert_eq!(caps["loadSession"], true);
    assert!(caps["sessionCapabilities"]["list"].is_object());
    assert_eq!(rows[1]["result"]["sessions"][0]["sessionId"], sid);
    assert_eq!(rows[2]["params"]["update"]["content"]["text"], prompt);
    assert_eq!(rows[3]["params"]["update"]["content"]["text"], "saved!");
    assert_eq!(rows[4]["result"], json!({}));
    let calls = mock.seen_messages.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].iter().any(|m| m.content.contains(prompt)));
    let history = make().load(&sid, cwd).unwrap();
    assert_eq!(history.len(), 2);
    assert!(history[1].answer.contains("continued"));
    // The agent's folder says what it holds, without the text itself.
    let view = fs::read_to_string(agent.join("view.json")).unwrap();
    assert!(!view.contains("secret text"), "{view}");
    let view: Value = serde_json::from_str(&view).unwrap();
    assert_eq!(view["turn"], format!("{sid}:4"));
    assert_eq!(view["nodes"][0]["path"], "a.md");
    assert_eq!(view["nodes"][0]["state"], "pinned");
    assert!(view["tokens"]["total"].as_u64() > view["nodes"][0]["tokens"].as_u64());
}

#[test]
fn legacy_pagination_and_interrupted_turn() {
    use kodama::stream::Streams;
    let dir = TempDir::new("legacy");
    let make = || Streams::new(&dir.0, "Kodama").with_legacy_cwd("/project");
    for i in 0..51 {
        fs::write(
            dir.0.join(format!("1797707526828-{i}.md")),
            "# Kodama · Zed\n\n\n## User\n\nhi\n\n## Assistant\n\npartial",
        )
        .unwrap();
    }
    let first = make().list(&json!({})).unwrap();
    assert_eq!(first["sessions"].as_array().unwrap().len(), 50);
    let page = make().list(&json!({"cursor":first["nextCursor"]})).unwrap();
    assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(page["sessions"][0]["cwd"], "/project");
    let id = "1797707526828-0";
    let mut store = make();
    assert_eq!(store.load(id, "/project").unwrap()[0].answer, "partial");
    store.start(&json!({"method":"session/prompt","id":2,"params":{"sessionId":id,"prompt":[{"type":"text","text":"again"}]}})).unwrap();
    drop(store);
    assert_eq!(make().load(id, "/project").unwrap().len(), 2);
}

#[test]
fn echo_set_changes_only_the_frontmatter_scalar() {
    let dir = TempDir::new("set");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    let path = dir.0.join("card.md");
    let original = "---\r\nstatus:  active  \r\ntags: []\r\n---\r\nstatus: active\r\n";
    fs::write(&path, original).unwrap();
    for script in [
        "set 'card.md', 'missing', 'ready'",
        "set 'card.md', 'status', 'bad\\nother: key'",
        "set 'card.md', 'tags', 'ready'",
    ] {
        assert!(run_echo_block(script, &cfg).error.is_some());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
    let out = run_echo_block("set 'card.md', 'status', 'in-review'", &cfg);
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        original.replacen("active", "in-review", 1)
    );
}

#[test]
fn truncated_closed_fence_never_executes() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("truncated");
    let mock = MockClient::new(vec![
        "```echo\ncreate 'x', 'bad'\n```\n[mock-length]",
        "```echo\ncreate 'x', 'good'\nfinish 'done'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone()).echo_only();
    session
        .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    assert_eq!(fs::read_to_string(dir.0.join("x")).unwrap(), "good");
    let calls = mock.seen_messages.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].last().unwrap().content.contains("Output limit"));
    assert!(!calls[1].iter().any(|m| m.content.contains("bad")));
}

#[test]
fn repeated_script_errors_stop_before_round_limit() {
    use kodama::agent::{AgentSession, StopReason};
    let dir = TempDir::new("syntax");
    let mock = MockClient::new(vec!["```echo\nx = (\n```"; 4]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone()).echo_only();
    assert_eq!(
        session
            .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap(),
        StopReason::MaxTurnRequests
    );
    let calls = mock.seen_messages.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[1].last().unwrap().content.contains("literal braces"));
}

#[test]
fn target_creates_rust() {
    let dir = run_target_test("demo.rs", "fn main() {}\n");
    assert_eq!(
        fs::read_to_string(dir.0.join("demo.rs")).unwrap(),
        "fn main() {}\n"
    );
}

fn run_target_test(name: &str, body: &str) -> TempDir {
    let response = format!("```echo\ntarget '{name}', 'create'\n```\n````file\n{body}````");
    target_turn(&[&response])
}

fn target_turn(replies: &[&str]) -> TempDir {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("literal");
    let mut replies = replies.to_vec();
    replies.push("```echo\nfinish 'ok'\n```");
    let client = MockClient::new(replies);
    let mut session = AgentSession::new(dir.0.clone(), client).echo_only();
    session
        .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    dir
}

#[test]
fn target_preserves_literal_nested_fences_and_crlf() {
    let body = "```echo\r\ncreate 'oops', 'no'\r\n```\r\nλ {x} \\t\r\n";
    let dir = run_target_test("doc.md", body);
    assert_eq!(fs::read_to_string(dir.0.join("doc.md")).unwrap(), body);
    assert!(!dir.0.join("oops").exists());
}

#[test]
fn target_rejects_bad_pairs_and_truncation() {
    let script = "```echo\ntarget 'x', 'create'\n```";
    for tail in [
        "",
        "\n```file\npartial",
        "\n```file\nfirst\n```\n```file\nsecond\n```",
        "\n```file\npartial\n```\n[ mock ]",
        "\n```file\npartial\n```\n[mock-length]",
    ] {
        let dir = target_turn(&[&format!("{script}{tail}")]);
        assert!(!dir.0.join("x").exists());
    }
}

#[test]
fn of_several_scripts_the_first_runs_and_the_model_is_told() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("several");
    let mock = MockClient::new(vec![
        "```echo\ncreate 'a.md', 'one'\n```\n\n```echo\ncreate 'b.md', 'two'\n```\n```echo\nfinish 'both'\n```",
        "```echo\nplan 2, 'Look', 'Write'\ntarget 'c.md', 'create'\n```\n```file\nthree\n```",
        "```echo\nfinish 'done'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone()).echo_only();
    session
        .run_turn("write", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    let text = |name| fs::read_to_string(dir.0.join(name)).ok();
    assert_eq!(text("a.md").as_deref(), Some("one"));
    assert_eq!(text("b.md"), None, "a later step waits for the result");
    assert_eq!(text("c.md").as_deref(), Some("three\n"));
    let seen = mock.seen_messages.lock().unwrap();
    let last = format!("{:?}", seen[1]);
    assert!(last.contains("Only the first echo block") && !last.contains("b.md"));
}

#[test]
fn target_is_single_use_and_reuses_versioned_edits() {
    let dir = target_turn(&[
        "```echo\ntarget 'x', 'create'\ntarget 'leak', 'create'\n```\n```file\none\n```",
        "```echo\ntarget 'x', 'append'\n```\n```file\ntwo\n```",
        "```echo\ntarget 'x#L1', 'replace'\n```\n```file\nONE\n```",
        "```echo\ntarget 'x', 'insert_before', 'two'\n```\n```file\nmiddle\n```",
        "```echo\ntarget 'other', 'create'\n```",
    ]);
    assert_eq!(
        fs::read_to_string(dir.0.join("x")).unwrap(),
        "ONE\nmiddle\ntwo\n"
    );
    for name in ["leak", "other"] {
        assert!(!dir.0.join(name).exists());
    }
}

#[test]
fn round_warning_expires_after_finish() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("rounds");
    let mock = MockClient::new(vec![
        "```echo\nprint 'ok'\n```",
        "```echo\nfinish 'done'\n```",
        "```echo\nfinish 'next'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock.clone())
        .echo_only()
        .with_max_rounds(2);
    for text in ["first", "second"] {
        session
            .run_turn(text, Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap();
    }
    let seen = mock.seen_messages.lock().unwrap();
    assert!(seen[1].last().unwrap().content.contains("Last round"));
    assert!(!seen[2].iter().any(|m| m.content.contains("Last round")));
}

#[test]
fn batch_missing_match_keeps_both_files() {
    let dir = TempDir::new("batch");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    fs::write(dir.0.join("a.txt"), "draft").unwrap();
    fs::write(dir.0.join("b.txt"), "draft").unwrap();
    let result = run_echo_block(
        "batch 'a.txt', 'draft', 'ready', 'b.txt', 'missing', 'ready'",
        &cfg,
    );
    assert!(result.error.is_some());
    assert_eq!(fs::read_to_string(dir.0.join("a.txt")).unwrap(), "draft");
    assert_eq!(fs::read_to_string(dir.0.join("b.txt")).unwrap(), "draft");
}

#[test]
fn batch_groups_aliases_and_reports_one_call_with_each_diff() {
    let dir = TempDir::new("batch-success");
    let (cfg, events) = make_echo_cfg(&dir, MockClient::new(vec![]));
    fs::write(dir.0.join("a"), "a b").unwrap();
    fs::write(dir.0.join("b"), "λ").unwrap();
    let result = run_echo_block("batch 'a', 'a', 'b', './a', 'b', 'c', 'b', 'λ', 'ö'", &cfg);
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(fs::read_to_string(dir.0.join("a")).unwrap(), "b c");
    assert_eq!(fs::read_to_string(dir.0.join("b")).unwrap(), "ö");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    let events = events.lock().unwrap();
    let [
        ToolEvent::Start { id, name, .. },
        ToolEvent::BatchFinish { id: end, diffs, .. },
    ] = events.as_slice()
    else {
        panic!("expected a grouped batch")
    };
    assert_eq!(name, "batch");
    assert_eq!(id, end);
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[0].old_text, "a b");
    assert_eq!(diffs[1].new_text, "ö");
}

#[test]
fn batch_rejects_bad_arguments_conflicts_and_busy_files() {
    let dir = TempDir::new("batch-invalid");
    let (cfg, _) = make_echo_cfg(&dir, MockClient::new(vec![]));
    fs::write(dir.0.join("a"), "abc").unwrap();
    fs::write(dir.0.join("b"), "yes yes").unwrap();
    for script in [
        "batch 'a', 'ab', 'x', 'a', 'bc', 'y'",
        "batch 'a', 'a', 'x', 'b', 'yes', 'no'",
        "batch 'a', 'a', 'x', '../outside', 'a', 'b'",
        "batch 'a', 'a', 'x', 'b'",
        "batch 'a', '', 'x'",
    ] {
        assert!(run_echo_block(script, &cfg).error.is_some(), "{script}");
    }
    let busy = fs::File::open(dir.0.join("b")).unwrap();
    busy.try_lock().unwrap();
    assert!(
        run_echo_block("batch 'a','abc','x','b','yes yes','z'", &cfg)
            .error
            .unwrap()
            .contains("busy")
    );
    assert_eq!(fs::read_to_string(dir.0.join("a")).unwrap(), "abc");
    assert_eq!(fs::read_to_string(dir.0.join("b")).unwrap(), "yes yes");
}

#[test]
fn batch_checks_every_snapshot_and_refreshes_on_success() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("batch-snapshots");
    let a = dir.0.join("a");
    let b = dir.0.join("b");
    fs::write(&a, "draft").unwrap();
    fs::write(&b, "draft").unwrap();
    let mock = MockClient::new(vec![
        "```echo\nopen 'a'\nbatch 'a','draft','bad','b','draft','bad'\n```",
        "```echo\nopen 'b'\nfinish 'opened'\n```",
        "```echo\nbatch 'a','draft','bad','b','draft','bad'\n```",
        "```echo\nfinish 'conflict'\n```",
        "```echo\nopen 'b'\nbatch 'a','draft','done','b','draft','done'\nappend 'a','!'\nappend 'b','!'\nfinish 'ok'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), mock).echo_only();
    let mut run = || {
        session
            .run_turn("change", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
            .unwrap()
    };
    run();
    assert_eq!(fs::read_to_string(&a).unwrap(), "draft");
    fs::write(&b, "draft by peer").unwrap();
    run();
    assert_eq!(fs::read_to_string(&a).unwrap(), "draft");
    assert_eq!(fs::read_to_string(&b).unwrap(), "draft by peer");
    run();
    assert_eq!(fs::read_to_string(&a).unwrap(), "done!");
    assert_eq!(fs::read_to_string(&b).unwrap(), "done by peer!");
    assert!(
        session
            .messages()
            .iter()
            .any(|m| m.content.contains("stale file"))
    );
}

#[test]
fn live_activity_follows_client_capabilities() {
    for notices in [false, true] {
        let dir = TempDir::new("activity");
        let mock = MockClient::new(vec![
            "not for display[mock-length]",
            "```echo\nplan 1, 'Inspect', 'Verify'\nprogress 'Scanning'\n```",
            "```echo\nplan 2\n```",
            "```echo\nplan 0\nfinish 'ok'\n```",
        ]);
        let caps = if notices {
            json!({"session":{"notices":{}}})
        } else {
            json!({})
        };
        let input = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":caps}}),
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.0,"mcpServers":[]}}),
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"kodama-session-1","prompt":[{"type":"text","text":"check"}]}})
        );
        let path = dir.0.join("out");
        acp::serve_with_workspace(
            Cursor::new(input),
            fs::File::create(&path).unwrap(),
            mock,
            true,
            |_, _| Ok(dir.0.clone()),
        )
        .unwrap();
        let raw = fs::read_to_string(path).unwrap();
        let updates: Vec<_> = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["params"]["update"].clone())
            .collect();
        let of_kind = |kind: &str| {
            updates
                .iter()
                .filter(|u| u["sessionUpdate"] == kind)
                .collect::<Vec<_>>()
        };
        let plans = of_kind("plan");
        assert_eq!(plans.len(), 3, "{raw}");
        assert_eq!(plans[0]["entries"][0]["status"], "in_progress");
        assert_eq!(plans[1]["entries"][1]["status"], "in_progress");
        assert!(
            plans[2]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["status"] == "completed")
        );
        assert_eq!(of_kind("notice").len(), usize::from(notices));
        assert_eq!(of_kind("usage_update").len(), 4);
        assert!(!raw.contains("not for display"));
        assert!(
            updates
                .iter()
                .any(|u| u["_meta"]["kodama.dev/activity"]["phase"] == "retry")
        );
        assert!(raw.contains("Scanning"));
        assert!(
            of_kind("agent_message_chunk")
                .iter()
                .all(|u| !u.to_string().contains("Scanning"))
        );
        let start = of_kind("tool_call")[0];
        let end = *of_kind("tool_call_update").last().unwrap();
        assert_eq!(end["toolCallId"], start["toolCallId"]);
        assert_eq!(end["status"], "completed");
    }
}

#[test]
fn idle_windows_share_history_but_turns_require_a_current_snapshot() {
    use kodama::stream::Streams;
    let dir = TempDir::new("two-windows");
    let make = || Streams::new(&dir.0, "Kodama");
    let mut a = make();
    let mut b = make();
    let cwd = "/project";
    let sid = a.reserve(cwd).unwrap();
    let prompt = json!({"method":"session/prompt","id":1,"params":{"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}});
    let end = json!({"id":1,"result":{"stopReason":"end_turn"}});
    a.start(&prompt).unwrap();
    assert_eq!(
        b.load(&sid, cwd).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    a.receive(&end).unwrap();
    assert_eq!(b.load(&sid, cwd).unwrap().len(), 1);
    a.start(&prompt).unwrap();
    assert_eq!(
        b.start(&prompt).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    a.receive(&json!({"id":1,"result":{"stopReason":"cancelled"}}))
        .unwrap();
    assert!(b.start(&prompt).unwrap_err().to_string().contains("Reopen"));
    let (history, changed) = b.load_snapshot(&sid, cwd).unwrap();
    assert!(changed);
    assert_eq!(history.len(), 2);
    b.start(&prompt).unwrap();
    b.receive(&json!({"id":1,"error":{"code":-32603}})).unwrap();
    assert_eq!(a.load(&sid, cwd).unwrap().len(), 3);
    assert!(!a.load_snapshot(&sid, cwd).unwrap().1);
}

#[test]
fn echo_rebuild_keeps_pinned_decision_and_goal_then_reopens_full_selection() {
    use kodama::agent::AgentSession;
    let dir = TempDir::new("rebuild");
    fs::write(dir.0.join("decision"), "DECISION-709").unwrap();
    fs::write(
        dir.0.join("old"),
        format!("{}RECOVER-84", "界".repeat(1600)),
    )
    .unwrap();
    fs::write(dir.0.join("pressure"), "x".repeat(21000)).unwrap();
    let client = MockClient::new(vec![
        "```echo\npin 'decision'\nopen 'old'\n```",
        "```echo\nclose 'old'\nopen 'pressure'\n```",
        "```echo\nclose 'pressure'\nopen 'old'\n```",
        "```echo\nfinish 'ok'\n```",
    ]);
    let mut session = AgentSession::new(dir.0.clone(), client.clone())
        .echo_only()
        .with_context_budget(5000, 3500)
        .unwrap();
    session
        .run_turn(
            "CURRENT-72",
            Arc::new(AtomicBool::new(false)),
            Arc::new(|_| {}),
        )
        .unwrap();
    let calls = client.seen_messages.lock().unwrap();
    assert_eq!(calls.len(), 4);
    let joined = |i: usize| {
        calls[i]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<String>()
    };
    assert!(joined(1).contains("RECOVER-84"));
    assert!(!joined(2).contains("RECOVER-84"));
    assert!(joined(3).contains("RECOVER-84"));
    assert!(!joined(3).contains(&"x".repeat(1000)));
    for i in [2, 3] {
        assert_eq!(joined(i).matches("DECISION-709").count(), 1);
        assert!(joined(i).contains("CURRENT-72"));
    }
    assert!(session.rebuilds() >= 2);
}

fn echo_turn(dir: &TempDir, replies: Vec<&str>) -> (Arc<MockClient>, String) {
    use kodama::agent::{AgentSession, LoopEvent};
    let client = MockClient::new(replies);
    let said = Arc::new(Mutex::new(String::new()));
    let sink = said.clone();
    AgentSession::new(dir.0.clone(), client.clone())
        .echo_only()
        .run_turn(
            "test",
            Arc::new(AtomicBool::new(false)),
            Arc::new(move |event| {
                if let LoopEvent::TextChunk(text) = event {
                    sink.lock().unwrap().push_str(&text);
                }
            }),
        )
        .unwrap();
    let said = said.lock().unwrap().clone();
    (client, said)
}

fn last_feedback(client: &MockClient, call: usize) -> String {
    client.seen_messages.lock().unwrap()[call]
        .iter()
        .rfind(|m| m.content.contains("[Echo result]"))
        .unwrap()
        .content
        .clone()
}

#[test]
fn failed_script_lists_what_it_already_changed() {
    let dir = TempDir::new("partial");
    fs::write(dir.0.join("a.txt"), "one\n").unwrap();
    fs::write(dir.0.join("b.txt"), "two\n").unwrap();
    let (client, _) = echo_turn(
        &dir,
        vec![
            "```echo\nread 'a.txt'\nread 'b.txt'\nedit 'a.txt', 'one', 'ONE'\nedit 'b.txt', 'zzz', 'TWO'\n```",
            "```echo\nedit 'b.txt', 'zzz', 'TWO'\n```",
            "```echo\nfinish 'done'\n```",
        ],
    );
    assert_eq!(fs::read_to_string(dir.0.join("a.txt")).unwrap(), "ONE\n");
    let partial = last_feedback(&client, 1);
    assert!(partial.contains("not undone: changed a.txt."), "{partial}");
    let clean = last_feedback(&client, 2);
    assert!(!clean.contains("not undone"), "{clean}");
}

#[test]
fn error_after_finish_returns_to_the_model_without_the_answer() {
    let dir = TempDir::new("finish-error");
    let (client, said) = echo_turn(
        &dir,
        vec![
            "```echo\nfinish 'too early'\ncreate 'late.txt', 'x'\n```",
            "```echo\nfinish 'really done'\n```",
        ],
    );
    assert_eq!(said, "really done");
    assert!(last_feedback(&client, 1).contains("The finish answer was not sent."));
    assert!(!dir.0.join("late.txt").exists());
}
