//! MCP tools through Echo, against a scripted server on in-process pipes.
use kodama::agent::{AgentSession, LoopEvent, StopReason};
use kodama::budget::{Budget, Usage};
use kodama::echo::ToolEvent;
use kodama::mcp::Client;
use kodama::together::{ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse};
use kodama::tools::Tools;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct Model {
    budget: Budget,
    replies: Mutex<VecDeque<String>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
}

impl ChatClient for Model {
    fn chat(
        &self,
        messages: &[ChatMessage],
        _: &AtomicBool,
        _: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        let script = self.replies.lock().unwrap().pop_front();
        let script = script.unwrap_or_else(|| "finish 'done'".into());
        let record = self.budget.record(self.model(), Usage::default());
        Ok(ChatResponse {
            cache_reported: true,
            truncated: false,
            text: format!("```echo\n{script}\n```"),
            reasoning: String::new(),
            usage: record.usage,
            cost_usd: record.call_cost_usd,
            budget: record.snapshot,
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

type Log = Arc<Mutex<Vec<Value>>>;

fn tool(name: &str, description: &str, key: &str) -> Value {
    json!({"name":name,"description":description,"inputSchema":{
        "type":"object","properties":{key:{"type":"string"}},"required":[key],
        "additionalProperties":true}})
}

/// A server of either era. `slow` never answers, `fail` reports its own error.
fn connect(modern: bool, timeout: Duration) -> (Result<Client, String>, Log) {
    connect_after(Duration::ZERO, modern, timeout)
}

fn connect_after(
    startup: Duration,
    modern: bool,
    timeout: Duration,
) -> (Result<Client, String>, Log) {
    let (requests, to_server) = std::io::pipe().unwrap();
    let (from_server, mut replies) = std::io::pipe().unwrap();
    let log = Log::default();
    let seen = log.clone();
    thread::spawn(move || {
        thread::sleep(startup);
        let mut lines = BufReader::new(requests).lines();
        while let Some(line) = lines.next() {
            let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
            seen.lock().unwrap().push(message.clone());
            if message["method"].is_null() || message["id"].is_null() {
                continue;
            }
            let params = &message["params"];
            let mut reply = json!({"jsonrpc":"2.0","id":message["id"]});
            let text = |text: String| json!({"content":[{"type":"text","text":text}]});
            match message["method"].as_str().unwrap() {
                "server/discover" if modern => {
                    reply["result"] = json!({"supportedVersions":["2026-07-28"]});
                }
                "initialize" if !modern => {
                    reply["result"] = json!({"protocolVersion":"2025-06-18","capabilities":{}});
                }
                "tools/list" if params["cursor"].is_null() => {
                    reply["result"] = json!({"nextCursor":"2","tools":[
                        tool("echo", "Repeat a text", "text"),
                        tool("delete_all", "Remove everything", "why"),
                    ]});
                }
                "tools/list" => {
                    reply["result"] = json!({"tools":[
                        tool("fail", "Always fails", "text"),
                        tool("slow", "Never answers", "text"),
                    ]});
                }
                "tools/call" => match params["name"].as_str().unwrap() {
                    "echo" => {
                        // The client must answer this while its own call waits.
                        let ping = json!({"jsonrpc":"2.0","id":"p1","method":"ping"});
                        writeln!(replies, "{ping}").unwrap();
                        let pong = lines.next().unwrap().unwrap();
                        seen.lock()
                            .unwrap()
                            .push(serde_json::from_str(&pong).unwrap());
                        reply["result"] = text(format!("heard {}", params["arguments"]));
                    }
                    "fail" => {
                        reply["result"] = text("no such page".into());
                        reply["result"]["isError"] = true.into();
                    }
                    "slow" => continue,
                    other => panic!("unexpected tool {other}"),
                },
                _ => reply["error"] = json!({"code":-32601,"message":"unknown method"}),
            }
            writeln!(replies, "{reply}").unwrap();
        }
    });
    (Client::connect(from_server, to_server, timeout), log)
}

fn requests(log: &Log, method: &str) -> Vec<Value> {
    let log = log.lock().unwrap();
    log.iter()
        .filter(|m| m["method"] == method)
        .cloned()
        .collect()
}

struct Run {
    root: PathBuf,
    model: Arc<Model>,
    log: Log,
    events: Vec<ToolEvent>,
    stop: StopReason,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Run {
    /// What the model saw as the result of script number `index`.
    fn feedback(&self, index: usize) -> String {
        let seen = self.model.seen.lock().unwrap();
        let mut results = seen[index + 1]
            .iter()
            .filter(|m| m.content.contains("[Echo result]"));
        results.nth(index).unwrap().content.clone()
    }
}

fn run(scripts: &[&str], timeout: Duration, cancel_after: Option<Duration>) -> Run {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "kodama-tools-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let (client, log) = connect(true, timeout);
    let tools = Tools::default()
        .mount(
            "demo",
            "Demo tools",
            client.unwrap(),
            &["slow", "echo", "fail"],
        )
        .unwrap();
    let model = Arc::new(Model {
        budget: Budget::with_logging(1.0, false),
        replies: Mutex::new(scripts.iter().map(|s| s.to_string()).collect()),
        seen: Mutex::default(),
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    if let Some(delay) = cancel_after {
        let (cancelled, log) = (cancelled.clone(), log.clone());
        thread::spawn(move || {
            // From when the server has the call: before that, none is cancelled.
            while requests(&log, "tools/call").is_empty() {
                thread::sleep(Duration::from_millis(2));
            }
            thread::sleep(delay);
            cancelled.store(true, Ordering::SeqCst);
        });
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let stop = AgentSession::new(root.clone(), model.clone())
        .with_tools(Arc::new(tools))
        .echo_only()
        .run_turn(
            "test",
            cancelled,
            Arc::new(move |event| {
                if let LoopEvent::Tool(event) = event {
                    sink.lock().unwrap().push(event);
                }
            }),
        )
        .unwrap();
    let events = events.lock().unwrap().clone();
    Run {
        root,
        model,
        log,
        events,
        stop,
    }
}

const LONG: Duration = Duration::from_secs(10);

#[test]
fn schemas_load_only_when_a_tool_is_opened() {
    let run = run(
        &["open 'tools/mcp/demo'", "open 'tools/mcp/demo/echo'"],
        LONG,
        None,
    );
    let system = run.model.seen.lock().unwrap()[0][0].content.clone();
    assert!(system.contains("tools/mcp/demo  Demo tools"));
    assert!(!system.contains("Repeat a text"));
    let server = run.feedback(0);
    assert!(server.contains("tools/mcp/demo/echo  Repeat a text"));
    assert!(!server.contains("schema") && !server.contains("delete_all"));
    assert!(run.feedback(1).contains(r#""required":["text"]"#));
}

#[test]
fn a_call_reaches_the_server_and_returns_its_text() {
    let run = run(
        &["r = call 'tools/mcp/demo/echo', {text: 'hi', n: [1, 2.5, true, null]}\nprint r"],
        LONG,
        None,
    );
    let feedback = run.feedback(0);
    assert!(
        feedback.contains(r#"heard {"n":[1,2.5,true,null],"text":"hi"}"#),
        "{feedback}"
    );
    let calls = requests(&run.log, "tools/call");
    assert_eq!(
        calls[0]["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    let pong = run
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "p1" && m["result"].is_object());
    assert!(pong);
    // Activity names the tool and leaves out inputs and results.
    assert!(!format!("{:?}", run.events).contains("hi"));
}

#[test]
fn an_answer_that_nobody_has_read_does_not_end_the_turn() {
    let finish = "finish call 'tools/mcp/demo/echo', {text: 'hi'}";
    let seen = |run: &Run| run.model.seen.lock().unwrap().len();
    let first = run(&[finish, "finish 'It says hi'"], LONG, None);
    let feedback = first.feedback(0);
    assert!(feedback.contains("your turn goes on"), "{feedback}");
    assert!(feedback.contains(r#"heard {"text":"hi"}"#), "{feedback}");
    assert_eq!((seen(&first), first.stop), (2, StopReason::EndTurn));

    // Who has read it may finish with it, and own words about it go out at once.
    let again = run(&[finish, finish, "finish 'too late'"], LONG, None);
    assert_eq!((seen(&again), again.stop), (2, StopReason::EndTurn));
    let own = "r = call 'tools/mcp/demo/echo', {text: 'hi'}\nfinish 'It says {r}'";
    assert_eq!(seen(&run(&[own, "finish 'too late'"], LONG, None)), 1);

    // Another answer is unread again, however often it happens.
    let next = |text: &str| format!("finish call 'tools/mcp/demo/echo', {{text: '{text}'}}");
    let (b, c) = (next("b"), next("c"));
    let often = run(&[finish, "print 1", &b, &c, "finish 'done'"], LONG, None);
    assert_eq!((seen(&often), often.stop), (5, StopReason::EndTurn));
}

#[test]
fn a_script_with_a_forbidden_tool_does_nothing_at_all() {
    let run = run(
        &[
            "create 'a.txt', 'x'\ncall 'tools/mcp/demo/delete_all', {why: 'no'}",
            // A computed path passes the first check and is refused by the call.
            "p = 'delete_all'\ncall 'tools/mcp/demo/{p}', {why: 'no'}",
        ],
        LONG,
        None,
    );
    assert!(
        run.feedback(0)
            .contains("Nothing in this script ran. Line 2")
    );
    assert!(!run.root.join("a.txt").exists());
    assert!(
        run.feedback(1)
            .contains("no tool 'tools/mcp/demo/delete_all'")
    );
    assert!(requests(&run.log, "tools/call").is_empty());
}

#[test]
fn a_misspelled_call_stops_the_script_before_it_starts() {
    let run = run(
        &[
            "create 'a.txt', 'x'\nif false\n  finsh 'done'",
            "twice = |x| x * 2\nshow = |f, x| f x\nprint show twice, 4\nprint size 'abc'\nprint 'abc'.to_uppercase()",
        ],
        LONG,
        None,
    );
    let feedback = run.feedback(0);
    assert!(
        feedback.contains("Line 3: 'finsh' is not defined."),
        "{feedback}"
    );
    assert!(!run.root.join("a.txt").exists());
    let valid = run.feedback(1);
    assert!(
        valid.contains("8\n3\nABC") && !valid.contains("error:"),
        "{valid}"
    );
}

#[test]
fn failures_reach_the_model_with_what_was_done() {
    let run = run(
        &[
            "call 'tools/mcp/demo/echo'",
            "call 'tools/mcp/demo/fail', {text: 'x'}",
        ],
        LONG,
        None,
    );
    assert!(run.feedback(0).contains("needs 'text'"));
    let failed = run.feedback(1);
    assert!(failed.contains("tool failed: no such page"));
    assert!(failed.contains("not undone: called tools/mcp/demo/fail."));
    assert_eq!(requests(&run.log, "tools/call").len(), 1);
}

#[test]
fn a_slow_call_can_be_cancelled_or_time_out() {
    let started = Instant::now();
    let slow = "call 'tools/mcp/demo/slow', {text: 'x'}";
    let cancelled = run(&[slow], LONG, Some(Duration::from_millis(100)));
    assert_eq!(cancelled.stop, StopReason::Cancelled);
    let late = run(&[slow], Duration::from_millis(200), None);
    assert!(
        late.feedback(0)
            .contains("timed out, the server may still have acted")
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    // The pipe delivers the notification just after the call returns.
    for run in [&cancelled, &late] {
        while requests(&run.log, "notifications/cancelled").is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn older_servers_get_the_handshake_and_bad_mounts_are_refused() {
    let (client, log) = connect(false, LONG);
    let client = client.unwrap();
    assert_eq!(client.tools(&AtomicBool::new(false)).unwrap().len(), 4);
    assert_eq!(requests(&log, "notifications/initialized").len(), 1);
    assert!(requests(&log, "tools/list")[0]["params"]["_meta"].is_null());
    let missing = Tools::default().mount("demo", "", client, &["ehco"]);
    assert!(missing.err().unwrap().contains("no usable tool 'ehco'"));
}

/// A server program from before 2026-07-28. It notes calls and its own end.
const SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":"2025-11-25","capabilities":{}}' ;;
    *'"tools/list"'*) r='{"tools":[{"name":"post","description":"Post a text","inputSchema":{"type":"object","required":["text"]}}]}' ;;
    *'"tools/call"'*) echo call >> calls.log; r='{"content":[{"type":"text","text":"posted by '$WHO'"}]}' ;;
    *'"id"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"?"}}\n' "$id"; continue ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
echo end >> ended.log
"#;

struct Editor {
    root: PathBuf,
    model: Arc<Model>,
    asked: Vec<Value>,
    result: Value,
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Run one prompt over ACP, answering each approval with the next outcome.
/// None closes the connection instead of answering.
fn edit(name: &str, mcp: bool, scripts: &[&str], outcomes: Vec<Option<Value>>) -> Editor {
    let root = std::env::temp_dir().join(format!("kodama-mcp-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let model = Arc::new(Model {
        budget: Budget::with_logging(1.0, false),
        replies: Mutex::new(scripts.iter().map(|s| s.to_string()).collect()),
        seen: Mutex::default(),
    });
    let (requests, to_agent) = std::io::pipe().unwrap();
    let (from_agent, output) = std::io::pipe().unwrap();
    let client = model.clone();
    let agent = thread::spawn(move || {
        let input = BufReader::new(requests);
        let folder = |path, _| Ok(path);
        if mcp {
            kodama::acp::serve_with_mcp(input, output, client, true, folder, None)
        } else {
            kodama::acp::serve_with_history(input, output, client, true, folder, None)
        }
    });
    let mut to_agent = Some(to_agent);
    let start = json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{
        "cwd":root,"mcpServers":[
            {"name":"my blog","command":"/bin/sh","args":["-c",SERVER],
                "env":[{"name":"WHO","value":"kodama"}]},
            {"type":"http","name":"remote","url":"https://example.invalid","headers":[]},
    ]}});
    writeln!(to_agent.as_mut().unwrap(), "{start}").unwrap();
    let mut outcomes = VecDeque::from(outcomes);
    let mut asked = Vec::new();
    let mut result = Value::Null;
    for line in BufReader::new(from_agent).lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut reply = None;
        if message["id"] == 1 {
            reply = Some(
                json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
                "sessionId":message["result"]["sessionId"],
                "prompt":[{"type":"text","text":"test"}]}}),
            );
        } else if message["method"] == "session/request_permission" {
            asked.push(message["params"].clone());
            match outcomes.pop_front().expect("unexpected approval request") {
                Some(outcome) => {
                    reply = Some(json!({"jsonrpc":"2.0","id":message["id"],
                        "result":{"outcome":outcome}}));
                }
                None => to_agent = None,
            }
        } else if message["id"] == 2 {
            result = message["result"].clone();
            break;
        }
        if let Some(reply) = reply {
            writeln!(to_agent.as_mut().unwrap(), "{reply}").unwrap();
        }
    }
    drop(to_agent);
    agent.join().unwrap().unwrap();
    Editor {
        root,
        model,
        asked,
        result,
    }
}

fn pick(option: &str) -> Option<Value> {
    Some(json!({"outcome":"selected","optionId":option}))
}

const POST: &str = "print call 'tools/mcp/my-blog/post', {text: 'hello'}";

#[test]
fn an_editor_server_starts_on_use_and_each_call_is_approved() {
    let run = edit(
        "approve",
        true,
        &["open 'tools/mcp/my-blog'", POST, POST, POST, POST],
        vec![pick("reject"), pick("once"), pick("session")],
    );
    assert_eq!(run.result["stopReason"], "end_turn");
    let seen = run.model.seen.lock().unwrap();
    assert!(seen[0][0].content.contains("tools/mcp/my-blog\n"));
    assert!(seen[0][0].content.contains("tools/mcp/remote"));
    let last: String = seen
        .last()
        .unwrap()
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert!(last.contains("tools/mcp/my-blog/post  Post a text"));
    assert_eq!(last.matches("did not approve this call").count(), 1);
    assert_eq!(last.matches("posted by kodama").count(), 3);
    assert!(
        !last.contains("not undone: called"),
        "a refused call never ran"
    );
    // The person sees exactly what would be sent.
    assert_eq!(
        run.asked[0]["toolCall"]["rawInput"]["input"],
        json!({"text":"hello"})
    );
    assert_eq!(run.asked.len(), 3);
    let log = |name| std::fs::read_to_string(run.root.join(name)).unwrap();
    assert_eq!(log("calls.log").lines().count(), 3);
    assert_eq!(log("ended.log"), "end\n");
}

#[test]
fn a_cancelled_or_abandoned_approval_never_makes_the_call() {
    let cancelled = edit(
        "cancel",
        true,
        &[POST],
        vec![Some(json!({"outcome":"cancelled"}))],
    );
    let gone = edit("gone", true, &[POST], vec![None]);
    for run in [&cancelled, &gone] {
        assert_eq!(run.asked.len(), 1);
        assert!(!run.root.join("calls.log").exists());
    }
}

#[test]
fn hosts_that_did_not_opt_in_start_nothing() {
    let run = edit("off", false, &[POST], vec![]);
    let seen = run.model.seen.lock().unwrap();
    assert!(!seen[0][0].content.contains("tools/mcp"));
    assert!(
        seen[1]
            .iter()
            .any(|m| m.content.contains("'call' is not defined"))
    );
}

#[test]
fn a_new_server_that_starts_slowly_is_not_taken_for_an_old_one() {
    let (client, log) = connect_after(Duration::from_millis(1500), true, Duration::from_secs(1));
    let tools = client.unwrap().tools(&AtomicBool::new(false)).unwrap();
    assert_eq!(tools.len(), 4);
    assert_eq!(requests(&log, "initialize").len(), 1);
    assert!(requests(&log, "tools/list")[0]["params"]["_meta"].is_object());
}

/// A host that records what it is asked, and refuses one command.
#[derive(Default)]
struct FakeHost {
    seen: Log,
    down: bool,
}

impl kodama::tools::Host for FakeHost {
    fn servers(&self) -> Vec<(String, String)> {
        vec![("kota".into(), "Notes and messages".into())]
    }
    fn tools(&self, server: &str, _: &AtomicBool) -> Result<Vec<kodama::mcp::Tool>, String> {
        assert_eq!(server, "kota");
        if self.down {
            return Err("nobody home".into());
        }
        Ok(vec![kodama::mcp::Tool {
            name: "read_note".into(),
            description: "Read a note".into(),
            schema: json!({"required":["path"],"properties":{"path":{},"limit":{}}}),
            read_only: true,
        }])
    }
    fn call(
        &self,
        id: &str,
        server: &str,
        tool: &str,
        input: &Value,
        _: &AtomicBool,
    ) -> Result<String, String> {
        let entry = json!([id, server, tool, input]);
        self.seen.lock().unwrap().push(entry);
        Ok("note text".into())
    }
    fn run(
        &self,
        id: &str,
        command: &str,
        folder: Option<&str>,
        _: &AtomicBool,
    ) -> Result<kodama::tools::RunResult, String> {
        let entry = json!([id, command, folder]);
        self.seen.lock().unwrap().push(entry);
        if command == "secret" {
            return Err("blocked by the person's settings".into());
        }
        Ok(kodama::tools::RunResult {
            ok: false,
            status: 3,
            stdout: "out".into(),
            stderr: "err".into(),
        })
    }
}

fn hosted(host: FakeHost, scripts: &[&str]) -> (Arc<Model>, Vec<Value>) {
    let seen = host.seen.clone();
    let model = Arc::new(Model {
        budget: Budget::with_logging(1.0, false),
        replies: Mutex::new(scripts.iter().map(|s| s.to_string()).collect()),
        seen: Mutex::default(),
    });
    AgentSession::new(std::env::temp_dir(), model.clone())
        .with_tools(Arc::new(Tools::default().with_host(Arc::new(host))))
        .echo_only()
        .run_turn("test", Arc::new(AtomicBool::new(false)), Arc::new(|_| {}))
        .unwrap();
    let seen = seen.lock().unwrap().clone();
    (model, seen)
}

/// Everything the model was sent, for checks on wording.
fn sent(model: &Model) -> String {
    let seen = model.seen.lock().unwrap();
    let last = seen.last().unwrap().iter();
    last.map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn host_commands_and_named_tools_reach_the_host() {
    let (model, seen) = hosted(
        FakeHost::default(),
        &[
            "r = run 'make', '/srv'\nprint r.status, r.stdout, r.stderr\nprint (kota.read_note {path: 'a.md'})",
            "run 'secret'",
        ],
    );
    assert_eq!(
        seen,
        [
            json!(["echo-1", "make", "/srv"]),
            json!(["echo-2", "kota", "read_note", {"path":"a.md"}]),
            json!(["echo-3", "secret", null]),
        ]
    );
    let text = sent(&model);
    assert!(
        text.contains("(3, 'out', 'err')") || text.contains("3, out, err"),
        "{text}"
    );
    assert!(text.contains("note text") && text.contains("blocked by the person's settings"));
}

#[test]
fn an_unknown_named_tool_stops_the_script_before_it_acts() {
    let (model, seen) = hosted(
        FakeHost::default(),
        &["run 'make'\nkota.delete_everything {}"],
    );
    assert_eq!(seen, Vec::<Value>::new());
    assert!(sent(&model).contains("Line 2: 'kota.delete_everything' is not defined"));
}

#[test]
fn a_host_that_cannot_list_tools_only_stops_scripts_that_use_them() {
    let down = || FakeHost {
        down: true,
        ..Default::default()
    };
    let (_, seen) = hosted(down(), &["x = 'see kota.example'\nrun 'make'"]);
    assert_eq!(seen.len(), 1);
    let (model, seen) = hosted(down(), &["run 'make'\nkota.read_note {path: 'a.md'}"]);
    assert_eq!(seen.len(), 0);
    assert!(sent(&model).contains("nobody home"));
}

#[test]
fn an_input_name_the_tool_does_not_have_is_refused() {
    let script = "kota.read_note {path: 'a.md', folder: 'x'}";
    let (model, seen) = hosted(FakeHost::default(), &[script]);
    assert_eq!(seen.len(), 0);
    let text = sent(&model);
    assert!(text.contains("has no input 'folder', it takes"), "{text}");
}
