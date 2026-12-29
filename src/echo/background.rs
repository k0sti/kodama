//! Echo functions for work that a script does not wait for, helper agents and
//! questions with a fixed answer format.
use super::*;
use crate::{
    agent::{AgentSession, LoopEvent, StopReason},
    jobs::{Helper, Job, Running, Status, Worker},
};

const HELPER_USD: f64 = 0.10;
const HELPER_ROUNDS: i64 = 12;
/// Helpers may have helpers of their own, but not deeper.
const MAX_DEPTH: usize = 2;
const MAX_VIEW: usize = 64 * 1024;
const RECORD: &str = "agents/track-record.md";
const RECORD_HEAD: &str = "# Track record\n\nHow well helper agents did, by kind of task.\n\n| Task kind | Model | Uses | Good enough | Last note |\n|---|---|---|---|---|\n";

/// What an agent may do. A helper never has more than the agent that made it.
#[derive(Clone, PartialEq)]
pub(crate) struct Rights {
    pub write: bool,
    pub run: bool,
    pub spawn: bool,
    pub depth: usize,
    /// Run commands even when Echo is the only way to act and there is no host.
    pub shell: bool,
}

impl Rights {
    /// Whether `run` works. A helper only has it from an agent that does.
    pub fn runs(&self, limited: bool, hosted: bool) -> bool {
        self.run && (!limited || hosted || self.shell || self.depth > 0)
    }
}

impl Default for Rights {
    fn default() -> Self {
        Self {
            write: true,
            run: true,
            spawn: true,
            depth: 0,
            shell: false,
        }
    }
}

pub(crate) const WRITERS: [&str; 10] = [
    "edit",
    "create",
    "set",
    "append",
    "insert_before",
    "insert_after",
    "replace",
    "batch",
    "target",
    "judge",
];

/// The part of the prompt about background work, for what this agent may do.
pub(crate) fn prompt(rights: &Rights, tools: bool) -> String {
    let mut text = String::from(
        "\nSlow work can run in the background and give a node path like 'scratch/0001-name' at once.",
    );
    if tools {
        text.push_str(" h = start 'tools/mcp/SERVER/TOOL', {name: 'value'} starts a call.");
    }
    text.push_str(
        r##" r = wait h gives r.ok, r.status, r.text and r.path. wait [a, b] waits for all, race [a, b] for the first to end. If time runs out status is 'running', so do other work and wait again. status h only looks. cancel h stops it. Results that end later are shown to you by themselves. open 'scratch' lists results. open 'scratch/0001-name#L1-50' or '#/key/0' for JSON opens a part. Never repeat an interrupted action without checking whether it happened.
ask 'question' or ask 'question', 'instructions' asks the model once, without your context. h = start_ask 'question' does it in the background. r = ask_as 'question', {ok: 'bool', notes: 'text', files: ['text']} returns a map with exactly those fields. Field types: text, number, int, bool, or a list or map of them. All of it spends your budget."##,
    );
    if rights.run {
        text.push_str(
            "\nh = start_run 'command' or start_run 'command', 'folder' runs a command in the background.",
        );
    }
    if rights.spawn && rights.depth < MAX_DEPTH {
        text.push_str(
            r##"
h = spawn 'goal', {view: ['src/lib.rs#fn greet'], budget: 0.05, kind: 'review'} starts a helper agent with its own context. Its answer is the result of h. It sees only the goal and view, so say all it needs. It can only read, unless you add can: ['write', 'run', 'spawn'] or a tool path. You can pass on only what you have. budget is dollars or '20%' of what is left. Optional: model, rounds, role. again h, 'next task' continues a helper that kept its context. Give parallel helpers separate files to write. Use helpers for searches and independent parts, not for small steps."##,
        );
        if rights.write {
            text.push_str("\nAfter using a helper's result, judge h, true, 'short note' records whether it was good enough. See agents/track-record.md before you choose a model for a kind of task.");
        }
    }
    text
}

