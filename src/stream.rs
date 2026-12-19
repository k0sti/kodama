//! Per-agent Markdown stream for ACP hosts. Keep this on the host side of
//! the sandbox. Model output and client session IDs never supply paths.
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

const DATE_FORMAT: &str = "%Y-%m-%dT%H-%M-%S%.3fZ";

fn filename(time: u128, id: u32) -> String {
    let date = chrono::DateTime::from_timestamp_millis(time as i64).expect("system clock in range");
    format!("{}-{id:06x}.md", date.format(DATE_FORMAT))
}

/// Sort new filenames together with old millisecond filenames and zed-* directories.
pub fn stream_start(name: &str) -> Option<u64> {
    if let Some((date, _)) = name.split_once("Z-") {
        let t = chrono::NaiveDateTime::parse_from_str(&format!("{date}Z"), DATE_FORMAT).ok()?;
        return t.and_utc().timestamp_millis().try_into().ok();
    }
    let raw = name
        .strip_prefix("zed-")
        .unwrap_or(name)
        .split('-')
        .next()?;
    if raw.len() != 13 {
        return None;
    }
    raw.parse().ok()
}

#[test]
fn log_names_sort_with_previous_formats() {
    let t = 1797707526828;
    let name = filename(t, 0x3df954);
    assert_eq!(name, "2026-12-19T19-12-06.828Z-3df954.md");
    for n in [
        name.as_str(),
        "1797707526828-3df954.md",
        "zed-1797707526828-1234-0",
    ] {
        assert_eq!(stream_start(n), Some(t as u64));
    }
}

struct Stream {
    path: PathBuf,
    active: Option<Value>,
    tools: HashMap<String, String>,
}

impl Stream {
    fn append(&self, text: &str, durable: bool) -> io::Result<()> {
        if self.path.is_symlink() || self.path.parent().unwrap().is_symlink() {
            return Err(io::Error::other("refusing redirected stream"));
        }
        let mut f = OpenOptions::new().append(true).open(&self.path)?;
        f.write_all(text.as_bytes())?;
        if durable {
            f.sync_data()?;
        }
        Ok(())
    }
}

pub struct Streams {
    root: PathBuf,
    name: String,
    logs: HashMap<String, Stream>,
}

impl Streams {
    pub fn new(root: &Path, name: &str) -> Self {
        Self {
            root: root.into(),
            name: name.into(),
            logs: HashMap::new(),
        }
    }
    pub fn path(&self, id: &str) -> Option<&Path> {
        self.logs.get(id).map(|s| s.path.as_path())
    }

    fn create(&self) -> io::Result<Stream> {
        if self.root.is_symlink() {
            return Err(io::Error::other("refusing redirected agent directory"));
        }
        fs::create_dir_all(&self.root)?;
        let time = now();
        for n in 0..100 {
            let short_id = std::process::id().wrapping_add(n);
            let path = self.root.join(filename(time, short_id));
            let mut opts = OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = match opts.create_new(true).write(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            writeln!(f, "# {} · Zed\n", self.name)?;
            return Ok(Stream {
                path,
                active: None,
                tools: HashMap::new(),
            });
        }
        Err(io::Error::other("cannot allocate unique agent stream"))
    }

    /// Call before forwarding an accepted text prompt to the agent.
    pub fn start(&mut self, req: &Value) -> io::Result<()> {
        if req["method"] != "session/prompt" {
            return Ok(());
        }
        let p = &req["params"];
        let id = p["sessionId"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing session"))?;
        if !self.logs.contains_key(id) {
            self.logs.insert(id.into(), self.create()?);
        }
        let log = self.logs.get_mut(id).unwrap();
        if log.active.is_some() {
            return Err(io::Error::other("agent is still answering"));
        }
        let text = p["prompt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        log.append(&format!("\n## User\n\n{text}\n\n## Assistant\n\n"), true)?;
        log.active = Some(req["id"].clone());
        Ok(())
    }
    /// Only record visible messages and short action receipts. No reasoning,
    /// raw tool inputs, file contents, or provider error payloads.
    pub fn receive(&mut self, msg: &Value) -> io::Result<()> {
        if msg["method"] == "session/update" {
            let p = &msg["params"];
            let Some(log) = p["sessionId"]
                .as_str()
                .and_then(|id| self.logs.get_mut(id))
                .filter(|l| l.active.is_some())
            else {
                return Ok(());
            };
            let u = &p["update"];
            let call = u["toolCallId"].as_str().unwrap_or_default();
            match u["sessionUpdate"].as_str() {
                Some("agent_message_chunk") if u["content"]["type"] == "text" => {
                    log.append(u["content"]["text"].as_str().unwrap_or_default(), false)?
                }
                Some("tool_call")
                    if matches!(
                        u["name"].as_str(),
                        Some(
                            "send"
                                | "reply"
                                | "edit"
                                | "create"
                                | "append"
                                | "insert_before"
                                | "insert_after"
                                | "replace"
                                | "find_lines"
                                | "open"
                                | "pin"
                                | "read"
                        )
                    ) =>
                {
                    let title = u["title"]
                        .as_str()
                        .unwrap_or_default()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(180)
                        .collect();
                    log.tools.insert(call.into(), title);
                }
                Some("tool_call_update") => {
                    if let Some(title) = log.tools.remove(call) {
                        let state = if u["status"] == "completed" {
                            "completed"
                        } else {
                            "failed"
                        };
                        log.append(&format!("\n\n> {title} ({state})\n\n"), false)?;
                    }
                }
                _ => {}
            }
        } else if !msg["id"].is_null()
            && let Some(log) = self
                .logs
                .values_mut()
                .find(|l| l.active.as_ref() == Some(&msg["id"]))
        {
            let state = match msg["result"]["stopReason"].as_str() {
                Some("end_turn") => "complete",
                Some("cancelled") => "cancelled",
                Some(_) => "stopped",
                None => "failed",
            };
            log.append(&format!("\n\n<!-- {state} {} -->\n", now()), true)?;
            log.active = None;
            log.tools.clear();
        }
        Ok(())
    }
}
