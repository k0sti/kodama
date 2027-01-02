//! A registered agent's shared stream, written by the ACP host.
//!
//! Kota's web UI and Kodama's ACP host write the same two files in the
//! agent's folder, so every client of the agent shares one history:
//!
//! ```text
//! agents/<name>/agent.md      registry entry (must exist)
//! agents/<name>/events.jsonl  one JSON object per line, append-only
//! agents/<name>/stream.md     the same turns, readable
//! agents/<name>/view.json     what is in the agent's context now, replaced
//! ```
//!
//! Event lines: `{"at":ms,"turn":id,"source":"zed","kind":"user","text":…}`
//! and `{…,"kind":"assistant","text":…,"status":"done"|"cancelled"|"error",
//! "stopReason":…,"costUsd":null}`. A host that acts outside the sandbox adds
//! `{…,"kind":"action","action":id,"state":…}` lines. A reader's cursor is the number of
//! complete lines it has read. Each line is written with one append, so a
//! line is never split by another writer. Only visible text is recorded, as
//! in the per-thread Markdown stream.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Lowercase letters, digits and inner hyphens, at most 64: Kota agent names.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

struct Turn {
    turn: String,
    prompt: String,
    answer: String,
}

pub struct AgentLog {
    dir: PathBuf,
    name: String,
    source: String,
    /// Open turns by ACP request ID.
    turns: HashMap<String, Turn>,
}

fn refuse_links(path: &Path) -> io::Result<()> {
    if path.is_symlink() {
        return Err(io::Error::other("refusing redirected agent stream"));
    }
    Ok(())
}

