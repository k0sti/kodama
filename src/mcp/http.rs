//! MCP's streamable HTTP transport. Each request is one POST, answered with
//! JSON or with an event stream that ends in the answer.
use super::{MAX_LINE, MODERN, Remote, cancellation};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// The connection outlives our own wait, so a late answer is always reported as
/// one that may have acted, never as a server that could not be reached.
const SPARE: Duration = Duration::from_secs(1);

pub(super) struct Http {
    remote: Remote,
    /// Of servers that start with `initialize`: the agreed version and session.
    legacy: Mutex<Legacy>,
}

#[derive(Clone, Default)]
struct Legacy {
    version: Option<String>,
    session: Option<String>,
    expired: bool,
}

struct Reply {
    message: Value,
    session: Option<String>,
}

impl Http {
    pub fn new(remote: &Remote) -> Result<Self, String> {
        if !remote.url.starts_with("https://") && !remote.url.starts_with("http://") {
            return Err("an MCP server's address must start with http:// or https://".into());
        }
        Ok(Self {
            remote: remote.clone(),
            legacy: Mutex::default(),
        })
    }

    pub fn agree(&self, version: &str) {
        self.legacy.lock().unwrap().version = Some(version.into());
    }

    pub fn is_open(&self) -> bool {
        !self.legacy.lock().unwrap().expired
    }