fn helper_note(rights: &Rights, role: &str) -> String {
    let mut can = vec!["read"];
    for (allowed, name) in [
        (rights.write, "write files"),
        (rights.run, "run commands"),
        (rights.spawn, "start helpers"),
    ] {
        if allowed {
            can.push(name);
        }
    }
    let mut text = format!(
        "\nYou are a helper agent. Another agent gave you one task and reads your finish text as the result. You can {}. Functions you may not use are not defined. Finish with the facts, paths and line numbers it needs. Say what you could not do.",
        can.join(", ")
    );
    if !role.is_empty() {
        text.push_str(&format!("\nYour role: {role}"));
    }
    text
}

type Outcome<T> = koto::runtime::Result<T>;

/// The Koto-free part of the environment, which background threads can own.
fn detached(env: &BuiltinEnv, workspace: &Arc<Mutex<Workspace>>) -> BuiltinEnv {
    let relay = workspace.lock().unwrap().relay_events.clone();
    BuiltinEnv {
        on_tool: Arc::new(move |event| relay.lock().unwrap().send(event)),
        effects: Effects::default(),
        // A thread that kept the workspace would keep the whole session alive.
        workspace: None,
        output: Arc::new(|_| {}),
        ..env.clone()
    }
}

pub(super) fn register(
    prelude: &KMap,
    env: &BuiltinEnv,
    workspace: &Arc<Mutex<Workspace>>,
    until: Instant,
) {
    let (jobs, rights, tools) = {
        let state = workspace.lock().unwrap();
        if state.relay {
            return;
        }
        (state.jobs.clone(), state.rights.clone(), state.tools())
    };

    for action in ["start", "start_run", "start_ask"] {
        if action == "start" && tools.is_none() {
            continue;
        }
        let (env, workspace, jobs, tools) =
            (env.clone(), workspace.clone(), jobs.clone(), tools.clone());
        prelude.add_fn(action, move |ctx| {
            env.check_cancelled()?;
            let quiet = detached(&env, &workspace);
            let started = match (action, ctx.args()) {
                ("start", [KValue::Str(path)]) => {
                    start_call(quiet, &jobs, tools.clone().unwrap(), path, json!({}))
                }
                ("start", [KValue::Str(path), input @ KValue::Map(_)]) => {
                    let input = to_json(input, 0)?;
                    start_call(quiet, &jobs, tools.clone().unwrap(), path, input)
                }
                ("start_run", [KValue::Str(command), folder @ ..]) => {
                    let host = tools.as_ref().and_then(|t| t.host());
                    let folder = match folder {
                        [] => None,
                        [KValue::Str(folder)] if host.is_some() => Some(folder.to_string()),
                        _ => return Err("start_run expects a command and maybe a folder".into()),
                    };
                    let command = command.to_string();
                    jobs.start(&format!("run {command}"), None, move |running| {
                        let env = quiet.stopped_by(&running);
                        let result =
                            run_command(&env, host.as_deref(), &command, folder.as_deref())?;
                        let text = result.text();
                        if result.ok { Ok(text) } else { Err(text) }
                    })
                }
                ("start_ask", [KValue::Str(prompt), system @ ..]) => {
                    let system = match system {
                        [] => None,
                        [KValue::Str(system)] => Some(system.to_string()),
                        _ => return Err("start_ask expects one or two strings".into()),
                    };
                    let prompt = prompt.to_string();
                    jobs.start(&format!("ask {prompt}"), None, move |running| {
                        question(&quiet.stopped_by(&running), &prompt, system.as_deref())
                    })
                }
                _ => return Err(format!("invalid arguments to {action}").into()),
            };
            let path = started.map_err(koto::runtime::Error::from)?;
            jobs.begin(&path);
            env.block_calls.fetch_add(1, Ordering::SeqCst);
            env.effects.push(format!("started {path}"));
            Ok(KValue::Str(path.into()))
        });
    }

    for any in [false, true] {
        let (env, jobs) = (env.clone(), jobs.clone());
        prelude.add_fn(if any { "race" } else { "wait" }, move |ctx| {
            env.check_cancelled()?;
            env.block_calls.fetch_add(1, Ordering::SeqCst);
            let wait = |paths: &[String]| {
                jobs.wait(paths, any, until, &env.cancelled)
                    .map_err(koto::runtime::Error::from)
            };
            match ctx.args() {
                [KValue::Str(path)] => Ok(result(&wait(&[path.to_string()])?[0])),
                [KValue::List(list)] => many(wait(&handles(&list.data())?)?, any),
                [KValue::Tuple(list)] => many(wait(&handles(list.data())?)?, any),
                _ => Err("expected a job or a list of jobs".into()),
            }
        });
    }

    for action in ["status", "cancel"] {
        let (env, jobs) = (env.clone(), jobs.clone());
        prelude.add_fn(action, move |ctx| {
            env.check_cancelled()?;
            let [KValue::Str(path)] = ctx.args() else {
                return Err(format!("{action} expects a job").into());
            };
            if action == "cancel" {
                jobs.cancel(path).map_err(koto::runtime::Error::from)?;
                return Ok(KValue::Null);
            }
            let job = jobs.get(path).map_err(koto::runtime::Error::from)?;
            Ok(KValue::Str(job.status.as_str().into()))
        });
    }

    {
        let env = env.clone();
        prelude.add_fn("ask_as", move |ctx| {
            env.check_cancelled()?;
            let [KValue::Str(prompt), shape @ KValue::Map(_)] = ctx.args() else {
                return Err("ask_as expects a question and a map of field types".into());
            };
            let shape = to_json(shape, 0)?;
            valid_shape(&shape).map_err(koto::runtime::Error::from)?;
            typed(&env, prompt, &shape)
                .map(|value| from_json(&value))
                .map_err(koto::runtime::Error::from)
        });
    }

    if !rights.spawn || rights.depth >= MAX_DEPTH {
        return;
    }
    {
        let (env, workspace) = (env.clone(), workspace.clone());
        prelude.add_fn("spawn", move |ctx| {
            env.check_cancelled()?;
            let (goal, options) = match ctx.args() {
                [KValue::Str(goal)] => (goal, json!({})),
                [KValue::Str(goal), options @ KValue::Map(_)] => (goal, to_json(options, 0)?),
                _ => return Err("spawn expects a goal and a map of options".into()),
            };
            let path =
                spawn(&env, &workspace, goal, &options).map_err(koto::runtime::Error::from)?;
            env.block_calls.fetch_add(1, Ordering::SeqCst);
            env.effects.push(format!("started {path}"));
            Ok(KValue::Str(path.into()))
        });
    }
    {
        let (env, jobs, workspace) = (env.clone(), jobs.clone(), workspace.clone());
        prelude.add_fn("again", move |ctx| {
            env.check_cancelled()?;
            let [KValue::Str(path), KValue::Str(task)] = ctx.args() else {
                return Err("again expects a helper and its next task".into());
            };
            let quiet = detached(&env, &workspace);
            let task = task.to_string();
            jobs.resume(path, move |helper, running| {
                work(&helper, &task, &running, quiet.on_tool)
            })
            .map_err(koto::runtime::Error::from)?;
            env.block_calls.fetch_add(1, Ordering::SeqCst);
            Ok(KValue::Str(path.clone()))
        });
    }
    let env = env.clone();
    prelude.add_fn("judge", move |ctx| {
        env.check_cancelled()?;
        let (path, good, note) = match ctx.args() {
            [KValue::Str(path), KValue::Bool(good)] => (path, *good, ""),
            [KValue::Str(path), KValue::Bool(good), KValue::Str(note)] => {
                (path, *good, note.as_str())
            }
            _ => return Err("judge expects a helper, true or false, and a note".into()),
        };
        let worker = jobs.judge(path).map_err(koto::runtime::Error::from)?;
        record(&env.root, &worker, good, note).map_err(koto::runtime::Error::from)?;
        env.effects.push(format!("changed {RECORD}"));
        Ok(KValue::Null)
    });
}

