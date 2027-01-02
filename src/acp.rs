mod activity;
mod chat;
use activity::Activity;
pub use chat::serve_chat;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::VERSION;
use crate::agent::{AgentSession, LoopEvent, LoopSink};
use crate::echo::ToolEvent;
use crate::mcp::{Launch, Remote};
use crate::together::ChatClient;
use crate::tools::{Ask, Tools};

pub const ACP_PROTOCOL_VERSION: u16 = 1;
/// Ends before the script time limit, so an approved call can still run.
const APPROVAL_WAIT: Duration = Duration::from_secs(110);

#[derive(Deserialize)]
struct JsonRpcIncoming {
    #[allow(dead_code)]
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion")]
    protocol_version: u16,
}

#[derive(Deserialize)]
struct NewSessionParams {
    cwd: String,
    #[serde(default, rename = "mcpServers")]
    mcp_servers: Vec<Value>,
}

#[derive(Deserialize)]
struct PromptParams {
    #[serde(rename = "sessionId")]
    session_id: String,
    prompt: Vec<Value>,
}

#[derive(Deserialize)]
struct CancelParams {
    #[serde(rename = "sessionId")]
    session_id: String,
}

struct SessionSlot {
    agent: Arc<Mutex<AgentSession>>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

#[derive(Clone)]
struct JsonRpcWriter {
    notices: bool,
    history: Option<Arc<Mutex<crate::stream::Streams>>>,
    out: Arc<Mutex<Box<dyn Write + Send>>>,
    asks: Asks,
}

/// Questions waiting for the client. None once it has gone.
type Asks = Arc<Mutex<Option<HashMap<String, mpsc::Sender<Value>>>>>;

impl JsonRpcWriter {
    fn new<W: Write + Send + 'static>(writer: W) -> Self {
        Self {
            notices: false,
            history: None,
            out: Arc::new(Mutex::new(Box::new(writer))),
            asks: Arc::new(Mutex::new(Some(HashMap::new()))),
        }
    }

    /// Hand a client's answer to the turn that asked. Late answers are ignored.
    fn answer(&self, message: Value) {
        let waiting = message["id"]
            .as_str()
            .and_then(|id| self.asks.lock().unwrap().as_mut()?.remove(id));
        if let Some(sender) = waiting {
            let _ = sender.send(message);
        }
    }

