//! Minimal MCP client over newline-delimited JSON-RPC (the stdio transport).
//! It only lists and calls tools. The model never talks to it directly.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Every request carries its version and there is no handshake.
const MODERN: &str = "2026-07-28";
/// Versions that start with `initialize`, newest first.
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const UNSUPPORTED_VERSION: i64 = -32022;
const PROBE: Duration = Duration::from_secs(3);
const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_PAGES: usize = 100;

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;
/// None once the server has closed its output.
type Pending = Arc<Mutex<Option<HashMap<u64, mpsc::Sender<Value>>>>>;

pub struct Client {
    writer: Writer,
    pending: Pending,
    next: AtomicU64,
    modern: bool,
    timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

enum Failure {
    /// The server answered with a JSON-RPC error.
    Rpc(Value),
    Other(String),
}

impl Failure {
    fn text(self) -> String {
        match self {
            Self::Rpc(error) => format!(
                "MCP error {}: {}",
                error["code"],
                error["message"].as_str().unwrap_or("unknown")
            ),
            Self::Other(text) => text,
        }
    }
}

impl Client {
    /// Connect to a running server. The host owns the process and its sandbox.
    /// `timeout` applies to each request.
    pub fn connect(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        timeout: Duration,
    ) -> Result<Self, String> {
        let writer: Writer = Arc::new(Mutex::new(Box::new(writer)));
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        {
            let (writer, pending) = (writer.clone(), pending.clone());
            thread::spawn(move || {
                receive(BufReader::new(reader), &writer, &pending);
                // Dropping the senders wakes every waiting request.
                *pending.lock().unwrap() = None;
            });
        }
        let mut client = Self {
            writer,
            pending,
            next: AtomicU64::new(1),
            modern: true,
            timeout,
        };
        client.negotiate()?;
        Ok(client)
    }

    fn negotiate(&mut self) -> Result<(), String> {
        let idle = AtomicBool::new(false);
        // A legacy server may answer with any error, or not at all.
        let versions = match self.request("server/discover", json!({}), PROBE, &idle) {
            Ok(found) => found["supportedVersions"].clone(),
            Err(Failure::Rpc(e)) if e["code"] == UNSUPPORTED_VERSION => {
                e["data"]["supported"].clone()
            }
            Err(_) => return self.initialize(&idle),
        };
        if versions
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v == MODERN))
        {
            return Ok(());
        }
        Err(format!("MCP server does not support version {MODERN}"))
    }

    fn initialize(&mut self, idle: &AtomicBool) -> Result<(), String> {
        self.modern = false;
        let params = json!({
            "protocolVersion": LEGACY[0],
            "capabilities": {},
            "clientInfo": client_info(),
        });
        let result = self
            .request("initialize", params, self.timeout, idle)
            .map_err(Failure::text)?;
        let version = result["protocolVersion"].as_str().unwrap_or("");
        if !LEGACY.contains(&version) {
            return Err("MCP server chose an unsupported protocol version".into());
        }
        send(
            &self.writer,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
    }

    pub fn tools(&self) -> Result<Vec<Tool>, String> {
        let idle = AtomicBool::new(false);
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..MAX_PAGES {
            let page = self
                .request("tools/list", params, self.timeout, &idle)
                .map_err(Failure::text)?;
            for tool in page["tools"].as_array().ok_or("invalid MCP tool list")? {
                tools.push(Tool {
                    name: tool["name"].as_str().ok_or("MCP tool has no name")?.into(),
                    description: tool["description"].as_str().unwrap_or("").into(),
                    schema: tool["inputSchema"].clone(),
                });
            }
            match page["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor":cursor}),
                None => return Ok(tools),
            }
        }
        Err("MCP tool list has too many pages".into())
    }

    /// Returns the text of the result. A tool's own failure is an error.
    pub fn call(&self, name: &str, args: &Value, cancelled: &AtomicBool) -> Result<String, String> {
        let result = self
            .request(
                "tools/call",
                json!({"name":name,"arguments":args}),
                self.timeout,
                cancelled,
            )
            .map_err(Failure::text)?;
        if result["resultType"].as_str().unwrap_or("complete") != "complete" {
            return Err("the tool asked for more input, which Kodama can't give yet".into());
        }
        let mut text = Vec::new();
        for item in result["content"].as_array().into_iter().flatten() {
            text.push(match item["text"].as_str() {
                Some(part) => part.to_string(),
                None => format!("[{} omitted]", item["type"].as_str().unwrap_or("content")),
            });
        }
        if text.is_empty() && !result["structuredContent"].is_null() {
            text.push(result["structuredContent"].to_string());
        }
        let text = text.join("\n");
        if result["isError"] == true {
            Err(format!("tool failed: {text}"))
        } else {
            Ok(text)
        }
    }

    fn request(
        &self,
        method: &str,
        mut params: Value,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Value, Failure> {
        if self.modern {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": client_info(),
            });
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (sender, answer) = mpsc::channel();
        self.pending
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(|| Failure::Other("MCP server closed the connection".into()))?
            .insert(id, sender);
        let started = Instant::now();
        let outcome = send(
            &self.writer,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .and_then(|()| {
            loop {
                match answer.recv_timeout(Duration::from_millis(20)) {
                    Ok(message) => return Ok(message),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("MCP server closed the connection".into());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let reason = if cancelled.load(Ordering::SeqCst) {
                    "cancelled"
                } else if started.elapsed() >= timeout {
                    "timed out"
                } else {
                    continue;
                };
                if method != "initialize" {
                    let _ = send(
                        &self.writer,
                        &json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                            "params":{"requestId":id,"reason":reason}}),
                    );
                }
                return Err(format!("{reason}, the server may still have acted"));
            }
        });
        if let Some(pending) = self.pending.lock().unwrap().as_mut() {
            pending.remove(&id);
        }
        let mut message = outcome.map_err(Failure::Other)?;
        if message["error"].is_object() {
            return Err(Failure::Rpc(message["error"].take()));
        }
        Ok(message["result"].take())
    }
}

fn client_info() -> Value {
    json!({"name":"kodama","version":crate::VERSION})
}

fn send(writer: &Writer, message: &Value) -> Result<(), String> {
    let mut writer = writer.lock().unwrap();
    writeln!(writer, "{message}")
        .and_then(|()| writer.flush())
        .map_err(|e| format!("MCP server is not reachable: {e}"))
}

fn receive(mut reader: impl BufRead, writer: &Writer, pending: &Pending) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(n) if n > 0 && line.ends_with(b"\n") => {}
            _ => return,
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(method) = message["method"].as_str() {
            // Requests need an answer. Notifications have no id.
            if !message["id"].is_null() {
                let mut reply = json!({"jsonrpc":"2.0","id":message["id"]});
                if method == "ping" {
                    reply["result"] = json!({});
                } else {
                    reply["error"] = json!({"code":-32601,"message":"method not supported"});
                }
                if send(writer, &reply).is_err() {
                    return;
                }
            }
            continue;
        }
        let waiting = message["id"]
            .as_u64()
            .and_then(|id| pending.lock().unwrap().as_mut()?.remove(&id));
        if let Some(sender) = waiting {
            let _ = sender.send(message);
        }
    }
}
