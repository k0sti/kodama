pub use batch::replace_files;
pub(crate) mod background;
mod batch;
mod check;
use crate::context::{Node, Selection, View};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use koto::prelude::*;
use koto::{Koto, KotoSettings, Ptr};
use serde_json::{Value, json};

use crate::together::{ChatClient, ChatError, ChatMessage};
use crate::tools::RunResult;

pub(crate) const MAX_READ_BYTES: usize = 32 * 1024;
const MAX_CMD_OUTPUT_BYTES: usize = 16 * 1024;
const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_SCRIPT_LIMIT: Duration = Duration::from_secs(180);
/// A host's command may be a long build, and may first wait for approval.
const HOST_SCRIPT_LIMIT: Duration = Duration::from_secs(15 * 60);
/// Time a script keeps for its other work when it waits for background work.
const WAIT_MARGIN: Duration = Duration::from_secs(30);

pub type ToolSink = Arc<dyn Fn(ToolEvent) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Execute,
    Think,
    Other,
}

impl ToolKind {
    pub fn as_acp_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Think => "think",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDiff {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone)]
pub enum ToolEvent {
    Plan {
        steps: Vec<String>,
        current: usize,
    },
    Progress(String),
    BatchFinish {
        id: String,
        output: String,
        diffs: Vec<ToolDiff>,
    },
    Start {
        id: String,
        name: String,
        kind: ToolKind,
        title: String,
        path: Option<String>,
        raw_input: Value,
    },
    Finish {
        id: String,
        ok: bool,
        output: String,
        diff: Option<ToolDiff>,
    },
}

#[derive(Debug, Clone)]
pub struct EchoOutcome {
    pub stdout: String,
    pub return_value: Option<String>,
    pub error: Option<String>,
    pub cancelled: bool,
    pub tool_calls: u64,
}

impl EchoOutcome {
    pub fn format_for_model(&self) -> String {
        let mut out = String::new();
        if !self.stdout.trim().is_empty() {
            out.push_str("stdout:\n");
            out.push_str(self.stdout.trim_end());
            out.push('\n');
        }
        if let Some(val) = &self.return_value
            && !val.is_empty()
        {
            out.push_str("result:\n");
            out.push_str(val);
            out.push('\n');
        }
        if let Some(err) = &self.error {
            out.push_str("error:\n");
            out.push_str(err);
            out.push('\n');
        }
        if out.is_empty() {
            out.push_str("(ok, no output)\n");
        }
        out
    }
}

/// Only closed backtick Echo fences are actions. Track other fences as well
/// so examples inside documentation never become separate action blocks.
pub fn extract_echo_blocks(text: &str) -> Vec<String> {
    parse_reply(text).scripts
}

#[derive(Default)]
pub(crate) struct EchoReply {
    pub scripts: Vec<String>,
    pub file: Option<String>,
}

#[derive(Clone, Copy)]
enum Fence {
    Script,
    File,
    Other,
}

/// A file fence is literal data belonging to exactly one preceding Echo script.
/// Reject malformed pairs before executing even the first command.
pub(crate) fn parse_reply(text: &str) -> EchoReply {
    let mut reply = EchoReply::default();
    let mut active = None;
    let mut current = String::new();

    for line in text.split_inclusive('\n') {
        if reply.file.is_some() && !line.trim().is_empty() {
            return EchoReply::default();
        }
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.as_bytes().first().copied();
        let width = if indent <= 3 && matches!(marker, Some(b'`' | b'~')) {
            trimmed.bytes().take_while(|&b| Some(b) == marker).count()
        } else {
            0
        };
        let info = trimmed[width..].trim();
        if let Some((opening, minimum, kind)) = active {
            if marker == opening && width >= minimum && info.is_empty() {
                match kind {
                    Fence::Script => reply.scripts.push(std::mem::take(&mut current)),
                    Fence::File => reply.file = Some(std::mem::take(&mut current)),
                    Fence::Other => {}
                }
                active = None;
            } else if !matches!(kind, Fence::Other) {
                current.push_str(line);
            }
        } else if width >= 3 && !(marker == Some(b'`') && info.contains('`')) {
            let language = info.split_whitespace().next().unwrap_or("");
            let kind = if marker == Some(b'`') && language.eq_ignore_ascii_case("echo") {
                Fence::Script
            } else if marker == Some(b'`') && info.eq_ignore_ascii_case("file") {
                if reply.scripts.len() != 1 || reply.file.is_some() {
                    return EchoReply::default();
                }
                Fence::File
            } else {
                Fence::Other
            };
            active = Some((marker, width, kind));
        }
    }

    let target = reply.scripts.iter().any(|script| {
        let mut lines = script.lines();
        lines.any(|line| line.trim_start().starts_with("target "))
    });
    if target != reply.file.is_some()
        || matches!(active, Some((_, _, Fence::Script | Fence::File)))
        || reply.file.is_some() && reply.scripts.len() != 1
    {
        return EchoReply::default();
    }
    reply
}

/// The first script of a reply that has several, with the text up to its end.
/// None if it needs a file block, since where that ends would be a guess.
pub(crate) fn first_script(text: &str) -> Option<(String, &str)> {
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        end += line.len();
        if line.trim_start().starts_with("```") {
            let mut scripts = parse_reply(&text[..end]).scripts;
            if !scripts.is_empty() {
                return Some((scripts.remove(0), &text[..end]));
            }
        }
    }
    None
}

/// In-memory `KotoFile` capturing Koto `print` output so ACP stdout is never polluted.
#[derive(Clone)]
pub(crate) struct CaptureStream {
    id: KString,
    buf: Arc<Mutex<String>>,
}

impl CaptureStream {
    pub(crate) fn new(id: &str, buf: Arc<Mutex<String>>) -> Self {
        Self { id: id.into(), buf }
    }
}

impl KotoRead for CaptureStream {}

impl KotoWrite for CaptureStream {
    fn write(&self, bytes: &[u8]) -> koto::runtime::Result<()> {
        let s = String::from_utf8_lossy(bytes);
        let mut buf = self.buf.lock().expect("capture stream mutex poisoned");
        buf.push_str(&s);
        Ok(())
    }

    fn write_line(&self, text: &str) -> koto::runtime::Result<()> {
        let mut buf = self.buf.lock().expect("capture stream mutex poisoned");
        buf.push_str(text);
        buf.push('\n');
        Ok(())
    }

    fn flush(&self) -> koto::runtime::Result<()> {
        Ok(())
    }
}

impl KotoFile for CaptureStream {
    fn id(&self) -> KString {
        self.id.clone()
    }
}