impl BuiltinEnv {
    fn stopped_by(mut self, running: &Running) -> Self {
        self.cancelled = running.cancelled.clone();
        let (events, begun) = (self.on_tool.clone(), running.begun.clone());
        self.on_tool = Arc::new(move |event| {
            events(event);
            begun.store(true, Ordering::SeqCst);
        });
        self
    }
}

fn start_call(
    env: BuiltinEnv,
    jobs: &crate::jobs::Jobs,
    tools: Arc<crate::tools::Tools>,
    path: &str,
    input: Value,
) -> Result<String, String> {
    // Wrong names and inputs should fail here, not later in the background.
    tools.prepare(path, &input, &env.cancelled)?;
    let path = path.to_string();
    let name = path.rsplit('/').next().unwrap_or(&path).to_string();
    jobs.start(&name, None, move |running| {
        act(
            &env.stopped_by(&running),
            &tools,
            &path,
            &format!("call {path}"),
            &input,
        )
    })
}

fn spawn(
    env: &BuiltinEnv,
    workspace: &Arc<Mutex<Workspace>>,
    goal: &str,
    options: &Value,
) -> Result<String, String> {
    const KNOWN: [&str; 7] = ["view", "budget", "can", "model", "rounds", "role", "kind"];
    let options = options.as_object().ok_or("expected a map of options")?;
    if let Some(name) = options.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(format!(
            "spawn has no option '{name}', it takes {}",
            KNOWN.join(", ")
        ));
    }
    if goal.trim().is_empty() {
        return Err("the goal is empty".into());
    }
    let text = |name: &str| match options.get(name) {
        None => Ok(""),
        Some(Value::String(text)) => Ok(text.as_str()),
        Some(_) => Err(format!("{name} must be a string")),
    };
    let list = |name: &str| match options.get(name) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("{name} must be a list of strings")),
        Some(_) => Err(format!("{name} must be a list of strings")),
    };
    let (rights, tools, jobs, limited) = {
        let state = workspace.lock().unwrap();
        (
            state.rights.clone(),
            state.tools(),
            state.jobs.clone(),
            state.limited,
        )
    };
    let runs = rights.runs(limited, tools.as_ref().is_some_and(|t| t.host().is_some()));

    let mut given = Rights {
        write: false,
        run: false,
        spawn: false,
        depth: rights.depth + 1,
        shell: false,
    };
    let mut paths = Vec::new();
    for right in list("can")? {
        let (own, slot) = match right.as_str() {
            "read" => continue,
            "write" => (rights.write, &mut given.write),
            "run" => (runs, &mut given.run),
            "spawn" => (given.depth < MAX_DEPTH, &mut given.spawn),
            _ => {
                paths.push(right);
                continue;
            }
        };
        if !own {
            return Err(format!("you have no '{right}' to pass on"));
        }
        *slot = true;
    }
    let mounted = match &tools {
        Some(tools) => Some(tools.narrow(&paths, given.run)?),
        None if paths.is_empty() => None,
        None => return Err(format!("you have no '{}' to pass on", paths[0])),
    };

    let left = env.client.budget().available();
    let cap = match options.get("budget") {
        None => HELPER_USD.min(left),
        Some(Value::String(share)) => share
            .strip_suffix('%')
            .and_then(|n| n.trim().parse::<f64>().ok())
            .filter(|n| *n > 0.0 && *n <= 100.0)
            .map(|n| left * n / 100.0)
            .ok_or("budget must be dollars or a share like '20%'")?,
        Some(amount) => amount
            .as_f64()
            .filter(|n| *n > 0.0)
            .ok_or("budget must be dollars or a share like '20%'")?,
    };
    let model = Some(text("model")?).filter(|m| !m.is_empty());
    let client = env.client.child(env.client.budget().child(cap), model)?;
    let rounds = match options.get("rounds") {
        None => HELPER_ROUNDS,
        Some(n) => n
            .as_i64()
            .filter(|n| (1..=32).contains(n))
            .ok_or("rounds must be 1 to 32")?,
    };

    let role = text("role")?;
    let worker = Worker {
        kind: match text("kind")? {
            "" if role.is_empty() => "general",
            "" => role,
            kind => kind,
        }
        .into(),
        model: client.model().into(),
    };
    let mut session = AgentSession::helper(
        env.root.clone(),
        client,
        mounted.map(Arc::new),
        given.clone(),
        helper_note(&given, role),
        env.call_counter.clone(),
    )
    .with_max_rounds(rounds as usize);
    let mut size = 0;
    for path in list("view")? {
        let selection = select(env, tools.as_deref(), &jobs, &path)?;
        size += selection.item.text.len();
        if size > MAX_VIEW {
            return Err("the view is over 64 KiB, choose smaller parts".into());
        }
        session.show(&path, selection);
    }

    let on_tool = detached(env, workspace).on_tool;
    let helper: Helper = Arc::new(Mutex::new(session));
    let task = goal.to_string();
    let agent = helper.clone();
    jobs.start(goal, Some((worker, helper)), move |running| {
        work(&agent, &task, &running, on_tool)
    })
}

