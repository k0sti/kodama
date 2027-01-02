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

fn lock_turn(file: &fs::File) -> io::Result<()> {
    file.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock,
            "Kodama is writing this conversation in another window. Retry after the turn finishes. If all windows are idle, restart Zed to release older server locks."),
        fs::TryLockError::Error(e) => e,
    })
}

fn revision(file: &fs::File) -> io::Result<(u64, SystemTime)> {
    let m = file.metadata()?;
    Ok((m.len(), m.modified()?))
}

struct Stream {
    revision: (u64, SystemTime),
    interrupted: bool,
    file: fs::File,
    path: PathBuf,
    active: Option<Value>,
    tools: HashMap<String, String>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // A forked child may still hold a duplicate descriptor until exec.
        // Release ownership when this session ends, even in that window.
        let _ = self.file.unlock();
    }
}

impl Stream {
    // Idle windows retain a snapshot, never a writer lock.
    fn begin(&mut self, created: bool, prompt: &str) -> io::Result<()> {
        if !created {
            lock_turn(&self.file)?;
        }
        let result = (|| {
            let current = revision(&self.file)?;
            let path_meta = fs::symlink_metadata(&self.path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let file = self.file.metadata()?;
                if file.nlink() != 1
                    || (file.dev(), file.ino()) != (path_meta.dev(), path_meta.ino())
                {
                    return Err(io::Error::other(
                        "Conversation file changed. Reopen this thread.",
                    ));
                }
            }
            if current != self.revision || !path_meta.is_file() {
                return Err(io::Error::other(
                    "Another window updated this conversation. Reopen the thread to load the latest messages.",
                ));
            }
            if self.interrupted {
                self.append(&format!("\n\n<!-- stopped {} -->\n", now()), true)?;
                self.interrupted = false;
            }
            self.append(prompt, true)
        })();
        if result.is_err() {
            self.file.unlock()?;
        }
        result
    }
    fn append(&self, text: &str, durable: bool) -> io::Result<()> {
        if self.path.is_symlink() || self.path.parent().unwrap().is_symlink() {
            return Err(io::Error::other("refusing redirected stream"));
        }
        let mut f = &self.file;
        f.write_all(text.as_bytes())?;
        if durable {
            f.sync_data()?;
        }
        Ok(())
    }
}

pub struct Streams {
    agent: Option<crate::agent_log::AgentLog>,
    legacy_cwd: Option<String>,
    root: PathBuf,
    name: String,
    pending: HashMap<String, String>,
    logs: HashMap<String, Stream>,
}

impl Streams {
    pub fn new(root: &Path, name: &str) -> Self {
        Self {
            agent: None,
            legacy_cwd: None,
            root: root.into(),
            name: name.into(),
            pending: HashMap::new(),
            logs: HashMap::new(),
        }
    }
    /// Also record every turn in a registered agent's shared stream, which
    /// Kota's web UI reads and writes too.
    pub fn with_agent(mut self, agent: crate::agent_log::AgentLog) -> Self {
        self.agent = Some(agent);
        self
    }
    pub fn with_legacy_cwd(mut self, cwd: &str) -> Self {
        self.legacy_cwd = Some(cwd.to_owned());
        self
    }
    pub fn path(&self, id: &str) -> Option<&Path> {
        self.logs.get(id).map(|s| s.path.as_path())
    }