pub struct EchoConfig {
    pub workspace_root: PathBuf,
    pub client: Arc<dyn ChatClient>,
    pub cancelled: Arc<AtomicBool>,
    pub call_counter: Arc<AtomicU64>,
    pub on_tool: ToolSink,
}

#[derive(Default)]
pub(crate) struct Workspace {
    pub plan: Vec<String>,
    pub limited: bool,
    pub mail: Option<crate::mailbox::Mailbox>,
    pub relay: bool,
    pub tools: Option<Arc<crate::tools::Tools>>,
    pub jobs: crate::jobs::Jobs,
    pub rights: background::Rights,
    pub relay_events: Arc<Mutex<crate::jobs::Relay>>,
    pub view: View,
    pub versions: HashMap<PathBuf, String>,
    pub injected: String,
    pub fading: crate::fading::Context,
    pub done: bool,
    /// Held until the script succeeds, so a failed script never reports success.
    pub answer: Option<String>,
    /// What the tools answered in the script that runs now. The model hasn't read it yet.
    pub unread: Vec<String>,
    /// The last answer that was held back in this turn. The model has read it since.
    pub held_back: Option<String>,
    /// In the last round there is no other to read an answer in.
    pub last_round: bool,
}
impl Workspace {
    /// Models like to end the turn with `finish call(...)` when they only meant to look. They get to read such an
    /// answer instead, and can finish with it after that.
    fn hold_back(&mut self, answer: &str) -> bool {
        let has_read = self.last_round || self.held_back.as_deref() == Some(answer);
        let unread = !has_read && self.unread.iter().any(|text| text.trim() == answer.trim());
        if unread {
            self.done = false;
            self.held_back = Some(answer.into());
        }
        unread
    }

    /// Relay turns only carry messages, so they get no tools.
    fn tools(&self) -> Option<Arc<crate::tools::Tools>> {
        self.tools.clone().filter(|_| !self.relay)
    }

    /// Show a selection to the agent and remember which version it saw.
    pub(crate) fn show(&mut self, path: &str, found: Found, pin: bool) {
        // A saved view only holds paths that can be rendered from files.
        if found.is_file {
            self.view.select(path, pin);
        }
        let text = truncate_utf8(
            &found.item.render(path, if pin { "pin" } else { "open" }),
            MAX_READ_BYTES,
        );
        if self.limited {
            let pinned = pin || found.is_file && self.view.pinned.iter().any(|id| id == path);
            self.fading.open(path, &text, pinned);
        }
        self.injected.push_str(&text);
        if let Some((path, source)) = found.item.snapshot {
            self.versions.insert(path, source);
        }
    }
}
/// What a path names: a file, a tool or a stored result.
pub(crate) struct Found {
    item: Selection,
    is_file: bool,
}

fn select(
    env: &BuiltinEnv,
    tools: Option<&crate::tools::Tools>,
    jobs: &crate::jobs::Jobs,
    path: &str,
) -> Result<Found, String> {
    let node = tools
        .and_then(|tools| tools.open(path, &env.cancelled))
        .or_else(|| jobs.open(path));
    let is_file = node.is_none();
    let item = match node {
        Some(text) => Selection {
            text: text?,
            snapshot: None,
        },
        None => Node::new(path).load(&env.root)?,
    };
    Ok(Found { item, is_file })
}

pub(crate) type Output = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone)]
struct BuiltinEnv {
    workspace: Option<Arc<Mutex<Workspace>>>,
    output: Output,
    root: PathBuf,
    client: Arc<dyn ChatClient>,
    cancelled: Arc<AtomicBool>,
    call_counter: Arc<AtomicU64>,
    block_calls: Arc<AtomicU64>,
    on_tool: ToolSink,
    /// Holds the person's rules, which also cover commands.
    tools: Option<Arc<crate::tools::Tools>>,
    effects: Effects,
}

/// What a script has already done, reported if a later line fails.
#[derive(Clone, Default)]
struct Effects(Arc<Mutex<Vec<String>>>);

impl Effects {
    fn push(&self, effect: String) {
        let mut done = self.0.lock().unwrap();
        if !done.contains(&effect) {
            done.push(effect);
        }
    }

    /// Pass tool events on and note each file that was written.
    fn watch(&self, root: &Path, next: ToolSink) -> ToolSink {
        let effects = self.clone();
        let root = root.to_path_buf();
        Arc::new(move |event| {
            let diffs = match &event {
                ToolEvent::Finish {
                    ok: true,
                    diff: Some(diff),
                    ..
                } => std::slice::from_ref(diff),
                ToolEvent::BatchFinish { diffs, .. } => diffs.as_slice(),
                _ => &[],
            };
            for diff in diffs {
                if diff.old_text != diff.new_text || diff.old_text.is_empty() {
                    let path = Path::new(&diff.path);
                    let path = path.strip_prefix(&root).unwrap_or(path);
                    effects.push(format!("changed {}", path.display()));
                }
            }
            next(event);
        })
    }

    fn note(&self) -> Option<String> {
        let done = self.0.lock().unwrap();
        (!done.is_empty()).then(|| {
            format!(
                "\nDone before this error and not undone: {}.",
                done.join(", ")
            )
        })
    }
}

impl BuiltinEnv {
    fn next_call_id(&self) -> String {
        let n = self.call_counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.block_calls.fetch_add(1, Ordering::SeqCst);
        format!("echo-{n}")
    }