    /// Ask the person about one call. Returns whether to stop asking.
    fn permission(
        &self,
        session_id: &str,
        ask: &Ask,
        cancelled: &AtomicBool,
    ) -> Result<bool, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = format!("kodama-ask-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let (sender, answer) = mpsc::channel();
        self.asks
            .lock()
            .unwrap()
            .as_mut()
            .ok_or("nobody is connected to approve this call")?
            .insert(id.clone(), sender);
        let input = serde_json::to_string_pretty(ask.input).unwrap_or_default();
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": ask.call_id,
                    "title": format!("call {}", ask.path),
                    "kind": "other",
                    "status": "pending",
                    "rawInput": {"tool": ask.path, "input": ask.input},
                    "content": [{"type":"content","content":{"type":"text","text":input}}],
                },
                "options": [
                    {"optionId":"once","name":"Allow once","kind":"allow_once"},
                    {"optionId":"session","name":"Allow this tool for this session","kind":"allow_always"},
                    {"optionId":"reject","name":"Reject","kind":"reject_once"},
                ],
            }
        }));
        let started = Instant::now();
        let reply = loop {
            match answer.recv_timeout(Duration::from_millis(20)) {
                Ok(reply) => break Ok(reply),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err("nobody is connected to approve this call");
                }
                Err(mpsc::RecvTimeoutError::Timeout) if cancelled.load(Ordering::SeqCst) => {
                    break Err("cancelled");
                }
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= APPROVAL_WAIT => {
                    break Err("nobody approved this call in time, and it was not made");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        if let Some(asks) = self.asks.lock().unwrap().as_mut() {
            asks.remove(&id);
        }
        let reply = reply?;
        let outcome = &reply["result"]["outcome"];
        match (outcome["outcome"].as_str(), outcome["optionId"].as_str()) {
            (Some("selected"), Some("once")) => Ok(false),
            (Some("selected"), Some("session")) => Ok(true),
            _ => Err("the person did not approve this call, and it was not made".into()),
        }
    }

    /// Asks the person about each call, until they allow a tool for the session.
    fn approver(&self, session_id: &str) -> crate::tools::Approve {
        let writer = self.clone();
        let session = session_id.to_string();
        let approved = Mutex::new(HashSet::new());
        Arc::new(move |ask, cancelled| {
            if approved.lock().unwrap().contains(ask.path) {
                return Ok(());
            }
            if writer.permission(&session, ask, cancelled)? {
                approved.lock().unwrap().insert(ask.path.to_string());
            }
            Ok(())
        })
    }

    /// Servers the client configured for this session. Each call needs approval.
    fn tools(&self, session_id: &str, servers: &[Value], cwd: &std::path::Path) -> Tools {
        let approve = self.approver(session_id);
        let mut tools = Tools::default();
        for server in servers {
            let name = server["name"].as_str().unwrap_or_default();
            let list = |key: &str| server[key].as_array().into_iter().flatten();
            let pairs = |key: &str| {
                list(key)
                    .filter_map(|v| Some((v["name"].as_str()?.into(), v["value"].as_str()?.into())))
                    .collect()
            };
            if server["type"] == "http"
                && let Some(url) = server["url"].as_str()
            {
                let remote = Remote {
                    url: url.into(),
                    headers: pairs("headers"),
                };
                tools = tools.remote(name, remote, approve.clone());
                continue;
            }
            let Some(command) = server["command"].as_str() else {
                eprintln!("[kodama] MCP server '{name}' skipped: use stdio or http");
                continue;
            };
            let launch = Launch {
                command: command.into(),
                args: list("args")
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                env: pairs("env"),
                cwd: cwd.into(),
            };
            tools = tools.launch(name, launch, approve.clone());
        }
        tools
    }

    fn send(&self, msg: &Value) {
        if let Some(logs) = &self.history
            && let Err(e) = logs.lock().unwrap().receive(msg)
        {
            eprintln!("Session log failed: {e}");
        }
        let mut guard = self.out.lock().expect("acp stdout mutex poisoned");
        if let Ok(line) = serde_json::to_string(msg) {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn send_error(&self, id: Value, code: i32, message: impl Into<String>) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message.into(),
            }
        }));
    }

    fn send_session_update(&self, session_id: &str, update: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            }
        }));
    }
}

/// Serves ACP v1 JSON-RPC 2.0 over newline-delimited `reader` and `writer`.
pub fn serve<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
) -> std::io::Result<()> {
    serve_with_output(reader, writer, client, false)
}

/// In Echo-only mode only explicit say/finish output reaches the conversation.
/// The launcher must still isolate the workspace and enforce the provider cap.
pub fn serve_with_output<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
) -> std::io::Result<()> {
    serve_with_workspace(reader, writer, client, echo_only, |path, _| Ok(path))
}

/// A host can provide a fresh workspace for every new session. Never use a
/// client-provided path to grant access beyond the launcher's sandbox.
pub fn serve_with_workspace<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
    workspace: impl Fn(PathBuf, u64) -> std::io::Result<PathBuf>,
) -> std::io::Result<()> {
    serve_with_history(reader, writer, client, echo_only, workspace, None)
}
/// Supply a trusted host-side stream directory to enable durable ACP history.
pub fn serve_with_history<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
    workspace: impl Fn(PathBuf, u64) -> std::io::Result<PathBuf>,
    history: Option<crate::stream::Streams>,
) -> std::io::Result<()> {
    let access = Access::None;
    serve_sessions(
        reader, writer, client, echo_only, workspace, history, access,
    )
}

/// Also start the MCP servers the client configures, with Kodama's own access
/// to the machine. Use this only when the client is trusted to run programs.
pub fn serve_with_mcp<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
    workspace: impl Fn(PathBuf, u64) -> std::io::Result<PathBuf>,
    history: Option<crate::stream::Streams>,
) -> std::io::Result<()> {
    let access = Access::Client;
    serve_sessions(
        reader, writer, client, echo_only, workspace, history, access,
    )
}

/// Give every session the commands and tools of a trusted host, which decides
/// on each action itself. Servers named by the client are ignored.
pub fn serve_with_host<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
    workspace: impl Fn(PathBuf, u64) -> std::io::Result<PathBuf>,
    host: Arc<dyn crate::tools::Host>,
) -> std::io::Result<()> {
    let access = Access::Host(host);
    serve_sessions(reader, writer, client, echo_only, workspace, None, access)
}

