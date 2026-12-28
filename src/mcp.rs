//! Minimal MCP client over newline-delimited JSON-RPC (the stdio transport).
//! It only lists and calls tools. The model never talks to it directly.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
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
/// Long enough for a server that is still starting.
const PROBE: Duration = Duration::from_secs(10);
const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_PAGES: usize = 100;

type Pipe = Mutex<Box<dyn Write + Send>>;
/// None once the server has closed its output.
type Pending = Arc<Mutex<Option<HashMap<u64, mpsc::Sender<Value>>>>>;

/// A server program to start, as an editor describes it.
#[derive(Debug, Clone)]
pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        // Its input is closed by now, which asks a server to stop.
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(500) {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Client {
    // Dropped before the process, so the server sees its input close.
    writer: Arc<Pipe>,
    _process: Option<Process>,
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
    /// The server says the tool changes nothing.
    pub read_only: bool,
}

enum Probe {
    Modern,
    Legacy,
    Silent,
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
        Self::attach(reader, writer, timeout, None, &AtomicBool::new(false))
    }

    /// Start a server that stops with this client. It has Kodama's own access
    /// to the machine, so only start what the person or host configured.
    pub fn launch(
        launch: &Launch,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Self, String> {
        let mut child = Command::new(&launch.command)
            .args(&launch.args)
            .envs(launch.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&launch.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start '{}': {e}", launch.command))?;
        let (reader, writer) = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
        Self::attach(reader, writer, timeout, Some(Process(child)), cancelled)
    }

    fn attach(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        timeout: Duration,
        process: Option<Process>,
        cancelled: &AtomicBool,
    ) -> Result<Self, String> {
        let writer: Arc<Pipe> = Arc::new(Mutex::new(Box::new(writer)));
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        {
            // A strong reference here would keep the server's input open.
            let (writer, pending) = (Arc::downgrade(&writer), pending.clone());
            thread::spawn(move || {
                receive(BufReader::new(reader), &writer, &pending);
                // Dropping the senders wakes every waiting request.
                *pending.lock().unwrap() = None;
            });
        }
        let mut client = Self {
            writer,
            _process: process,
            pending,
            next: AtomicU64::new(1),
            modern: true,
            timeout,
        };
        client.negotiate(cancelled)?;
        Ok(client)
    }

    /// Whether the server still answers. A stopped one has to be launched again.
    pub fn is_open(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }

    fn negotiate(&mut self, cancelled: &AtomicBool) -> Result<(), String> {
        // A legacy server may answer the probe with any error, or not at all.
        let silent = match self.discover(cancelled)? {
            Probe::Modern => return Ok(()),
            Probe::Legacy => false,
            Probe::Silent => true,
        };
        self.modern = false;
        match self.initialize(cancelled) {
            // It was only slow to start, and it doesn't know the handshake.
            Err(Failure::Rpc(error)) if silent => {
                self.modern = true;
                match self.discover(cancelled)? {
                    Probe::Modern => Ok(()),
                    _ => Err(Failure::Rpc(error).text()),
                }
            }
            result => result.map_err(Failure::text),
        }
    }

    fn discover(&self, cancelled: &AtomicBool) -> Result<Probe, String> {
        let wait = PROBE.min(self.timeout);
        let versions = match self.request("server/discover", json!({}), wait, cancelled) {
            Ok(found) => found["supportedVersions"].clone(),
            Err(Failure::Rpc(e)) if e["code"] == UNSUPPORTED_VERSION => {
                e["data"]["supported"].clone()
            }
            Err(Failure::Rpc(_)) => return Ok(Probe::Legacy),
            Err(Failure::Other(_)) => return Ok(Probe::Silent),
        };
        if versions
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v == MODERN))
        {
            return Ok(Probe::Modern);
        }
        Err(format!("MCP server does not support version {MODERN}"))
    }

    fn initialize(&self, cancelled: &AtomicBool) -> Result<(), Failure> {
        let params = json!({
            "protocolVersion": LEGACY[0],
            "capabilities": {},
            "clientInfo": client_info(),
        });
        let result = self.request("initialize", params, self.timeout, cancelled)?;
        let version = result["protocolVersion"].as_str().unwrap_or("");
        if !LEGACY.contains(&version) {
            return Err(Failure::Other(
                "MCP server chose an unsupported protocol version".into(),
            ));
        }
        send(
            &self.writer,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .map_err(Failure::Other)
    }

    pub fn tools(&self, cancelled: &AtomicBool) -> Result<Vec<Tool>, String> {
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..MAX_PAGES {
            let page = self
                .request("tools/list", params, self.timeout, cancelled)
                .map_err(Failure::text)?;
            for tool in page["tools"].as_array().ok_or("invalid MCP tool list")? {
                tools.push(Tool {
                    name: tool["name"].as_str().ok_or("MCP tool has no name")?.into(),
                    description: tool["description"].as_str().unwrap_or("").into(),
                    schema: tool["inputSchema"].clone(),
                    read_only: tool["annotations"]["readOnlyHint"] == true,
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

fn send(writer: &Pipe, message: &Value) -> Result<(), String> {
    let mut writer = writer.lock().unwrap();
    writeln!(writer, "{message}")
        .and_then(|()| writer.flush())
        .map_err(|e| format!("MCP server is not reachable: {e}"))
}

fn receive(mut reader: impl BufRead, writer: &Weak<Pipe>, pending: &Pending) {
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
                let Some(writer) = writer.upgrade() else {
                    return;
                };
                if send(&writer, &reply).is_err() {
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