    fn check_cancelled(&self) -> koto::runtime::Result<()> {
        if self
            .workspace
            .as_ref()
            .is_some_and(|s| s.lock().unwrap().done)
        {
            return Err("finish must be the last action".into());
        }
        if self.cancelled.load(Ordering::SeqCst) {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }
}

pub fn run_echo_block(script: &str, cfg: &EchoConfig) -> EchoOutcome {
    execute(script, cfg, None, Arc::new(|_| {}), None)
}

pub(crate) fn execute(
    script: &str,
    cfg: &EchoConfig,
    workspace: Option<Arc<Mutex<Workspace>>>,
    output: Output,
    file: Option<String>,
) -> EchoOutcome {
    if cfg.cancelled.load(Ordering::SeqCst) {
        return EchoOutcome {
            stdout: String::new(),
            return_value: None,
            error: Some("cancelled".to_string()),
            cancelled: true,
            tool_calls: 0,
        };
    }

    let canon_root = match fs::canonicalize(&cfg.workspace_root) {
        Ok(p) => p,
        Err(e) => {
            return EchoOutcome {
                stdout: String::new(),
                return_value: None,
                error: Some(format!(
                    "invalid workspace root {}: {e}",
                    cfg.workspace_root.display()
                )),
                cancelled: false,
                tool_calls: 0,
            };
        }
    };

    let captured_stdout = Arc::new(Mutex::new(String::new()));
    let captured_stderr = Arc::new(Mutex::new(String::new()));
    let block_calls = Arc::new(AtomicU64::new(0));

    let tools = workspace.as_ref().and_then(|s| s.lock().unwrap().tools());
    let host = tools.as_ref().and_then(|tools| tools.host());
    let limit = if tools.as_ref().is_some_and(|tools| tools.hosted()) {
        HOST_SCRIPT_LIMIT
    } else {
        DEFAULT_SCRIPT_LIMIT
    };

    let settings = KotoSettings {
        vm_settings: KotoVmSettings {
            execution_limit: Some(limit),
            stdout: make_ptr!(CaptureStream::new("echo_stdout", captured_stdout.clone())),
            stderr: make_ptr!(CaptureStream::new("echo_stderr", captured_stderr.clone())),
            ..KotoVmSettings::default()
        },
        ..KotoSettings::default()
    };

    let mut koto = Koto::with_settings(settings);

    // Sandbox: strip unrestricted host I/O and OS modules from Koto's default prelude.
    {
        let prelude = koto.prelude();
        let mut data = prelude.data_mut();
        data.shift_remove("io");
        data.shift_remove("os");
    }

    let effects = Effects::default();
    let env = BuiltinEnv {
        on_tool: effects.watch(&canon_root, cfg.on_tool.clone()),
        effects: effects.clone(),
        root: canon_root,
        workspace: workspace.clone(),
        output: output.clone(),
        client: cfg.client.clone(),
        cancelled: cfg.cancelled.clone(),
        call_counter: cfg.call_counter.clone(),
        block_calls: block_calls.clone(),
        tools: tools.clone(),
    };

    let (limited, rights, relay) = env.workspace.as_ref().map_or_else(Default::default, |s| {
        let state = s.lock().unwrap();
        (state.limited, state.rights.clone(), state.relay)
    });
    let refused = |problem: String| EchoOutcome {
        stdout: String::new(),
        return_value: None,
        error: Some(problem),
        cancelled: false,
        tool_calls: 0,
    };
    let mut unavailable = String::new();
    if let Some(tools) = &tools {
        for (name, members) in tools.named(script, &cfg.cancelled) {
            let set = KMap::new();
            match members {
                Ok(members) => {
                    for member in members {
                        register_named(&set, &env, tools, &name, &member);
                    }
                }
                Err(problem) => unavailable.push_str(&format!(" {problem}.")),
            }
            koto.prelude().insert(name.as_str(), set);
        }
    }
    if let Some(workspace) = &env.workspace {
        let until = Instant::now() + limit - WAIT_MARGIN;
        background::register(koto.prelude(), &env, workspace, until);
    }
    register_builtins(koto.prelude(), env, file);
    {
        let prelude = koto.prelude();
        let mut builtins = prelude.data_mut();
        if !rights.runs(limited, host.is_some()) {
            builtins.shift_remove("run");
            builtins.shift_remove("start_run");
        }
        if relay {
            builtins.shift_remove("ask");
        }
        if !rights.write {
            for name in background::WRITERS {
                builtins.shift_remove(name);
            }
        }
    }

    let prelude = koto.prelude().clone();
    if let Err(problem) = check::check(
        script,
        |name, member| match (prelude.get(name), member) {
            (Some(KValue::Map(set)), Some(member)) => set.get(member).is_some(),
            (found, _) => found.is_some(),
        },
        tools.as_deref(),
        &cfg.cancelled,
    ) {
        return refused(problem + &unavailable);
    }

    if let Some(state) = &workspace {
        state.lock().unwrap().unread.clear();
    }
    let run_res = koto.compile_and_run(script);

    let mut stdout = captured_stdout
        .lock()
        .expect("stdout mutex poisoned")
        .clone();
    let stderr = captured_stderr
        .lock()
        .expect("stderr mutex poisoned")
        .clone();
    if !stderr.is_empty() {
        if !stdout.is_empty() && !stdout.ends_with('\n') {
            stdout.push('\n');
        }
        stdout.push_str(&stderr);
    }

    let cancelled = cfg.cancelled.load(Ordering::SeqCst);
    let tool_calls = block_calls.load(Ordering::SeqCst);

    let answer = workspace.as_ref().and_then(|state| {
        let mut state = state.lock().unwrap();
        state.done &= run_res.is_ok();
        state.answer.take()
    });

    match run_res {
        Ok(value) => {
            if let Some(answer) = answer {
                let held_back = workspace
                    .as_ref()
                    .is_some_and(|state| state.lock().unwrap().hold_back(&answer));
                if held_back {
                    if !stdout.is_empty() && !stdout.ends_with('\n') {
                        stdout.push('\n');
                    }
                    stdout.push_str(
                        "The finish answer was not sent and your turn goes on: it was a tool's answer that you \
                         had not read. Read it here and go on with the task. When all is done, finish with your \
                         own words.\n",
                    );
                    stdout.push_str(&answer);
                } else {
                    output(answer);
                }
            }
            let return_value = match value {
                KValue::Null => None,
                other => match koto.value_to_string(other) {
                    Ok(s) => Some(truncate_utf8(&s, MAX_READ_BYTES)),
                    Err(e) => Some(format!("<display error: {e}>")),
                },
            };
            EchoOutcome {
                stdout: truncate_utf8(&stdout, MAX_READ_BYTES),
                return_value,
                error: None,
                cancelled,
                tool_calls,
            }
        }
        Err(err) => {
            let mut error = err.to_string();
            if let Some(note) = effects.note() {
                error.push_str(&note);
            }
            if answer.is_some() {
                error.push_str("\nThe finish answer was not sent.");
            }
            EchoOutcome {
                stdout: truncate_utf8(&stdout, MAX_READ_BYTES),
                return_value: None,
                error: Some(error),
                cancelled,
                tool_calls,
            }
        }
    }
}

fn target_args<'a>(args: &[&'a str], text: &'a str) -> Result<(&'a str, Vec<&'a str>), String> {
    match args {
        [mode @ ("create" | "append")] => Ok((*mode, vec![text])),
        ["replace"] => {
            // The existing anchor range excludes its final newline.
            let body = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(text);
            Ok(("replace", vec![body]))
        }
        [mode @ ("insert_before" | "insert_after"), anchor] => Ok((*mode, vec![*anchor, text])),
        _ => Err("target expects path, mode and a unique anchor only for insertions".into()),
    }
}

fn public_label(text: &str) -> Result<String, koto::runtime::Error> {
    let s = text.trim();
    if s.is_empty() || s.chars().count() > 160 || s.chars().any(char::is_control) {
        return Err("expected a short public label (1–160 characters, one line)".into());
    }
    Ok(s.into())
}