/// Where a session's outside tools come from.
enum Access {
    None,
    Client,
    Host(Arc<dyn crate::tools::Host>),
}

fn serve_sessions<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
    echo_only: bool,
    workspace: impl Fn(PathBuf, u64) -> std::io::Result<PathBuf>,
    history: Option<crate::stream::Streams>,
    access: Access,
) -> std::io::Result<()> {
    let limits = if echo_only {
        std::env::var_os("KODAMA_CONTEXT_TOKENS").map(|raw|{
            let invalid=||std::io::Error::new(std::io::ErrorKind::InvalidInput,
                "KODAMA_CONTEXT_TOKENS expects trigger,target with 0 < target < trigger <= 26624");
            let (a,b)=raw.to_str().and_then(|s|s.split_once(',')).ok_or_else(invalid)?;
            let trigger=a.parse::<usize>().map_err(|_|invalid())?;
            let target=b.parse::<usize>().map_err(|_|invalid())?;
            if trigger>26624 || target==0 || target>=trigger{return Err(invalid())}
            Ok((trigger,target))
        }).transpose()?
    } else {
        None
    };
    let mut writer = JsonRpcWriter::new(writer);
    writer.history = history.map(|h| Arc::new(Mutex::new(h)));
    let sessions: Arc<Mutex<HashMap<String, Arc<SessionSlot>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut scopes = HashMap::<PathBuf, crate::mailbox::Mailboxes>::new();
    let next_session_id = AtomicU64::new(1);
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let message = serde_json::from_str::<Value>(trimmed);
        if let Ok(message) = &message
            && message["method"].is_null()
            && (!message["result"].is_null() || !message["error"].is_null())
        {
            writer.answer(message.clone());
            continue;
        }
        let req: JsonRpcIncoming = match message.and_then(serde_json::from_value) {
            Ok(msg) => msg,
            Err(err) => {
                writer.send_error(Value::Null, -32700, format!("parse error: {err}"));
                continue;
            }
        };

        // A duplicate RPC ID cannot identify a second request. Reporting
        // the error under that ID would also end the original log entry.
        if let (Some(id), Some(history)) = (&req.id, &writer.history)
            && history.lock().unwrap().active_id(id)
        {
            writer.send_error(Value::Null, -32600, "request ID in use");
            continue;
        }

        // Reap completed worker threads periodically.
        workers.retain(|h| !h.is_finished());

        match req.method.as_str() {
            "initialize" => {
                let Some(id) = req.id else { continue };
                let notices = req.params["clientCapabilities"]["session"]["notices"].is_object();
                match serde_json::from_value::<InitializeParams>(req.params) {
                    Ok(params) => {
                        writer.notices = notices;
                        if params.protocol_version != ACP_PROTOCOL_VERSION {
                            eprintln!(
                                "[kodama] client requested ACP v{}, advertising v{}",
                                params.protocol_version, ACP_PROTOCOL_VERSION
                            );
                        }
                        writer.send_result(
                            id,
                            json!({
                                "protocolVersion": ACP_PROTOCOL_VERSION,
                                "agentCapabilities": {
                                    "loadSession":writer.history.is_some(), "sessionCapabilities":if writer.history.is_some(){json!({"list":{}})}else{json!({})},
                                    "promptCapabilities": {
                                        "image": false,
                                        "audio": false,
                                        "embeddedContext": false
                                    },
                                    "mcpCapabilities": {
                                        "http": matches!(access, Access::Client),
                                        "sse": false
                                    }
                                },
                                "authMethods": [],
                                "agentInfo": {
                                    "name": "kodama",
                                    "title": "Kodama",
                                    "version": VERSION
                                }
                            }),
                        );
                    }
                    Err(err) => {
                        writer.send_error(id, -32602, format!("invalid initialize params: {err}"));
                    }
                }
            }
            "session/list" if writer.history.is_some() => {
                let Some(id) = req.id else { continue };
                let result = writer
                    .history
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .list(&req.params);
                match result {
                    Ok(data) => writer.send_result(id, data),
                    Err(e) => writer.send_error(id, -32602, e.to_string()),
                }
            }
            "session/new" | "session/load" => {
                let Some(id) = req.id else { continue };
                let loading = req.method == "session/load";
                let requested = req.params["sessionId"].as_str().unwrap_or_default();
                match serde_json::from_value::<NewSessionParams>(req.params.clone()) {
                    Ok(params) => {
                        let num = next_session_id.fetch_add(1, Ordering::SeqCst);
                        let cwd = match workspace(PathBuf::from(&params.cwd), num) {
                            Ok(dir) => dir,
                            Err(e) => {
                                writer.send_error(id, -32603, e.to_string());
                                continue;
                            }
                        };
                        if !cwd.is_dir() {
                            writer.send_error(
                                id,
                                -32602,
                                format!("cwd is not an existing directory: {}", params.cwd),
                            );
                            continue;
                        }
                        let setup = if let Some(history) = &writer.history {
                            let mut h = history.lock().unwrap();
                            if loading {
                                h.load_snapshot(requested, &params.cwd)
                                    .map(|(turns, changed)| (requested.to_string(), turns, changed))
                            } else {
                                h.reserve(&params.cwd).map(|key| (key, vec![], false))
                            }
                        } else if loading {
                            Err(std::io::Error::other("history is disabled"))
                        } else {
                            Ok((format!("kodama-session-{num}"), vec![], false))
                        };
                        let (session_id, turns, changed) = match setup {
                            Ok(pair) => pair,
                            Err(e) => {
                                writer.send_error(id, -32602, e.to_string());
                                continue;
                            }
                        };
                        let replay = |id| {
                            for t in &turns {
                                for (kind, text) in [
                                    ("user_message_chunk", &t.prompt),
                                    ("agent_message_chunk", &t.answer),
                                ] {
                                    if !text.is_empty() {
                                        writer.send_session_update(&session_id,json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}));
                                    }
                                }
                            }
                            writer.send_result(id, json!({}));
                        };
                        let existing = sessions.lock().unwrap().get(&session_id).cloned();
                        if loading && let Some(slot) = existing {
                            if changed {
                                // Waiting here would also hold back cancel and approvals.
                                let Ok(mut agent) = slot.agent.try_lock() else {
                                    writer.send_error(id, -32000, "session has an active turn");
                                    continue;
                                };
                                agent.refresh(&turns);
                            }
                            replay(id);
                            continue;
                        }

                        let mut agent = AgentSession::new(cwd.clone(), client.clone());
                        let tools = match &access {
                            Access::None => Tools::default(),
                            Access::Client => writer.tools(&session_id, &params.mcp_servers, &cwd),
                            Access::Host(host) => Tools::default().with_host(host.clone()),
                        };
                        let tools = match std::env::var_os("KODAMA_POLICY") {
                            Some(path) if !path.is_empty() => tools.with_policy(
                                crate::policy::Policy::load(std::path::Path::new(&path)),
                                Some(writer.approver(&session_id)),
                            ),
                            _ => tools,
                        };
                        if !tools.is_empty() || tools.has_policy() {
                            agent = agent.with_tools(Arc::new(tools));
                        }
                        // Results of background work outlive this process, in the
                        // session's own folder. Only saved sessions have lasting IDs.
                        if writer.history.is_some()
                            && let Some(dir) = std::env::var_os("KODAMA_SCRATCH_DIR")
                            && !dir.is_empty()
                        {
                            agent = match agent.with_scratch(&PathBuf::from(dir).join(&session_id))
                            {
                                Ok(agent) => agent,
                                Err(e) => {
                                    writer.send_error(id, -32603, e);
                                    continue;
                                }
                            };
                        }
                        if let Some((trigger, target)) = limits {
                            agent = agent
                                .with_context_budget(trigger, target)
                                .map_err(std::io::Error::other)?;
                        }
                        if echo_only {
                            let mail = match scopes.entry(cwd).or_default().register(&session_id) {
                                Ok(m) => m,
                                Err(e) => {
                                    writer.send_error(id, -32602, e);
                                    continue;
                                }
                            };
                            // A registered agent also gets messages as synced files.
                            agent =
                                agent.with_mailbox(match std::env::var_os("KODAMA_AGENT_DIR") {
                                    Some(dir) if !dir.is_empty() => {
                                        mail.with_folder(std::path::Path::new(&dir))
                                    }
                                    _ => mail,
                                });
                        }
                        agent.restore(&turns);
                        let slot = Arc::new(SessionSlot {
                            agent: Arc::new(Mutex::new(if echo_only {
                                agent.echo_only()
                            } else {
                                agent
                            })),
                            active_cancel: Arc::new(Mutex::new(None)),
                        });
                        sessions
                            .lock()
                            .expect("sessions mutex poisoned")
                            .insert(session_id.clone(), slot);
                        if loading {
                            replay(id)
                        } else {
                            writer.send_result(id, json!({ "sessionId": session_id }));
                        }
                    }
                    Err(err) => {
                        writer.send_error(id, -32602, format!("invalid session/new params: {err}"));
                    }
                }
            }
            "session/cancel" => match serde_json::from_value::<CancelParams>(req.params) {
                Ok(params) => {
                    let slot = sessions
                        .lock()
                        .expect("sessions mutex poisoned")
                        .get(&params.session_id)
                        .cloned();
                    if let Some(slot) = slot
                        && let Some(flag) = slot
                            .active_cancel
                            .lock()
                            .expect("cancel mutex poisoned")
                            .as_ref()
                    {
                        flag.store(true, Ordering::SeqCst);
                    }
                    if let Some(id) = req.id {
                        writer.send_result(id, json!({}));
                    }
                }
                Err(err) => {
                    if let Some(id) = req.id {
                        writer.send_error(
                            id,
                            -32602,
                            format!("invalid session/cancel params: {err}"),
                        );
                    }
                }
            },
            "session/prompt" => {
                let Some(id) = req.id else { continue };
                let params = match serde_json::from_value::<PromptParams>(req.params) {
                    Ok(p) => p,
                    Err(err) => {
                        writer.send_error(
                            id,
                            -32602,
                            format!("invalid session/prompt params: {err}"),
                        );
                        continue;
                    }
                };

                let slot = sessions
                    .lock()
                    .expect("sessions mutex poisoned")
                    .get(&params.session_id)
                    .cloned();
                let Some(slot) = slot else {
                    writer.send_error(
                        id,
                        -32602,
                        format!("unknown sessionId: {}", params.session_id),
                    );
                    continue;
                };

                let prompt_text = flatten_prompt_blocks(&params.prompt);
                let session_id = params.session_id;
                let writer_clone = writer.clone();

                let cancelled = Arc::new(AtomicBool::new(false));
                {
                    let mut active = slot.active_cancel.lock().expect("cancel mutex poisoned");
                    if active.is_some() {
                        writer.send_error(id, -32000, "session already has an active prompt turn");
                        continue;
                    }
                    if let Some(history) = &writer.history {
                        let result=history.lock().unwrap().start(&json!({"method":"session/prompt","id":id,"params":{"sessionId":session_id,"prompt":params.prompt}}));
                        if let Err(e) = result {
                            writer.send_error(id, -32603, e.to_string());
                            continue;
                        }
                    }
                    *active = Some(cancelled.clone());
                }

                let handle = thread::spawn(move || {
                    let activity = Arc::new(Mutex::new(Activity::new()));
                    let live = activity.clone();
                    let sink_writer = writer_clone.clone();
                    let sink_sid = session_id.clone();
                    let sink: LoopSink = Arc::new(move |event| {
                        emit_loop_event(&sink_writer, &sink_sid, event, &mut live.lock().unwrap());
                    });

                    let outcome = {
                        let mut agent = slot.agent.lock().expect("agent mutex poisoned");
                        agent.run_turn(&prompt_text, cancelled.clone(), sink)
                    };

                    activity.lock().unwrap().finish(
                        &writer_clone,
                        &session_id,
                        outcome.as_ref().map(|r| r.as_acp_str()).unwrap_or("error"),
                    );
                    {
                        let mut active = slot.active_cancel.lock().expect("cancel mutex poisoned");
                        *active = None;
                    }

                    match outcome {
                        Ok(stop_reason) => {
                            writer_clone
                                .send_result(id, json!({ "stopReason": stop_reason.as_acp_str() }));
                        }
                        Err(err) => {
                            writer_clone.send_error(id, -32603, err);
                        }
                    }
                });
                workers.push(handle);
            }
            other => {
                if let Some(id) = req.id {
                    writer.send_error(id, -32601, format!("method not found: {other}"));
                }
            }
        }
    }

    // The client is gone. Release turns that wait for its answer.
    *writer.asks.lock().unwrap() = None;
    for worker in workers {
        let _ = worker.join();
    }

    Ok(())
}