/// One task for a helper. The agent's final answer is the result.
fn work(
    helper: &Helper,
    task: &str,
    running: &Running,
    on_tool: ToolSink,
) -> Result<String, String> {
    let said = Arc::new(Mutex::new(String::new()));
    let (heard, note) = (said.clone(), running.note.clone());
    let mut session = helper.lock().unwrap();
    let before = session.spent();
    let stop = session.run_turn(
        task,
        running.cancelled.clone(),
        Arc::new(move |event| match event {
            LoopEvent::TextChunk(text) => {
                heard.lock().unwrap().push_str(&text);
                *note.lock().unwrap() = truncate_utf8(&text, 1024);
            }
            LoopEvent::Tool(ToolEvent::Progress(text)) => *note.lock().unwrap() = text,
            LoopEvent::Tool(mut event) => {
                if let ToolEvent::Start { title, .. } = &mut event {
                    title.insert_str(0, "helper: ");
                }
                on_tool(event);
            }
            _ => {}
        }),
    );
    let text = said.lock().unwrap().clone();
    let cost = format!("[Helper spent ${:.6}]", session.spent() - before);
    match stop {
        Ok(StopReason::EndTurn) => Ok(format!("{text}\n{cost}")),
        Ok(stop) => Err(format!(
            "{text}\n[Stopped early: {}] {cost}",
            stop.as_acp_str()
        )),
        Err(error) => Err(format!("{text}\n[Failed: {error}] {cost}")),
    }
}