fn register_activity(prelude: &KMap, env: &BuiltinEnv, workspace: &Arc<Mutex<Workspace>>) {
    if workspace.lock().unwrap().relay {
        return;
    }
    let state = workspace.clone();
    let progress = env.clone();
    let sent = AtomicBool::new(false);
    prelude.add_fn("progress", move |ctx| {
        progress.check_cancelled()?;
        let [KValue::Str(text)] = ctx.args() else {
            return Err("progress expects one string".into());
        };
        let label = public_label(text.as_str())?;
        if sent.swap(true, Ordering::Relaxed) {
            return Err("only one progress update per script".into());
        }
        (progress.on_tool)(ToolEvent::Progress(label));
        Ok(KValue::Null)
    });
    let env = env.clone();
    let updates = AtomicU64::new(0);
    prelude.add_fn("plan", move |ctx| {
        env.check_cancelled()?;
        let [
            KValue::Number(koto::runtime::KNumber::I64(index)),
            labels @ ..,
        ] = ctx.args()
        else {
            return Err("plan expects step number then optional step labels".into());
        };
        if labels.len() > 12 || *index < 0 {
            return Err("expected 1–12 steps, 0 marks all complete".into());
        }
        let mut state = state.lock().unwrap();
        let steps = if labels.is_empty() {
            state.plan.clone()
        } else {
            labels
                .iter()
                .map(|arg| match arg {
                    KValue::Str(label) => public_label(label.as_str()),
                    _ => Err(koto::runtime::Error::from("step labels must be strings")),
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let current = *index as usize;
        if steps.is_empty() || current > steps.len() {
            return Err("plan step outside current checklist".into());
        }
        if updates.fetch_add(1, Ordering::Relaxed) >= 12 {
            return Err("too many plan updates".into());
        }
        state.plan.clone_from(&steps);
        drop(state);
        (env.on_tool)(ToolEvent::Plan { steps, current });
        Ok(KValue::Null)
    });
}

fn register_call(prelude: &KMap, env: BuiltinEnv, tools: Arc<crate::tools::Tools>) {
    prelude.add_fn("call", move |ctx| {
        env.check_cancelled()?;
        let (path, args) = match ctx.args() {
            [KValue::Str(path)] => (path, json!({})),
            [KValue::Str(path), args @ KValue::Map(_)] => (path, to_json(args, 0)?),
            _ => return Err("call expects a tool path and a map of inputs".into()),
        };
        perform(&env, &tools, path, &format!("call {path}"), args)
    });
}

/// The short form of `call`, as `name.tool {input}`.
fn register_named(
    set: &KMap,
    env: &BuiltinEnv,
    tools: &Arc<crate::tools::Tools>,
    name: &str,
    member: &str,
) {
    let (env, tools) = (env.clone(), tools.clone());
    let title = format!("{name}.{member}");
    let path = format!("tools/mcp/{name}/{member}");
    set.add_fn(member, move |ctx| {
        env.check_cancelled()?;
        let args = match ctx.args() {
            [] => json!({}),
            [args @ KValue::Map(_)] => to_json(args, 0)?,
            _ => return Err(format!("{title} expects a map of inputs").into()),
        };
        perform(&env, &tools, &path, &title, args)
    });
}

fn perform(
    env: &BuiltinEnv,
    tools: &crate::tools::Tools,
    path: &str,
    title: &str,
    args: Value,
) -> koto::runtime::Result<KValue> {
    let text = match act(env, tools, path, title, &args) {
        Ok(text) if text.len() > MAX_READ_BYTES => {
            // Too much for one answer, so all of it stays as a node.
            let jobs = env
                .workspace
                .as_ref()
                .map(|s| s.lock().unwrap().jobs.clone());
            match jobs {
                Some(jobs) => {
                    let name = path.rsplit('/').next().unwrap_or(path);
                    let node = jobs.keep(name, &Ok(text));
                    let kept = jobs.get(&node).map_err(koto::runtime::Error::from)?;
                    crate::context::outline(&node, &kept.text)
                }
                None => truncate_utf8(&text, MAX_READ_BYTES),
            }
        }
        Ok(text) => text,
        Err(error) => return Err(truncate_utf8(&error, MAX_READ_BYTES).into()),
    };
    if let Some(state) = &env.workspace {
        state.lock().unwrap().unread.push(text.clone());
    }
    Ok(KValue::Str(text.into()))
}

/// Make one call, with its activity events and the approval it may need.
fn act(
    env: &BuiltinEnv,
    tools: &crate::tools::Tools,
    path: &str,
    title: &str,
    args: &Value,
) -> Result<String, String> {
    if args.to_string().len() > MAX_READ_BYTES {
        return Err("call inputs exceed 32 KiB".into());
    }
    let action = tools.prepare(path, args, &env.cancelled)?;
    let id = env.next_call_id();
    // Inputs and results can be private, so activity shows only the path.
    (env.on_tool)(ToolEvent::Start {
        id: id.clone(),
        name: "call".into(),
        kind: ToolKind::Other,
        title: title.into(),
        path: None,
        raw_input: json!({"tool":path}),
    });
    let ask = crate::tools::Ask {
        call_id: &id,
        path,
        input: args,
    };
    let result = action.approve(&ask, &env.cancelled).and_then(|()| {
        // Noted first, because a failed or timed out call may still have acted.
        env.effects.push(format!("called {path}"));
        action.run(&id, args, &env.cancelled)
    });
    (env.on_tool)(ToolEvent::Finish {
        id,
        ok: result.is_ok(),
        output: match &result {
            Ok(text) => format!("returned {} bytes", text.len()),
            Err(_) => "failed".into(),
        },
        diff: None,
    });
    result
}

pub(crate) fn to_json(value: &KValue, depth: usize) -> koto::runtime::Result<Value> {
    if depth > 16 {
        return Err("call inputs are nested too deeply".into());
    }
    let list = |items: &[KValue]| {
        items
            .iter()
            .map(|item| to_json(item, depth + 1))
            .collect::<koto::runtime::Result<Vec<_>>>()
            .map(Value::Array)
    };
    Ok(match value {
        KValue::Null => Value::Null,
        KValue::Bool(value) => json!(value),
        KValue::Number(KNumber::I64(value)) => json!(value),
        KValue::Number(KNumber::F64(value)) if value.is_finite() => json!(value),
        KValue::Str(text) => json!(text.as_str()),
        KValue::List(items) => list(&items.data())?,
        KValue::Tuple(items) => list(items.data())?,
        KValue::Map(map) => {
            let mut object = serde_json::Map::new();
            for (key, item) in map.data().iter() {
                let KValue::Str(key) = key.value() else {
                    return Err("call input names must be strings".into());
                };
                object.insert(key.to_string(), to_json(item, depth + 1)?);
            }
            Value::Object(object)
        }
        _ => return Err("call inputs must be plain values".into()),
    })
}

fn register_builtins(prelude: &KMap, env: BuiltinEnv, file: Option<String>) {
    if let Some(workspace) = &env.workspace {
        register_activity(prelude, &env, workspace);
        let mail = {
            let state = workspace.lock().unwrap();
            if state.relay {
                None
            } else {
                state.mail.clone()
            }
        };
        if let Some(mail) = mail {
            for action in ["agents", "whoami", "inbox", "send", "reply"] {
                let env = env.clone();
                let mail = mail.clone();
                prelude.add_fn(action, move |ctx| {
                    env.check_cancelled()?;
                    let num = |n: u64| KValue::Number((n as i64).into());
                    let (title, result) = match (action, ctx.args()) {
                        ("whoami", []) => return Ok(KValue::Str(mail.name().into())),
                        ("agents", []) => {
                            return Ok(KValue::List(KList::from_slice(
                                &mail
                                    .agents()
                                    .into_iter()
                                    .map(|s| KValue::Str(s.into()))
                                    .collect::<Vec<_>>(),
                            )));
                        }
                        ("inbox", []) => {
                            return Ok(KValue::List(KList::from_slice(
                                &mail
                                    .drain()
                                    .into_iter()
                                    .map(|m| {
                                        let map = KMap::new();
                                        map.insert("id", num(m.id));
                                        map.insert("from", KValue::Str(m.from.into()));
                                        map.insert("text", KValue::Str(m.text.into()));
                                        map.insert(
                                            "reply_to",
                                            m.reply_to.map(num).unwrap_or(KValue::Null),
                                        );
                                        KValue::Map(map)
                                    })
                                    .collect::<Vec<_>>(),
                            )));
                        }
                        ("send", [KValue::Str(to), KValue::Str(text)]) => (
                            format!(
                                "send to {}",
                                to.as_str()
                                    .chars()
                                    .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
                                    .take(64)
                                    .collect::<String>()
                            ),
                            mail.send(to.as_str(), text.as_str()),
                        ),
                        (
                            "reply",
                            [
                                KValue::Number(koto::runtime::KNumber::I64(id)),
                                KValue::Str(text),
                            ],
                        ) if *id > 0 => (
                            format!("reply to #{id}"),
                            mail.reply(*id as u64, text.as_str()),
                        ),
                        _ => return Err(format!("invalid arguments to {action}").into()),
                    };
                    if result.is_ok() {
                        env.effects.push(title.clone());
                    }
                    let id = env.next_call_id();
                    (env.on_tool)(ToolEvent::Start {
                        id: id.clone(),
                        name: action.into(),
                        kind: ToolKind::Other,
                        title,
                        path: None,
                        raw_input: json!({}),
                    });
                    (env.on_tool)(ToolEvent::Finish {
                        id,
                        ok: result.is_ok(),
                        output: match &result {
                            Ok(n) => format!("queued #{n}"),
                            Err(e) => e.clone(),
                        },
                        diff: None,
                    });
                    result.map(num).map_err(koto::runtime::Error::from)
                });
            }
        }
        let tools = workspace.lock().unwrap().tools();
        if let Some(tools) = tools.clone() {
            register_call(prelude, env.clone(), tools);
        }
        for action in ["open", "pin", "close", "say", "finish"] {
            let tools = tools.clone();
            let env = env.clone();
            let workspace = workspace.clone();
            prelude.add_fn(action, move |ctx| {
                env.check_cancelled()?;
                let [KValue::Str(arg)] = ctx.args() else {
                    return Err(format!("{action} expects one string").into());
                };
                let arg = arg.as_str();
                match action {
                    "say" | "finish" => {
                        if action == "finish" {
                            let mut state = workspace.lock().unwrap();
                            state.done = true;
                            state.answer = Some(arg.into());
                        } else {
                            (env.output)(arg.into());
                        }
                        Ok(KValue::Null)
                    }
                    "close" => {
                        let mut state = workspace.lock().unwrap();
                        state.view.close(arg);
                        state.fading.close(arg);
                        Ok(KValue::Null)
                    }
                    _ => {
                        let id = env.next_call_id();
                        (env.on_tool)(ToolEvent::Start {
                            id: id.clone(),
                            name: action.into(),
                            kind: ToolKind::Read,
                            title: format!("{action} {arg}"),
                            path: Some(arg.into()),
                            raw_input: json!({"path":arg}),
                        });
                        let jobs = workspace.lock().unwrap().jobs.clone();
                        let loaded = select(&env, tools.as_deref(), &jobs, arg);
                        let selection = loaded.and_then(|found| {
                            let state=workspace.lock().unwrap();
                            if state.limited && (action=="pin" || state.view.pinned.iter().any(|id|id==arg))
                                && !state.fading.pin_fits(arg,found.item.render(arg,action).len()){
                                return Err("Pinned context exceeds 48 KiB. Close a pin or pin a shorter range.".into())
                            }
                            Ok(found)
                        });
                        let note = match &selection {
                            Ok(found) => format!("opened {} bytes", found.item.text.len()),
                            Err(e) => e.clone(),
                        };
                        (env.on_tool)(ToolEvent::Finish {
                            id,
                            ok: selection.is_ok(),
                            output: note,
                            diff: None,
                        });
                        let selection = selection.map_err(koto::runtime::Error::from)?;
                        let text = truncate_utf8(&selection.item.text, MAX_READ_BYTES);
                        workspace.lock().unwrap().show(arg, selection, action == "pin");
                        Ok(KValue::Str(text.into()))
                    }
                }
            });
        }
    }

    // read(path) or read(path, start_line, end_line)
    {
        let env = env.clone();
        prelude.add_fn("read", move |ctx| {
            env.check_cancelled()?;
            let (path_str, range) = match ctx.args() {
                [KValue::Str(p)] => (p.as_str().to_string(), None),
                [KValue::Str(p), KValue::Number(s), KValue::Number(e)] => {
                    let start = i64::from(s).max(1) as usize;
                    let end = i64::from(e).max(start as i64) as usize;
                    (p.as_str().to_string(), Some((start, end)))
                }
                _ => {
                    return Err("read expects (path: String) or (path: String, start_line: Number, end_line: Number)".into());
                }
            };

            let id = env.next_call_id();
            let title = match range {
                Some((s, e)) => format!("read {path_str}:{s}-{e}"),
                None => format!("read {path_str}"),
            };
            (env.on_tool)(ToolEvent::Start {
                id: id.clone(),
                name: "read".to_string(),
                kind: ToolKind::Read,
                title,
                path: Some(path_str.clone()),
                raw_input: json!({ "path": path_str, "range": range }),
            });

            match builtin_read(&env, &path_str, range) {
                Ok(content) => {
                    let preview = format!("read {} bytes", content.len());
                    (env.on_tool)(ToolEvent::Finish {
                        id,
                        ok: true,
                        output: preview,
                        diff: None,
                    });
                    Ok(KValue::Str(content.into()))
                }
                Err(msg) => {
                    (env.on_tool)(ToolEvent::Finish {
                        id,
                        ok: false,
                        output: msg.clone(),
                        diff: None,
                    });
                    Err(msg.into())
                }
            }
        });
    }

    batch::register(prelude, env.clone());
    let mut file = file;
    for action in [
        "target",
        "edit",
        "create",
        "set",
        "append",
        "insert_before",
        "insert_after",
        "replace",
        "find_lines",
    ] {
        let payload = Mutex::new(if action == "target" {
            file.take()
        } else {
            None
        });
        let env = env.clone();
        prelude.add_fn(action, move |ctx| {
            env.check_cancelled()?;
            let [KValue::Str(path), rest @ ..] = ctx.args() else {
                return Err("expected a file path and strings".into());
            };
            let args = rest
                .iter()
                .map(|arg| match arg {
                    KValue::Str(s) => Ok(s.as_str()),
                    _ => Err(koto::runtime::Error::from("expected string arguments")),
                })
                .collect::<koto::runtime::Result<Vec<_>>>()?;
            let path = path.as_str();
            let contents;
            let (action, args) = if action == "target" {
                contents = payload.lock().unwrap().take().ok_or_else(|| {
                    koto::runtime::Error::from(
                        "target requires a single file fence in the same response",
                    )
                })?;
                target_args(&args, &contents).map_err(koto::runtime::Error::from)?
            } else {
                (action, args)
            };
            let id = env.next_call_id();
            let search = action == "find_lines";
            (env.on_tool)(ToolEvent::Start {
                id: id.clone(),
                name: action.to_string(),
                kind: if search {
                    ToolKind::Read
                } else {
                    ToolKind::Edit
                },
                title: format!("{action} {path}"),
                path: Some(path.to_string()),
                raw_input: json!({"path":path}),
            });
            let result = match (action, args.as_slice()) {
                ("find_lines", [needle]) => find_lines(&env, path, needle).map(|s| (s, None)),
                ("create", [text]) => builtin_create(&env, path, text).map(|(s, d)| (s, Some(d))),
                ("create" | "find_lines", _) => Err(format!("{action} expects (path, text)")),
                _ => builtin_edit(&env, path, action, &args).map(|(s, d)| (s, Some(d))),
            };
            match result {
                Ok((summary, diff)) => {
                    (env.on_tool)(ToolEvent::Finish {
                        id,
                        ok: true,
                        output: summary.clone(),
                        diff,
                    });
                    Ok(KValue::Str(summary.into()))
                }
                Err(msg) => {
                    (env.on_tool)(ToolEvent::Finish {
                        id,
                        ok: false,
                        output: msg.clone(),
                        diff: None,
                    });
                    Err(msg.into())
                }
            }
        });
    }

    // run(command)
    {
        let env = env.clone();
        let host = env
            .workspace
            .as_ref()
            .and_then(|s| s.lock().unwrap().tools()?.host());
        prelude.add_fn("run", move |ctx| {
            env.check_cancelled()?;
            let (command, folder) = match ctx.args() {
                [KValue::Str(cmd)] => (cmd.as_str().to_string(), None),
                [KValue::Str(cmd), KValue::Str(dir)] if host.is_some() => {
                    (cmd.as_str().to_string(), Some(dir.as_str().to_string()))
                }
                _ if host.is_some() => {
                    return Err("run expects a command and optionally a folder".into());
                }
                _ => return Err("run expects (command: String)".into()),
            };

            env.effects.push("ran a shell command".into());
            let res = run_command(&env, host.as_deref(), &command, folder.as_deref())
                .map_err(koto::runtime::Error::from)?;
            let map = KMap::new();
            map.insert("ok", KValue::Bool(res.ok));
            map.insert("status", KValue::Number(res.status.into()));
            map.insert("stdout", KValue::Str(res.stdout.into()));
            map.insert("stderr", KValue::Str(res.stderr.into()));
            Ok(KValue::Map(map))
        });
    }

    // ask(prompt) or ask(prompt, system_prompt)
    {
        let env = env.clone();
        prelude.add_fn("ask", move |ctx| {
            env.check_cancelled()?;
            let (prompt, system) = match ctx.args() {
                [KValue::Str(p)] => (p.as_str().to_string(), None),
                [KValue::Str(p), KValue::Str(sys)] => {
                    (p.as_str().to_string(), Some(sys.as_str().to_string()))
                }
                _ => {
                    return Err(
                        "ask expects (prompt: String) or (prompt: String, system: String)".into(),
                    );
                }
            };

            question(&env, &prompt, system.as_deref())
                .map(|text| KValue::Str(text.into()))
                .map_err(koto::runtime::Error::from)
        });
    }

    // budget()
    {
        prelude.add_fn("budget", move |ctx| {
            env.check_cancelled()?;
            if !ctx.args().is_empty() {
                return Err("budget expects no arguments".into());
            }

            let id = env.next_call_id();
            (env.on_tool)(ToolEvent::Start {
                id: id.clone(),
                name: "budget".to_string(),
                kind: ToolKind::Other,
                title: "budget check".to_string(),
                path: None,
                raw_input: json!({}),
            });

            let snap = env.client.budget().snapshot();
            let summary = format!(
                "spent ${:.6} / ${:.2} (remaining ${:.6}, calls={}, in={}, cached={}, out={})",
                snap.spent_usd,
                snap.cap_usd,
                snap.remaining_usd,
                snap.calls,
                snap.input_tokens,
                snap.cached_tokens,
                snap.output_tokens,
            );
            (env.on_tool)(ToolEvent::Finish {
                id,
                ok: snap.ok(),
                output: summary,
                diff: None,
            });

            let map = KMap::new();
            map.insert("spent_usd", KValue::Number(snap.spent_usd.into()));
            map.insert("remaining_usd", KValue::Number(snap.remaining_usd.into()));
            map.insert("cap_usd", KValue::Number(snap.cap_usd.into()));
            map.insert(
                "input_tokens",
                KValue::Number((snap.input_tokens as i64).into()),
            );
            map.insert(
                "cached_tokens",
                KValue::Number((snap.cached_tokens as i64).into()),
            );
            map.insert(
                "output_tokens",
                KValue::Number((snap.output_tokens as i64).into()),
            );
            map.insert("calls", KValue::Number((snap.calls as i64).into()));
            map.insert("ok", KValue::Bool(snap.ok()));
            Ok(KValue::Map(map))
        });
    }
}

impl RunResult {
    fn text(&self) -> String {
        let mut output = format!("exit {}", self.status);
        if !self.stdout.trim().is_empty() {
            output.push('\n');
            output.push_str(self.stdout.trim_end());
        }
        if !self.stderr.trim().is_empty() {
            output.push_str("\nstderr:\n");
            output.push_str(self.stderr.trim_end());
        }
        output
    }
}

fn run_command(
    env: &BuiltinEnv,
    host: Option<&dyn crate::tools::Host>,
    command: &str,
    folder: Option<&str>,
) -> Result<RunResult, String> {
    let id = env.next_call_id();
    (env.on_tool)(ToolEvent::Start {
        id: id.clone(),
        name: "run".to_string(),
        kind: ToolKind::Execute,
        title: format!("run `{command}`"),
        path: None,
        raw_input: json!({ "command": command }),
    });
    let permitted = env.tools.as_ref().map_or(Ok(()), |tools| {
        tools.permit_run(&id, command, &env.cancelled)
    });
    let result = permitted.and_then(|()| match host {
        Some(host) => host.run(&id, command, folder, &env.cancelled),
        None => builtin_run(&env.root, command, &env.cancelled),
    });
    (env.on_tool)(ToolEvent::Finish {
        id,
        ok: result.as_ref().is_ok_and(|r| r.ok),
        output: result.as_ref().map_or_else(Clone::clone, RunResult::text),
        diff: None,
    });
    result
}

/// One question to the model, outside the agent's own context.
fn question(env: &BuiltinEnv, prompt: &str, system: Option<&str>) -> Result<String, String> {
    let id = env.next_call_id();
    let short: String = prompt.chars().take(60).collect();
    (env.on_tool)(ToolEvent::Start {
        id: id.clone(),
        name: "ask".to_string(),
        kind: ToolKind::Think,
        title: format!("ask: {short}"),
        path: None,
        raw_input: json!({ "prompt": prompt, "system": system }),
    });
    let mut messages: Vec<_> = system.map(ChatMessage::system).into_iter().collect();
    messages.push(ChatMessage::user(prompt));
    let result = match env.client.chat(&messages, &env.cancelled, &mut |_| {}) {
        Ok(reply) if reply.truncated => Err("the answer was cut off, ask for a shorter one".into()),
        Ok(reply) => Ok(reply.text),
        Err(ChatError::Cancelled) => Err("cancelled".to_string()),
        Err(error) => Err(error.to_string()),
    };
    (env.on_tool)(ToolEvent::Finish {
        id,
        ok: result.is_ok(),
        output: truncate_utf8(result.as_ref().unwrap_or_else(|e| e), 4096),
        diff: None,
    });
    result
}

pub(crate) fn resolve_existing_in_root(
    canon_root: &Path,
    requested: &str,
) -> Result<PathBuf, String> {
    if requested.trim().is_empty() {
        return Err("path must not be empty".to_string());
    }
    let req_path = Path::new(requested);
    let candidate = if req_path.is_absolute() {
        req_path.to_path_buf()
    } else {
        // Reject explicit parent escapes early for clearer messages.
        for comp in req_path.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(format!("path escapes workspace: {requested}"));
            }
        }
        canon_root.join(req_path)
    };
    let canonical =
        fs::canonicalize(&candidate).map_err(|e| format!("cannot access {requested}: {e}"))?;
    if !canonical.starts_with(canon_root) {
        return Err(format!("path outside workspace: {requested}"));
    }
    Ok(canonical)
}

fn builtin_read(
    env: &BuiltinEnv,
    path_str: &str,
    range: Option<(usize, usize)>,
) -> Result<String, String> {
    let lines_of = |content: &str| match range {
        Some((start, end)) => {
            let lines: Vec<&str> = content.lines().collect();
            let start = start.saturating_sub(1).min(lines.len());
            lines[start..end.min(lines.len())].join("\n")
        }
        None => content.to_string(),
    };
    if let Some(text) = stored(env, path_str) {
        return Ok(truncate_utf8(&lines_of(&text), MAX_READ_BYTES));
    }
    let target = resolve_existing_in_root(&env.root, path_str)?;
    let meta = fs::metadata(&target).map_err(|e| format!("stat failed for {path_str}: {e}"))?;
    if meta.is_dir() {
        let mut entries = Vec::new();
        let read_dir =
            fs::read_dir(&target).map_err(|e| format!("failed to list {path_str}: {e}"))?;
        for entry in read_dir {
            let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                entries.push(format!("{name}/"));
            } else {
                entries.push(name);
            }
        }
        entries.sort();
        return Ok(entries.join("\n"));
    }

    let content =
        fs::read_to_string(&target).map_err(|e| format!("failed to read {path_str}: {e}"))?;

    if let Some(state) = &env.workspace {
        state
            .lock()
            .unwrap()
            .versions
            .insert(target, content.clone());
    }
    Ok(truncate_utf8(&lines_of(&content), MAX_READ_BYTES))
}