fn flatten_prompt_blocks(blocks: &[Value]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
            "resource" => {
                if let Some(res) = block.get("resource") {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                    if let Some(t) = res.get("text").and_then(Value::as_str) {
                        parts.push(format!("[resource {uri}]\n{t}"));
                    }
                }
            }
            "resource_link" => {
                if let Some(uri) = block.get("uri").and_then(Value::as_str) {
                    parts.push(format!("[resource_link {uri}]"));
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn emit_loop_event(
    writer: &JsonRpcWriter,
    session_id: &str,
    event: LoopEvent,
    activity: &mut Activity,
) {
    match event {
        // An extension message: clients that don't know it ignore it.
        LoopEvent::View(mut view) => {
            view["sessionId"] = json!(session_id);
            writer.send(&json!({"jsonrpc":"2.0","method":"_kodama/view","params":view}));
        }
        LoopEvent::Round { number, limit } => activity.round(writer, session_id, number, limit),
        LoopEvent::Retry(reason) => activity.retry(writer, session_id, reason),
        LoopEvent::Tool(ToolEvent::Progress(text)) => activity.progress(writer, session_id, &text),
        LoopEvent::Tool(ToolEvent::Plan { steps, current }) => {
            let entries: Vec<_> = steps
                .into_iter()
                .enumerate()
                .map(|(i, content)| {
                    let status = if current == 0 || i + 1 < current {
                        "completed"
                    } else if i + 1 == current {
                        "in_progress"
                    } else {
                        "pending"
                    };
                    json!({"content":content,"priority":"medium","status":status})
                })
                .collect();
            writer.send_session_update(
                session_id,
                json!({"sessionUpdate":"plan","entries":entries}),
            );
        }
        LoopEvent::TextChunk(text) => {
            writer.send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": text,
                    }
                }),
            );
        }
        LoopEvent::ThoughtChunk(text) => {
            writer.send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {
                        "type": "text",
                        "text": text,
                    }
                }),
            );
        }
        LoopEvent::Tool(ToolEvent::Start {
            id,
            name,
            kind,
            title,
            path,
            raw_input,
        }) => {
            let locations = path.map(|p| vec![json!({ "path": p })]).unwrap_or_default();
            writer.send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": title,
                    "name": name,
                    "kind": kind.as_acp_str(),
                    "status": "in_progress",
                    "locations": locations,
                    "rawInput": raw_input,
                }),
            );
        }
        LoopEvent::Tool(ToolEvent::Finish {
            id,
            ok,
            output,
            diff,
        }) => send_tool_result(writer, session_id, id, ok, output, diff),
        LoopEvent::Tool(ToolEvent::BatchFinish { id, output, diffs }) => {
            send_tool_result(writer, session_id, id, true, output, diffs)
        }
        LoopEvent::Usage {
            used,
            size,
            call_cost,
            session_cost,
            tokens,
            cache_reported,
            ..
        } => {
            activity.charge(writer, session_id, call_cost);
            writer.send_session_update(
                session_id,
                json!({
                    "sessionUpdate": "usage_update",
                    "_meta":{"kodama.dev/usage":{"cached":cache_reported.then_some(tokens.cached_tokens),"output":tokens.completion_tokens,"call_usd":call_cost}},
                    "used": used,
                    "size": size,
                    "cost": {
                        "amount": session_cost,
                        "currency": "USD",
                    }
                }),
            );
        }
    }
}

fn send_tool_result(
    writer: &JsonRpcWriter,
    session_id: &str,
    id: String,
    ok: bool,
    output: String,
    diffs: impl IntoIterator<Item = crate::echo::ToolDiff>,
) {
    let mut content = Vec::new();
    for d in diffs {
        content.push(json!({
            "type": "diff",
            "path": d.path,
            "oldText": d.old_text,
            "newText": d.new_text,
        }));
    }
    content.push(json!({
        "type": "content",
        "content": {
            "type": "text",
            "text": output,
        }
    }));
    writer.send_session_update(
        session_id,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": if ok { "completed" } else { "failed" },
            "content": content,
            "rawOutput": {
                "ok": ok,
                "output": output,
            },
        }),
    );
}