    fn create(&self, id: &str) -> io::Result<Stream> {
        if self.root.is_symlink() {
            return Err(io::Error::other("refusing redirected agent directory"));
        }
        fs::create_dir_all(&self.root)?;
        let time = now();
        for n in 0..100 {
            let short_id = std::process::id().wrapping_add(n);
            let path = self.root.join(if self.pending.contains_key(id) {
                format!("{id}.md")
            } else {
                filename(time, short_id)
            });
            let mut opts = OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = match opts.create_new(true).append(true).open(&path) {
                Ok(f) => f,
                Err(e)
                    if !self.pending.contains_key(id)
                        && e.kind() == io::ErrorKind::AlreadyExists =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            lock_turn(&f)?;
            writeln!(f, "# {} · Zed\n", self.name)?;
            if let Some(cwd) = self.pending.get(id) {
                writeln!(f, "<!-- cwd {} -->", serde_json::to_string(cwd)?)?;
            }
            return Ok(Stream {
                revision: revision(&f)?,
                interrupted: false,
                file: f,
                path,
                active: None,
                tools: HashMap::new(),
            });
        }
        Err(io::Error::other("cannot allocate unique agent stream"))
    }

    pub(crate) fn active_id(&self, id: &Value) -> bool {
        self.logs
            .values()
            .any(|log| log.active.as_ref() == Some(id))
    }

    /// Call before forwarding an accepted text prompt to the agent.
    pub fn start(&mut self, req: &Value) -> io::Result<()> {
        if req["method"] != "session/prompt" {
            return Ok(());
        }
        if self.active_id(&req["id"]) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "request ID in use",
            ));
        }
        let p = &req["params"];
        let id = p["sessionId"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing session"))?;
        let created = !self.logs.contains_key(id);
        if created {
            self.logs.insert(id.into(), self.create(id)?);
            self.pending.remove(id);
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
        // Shared stream first: if it fails, nothing is written anywhere.
        if let Some(agent) = &mut self.agent {
            agent.user(id, &req["id"], &text)?;
        }
        let log = self.logs.get_mut(id).unwrap();
        if let Err(e) = log.begin(
            created,
            &format!(
                "\n## User\n\n<!-- prompt-bytes {} -->\n{text}\n\n## Assistant\n\n",
                text.len()
            ),
        ) {
            if let Some(agent) = &mut self.agent {
                agent.finish(&req["id"], &Value::Null)?;
            }
            return Err(e);
        }
        log.active = Some(req["id"].clone());
        Ok(())
    }
    /// The open turn of a session, under its name in the registered agent's
    /// stream. An outer None means that no turn is open.
    pub fn turn(&self, session: &str) -> Option<Option<String>> {
        let id = self.logs.get(session)?.active.as_ref()?;
        Some(self.agent.as_ref().and_then(|agent| agent.turn(id)))
    }
    /// Record an action outside the sandbox under the turn it began in, if this
    /// host serves a registered agent.
    pub fn action(&self, turn: Option<&str>, detail: Value) -> io::Result<()> {
        match (&self.agent, turn) {
            (Some(agent), Some(turn)) => agent.action(turn, detail),
            (None, _) => Ok(()),
            (_, None) => Err(io::Error::other("no open turn for this action")),
        }
    }
    /// Only record visible messages and short action receipts. No reasoning,
    /// raw tool inputs, file contents, or provider error payloads.
    pub fn receive(&mut self, msg: &Value) -> io::Result<()> {
        if msg["method"] == "_kodama/view" {
            let view = &msg["params"];
            if let Some(agent) = &self.agent
                && let Some(id) = view["sessionId"].as_str()
                && let Some(turn) = self.logs.get(id).and_then(|log| log.active.as_ref())
            {
                agent.view(turn, view)?;
            }
        } else if msg["method"] == "session/update" {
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
                    let chunk = u["content"]["text"].as_str().unwrap_or_default();
                    log.append(chunk, false)?;
                    if let Some(agent) = &mut self.agent
                        && let Some(id) = &log.active
                    {
                        agent.text(id, chunk);
                    }
                }
                Some("tool_call")
                    if matches!(
                        u["name"].as_str(),
                        Some(
                            "send"
                                | "call"
                                | "run"
                                | "reply"
                                | "batch"
                                | "edit"
                                | "create"
                                | "set"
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
            log.revision = revision(&log.file)?;
            log.file.unlock()?;
            log.active = None;
            log.tools.clear();
            if let Some(agent) = &mut self.agent {
                agent.finish(&msg["id"], msg)?;
            }
        }
        Ok(())
    }
}

use serde_json::json;
use std::io::Read;

const MAX_LOG: u64 = 16 * 1024 * 1024;
/// Visible text only. Replayed messages never go through the script runner.
#[derive(Clone, serde::Serialize, serde::Deserialize, Debug)]
pub struct Turn {
    pub prompt: String,
    pub answer: String,
}

fn parse_turns(mut body: &str) -> (Vec<Turn>, bool) {
    let mut interrupted = false;
    let mut turns = Vec::new();
    while let Some((_, tail)) = body.split_once("\n## ") {
        let Some((heading, tail)) = tail.split_once("\n\n") else {
            break;
        };
        let prefix = match heading {
            "User" => "",
            "Local agent" => "[Local agent] ",
            "Codex instruction" => "[Codex instruction] ",
            _ => {
                body = tail;
                continue;
            }
        };
        let sep = "\n\n## Assistant\n\n";
        let (prompt, answer) = if let Some(rest) = tail.strip_prefix("<!-- prompt-bytes ")
            && let Some((len, rest)) = rest.split_once(" -->\n")
            && let Ok(n) = len.parse::<usize>()
            && let Some((prompt, end)) = rest.split_at_checked(n)
            && let Some(answer) = end.strip_prefix(sep)
        {
            (prompt, answer)
        } else if let Some(pair) = tail.split_once(sep) {
            pair
        } else {
            break;
        };
        let mut end = answer.len();
        body = "";
        for (i, _) in answer.match_indices("\n\n<!-- ") {
            let Some((status, rest)) = answer[i + 7..].split_once(" -->\n") else {
                continue;
            };
            if let Some((state, time)) = status.split_once(' ')
                && matches!(state, "complete" | "failed" | "cancelled" | "stopped")
                && time.parse::<u64>().is_ok()
                && (rest.trim().is_empty() || rest.trim_start().starts_with("## "))
            {
                end = i;
                body = rest;
                break;
            }
        }
        interrupted = end == answer.len();
        turns.push(Turn {
            prompt: format!("{prefix}{prompt}"),
            answer: answer[..end].to_owned(),
        });
    }
    (turns, interrupted)
}

fn valid_cwd(cwd: &str) -> io::Result<()> {
    if !Path::new(cwd).is_absolute() || cwd.len() > 4096 || cwd.contains('\0') {
        return Err(io::Error::other("expected an absolute cwd"));
    }
    Ok(())
}

impl Streams {
    /// Reserve a stable ID before the first prompt. Empty chats leave no files.
    pub fn reserve(&mut self, cwd: &str) -> io::Result<String> {
        valid_cwd(cwd)?;
        let time = now();
        for n in 0..10000 {
            let file = filename(time, std::process::id().wrapping_add(n));
            let id = file.trim_end_matches(".md").to_string();
            if !self.pending.contains_key(&id)
                && !self.logs.contains_key(&id)
                && !self.root.join(file).try_exists()?
            {
                self.pending.insert(id.clone(), cwd.to_owned());
                return Ok(id);
            }
        }
        Err(io::Error::other("session ID unavailable"))
    }
    // Resolve only directory entries selected by the host. Never join a supplied session ID.
    fn entries(&self) -> io::Result<Vec<(String, PathBuf)>> {
        if self.root.is_symlink() {
            return Err(io::Error::other("redirected history"));
        }
        if !self.root.try_exists()? {
            return Ok(vec![]);
        }
        let mut entries = vec![];
        for item in fs::read_dir(&self.root)? {
            let item = item?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if stream_start(&name).is_none()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                continue;
            }
            let ty = item.file_type()?;
            if ty.is_file()
                && let Some(id) = name.strip_suffix(".md")
            {
                entries.push((id.to_owned(), item.path()));
            } else if ty.is_dir() && name.starts_with("zed-") {
                entries.push((name, item.path().join("stream.md")));
            }
        }
        Ok(entries)
    }
    fn inspect(
        &self,
        path: &Path,
        filter: Option<&str>,
        full: bool,
        lock: bool,
    ) -> io::Result<(fs::File, String, String, String)> {
        if path.is_symlink() || !path.is_file() {
            return Err(io::Error::other("invalid stream"));
        }
        let mut opts = OpenOptions::new();
        opts.read(true).append(lock);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(0o400000 | 0o4000);
        } // O_NOFOLLOW | O_NONBLOCK
        let mut f = opts.open(path)?;
        let meta = f.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(io::Error::other("linked stream"));
            }
        }
        if !meta.is_file() || meta.len() > MAX_LOG {
            return Err(io::Error::other("invalid or oversized stream"));
        }
        if lock {
            lock_turn(&f)?;
        }
        let mut data = vec![];
        (&mut f)
            .take(if full { MAX_LOG + 1 } else { 8192 })
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_LOG {
            return Err(io::Error::other("oversized stream"));
        }
        let data = String::from_utf8_lossy(&data);
        let header = format!("# {} · Zed\n\n", self.name);
        let mut body = data
            .strip_prefix(&header)
            .ok_or_else(|| io::Error::other("different agent"))?;
        let mut cwd = self
            .legacy_cwd
            .as_deref()
            .or(filter)
            .unwrap_or("/")
            .to_string();
        if let Some(rest) = body.strip_prefix("<!-- cwd ") {
            let (raw, tail) = rest
                .split_once(" -->\n")
                .ok_or_else(|| io::Error::other("invalid cwd header"))?;
            cwd = serde_json::from_str(raw)?;
            body = tail;
        }
        valid_cwd(&cwd)?;
        if filter.is_some_and(|s| s != cwd) {
            return Err(io::Error::other("different project"));
        }
        let updated = chrono::DateTime::<chrono::Utc>::from(meta.modified()?)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Ok((f, cwd, updated, body.into()))
    }
    pub fn list(&self, params: &Value) -> io::Result<Value> {
        let filter = if params["cwd"].is_null() {
            None
        } else {
            let cwd = params["cwd"]
                .as_str()
                .ok_or_else(|| io::Error::other("invalid cwd"))?;
            valid_cwd(cwd)?;
            Some(cwd)
        };
        let mut rows = vec![];
        for (id, path) in self.entries()? {
            let Ok((_, cwd, time, body)) = self.inspect(&path, filter, false, false) else {
                continue;
            };
            let Some((_, part)) = body.split_once("\n## ") else {
                continue;
            };
            let title = part
                .lines()
                .skip(1)
                .map(str::trim)
                .find(|s| !s.is_empty() && !s.starts_with("<!--"))
                .unwrap_or("Kodama")
                .chars()
                .take(100)
                .collect::<String>();
            rows.push(json!({"sessionId":id,"cwd":cwd,"title":title,"updatedAt":time}));
        }
        rows.sort_by_cached_key(|r| {
            std::cmp::Reverse((r["updatedAt"].to_string(), r["sessionId"].to_string()))
        });
        let start = if params["cursor"].is_null() {
            0
        } else {
            rows.iter()
                .position(|r| r["sessionId"] == params["cursor"])
                .ok_or_else(|| io::Error::other("invalid cursor"))?
                + 1
        };
        let end = (start + 50).min(rows.len());
        let mut result = json!({"sessions":&rows[start..end]});
        if end < rows.len() {
            result["nextCursor"] = rows[end - 1]["sessionId"].clone();
        }
        Ok(result)
    }
    pub fn load(&mut self, id: &str, cwd: &str) -> io::Result<Vec<Turn>> {
        self.load_snapshot(id, cwd).map(|(turns, _)| turns)
    }
    /// The flag tells an existing agent to refresh its context after another writer.
    pub fn load_snapshot(&mut self, id: &str, cwd: &str) -> io::Result<(Vec<Turn>, bool)> {
        valid_cwd(cwd)?;
        if self.pending.get(id).is_some_and(|c| c == cwd) {
            return Ok((vec![], false));
        }
        if self.logs.get(id).is_some_and(|l| l.active.is_some()) {
            return Err(io::Error::other("session busy"));
        }
        let path = self
            .entries()?
            .into_iter()
            .find(|(key, _)| key == id)
            .ok_or_else(|| {
                let message = if id.starts_with("kodama-session-") {
                    "This older thread reused a temporary ID. Import saved Kodama conversations from Thread History and open the imported copy. Threads without a saved stream cannot be restored."
                } else {
                    "No saved Kodama stream matches this thread. Check the agent and stream directory. Empty threads are saved only after the first message."
                };
                io::Error::other(message)
            })?
            .1;
        let (file, _, _, body) = self.inspect(&path, Some(cwd), true, true)?;
        let revision = revision(&file)?;
        file.unlock()?;
        let changed = self
            .logs
            .get(id)
            .is_some_and(|log| log.revision != revision);
        let (turns, interrupted) = parse_turns(&body);
        if turns.is_empty() {
            return Err(io::Error::other("no readable conversation"));
        }
        self.logs.insert(
            id.into(),
            Stream {
                revision,
                path,
                interrupted,
                file,
                active: None,
                tools: HashMap::new(),
            },
        );
        Ok((turns, changed))
    }
}

#[cfg(unix)]
#[test]
fn closing_stream_releases_lock_with_duplicate_descriptor() {
    let dir = std::env::temp_dir().join(format!("kodama-lock-{}-{}", std::process::id(), now()));
    let logs = Streams::new(&dir, "Kodama");
    let stream = logs.create("example").unwrap();
    let duplicate = stream.file.try_clone().unwrap();
    let other = fs::OpenOptions::new()
        .append(true)
        .open(&stream.path)
        .unwrap();
    assert!(other.try_lock().is_err());
    drop(stream);
    other.try_lock().unwrap();
    drop(duplicate);
    fs::remove_dir_all(dir).unwrap();
}