fn builtin_create(env: &BuiltinEnv, path: &str, text: &str) -> Result<(String, ToolDiff), String> {
    let requested = Path::new(path);
    let name = requested.file_name().ok_or("missing filename")?;
    let parent = requested.parent().and_then(Path::to_str).unwrap_or("");
    let dir = resolve_existing_in_root(&env.root, if parent.is_empty() { "." } else { parent })?;
    let target = dir.join(name);
    publish(&target, None, text).map_err(|e| format!("cannot create {path}: {e}"))?;
    if let Some(state) = &env.workspace {
        state
            .lock()
            .unwrap()
            .versions
            .insert(target.clone(), text.to_owned());
    }
    Ok((
        format!("created {path}"),
        ToolDiff {
            path: target.to_string_lossy().into_owned(),
            old_text: String::new(),
            new_text: text.to_owned(),
        },
    ))
}

fn find_lines(env: &BuiltinEnv, path: &str, needle: &str) -> Result<String, String> {
    if needle.is_empty() {
        return Err("empty search".into());
    }
    if let Some(text) = stored(env, path) {
        return Ok(matching(&text, needle));
    }
    let target = resolve_existing_in_root(&env.root, path)?;
    if !target.is_file() {
        return Err("expected regular file".into());
    }
    let text = fs::read_to_string(&target).map_err(|e| e.to_string())?;
    let found = matching(&text, needle);
    if let Some(state) = &env.workspace {
        state.lock().unwrap().versions.insert(target, text);
    }
    Ok(found)
}

