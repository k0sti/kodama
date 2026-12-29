//! MCP over HTTP, against a small server that checks what it is sent.
use kodama::agent::AgentSession;
use kodama::budget::{Budget, Usage};
use kodama::mcp::{Client, Remote};
use kodama::policy::Policy;
use kodama::together::{ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse};
use kodama::tools::{Approve, Tools};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Era {
    /// Answers in plain JSON.
    Modern,
    /// Answers in event streams.
    Streaming,
    /// Needs `initialize` and a session.
    Legacy,
}

type Log = Arc<Mutex<Vec<(HashMap<String, String>, Value)>>>;

fn serve(era: Era) -> (Remote, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let log = Log::default();
    let seen = log.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (stream, seen) = (stream.unwrap(), seen.clone());
            thread::spawn(move || answer(era, stream, &seen));
        }
    });
    let headers = vec![("Authorization".into(), "Bearer secret".into())];
    (Remote { url, headers }, log)
}

fn answer(era: Era, mut stream: TcpStream, log: &Log) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /mcp"), "{line}");
    let mut headers = HashMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim().split_once(':') else {
            break;
        };
        headers.insert(name.to_lowercase(), value.trim().to_string());
    }
    let mut body = vec![0; headers["content-length"].parse().unwrap()];
    reader.read_exact(&mut body).unwrap();
    let message: Value = serde_json::from_slice(&body).unwrap();
    log.lock().unwrap().push((headers.clone(), message.clone()));
    let mut reply = |status: &str, kind: &str, extra: &str, body: &str| {
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    };
    if headers.get("authorization").map(String::as_str) != Some("Bearer secret") {
        return reply("401 Unauthorized", "text/plain", "", "who are you?");
    }
    let method = message["method"].as_str().unwrap();
    let params = &message["params"];
    if message["id"].is_null() {
        return reply("202 Accepted", "text/plain", "", "");
    }
    let mut extra = String::new();
    if era == Era::Legacy {
        if method == "initialize" {
            extra = "Mcp-Session-Id: s-1\r\n".into();
        } else if headers.get("mcp-session-id").map(String::as_str) != Some("s-1") {
            return reply("400 Bad Request", "text/plain", "", "no session");
        }
    } else {
        assert_eq!(headers["mcp-protocol-version"], "2026-07-28");
        assert_eq!(headers["mcp-method"], method);
        let name = params["name"].as_str().or(params["uri"].as_str());
        assert_eq!(headers.get("mcp-name").map(String::as_str), name);
    }
    let result = match method {
        "server/discover" => json!({"supportedVersions":["2026-07-28"],
            "capabilities":{"tools":{},"resources":{},"prompts":{}}}),
        "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
        "tools/list" => json!({"tools":[
            {"name":"echo","description":"Repeat","inputSchema":{"type":"object",
                "properties":{"text":{"type":"string","x-mcp-header":"Text"}}}},
            {"name":"slow","description":"Never","inputSchema":{"type":"object"}},
            {"name":"broken","inputSchema":{"properties":{"n":{"type":"number","x-mcp-header":"N"}}}}]}),
        "tools/call" if params["name"] == "slow" => {
            thread::sleep(Duration::from_secs(3));
            return;
        }
        "tools/call" => json!({"resultType":"complete","content":[{"type":"text",
            "text":format!("heard {}", params["arguments"]["text"])}]}),
        "resources/list" => {
            json!({"resources":[{"uri":"file:///a/b.md","name":"b","description":"A note"}]})
        }
        "resources/read" => json!({"contents":[{"uri":params["uri"],"text":"the note"}]}),
        "prompts/list" => json!({"prompts":[{"name":"hello","description":"Greets"},
            {"name":"review","description":"Reviews","arguments":[{"name":"code","required":true}]}]}),
        "prompts/get" => json!({"messages":[{"role":"user","content":{"type":"text",
            "text":format!("prompt {} {}", params["name"], params["arguments"])}}]}),
        other => panic!("{other}"),
    };
    let message = json!({"jsonrpc":"2.0","id":message["id"],"result":result});
    if era == Era::Streaming {
        let progress = json!({"jsonrpc":"2.0","method":"notifications/progress","params":{}});
        let body = format!(": hi\n\nevent: message\ndata: {progress}\n\ndata: {message}\n\n");
        reply("200 OK", "text/event-stream", &extra, &body);
    } else {
        reply("200 OK", "application/json", &extra, &message.to_string());
    }
}

const WAIT: Duration = Duration::from_secs(5);

