mod activity;
use activity::Activity;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::VERSION;
use crate::agent::{AgentSession, LoopEvent, LoopSink};
use crate::echo::ToolEvent;
use crate::together::ChatClient;

pub const ACP_PROTOCOL_VERSION: u16 = 1;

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
}

impl JsonRpcWriter {
    fn new<W: Write + Send + 'static>(writer: W) -> Self {
        Self {
            notices: false,
            history: None,
            out: Arc::new(Mutex::new(Box::new(writer))),
        }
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

        let req: JsonRpcIncoming = match serde_json::from_str(trimmed) {
            Ok(msg) => msg,
            Err(err) => {
                writer.send_error(Value::Null, -32700, format!("parse error: {err}"));
                continue;
            }
        };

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
                                        "http": false,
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
                                slot.agent.lock().unwrap().refresh(&turns);
                            }
                            replay(id);
                            continue;
                        }

                        let mut agent = AgentSession::new(cwd.clone(), client.clone());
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
                            agent = agent.with_mailbox(mail);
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