fn matching(text: &str, needle: &str) -> String {
    let mut result = String::new();
    let mut count = 0;
    for (idx, line) in text.lines().enumerate() {
        if let Some(pos) = line.find(needle) {
            count += 1;
            if count <= 16 {
                let start = line.ceil_char_boundary(pos.saturating_sub(72));
                let stop = line.floor_char_boundary((start + 210).min(line.len()));
                result.push_str(&format!("{}: {}\n", idx + 1, &line[start..stop]));
            }
        }
    }
    format!("{count} matching lines (first 16)\n{result}")
}

/// All of a stored result, when the path names one.
fn stored(env: &BuiltinEnv, path: &str) -> Option<String> {
    let jobs = env.workspace.as_ref()?.lock().unwrap().jobs.clone();
    match jobs.get(path) {
        Ok(job) if job.status != crate::jobs::Status::Running => Some(job.text),
        // The list of results, or what a running job last said.
        _ if !path.contains('#') => jobs.open(path)?.ok(),
        _ => None,
    }
}

fn unique(text: &str, needle: &str) -> Result<std::ops::Range<usize>, String> {
    if needle.is_empty() {
        return Err("edit failed: old_text must not be empty".into());
    }
    let start = text.find(needle).ok_or("edit failed: old_text not found")?;
    if text.rfind(needle) != Some(start) {
        return Err(format!(
            "edit failed: old_text matched {} times; provide unique context",
            text.matches(needle).count().max(2)
        ));
    }
    Ok(start..start + needle.len())
}