fn handles(items: &[KValue]) -> Outcome<Vec<String>> {
    if items.is_empty() {
        return Err("expected at least one job".into());
    }
    items
        .iter()
        .map(|item| match item {
            KValue::Str(path) => Ok(path.to_string()),
            _ => Err("expected a list of jobs".into()),
        })
        .collect()
}

fn many(jobs: Vec<Job>, any: bool) -> Outcome<KValue> {
    if any {
        let ended = jobs.iter().find(|job| job.status != Status::Running);
        return Ok(result(ended.unwrap_or(&jobs[0])));
    }
    let results: Vec<_> = jobs.iter().map(result).collect();
    Ok(KValue::List(KList::from_slice(&results)))
}

fn result(job: &Job) -> KValue {
    let running = job.status == Status::Running;
    let mut text = if running {
        job.note()
    } else {
        job.text.clone()
    };
    if text.len() > MAX_READ_BYTES {
        text = crate::context::outline(&job.path, &text);
    }
    let map = KMap::new();
    map.insert("path", KValue::Str(job.path.as_str().into()));
    map.insert("status", KValue::Str(job.status.as_str().into()));
    map.insert("ok", KValue::Bool(job.status == Status::Done));
    map.insert("text", KValue::Str(text.into()));
    KValue::Map(map)
}

const TYPES: [&str; 5] = ["text", "string", "number", "int", "bool"];

fn valid_shape(shape: &Value) -> Result<(), String> {
    match shape {
        Value::String(name) if TYPES.contains(&name.as_str()) => Ok(()),
        Value::Array(items) if items.len() == 1 => valid_shape(&items[0]),
        Value::Object(fields) if !fields.is_empty() => fields.values().try_for_each(valid_shape),
        other => Err(format!(
            "unknown field type {other}, use {}, a list of one type or a map",
            TYPES.join(", ")
        )),
    }
}

/// Why a value does not have the asked form.
fn mismatch(value: &Value, shape: &Value, at: &str) -> Option<String> {
    let right = match shape {
        Value::String(name) => match name.as_str() {
            "text" | "string" => value.is_string(),
            "number" => value.is_number(),
            "int" => value.is_i64(),
            _ => value.is_boolean(),
        },
        Value::Array(item) => {
            let Some(values) = value.as_array() else {
                return Some(format!("{at} must be a list"));
            };
            return values
                .iter()
                .find_map(|value| mismatch(value, &item[0], at));
        }
        Value::Object(fields) => {
            let Some(values) = value.as_object() else {
                return Some(format!("{at} must be an object"));
            };
            if let Some(extra) = values.keys().find(|key| !fields.contains_key(*key)) {
                return Some(format!("{at} has an extra field '{extra}'"));
            }
            return fields.iter().find_map(|(key, shape)| {
                mismatch(
                    values.get(key).unwrap_or(&Value::Null),
                    shape,
                    &format!("{at}.{key}"),
                )
            });
        }
        _ => false,
    };
    (!right).then(|| format!("{at} must be {shape}"))
}