fn go() -> AtomicBool {
    AtomicBool::new(false)
}

#[test]
fn every_era_answers_over_http() {
    for era in [Era::Modern, Era::Streaming, Era::Legacy] {
        let (remote, log) = serve(era);
        let client = Client::remote(&remote, WAIT, &go()).unwrap();
        let names: Vec<_> = client
            .tools(&go())
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["echo", "slow"]);
        let text = client.call("echo", &json!({"text":"hyvä"}), &go()).unwrap();
        assert_eq!(text, "heard \"hyvä\"");
        let (headers, _) = log.lock().unwrap().last().unwrap().clone();
        let copy = headers.get("mcp-param-text").map(String::as_str);
        assert_eq!(copy, (era != Era::Legacy).then_some("=?base64?aHl2w6Q=?="));
    }
}

#[test]
fn a_refused_key_or_address_is_reported() {
    let (mut remote, _) = serve(Era::Modern);
    remote.headers.clear();
    let problem = Client::remote(&remote, WAIT, &go()).err().unwrap();
    assert!(problem.contains("HTTP 401"), "{problem}");
    remote.url = "file:///etc/passwd".into();
    assert!(Client::remote(&remote, WAIT, &go()).is_err());
}

#[test]
fn a_slow_answer_can_be_cancelled_or_time_out() {
    let (remote, log) = serve(Era::Legacy);
    let client = Client::remote(&remote, Duration::from_millis(400), &go()).unwrap();
    let started = Instant::now();
    let problem = client.call("slow", &json!({}), &go()).unwrap_err();
    assert!(problem.contains("may still have acted"), "{problem}");
    let stop = Arc::new(go());
    let flag = stop.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        flag.store(true, Ordering::SeqCst);
    });
    let problem = client.call("slow", &json!({}), &stop).unwrap_err();
    assert!(problem.starts_with("cancelled"), "{problem}");
    assert!(started.elapsed() < Duration::from_secs(2));
    thread::sleep(Duration::from_millis(200));
    let log = log.lock().unwrap();
    let notices = log
        .iter()
        .filter(|(_, m)| m["method"] == "notifications/cancelled");
    assert_eq!(notices.count(), 2);
}

struct Model(Budget, Mutex<VecDeque<String>>);

impl ChatClient for Model {
    fn chat(
        &self,
        _: &[ChatMessage],
        _: &AtomicBool,
        _: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        let script = self.1.lock().unwrap().pop_front();
        let script = script.unwrap_or_else(|| "finish 'done'".into());
        let record = self.0.record("local/test", Usage::default());
        Ok(ChatResponse {
            cache_reported: true,
            truncated: false,
            text: format!("```echo\n{script}\n```"),
            reasoning: String::new(),
            usage: record.usage,
            cost_usd: 0.0,
            budget: record.snapshot,
        })
    }
    fn model(&self) -> &str {
        "local/test"
    }
    fn context_window(&self) -> u64 {
        100_000
    }
    fn budget(&self) -> &Budget {
        &self.0
    }
}

/// Run scripts with one server and rules. Returns what the model was told and
/// which calls a person was asked about.
fn run(rules: &str, person: bool, scripts: &[&str]) -> (String, Vec<String>) {
    let (remote, _) = serve(Era::Modern);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let approve: Approve = Arc::new(move |ask, _| {
        seen.lock().unwrap().push(ask.path.to_string());
        Ok(())
    });
    let tools = Tools::default()
        .remote("web", remote, approve.clone())
        .with_policy(Policy::parse(rules).unwrap(), person.then_some(approve));
    let scripts = scripts.iter().map(|s| s.to_string()).collect();
    let model = Arc::new(Model(Budget::with_logging(1.0, false), Mutex::new(scripts)));
    let mut session = AgentSession::new(std::env::temp_dir(), model)
        .with_tools(Arc::new(tools))
        .echo_only();
    session
        .run_turn("go", Arc::new(go()), Arc::new(|_| {}))
        .unwrap();
    let told: Vec<_> = session
        .messages()
        .iter()
        .map(|m| m.content.clone())
        .collect();
    (told.join("\n"), asked.lock().unwrap().clone())
}