fn apply_replacements(
    original: &str,
    mut changes: Vec<(std::ops::Range<usize>, &str)>,
) -> Result<String, String> {
    changes.sort_by_key(|(r, _)| r.start);
    if changes.windows(2).any(|w| w[0].0.end > w[1].0.start) {
        return Err("overlapping edits".into());
    }
    let mut updated = original.to_owned();
    for (range, text) in changes.iter().rev() {
        updated.replace_range(range.clone(), text);
    }
    Ok(updated)
}

fn builtin_edit(
    env: &BuiltinEnv,
    path_str: &str,
    action: &str,
    args: &[&str],
) -> Result<(String, ToolDiff), String> {
    let (path, anchor) = if action == "replace" {
        let (p, a) = path_str
            .split_once('#')
            .ok_or("replace expects path#anchor")?;
        (p, Some(a))
    } else {
        (path_str, None)
    };
    let target = resolve_existing_in_root(&env.root, path)?;
    if !target.is_file() {
        return Err("expected regular file".into());
    }
    let lock = fs::File::open(&target).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|e| format!("file busy: {e}"))?;
    let original =
        fs::read_to_string(&target).map_err(|e| format!("failed to read {path_str}: {e}"))?;

    if let Some(state) = &env.workspace {
        let state = state.lock().unwrap();
        let seen = state
            .versions
            .get(&target)
            .ok_or("open or read the file before editing")?;
        if seen != &original {
            return Err(format!("stale file {path_str}, reopen it before editing"));
        }
    }
    let mut changes = Vec::new();
    match (action, args) {
        ("edit", pairs)
            if !pairs.is_empty() && pairs.len() <= 128 && pairs.len().is_multiple_of(2) =>
        {
            for pair in pairs.as_chunks::<2>().0 {
                changes.push((unique(&original, pair[0])?, pair[1]));
            }
        }
        ("set", [key, value]) => {
            if target.extension().and_then(|ext| ext.to_str()) != Some("md") {
                return Err("set requires a Markdown file".into());
            }
            if !crate::frontmatter::simple(value) {
                return Err("expected a simple unquoted scalar".into());
            }
            changes.push((crate::frontmatter::field_range(&original, key)?, *value));
        }
        ("append", [text]) => changes.push((original.len()..original.len(), *text)),
        ("insert_before" | "insert_after", [needle, text]) => {
            let r = unique(&original, needle)?;
            let pos = if action == "insert_before" {
                r.start
            } else {
                r.end
            };
            changes.push((pos..pos, *text));
        }
        ("replace", [text]) => {
            let range = crate::context::section_range(
                &original,
                anchor.unwrap(),
                target.extension().and_then(|e| e.to_str()),
            )?;
            changes.push((range, *text));
        }
        _ => return Err(format!("invalid arguments for {action}")),
    }
    let count = changes.len();
    let updated = apply_replacements(&original, changes)?;
    let summary = format!(
        "{action} {path_str} ({} changes, {} bytes)",
        count,
        updated.len()
    );
    if updated != original {
        publish(&target, Some(&original), &updated)
            .map_err(|e| format!("failed to write {path_str}: {e}"))?;
    }
    if let Some(state) = &env.workspace {
        state
            .lock()
            .unwrap()
            .versions
            .insert(target.clone(), updated.clone());
    }

    let diff = ToolDiff {
        path: target.to_string_lossy().to_string(),
        old_text: original,
        new_text: updated,
    };
    Ok((summary, diff))
}