fn typed(env: &BuiltinEnv, prompt: &str, shape: &Value) -> Result<Value, String> {
    let system = format!(
        "Answer with one JSON object and nothing else. It has exactly the fields shown here, each with a value of the named type (a list means any number of such items): {shape}"
    );
    let mut request = prompt.to_string();
    let mut problem = String::new();
    for _ in 0..2 {
        let answer = question(env, &request, Some(&system))?;
        let parsed = match (answer.find('{'), answer.rfind('}')) {
            (Some(start), Some(end)) if start < end => {
                serde_json::from_str::<Value>(&answer[start..=end]).map_err(|e| e.to_string())
            }
            _ => Err("no JSON object".into()),
        };
        match parsed {
            Ok(value) => match mismatch(&value, shape, "answer") {
                None => return Ok(value),
                Some(why) => problem = why,
            },
            Err(why) => problem = why,
        }
        request = format!("{prompt}\n\nYour last answer could not be used: {problem}");
    }
    Err(format!("no usable answer after two tries: {problem}"))
}

pub(crate) fn from_json(value: &Value) -> KValue {
    match value {
        Value::Null => KValue::Null,
        Value::Bool(value) => KValue::Bool(*value),
        Value::Number(n) => match n.as_i64() {
            Some(n) => KValue::Number(n.into()),
            None => KValue::Number(n.as_f64().unwrap_or(f64::NAN).into()),
        },
        Value::String(text) => KValue::Str(text.as_str().into()),
        Value::Array(items) => KValue::List(KList::from_slice(
            &items.iter().map(from_json).collect::<Vec<_>>(),
        )),
        Value::Object(fields) => {
            let map = KMap::new();
            for (key, value) in fields {
                map.insert(key.as_str(), from_json(value));
            }
            KValue::Map(map)
        }
    }
}

/// Add one judgement to the shared table.
fn record(root: &Path, worker: &Worker, good: bool, note: &str) -> Result<(), String> {
    let cell = |text: &str, width: usize| -> String {
        let text = text.replace('|', "/");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        text.chars().take(width).collect()
    };
    let (kind, model) = (cell(&worker.kind, 60), cell(&worker.model, 80));
    let path = root.join(RECORD);
    let fault = |e: std::io::Error| format!("could not update {RECORD}: {e}");
    fs::create_dir_all(root.join("agents")).map_err(fault)?;
    let path = match resolve_existing_in_root(root, RECORD) {
        Ok(path) => path,
        Err(_) if path.is_symlink() => return Err(format!("{RECORD} is not a file")),
        Err(_) => {
            // Someone else may create it at the same moment, which is fine.
            let _ = resolve_existing_in_root(root, "agents")?;
            let _ = publish(&path, None, RECORD_HEAD);
            path
        }
    };
    let lock = fs::File::open(&path).map_err(fault)?;
    lock.lock().map_err(fault)?;
    let old = fs::read_to_string(&path).map_err(fault)?;
    let mut lines: Vec<String> = old.lines().map(String::from).collect();
    let row = |line: &str| -> Option<(u64, u64)> {
        let cells: Vec<_> = line.split('|').map(str::trim).collect();
        (cells.len() >= 6 && cells[1] == kind && cells[2] == model)
            .then(|| Some((cells[3].parse().ok()?, cells[4].parse().ok()?)))?
    };
    let found = lines.iter().position(|line| row(line).is_some());
    let (uses, right) = found.and_then(|at| row(&lines[at])).unwrap_or((0, 0));
    let line = format!(
        "| {kind} | {model} | {} | {} | {} |",
        uses + 1,
        right + u64::from(good),
        cell(note, 160)
    );
    match found {
        Some(at) => lines[at] = line,
        None => lines.push(line),
    }
    publish(&path, Some(&old), &(lines.join("\n") + "\n")).map_err(fault)
}