#[test]
fn resources_and_prompts_are_nodes() {
    let (told, asked) = run(
        "web: allow",
        true,
        &[
            "open 'tools/mcp/web'\nopen 'tools/mcp/web/resources'\nopen 'tools/mcp/web/prompts/review'",
            "open 'tools/mcp/web/resources/file:///a/b.md'\nopen 'tools/mcp/web/prompts/hello'\nprint call 'tools/mcp/web/prompts/review', {code: 'x'}",
        ],
    );
    for part in [
        "tools/mcp/web/resources  What the server offers",
        "tools/mcp/web/resources/file:///a/b.md  b: A note",
        "Inputs: code",
        "the note",
        "prompt \"hello\" {}",
        "prompt \"review\" {\"code\":\"x\"}",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(asked.is_empty());
}

#[test]
fn a_persons_rules_decide_on_each_call() {
    let call = "print call 'tools/mcp/web/echo', {text: 'hi'}";
    let ask = "tools/mcp/web/echo".to_string();
    // Without a rule the editor's own servers always ask.
    let (told, asked) = run("run: deny", true, &[call]);
    assert!(told.contains("heard \"hi\"") && asked == [ask.clone()]);
    let (told, asked) = run("web/echo: allow", true, &[call]);
    assert!(told.contains("heard \"hi\"") && asked.is_empty());
    let (told, asked) = run("default: confirm", true, &[call]);
    assert!(told.contains("heard \"hi\"") && asked == [ask]);
    let (told, _) = run("default: confirm", false, &[call]);
    assert!(told.contains("nobody can give it here") && !told.contains("heard"));
    let (told, asked) = run("web/echo: deny", true, &[call, "open 'tools/mcp/web'"]);
    assert!(told.contains("Nothing in this script ran") && asked.is_empty());
    assert!(told.contains("tools/mcp/web/slow") && !told.contains("web/echo  Repeat"));
    let (told, _) = run("default: deny", true, &[call]);
    assert!(!told.contains("Servers:") && told.contains("no tool 'tools/mcp/web/echo'"));
}

#[test]
fn rules_cover_commands_in_every_form() {
    let policy = Policy::parse("run: deny").unwrap();
    let marker = std::env::temp_dir().join(format!("kodama-rule-{}", std::process::id()));
    let touch = format!("touch {}", marker.display());
    let scripts = VecDeque::from([
        format!("run '{touch}'"),
        format!("h = start_run '{touch}'\nr = wait h\nprint r.text"),
        format!("h = spawn 'x', {{can: ['run']}}\nr = wait h\nprint r.text\nrun '{touch}'"),
    ]);
    let model = Arc::new(Model(Budget::with_logging(1.0, false), Mutex::new(scripts)));
    let mut session = AgentSession::new(std::env::temp_dir(), model)
        .with_tools(Arc::new(Tools::default().with_policy(policy, None)));
    session
        .run_turn("go", Arc::new(go()), Arc::new(|_| {}))
        .unwrap();
    let told: Vec<_> = session
        .messages()
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert!(
        told.join("\n")
            .matches("blocked by the person's rules")
            .count()
            >= 2
    );
    assert!(!marker.exists());
}

#[test]
fn a_file_names_servers_for_one_task() {
    let here = std::env::temp_dir();
    let (remote, _) = serve(Era::Modern);
    let config = json!({"mcpServers":{"web":{"url":remote.url,
        "headers":remote.headers.into_iter().collect::<std::collections::BTreeMap<_,_>>()}}});
    for (rules, works) in [("run: deny", true), ("web: confirm", false)] {
        let tools = Tools::from_config(&config.to_string(), &here)
            .unwrap()
            .with_policy(Policy::parse(rules).unwrap(), None);
        let script = "print call 'tools/mcp/web/echo', {text: 'hi'}";
        let model = Model(
            Budget::with_logging(1.0, false),
            Mutex::new([script.to_string()].into_iter().collect()),
        );
        let mut session = AgentSession::new(here.clone(), Arc::new(model))
            .with_tools(Arc::new(tools))
            .echo_only();
        session
            .run_turn("go", Arc::new(go()), Arc::new(|_| {}))
            .unwrap();
        let told: Vec<_> = session
            .messages()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        let refused = told.join("\n").contains("nobody can");
        assert_eq!(refused, !works, "{told:?}");
    }
    for (config, why) in [
        ("{}", "mcpServers"),
        (r#"{"mcpServers":{"a":{}}}"#, "needs `command` or `url`"),
        (
            r#"{"mcpServers":{"a":{"command":"x","args":[1]}}}"#,
            "a list of texts",
        ),
        (
            r#"{"mcpServers":{"a":{"command":"x","env":{"K":1}}}}"#,
            "an object of texts",
        ),
    ] {
        let error = Tools::from_config(config, &here).err().unwrap();
        assert!(error.contains(why), "{error}");
    }
}