// Cooperating writers lock the file. Recheck before atomic publication to
// catch changes by editors that don't take the advisory lock.
fn publish(path: &Path, expected: Option<&str>, content: &str) -> std::io::Result<()> {
    use std::io::{Error, Write};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_file_name(format!(
        ".kodama-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::File::create_new(&temp)?;
    let result = (|| {
        if expected.is_some() {
            file.set_permissions(fs::metadata(path)?.permissions())?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        let Some(expected) = expected else {
            // Publish only complete bytes, refusing to clobber any existing destination.
            fs::hard_link(&temp, path)?;
            let _ = fs::remove_file(&temp);
            return Ok(());
        };
        if fs::read_to_string(path)? != expected {
            return Err(Error::other("stale file"));
        }
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn builtin_run(
    canon_root: &Path,
    command: &str,
    cancelled: &AtomicBool,
) -> Result<RunResult, String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(canon_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;

    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = child_stdout {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = child_stderr {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        if cancelled.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err("cancelled".to_string());
        }
        if start.elapsed() > DEFAULT_RUN_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            return Err(format!(
                "command timed out after {}s",
                DEFAULT_RUN_TIMEOUT.as_secs()
            ));
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting on command: {e}"));
            }
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let stdout = truncate_utf8(
        &String::from_utf8_lossy(&stdout_bytes),
        MAX_CMD_OUTPUT_BYTES,
    );
    let stderr = truncate_utf8(
        &String::from_utf8_lossy(&stderr_bytes),
        MAX_CMD_OUTPUT_BYTES,
    );
    let code = status.code().unwrap_or(-1);

    Ok(RunResult {
        ok: status.success(),
        status: code,
        stdout,
        stderr,
    })
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n...[truncated {} bytes]",
        &s[..end],
        s.len().saturating_sub(end)
    )
}