impl AgentLog {
    /// The agent's folder, chosen by the trusted host. Its name is the
    /// folder name and its `agent.md` must exist: only registered agents
    /// have a shared stream.
    pub fn open(dir: &Path, source: &str) -> io::Result<Self> {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| valid_name(n))
            .ok_or_else(|| io::Error::other("agent folder name must be a Kota agent name"))?
            .to_owned();
        refuse_links(dir)?;
        let entry = dir.join("agent.md");
        refuse_links(&entry)?;
        if !entry.is_file() {
            return Err(io::Error::other(format!(
                "{} is not a registered agent: agent.md is missing",
                dir.display()
            )));
        }
        Ok(Self {
            dir: dir.into(),
            name,
            source: source.into(),
            turns: HashMap::new(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn append(&self, file: &str, text: &str, header: Option<&str>) -> io::Result<()> {
        refuse_links(&self.dir)?;
        let path = self.dir.join(file);
        refuse_links(&path)?;
        let mut opts = OpenOptions::new();
        opts.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path)?;
        let text = match header {
            Some(h) if f.metadata()?.len() == 0 => format!("{h}{text}"),
            _ => text.to_owned(),
        };
        f.write_all(text.as_bytes())?;
        f.sync_data()
    }

    fn event(&self, turn: &str, kind: &str, extra: Value) -> io::Result<()> {
        let mut v = json!({"at":now(),"turn":turn,"source":self.source,"kind":kind});
        if let Value::Object(extra) = extra {
            for (k, x) in extra {
                v[k] = x;
            }
        }
        self.append("events.jsonl", &format!("{v}\n"), None)
    }

    /// A prompt accepted for `session` under ACP request `id`.
    pub fn user(&mut self, session: &str, id: &Value, prompt: &str) -> io::Result<()> {
        let key = id.to_string();
        if self.turns.contains_key(&key) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("request {key} is already open"),
            ));
        }
        let turn = format!("{session}:{key}");
        self.event(&turn, "user", json!({"text":prompt}))?;
        self.turns.insert(
            key,
            Turn {
                turn,
                prompt: prompt.into(),
                answer: String::new(),
            },
        );
        Ok(())
    }

    /// Visible assistant text for the open turn of request `id`.
    pub fn text(&mut self, id: &Value, chunk: &str) {
        if let Some(t) = self.turns.get_mut(&id.to_string()) {
            t.answer.push_str(chunk);
        }
    }

    /// The name of the open turn of request `id`.
    pub fn turn(&self, id: &Value) -> Option<String> {
        Some(self.turns.get(&id.to_string())?.turn.clone())
    }

    /// Something the agent did outside its sandbox in `turn`. A later line with
    /// the same `action` replaces an earlier one in a reader. Background work
    /// keeps the turn it began in, also after that has ended.
    pub fn action(&self, turn: &str, detail: Value) -> io::Result<()> {
        self.event(turn, "action", detail)
    }

    /// Replace `view.json`: what the agent holds in its context during request
    /// `id`. It names files and tools, never their contents.
    pub fn view(&self, id: &Value, view: &Value) -> io::Result<()> {
        const LIMIT: usize = 64 * 1024;
        let Some(turn) = self.turns.get(&id.to_string()) else {
            return Ok(());
        };
        let mut out = json!({"at":now(),"turn":turn.turn,"source":self.source});
        for key in ["model", "nodes", "jobs", "tokens", "rebuilds", "budget"] {
            out[key] = view[key].clone();
        }
        let text = format!("{out}\n");
        if text.len() > LIMIT {
            return Ok(());
        }
        refuse_links(&self.dir)?;
        // A hidden sibling, so a reader never sees half a file.
        let part = self.dir.join(".view.json.part");
        refuse_links(&part)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&part)?.write_all(text.as_bytes())?;
        std::fs::rename(part, self.dir.join("view.json"))
    }

    pub fn is_open(&self, id: &Value) -> bool {
        self.turns.contains_key(&id.to_string())
    }

    /// The turn of request `id` ended with this ACP response.
    pub fn finish(&mut self, id: &Value, response: &Value) -> io::Result<()> {
        let Some(t) = self.turns.remove(&id.to_string()) else {
            return Ok(());
        };
        let reason = response["result"]["stopReason"].as_str();
        let status = match reason {
            Some("end_turn") => "done",
            Some("cancelled") => "cancelled",
            _ => "error",
        };
        self.event(
            &t.turn,
            "assistant",
            json!({"text":t.answer,"status":status,"stopReason":reason,"costUsd":null}),
        )?;
        let header = format!("# {}\n", self.name);
        self.append(
            "stream.md",
            &format!(
                "\n## User\n\n{}\n\n## Assistant\n\n{}\n\n*{status} · {} · unknown*\n",
                t.prompt, t.answer, self.source
            ),
            Some(&header),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn agent_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("kodama-agent-{tag}-{}", std::process::id()));
        let dir = root.join("scout");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_registered_agents_with_valid_names() {
        let dir = agent_dir("registry");
        assert!(AgentLog::open(&dir, "zed").is_err());
        fs::write(dir.join("agent.md"), "---\nruntime: kodama\n---\n").unwrap();
        assert_eq!(AgentLog::open(&dir, "zed").unwrap().name(), "scout");
        let bad = dir.parent().unwrap().join("Bad_Name");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join("agent.md"), "").unwrap();
        assert!(AgentLog::open(&bad, "zed").is_err());
        assert!(
            valid_name("kodama-7") && !valid_name("-a") && !valid_name("a-") && !valid_name("")
        );
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn duplicate_open_id() {
        let dir = agent_dir("dup-open");
        fs::write(dir.join("agent.md"), "").unwrap();
        let mut log = AgentLog::open(&dir, "zed").unwrap();
        log.user("s1", &json!(7), "hi").unwrap();
        let err = log.user("s1", &json!(7), "again").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        // The rejected call wrote no event and left the open turn intact.
        assert!(log.is_open(&json!(7)));
        let text = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert_eq!(log.turns.get("7").unwrap().prompt, "hi");
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn turns_append_events_and_readable_stream() {
        let dir = agent_dir("turns");
        fs::write(dir.join("agent.md"), "").unwrap();
        // A web turn already in the stream stays first; lines only append.
        fs::write(
            dir.join("events.jsonl"),
            "{\"kind\":\"user\",\"source\":\"web\"}\n",
        )
        .unwrap();
        let mut log = AgentLog::open(&dir, "zed").unwrap();
        log.user("s1", &json!(7), "hi").unwrap();
        log.text(&json!(7), "hel");
        log.text(&json!(7), "lo");
        log.text(&json!(8), "ignored");
        assert!(log.is_open(&json!(7)));
        let turn = log.turn(&json!(7)).unwrap();
        log.action(&turn, json!({"action":"a1","state":"running"}))
            .unwrap();
        assert!(log.turn(&json!(8)).is_none());
        let view = json!({"nodes":[{"path":"a.md","state":"open","tokens":3}],"text":"private"});
        log.view(&json!(7), &view).unwrap();
        log.view(&json!(8), &json!({"nodes":[]})).unwrap();
        let saved = fs::read_to_string(dir.join("view.json")).unwrap();
        assert!(!saved.contains("private") && !dir.join(".view.json.part").exists());
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            (&saved["turn"], &saved["nodes"]),
            (&json!("s1:7"), &view["nodes"])
        );
        log.finish(&json!(7), &json!({"result":{"stopReason":"end_turn"}}))
            .unwrap();
        assert!(!log.is_open(&json!(7)));
        log.user("s1", &json!(9), "again").unwrap();
        // It ends during a later turn but still belongs to the first one.
        log.action(&turn, json!({"action":"a1","state":"done"}))
            .unwrap();
        log.finish(&json!(9), &json!({"error":{"message":"secret"}}))
            .unwrap();
        log.finish(&json!(9), &json!({"result":{"stopReason":"end_turn"}}))
            .unwrap();

        let text = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 7);
        assert_eq!(
            (&lines[5]["turn"], &lines[5]["state"]),
            (&json!("s1:7"), &json!("done"))
        );
        assert_eq!(lines[2]["kind"], "action");
        assert_eq!(lines[2]["turn"], "s1:7");
        assert_eq!(lines[0]["source"], "web");
        assert_eq!(
            (
                &lines[1]["kind"],
                &lines[1]["text"],
                &lines[1]["turn"],
                &lines[1]["source"]
            ),
            (&json!("user"), &json!("hi"), &json!("s1:7"), &json!("zed"))
        );
        assert_eq!(
            (&lines[3]["text"], &lines[3]["status"]),
            (&json!("hello"), &json!("done"))
        );
        assert_eq!(lines[6]["status"], "error");
        assert!(!text.contains("secret") && !text.contains("ignored"));
        let stream = fs::read_to_string(dir.join("stream.md")).unwrap();
        assert!(
            stream.starts_with("# scout\n\n## User\n\nhi\n\n## Assistant\n\nhello\n\n*done · zed")
        );
        assert_eq!(stream.matches("# scout").count(), 1);
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn redirected_files_are_refused() {
        let dir = agent_dir("links");
        fs::write(dir.join("agent.md"), "").unwrap();
        let mut log = AgentLog::open(&dir, "zed").unwrap();
        let elsewhere = dir.parent().unwrap().join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("events.jsonl")).unwrap();
        assert!(log.user("s1", &json!(1), "hi").is_err());
        assert_eq!(fs::read_to_string(elsewhere).unwrap(), "");
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