    pub fn request(
        &self,
        request: &Value,
        modern: bool,
        extra: Vec<(String, String)>,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Value, String> {
        let legacy = self.legacy.lock().unwrap().clone();
        let mut headers = self.headers(request, modern, &legacy);
        headers.extend(extra);
        let (sender, answer) = mpsc::channel();
        let abandoned = Arc::new(AtomicBool::new(false));
        {
            let (url, request, abandoned) =
                (self.remote.url.clone(), request.clone(), abandoned.clone());
            // Reading blocks, so it gets a thread that ends by its own timeout.
            thread::spawn(move || {
                let _ = sender.send(post(&url, &headers, &request, timeout + SPARE, &abandoned));
            });
        }
        let started = Instant::now();
        let reason = loop {
            match answer.recv_timeout(Duration::from_millis(20)) {
                Ok(reply) => {
                    let reply = reply.inspect_err(|error| {
                        // The server forgot this session, so start a new one.
                        if error.starts_with("HTTP 404") && legacy.session.is_some() {
                            self.legacy.lock().unwrap().expired = true;
                        }
                    })?;
                    if request["method"] == "initialize" {
                        self.legacy.lock().unwrap().session = reply.session;
                    }
                    return Ok(reply.message);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the MCP request stopped".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) if cancelled.load(Ordering::SeqCst) => {
                    break "cancelled";
                }
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= timeout => {
                    break "timed out";
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        // Closing the stream cancels the request, but older servers need a notice.
        abandoned.store(true, Ordering::SeqCst);
        if legacy.version.is_some()
            && let Some(id) = request["id"].as_u64()
        {
            let notice = cancellation(id, reason);
            let headers = self.headers(&notice, false, &legacy);
            let url = self.remote.url.clone();
            thread::spawn(move || {
                post(
                    &url,
                    &headers,
                    &notice,
                    Duration::from_secs(5),
                    &AtomicBool::new(false),
                )
            });
        }
        Err(format!("{reason}, the server may still have acted"))
    }

    pub fn notify(&self, message: &Value) -> Result<(), String> {
        let legacy = self.legacy.lock().unwrap().clone();
        let headers = self.headers(message, false, &legacy);
        let open = AtomicBool::new(false);
        post(
            &self.remote.url,
            &headers,
            message,
            Duration::from_secs(10),
            &open,
        )
        .map(|_| ())
    }

    fn headers(&self, message: &Value, modern: bool, legacy: &Legacy) -> Vec<(String, String)> {
        let mut headers = self.remote.headers.clone();
        let mut add = |name: &str, value: &str| headers.push((name.into(), value.into()));
        add("Content-Type", "application/json");
        add("Accept", "application/json, text/event-stream");
        if modern {
            add("MCP-Protocol-Version", MODERN);
            add("Mcp-Method", message["method"].as_str().unwrap_or(""));
            let params = &message["params"];
            let name = params["name"].as_str().or(params["uri"].as_str());
            if let Some(name) = name {
                add("Mcp-Name", &header_value(name));
            }
        } else {
            if let Some(version) = &legacy.version {
                add("MCP-Protocol-Version", version);
            }
            if let Some(session) = &legacy.session {
                add("Mcp-Session-Id", session);
            }
        }
        headers
    }
}

fn post(
    url: &str,
    headers: &[(String, String)],
    message: &Value,
    timeout: Duration,
    abandoned: &AtomicBool,
) -> Result<Reply, String> {
    crate::together::ensure_crypto_provider();
    // A redirect could carry the person's headers to somebody else's server.
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .build();
    let mut request = ureq::Agent::new_with_config(config).post(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request
        .send(message.to_string().as_bytes())
        .map_err(|e| format!("MCP server is not reachable: {e}"))?;
    let status = response.status().as_u16();
    let header = |name: &str| {
        let value = response.headers().get(name)?.to_str().ok()?;
        Some(value.to_string())
    };
    let session = header("mcp-session-id");
    let events = header("content-type").is_some_and(|t| t.starts_with("text/event-stream"));
    let mut body = BufReader::new(response.into_body().into_reader()).take(MAX_LINE);
    let done = |message| Ok(Reply { message, session });
    if message["id"].is_null() && (200..300).contains(&status) {
        return done(Value::Null);
    }
    if events && status < 300 {
        let mut data = String::new();
        let mut line = String::new();
        while !abandoned.load(Ordering::SeqCst) {
            line.clear();
            let read = body.read_line(&mut line).map_err(|e| e.to_string())?;
            let text = line.trim_end_matches(['\r', '\n']);
            if let Some(part) = text.strip_prefix("data:") {
                data.push_str(part.strip_prefix(' ').unwrap_or(part));
                data.push('\n');
            } else if read == 0 || text.is_empty() {
                // Progress and log messages come before the answer.
                if let Ok(found) = serde_json::from_str::<Value>(&data)
                    && found["id"] == message["id"]
                    && found["method"].is_null()
                {
                    return done(found);
                }
                data.clear();
            }
            if read == 0 {
                break;
            }
        }
        return Err("MCP server closed the connection".into());
    }
    let mut text = String::new();
    body.read_to_string(&mut text).map_err(|e| e.to_string())?;
    // An error status can still carry a proper JSON-RPC error.
    match serde_json::from_str::<Value>(&text) {
        Ok(found) if found["error"].is_object() || status < 300 && found["result"].is_object() => {
            done(found)
        }
        _ => {
            let start: String = text.chars().take(200).collect();
            Err(format!("HTTP {status} from the MCP server: {start}")
                .trim_end()
                .into())
        }
    }
}

/// Where an input is, and the name of the header that repeats it.
pub(super) type Mirror = (Vec<String>, String);

/// Inputs marked `x-mcp-header`. A tool with a wrong mark can't be used.
pub(super) fn mirrors(schema: &Value) -> Result<Vec<Mirror>, String> {
    fn marks(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                usize::from(map.contains_key("x-mcp-header"))
                    + map.values().map(marks).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(marks).sum(),
            _ => 0,
        }
    }
    fn walk(schema: &Value, at: &[String], found: &mut Vec<Mirror>) -> Result<(), String> {
        for (key, property) in schema["properties"].as_object().into_iter().flatten() {
            let path = [at, std::slice::from_ref(key)].concat();
            walk(property, &path, found)?;
            let Some(mark) = property.get("x-mcp-header") else {
                continue;
            };
            let name = mark.as_str().unwrap_or_default();
            let token = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
            let plain = ["string", "integer", "boolean"]
                .iter()
                .any(|kind| property["type"] == *kind);
            if !token || !plain || found.iter().any(|(_, n)| n.eq_ignore_ascii_case(name)) {
                return Err(format!("wrong header mark on '{key}'"));
            }
            found.push((path, name.into()));
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(schema, &[], &mut found)?;
    if marks(schema) != found.len() {
        return Err("header mark in an unusable place".into());
    }
    Ok(found)
}

pub(super) fn copies(mirrors: &[Mirror], input: &Value) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for (path, name) in mirrors {
        let value = path.iter().fold(input, |value, key| &value[key]);
        let text = match value {
            Value::String(text) => header_value(text),
            Value::Bool(_) | Value::Number(_) => value.to_string(),
            _ => continue,
        };
        headers.push((format!("Mcp-Param-{name}"), text));
    }
    headers
}

/// Names that a header can't hold are sent as Base64 in a marked form.
fn header_value(name: &str) -> String {
    let plain = name.bytes().all(|b| (0x20..0x7f).contains(&b))
        && name.trim() == name
        && !name.starts_with("=?base64?");
    if plain {
        return name.into();
    }
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::from("=?base64?");
    for chunk in name.as_bytes().chunks(3) {
        let bits =
            chunk.iter().fold(0u32, |all, b| all << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for place in 0..4 {
            text.push(if place <= chunk.len() {
                char::from(DIGITS[(bits >> (18 - 6 * place) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text + "?="
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn marked_inputs_are_repeated_and_wrong_marks_refused() {
        let schema = json!({"properties":{
            "region":{"type":"string","x-mcp-header":"Region"},
            "deep":{"type":"object","properties":{"n":{"type":"integer","x-mcp-header":"N"}}},
            "query":{"type":"string"}}});
        let mirrors = super::mirrors(&schema).unwrap();
        let headers = super::copies(&mirrors, &json!({"region":" a","deep":{"n":3},"query":"x"}));
        assert!(headers.contains(&("Mcp-Param-Region".into(), "=?base64?IGE=?=".into())));
        assert!(headers.contains(&("Mcp-Param-N".into(), "3".into())));
        assert_eq!(super::copies(&mirrors, &json!({})), []);
        for bad in [
            json!({"properties":{"a":{"type":"number","x-mcp-header":"A"}}}),
            json!({"properties":{"a":{"type":"string","x-mcp-header":"A\r\nB: c"}}}),
            json!({"properties":{"a":{"type":"array","items":{"type":"string","x-mcp-header":"A"}}}}),
            json!({"properties":{"a":{"type":"string","x-mcp-header":"A"},"b":{"type":"string","x-mcp-header":"a"}}}),
        ] {
            assert!(super::mirrors(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_outside_ascii_are_encoded() {
        assert_eq!(super::header_value("read_note"), "read_note");
        assert_eq!(super::header_value("päivä"), "=?base64?cMOkaXbDpA==?=");
    }
}
