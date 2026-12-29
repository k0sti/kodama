//! Background work, helper agents and typed questions, with a scripted model.
use kodama::agent::{AgentSession, LoopEvent, StopReason};
use kodama::budget::{Budget, Usage};
use kodama::echo::ToolEvent;
use kodama::jobs::Status;
use kodama::mcp::Tool;
use kodama::together::{ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse};
use kodama::tools::{Host, RunResult, Tools};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type Answer = dyn Fn(&[ChatMessage], &AtomicBool) -> String + Send + Sync;

/// Answers from the messages it gets, so helpers can run in any order.
#[derive(Clone)]
struct Model {
    budget: Budget,
    name: String,
    answer: Arc<Answer>,
    cost: u64,
}

impl ChatClient for Model {
    fn chat(
        &self,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        _: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.budget.check_available().map_err(ChatError::Budget)?;
        let text = (self.answer)(messages, cancelled);
        if cancelled.load(Ordering::SeqCst) {
            return Err(ChatError::Cancelled);
        }
        let usage = Usage {
            completion_tokens: self.cost,
            ..Usage::default()
        };
        let record = self.budget.record(&self.name, usage);
        Ok(ChatResponse {
            cache_reported: true,
            truncated: false,
            text,
            reasoning: String::new(),
            usage,
            cost_usd: record.call_cost_usd,
            budget: record.snapshot,
        })
    }
    fn model(&self) -> &str {
        &self.name
    }
    fn context_window(&self) -> u64 {
        1_048_576
    }
    fn budget(&self) -> &Budget {
        &self.budget
    }
    fn child(&self, budget: Budget, model: Option<&str>) -> Result<Arc<dyn ChatClient>, String> {
        Ok(Arc::new(Self {
            budget,
            name: model.unwrap_or(&self.name).into(),
            ..self.clone()
        }))
    }
}

/// `page` returns many lines, `slow` waits until it is cancelled.
#[derive(Default)]
struct Computer {
    calls: Mutex<Vec<String>>,
    stopped: AtomicUsize,
}

impl Host for Computer {
    fn instructions(&self) -> Option<&str> {
        Some("You are Kodama on this computer.")
    }
    fn servers(&self) -> Vec<(String, String)> {
        vec![("web".into(), "Pages".into())]
    }
    fn tools(&self, _: &str, _: &AtomicBool) -> Result<Vec<Tool>, String> {
        let tool = |name: &str| Tool {
            name: name.into(),
            description: name.into(),
            schema: json!({"type":"object","properties":{"n":{"type":"integer"}}}),
            read_only: true,
        };
        Ok(vec![tool("page"), tool("slow"), tool("post")])
    }
    fn call(
        &self,
        _: &str,
        _: &str,
        tool: &str,
        input: &Value,
        cancelled: &AtomicBool,
    ) -> Result<String, String> {
        self.calls.lock().unwrap().push(format!("{tool} {input}"));
        if tool == "slow" {
            let start = Instant::now();
            while !cancelled.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(2));
            }
            self.stopped.fetch_add(1, Ordering::SeqCst);
            return Err("cancelled".into());
        }
        thread::sleep(Duration::from_millis(30));
        let rows: Vec<_> = (0..input["n"].as_u64().unwrap_or(1))
            .map(|n| json!({"row":n,"text":"some text"}))
            .collect();
        Ok(json!({"rows":rows,"title":"All rows"}).to_string())
    }
    fn run(
        &self,
        _: &str,
        command: &str,
        _: Option<&str>,
        _: &AtomicBool,
    ) -> Result<RunResult, String> {
        self.calls.lock().unwrap().push(format!("run {command}"));
        Ok(RunResult {
            ok: true,
            status: 0,
            stdout: format!("ran {command}"),
            stderr: String::new(),
        })
    }
}

struct Setup {
    root: PathBuf,
    computer: Arc<Computer>,
    budget: Budget,
    events: Arc<Mutex<Vec<ToolEvent>>>,
    seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    session: AgentSession,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn is_helper(messages: &[ChatMessage]) -> bool {
    messages[0].content.contains("You are a helper agent")
}

fn echo(script: &str) -> String {
    format!("```echo\n{script}\n```")
}

/// The main agent runs `scripts` in order, `other` answers everything else.
fn setup(
    scripts: &[&str],
    cost: u64,
    other: impl Fn(&[ChatMessage], &AtomicBool) -> String + Send + Sync + 'static,
) -> Setup {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "kodama-background-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.md"), "# One\nfirst\n# Two\nsecond\n").unwrap();
    let budget = Budget::with_logging(1.0, false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let scripts: Vec<String> = scripts.iter().map(|s| s.to_string()).collect();
    let (log, next) = (seen.clone(), AtomicUsize::new(0));
    let model = Model {
        budget: budget.clone(),
        name: "test-model".into(),
        cost,
        answer: Arc::new(move |messages, cancelled| {
            log.lock().unwrap().push(messages.to_vec());
            if is_helper(messages) || !messages[0].content.contains("You are Kodama") {
                return other(messages, cancelled);
            }
            let at = next.fetch_add(1, Ordering::SeqCst);
            echo(scripts.get(at).map_or("finish 'done'", String::as_str))
        }),
    };
    let computer = Arc::new(Computer::default());
    let session = AgentSession::new(root.clone(), Arc::new(model))
        .with_tools(Arc::new(Tools::default().with_host(computer.clone())))
        .echo_only();
    Setup {
        root,
        computer,
        budget,
        events: Arc::default(),
        seen,
        session,
    }
}

impl Setup {
    fn turn(&mut self, cancel_after: Option<Duration>) -> StopReason {
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Some(delay) = cancel_after {
            let cancelled = cancelled.clone();
            thread::spawn(move || {
                thread::sleep(delay);
                cancelled.store(true, Ordering::SeqCst);
            });
        }
        let events = self.events.clone();
        self.session
            .run_turn(
                "go",
                cancelled,
                Arc::new(move |event| {
                    if let LoopEvent::Tool(event) = event {
                        events.lock().unwrap().push(event);
                    }
                }),
            )
            .unwrap()
    }

    /// Everything the main agent has been told.
    fn told(&self) -> String {
        let messages = self.session.messages();
        messages[1..]
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn settle(&self) {
        let start = Instant::now();
        while self
            .session
            .jobs()
            .list()
            .iter()
            .any(|j| j.status == Status::Running)
        {
            assert!(start.elapsed() < Duration::from_secs(5), "still running");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn silent(_: &[ChatMessage], _: &AtomicBool) -> String {
    echo("finish 'nothing'")
}

#[test]
fn a_started_call_does_not_block_and_can_be_awaited() {
    let mut s = setup(
        &[
            "h = start 'tools/mcp/web/page', {n: 1}\nprint status h\nr = wait h\nprint '{r.status} {r.ok} {r.path}'\nprint r.text",
            "a = start 'tools/mcp/web/slow'\nb = start_run 'make'\nr = race [a, b]\nprint r.text\ncancel a\nrs = wait [a, b]\nprint rs[0].status",
        ],
        0,
        silent,
    );
    assert_eq!(s.turn(None), StopReason::EndTurn);
    let told = s.told();
    assert!(
        told.contains("running\ndone true scratch/0001-page"),
        "{told}"
    );
    assert!(told.contains("All rows"));
    assert!(told.contains("ran make\ncancelled"), "{told}");
    // What the agent waited for or stopped itself is not announced again.
    assert!(!told.contains("[Background results"));
}

#[test]
fn work_started_just_before_finish_begins_in_the_turn() {
    for _ in 0..20 {
        let mut s = setup(&["start_run 'make'\nfinish 'started'"], 0, silent);
        s.turn(None);
        let events = s.events.lock().unwrap();
        let begun =
            |e: &ToolEvent| matches!(e, ToolEvent::Start { title, .. } if title.contains("make"));
        assert!(events.iter().any(begun));
    }
}

#[test]
fn a_later_result_is_announced_once_and_opens_in_parts() {
    let mut s = setup(
        &[
            "start 'tools/mcp/web/page', {n: 3000}",
            "finish 'started'",
            "open 'scratch/0001-page'\nopen 'scratch/0001-page#/rows/2999/row'",
            "print find_lines 'scratch/0001-page', '1234'\nprint read 'scratch/0001-page', 1, 2\nopen 'scratch'",
        ],
        0,
        silent,
    );
    s.turn(None);
    s.settle();
    s.turn(None);
    let told = s.told();
    assert_eq!(told.matches("[Background results").count(), 1, "{told}");
    assert!(told.contains("JSON parts: #/rows #/title"));
    assert!(told.contains("tokens)\n2999\n"), "{told}");
    assert!(told.contains("\"row\": 1234"));
    assert!(told.contains("scratch/0001-page  page (done, "));
    assert!(told.len() < 60_000, "{}", told.len());
}

#[test]
fn a_new_turn_hears_what_is_still_running() {
    let mut s = setup(
        &[
            "start 'tools/mcp/web/slow'\nfinish 'started'",
            "print read 'scratch'\ncancel 'scratch/0001-slow'",
        ],
        0,
        silent,
    );
    s.turn(None);
    s.turn(None);
    let told = s.told();
    assert!(
        told.contains("[Still running from before: scratch/0001-slow."),
        "{told}"
    );
    assert!(told.contains("scratch/0001-slow  slow (running"), "{told}");
}

#[test]
fn a_large_answer_is_kept_whole() {
    let mut s = setup(
        &[
            "r = call 'tools/mcp/web/page', {n: 3000}\nprint r",
            "open 'scratch/0001-page#/rows/2999'",
        ],
        0,
        silent,
    );
    s.turn(None);
    assert!(s.told().contains("Open 'scratch/0001-page#L1-200'"));
    assert!(s.told().contains("\"row\": 2999"));
}

#[test]
fn cancelling_the_turn_stops_background_work() {
    let mut s = setup(
        &["h = start 'tools/mcp/web/slow'\nwait h", "finish 'ok'"],
        0,
        silent,
    );
    assert_eq!(
        s.turn(Some(Duration::from_millis(80))),
        StopReason::Cancelled
    );
    s.settle();
    assert_eq!(s.computer.stopped.load(Ordering::SeqCst), 1);
    assert_eq!(s.session.jobs().list()[0].status, Status::Cancelled);
    s.turn(None);
    assert!(s.told().contains("(slow) cancelled"));
}

#[test]
fn closing_a_session_stops_its_work() {
    let mut s = setup(&["start 'tools/mcp/web/slow'"], 0, silent);
    s.turn(None);
    let computer = s.computer.clone();
    drop(s);
    let start = Instant::now();
    while computer.stopped.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stored_results_survive_and_interrupted_work_is_never_repeated() {
    let mut s = setup(
        &["start 'tools/mcp/web/slow'\nh = start_run 'make'\nwait h"],
        0,
        silent,
    );
    let dir = s.root.join("private");
    let empty = AgentSession::new(s.root.clone(), Arc::new(model_with(silent)));
    let old = std::mem::replace(&mut s.session, empty);
    s.session = old.with_scratch(&dir).unwrap();
    s.turn(None);
    // A second process that finds the same folder.
    let copy = s.root.join("copy");
    std::fs::create_dir(&copy).unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
    let mut again = setup(&["open 'scratch/0002-run-make'"], 0, silent);
    let empty = AgentSession::new(s.root.clone(), Arc::new(model_with(silent)));
    let old = std::mem::replace(&mut again.session, empty);
    again.session = old.with_scratch(&copy).unwrap();
    again.turn(None);
    let told = again.told();
    assert!(told.contains("(slow) interrupted"), "{told}");
    assert!(told.contains("It may have acted"));
    assert!(told.contains("ran make"));
    assert!(again.computer.calls.lock().unwrap().is_empty());
}

fn model_with(
    answer: impl Fn(&[ChatMessage], &AtomicBool) -> String + Send + Sync + 'static,
) -> Model {
    Model {
        budget: Budget::with_logging(1.0, false),
        name: "test-model".into(),
        answer: Arc::new(answer),
        cost: 0,
    }
}

#[test]
fn a_helper_sees_only_its_goal_and_view_and_can_only_read() {
    let mut s = setup(
        &[
            "print 'private thought'",
            "h = spawn 'Report the second part', {view: ['notes.md#Two']}\nr = wait h\nprint r.text",
        ],
        0,
        |messages, _| {
            let all = messages[1..]
                .iter()
                .map(|m| &*m.content)
                .collect::<String>();
            assert!(!all.contains("private thought") && !all.contains("first"));
            assert!(messages[0].content.contains("You can read."));
            assert!(!messages[0].content.contains("on this computer"));
            for name in ["start_run", "h = spawn", "judge"] {
                assert!(!messages[0].content.contains(name), "{name}");
            }
            match messages.len() {
                2 => {
                    assert!(all.contains("# Two\nsecond") && all.contains("Report the second"));
                    echo("create 'made.txt', 'x'")
                }
                4 => {
                    assert!(all.contains("'create' is not defined"));
                    echo("run 'touch made.txt'")
                }
                6 => {
                    assert!(all.contains("'run' is not defined"), "{all}");
                    echo("call 'tools/mcp/web/page'")
                }
                8 => {
                    assert!(all.contains("no tool 'tools/mcp/web/page'"), "{all}");
                    echo("p = 'read'\nprint read 'notes.md'\nfinish 'it says second'")
                }
                n => panic!("{n} messages"),
            }
        },
    );
    s.turn(None);
    let told = s.told();
    assert!(told.contains("it says second"), "{told}");
    let own = &s.seen.lock().unwrap()[0][0].content;
    assert!(own.starts_with("You are Kodama on this computer.") && own.contains("h = spawn"));
    assert!(!s.root.join("made.txt").exists());
    assert!(s.computer.calls.lock().unwrap().is_empty());
}

#[test]
fn rights_are_passed_on_but_never_grow() {
    let mut s = setup(
        &[
            "h = spawn 'work', {can: ['write', 'spawn', 'tools/mcp/web/page']}\nr = wait h\nprint r.text",
        ],
        0,
        |messages, _| {
            let all = messages.iter().map(|m| &*m.content).collect::<String>();
            let deeper = all.contains("goal two");
            match (deeper, messages.len()) {
                (false, 2) => echo("spawn 'x', {can: ['run']}"),
                (false, 4) => {
                    assert!(all.contains("you have no 'run' to pass on"), "{all}");
                    echo(
                        "spawn 'x', {can: ['tools/mcp/web']}\nspawn 'x', {can: ['tools/mcp/web/post']}",
                    )
                }
                (false, 6) => {
                    assert!(all.contains("you have no 'tools/mcp/web/post'"), "{all}");
                    echo(
                        "h = spawn 'goal two', {can: ['write', 'tools/mcp/web/page']}\nr = wait h\nprint r.text\nfinish r.text",
                    )
                }
                (true, 2) => {
                    echo("create 'made.txt', 'x'\ncall 'tools/mcp/web/page'\nspawn 'three'")
                }
                (true, 4) => {
                    assert!(all.contains("'spawn' is not defined"), "{all}");
                    echo("create 'made.txt', 'x'\ncall 'tools/mcp/web/page'\nfinish 'made it'")
                }
                other => panic!("{other:?}: {all}"),
            }
        },
    );
    s.turn(None);
    assert!(s.told().contains("made it"), "{}", s.told());
    assert_eq!(
        std::fs::read_to_string(s.root.join("made.txt")).unwrap(),
        "x"
    );
    // A whole server includes tools the first helper doesn't have, and those stay hidden.
    assert_eq!(*s.computer.calls.lock().unwrap(), ["page {}"]);
}

#[test]
fn helpers_share_the_budget_and_stop_at_their_own_cap() {
    // 10,000 output tokens cost $0.012 at the default price.
    let mut s = setup(
        &["h = spawn 'loop', {budget: 0.03, rounds: 20}\nr = wait h\nprint r.status\nprint r.text"],
        10_000,
        |_, _| echo("print 'again'"),
    );
    s.turn(None);
    let told = s.told();
    assert!(
        told.contains("failed") && told.contains("spend cap"),
        "{told}"
    );
    // Three calls by the helper, two by the main agent.
    let spent = s.budget.snapshot().spent_usd;
    assert!((spent - 0.06).abs() < 1e-9, "{spent}");
}

#[test]
fn helpers_run_side_by_side_and_keep_their_context() {
    let started = Arc::new(AtomicUsize::new(0));
    let count = started.clone();
    let mut s = setup(
        &[
            "hs = [spawn('one'), spawn('two'), spawn('three')]\nrs = wait hs\nfor r in rs\n  print r.text\nagain hs[0], 'more'\nprint (wait hs[0]).text",
        ],
        0,
        move |messages, _| {
            let all = messages[1..]
                .iter()
                .map(|m| &*m.content)
                .collect::<String>();
            if all.contains("more") {
                assert!(all.contains("one") && all.contains("answer"));
                return echo("finish 'remembered'");
            }
            // Each waits for the others, so this only ends if they overlap.
            count.fetch_add(1, Ordering::SeqCst);
            let start = Instant::now();
            while count.load(Ordering::SeqCst) < 3 {
                assert!(start.elapsed() < Duration::from_secs(5), "not parallel");
                thread::sleep(Duration::from_millis(2));
            }
            echo("finish 'answer'")
        },
    );
    s.turn(None);
    let told = s.told();
    assert_eq!(told.matches("answer\n[Helper spent").count(), 3, "{told}");
    assert!(told.contains("remembered"));
}

#[test]
fn judgements_add_up_by_kind_and_model() {
    let mut s = setup(
        &[
            "a = spawn 'one', {kind: 'find | files'}\nb = spawn 'two', {kind: 'find | files'}\nwait [a, b]\njudge a, true, 'found all'\njudge b, false, 'missed one'\njudge b, false",
        ],
        0,
        silent,
    );
    s.turn(None);
    let table = std::fs::read_to_string(s.root.join("agents/track-record.md")).unwrap();
    assert!(
        table.ends_with("| find / files | test-model | 2 | 1 | missed one |\n"),
        "{table}"
    );
    assert!(s.told().contains("already judged"));
}

#[test]
fn a_typed_question_is_checked_and_asked_again_once() {
    let mut s = setup(
        &[
            "r = ask_as 'Is it fine?', {ok: 'bool', files: ['text'], size: {lines: 'int'}}\nprint '{r.ok} {r.files[1]} {r.size.lines}'",
            "ask_as 'Never right', {ok: 'bool'}",
            "ask_as 'x', {ok: 'maybe'}",
        ],
        0,
        |messages, _| {
            let ask = &messages.last().unwrap().content;
            if ask.contains("Never right") {
                return "no".into();
            }
            if ask.contains("could not be used: answer.ok must be \"bool\"") {
                return "```json\n{\"ok\":true,\"files\":[\"a\",\"b\"],\"size\":{\"lines\":3}}\n```"
                    .into();
            }
            r#"{"ok":"yes","files":[],"size":{"lines":3}}"#.into()
        },
    );
    s.turn(None);
    let told = s.told();
    assert!(told.contains("true b 3"), "{told}");
    assert!(told.contains("no usable answer after two tries"));
    assert!(told.contains("unknown field type"));
}

#[test]
fn activity_of_helpers_is_shown_and_always_ends() {
    let mut s = setup(
        &[
            "h = spawn 'look', {can: ['tools/mcp/web/slow', 'write']}\nh2 = spawn 'write', {can: ['write']}\nwait h2",
        ],
        0,
        |messages, _| {
            let all = messages[1..]
                .iter()
                .map(|m| &*m.content)
                .collect::<String>();
            if messages.len() > 2 {
                return echo("finish 'ok'");
            }
            if all.contains("look") {
                echo("call 'tools/mcp/web/slow'")
            } else {
                thread::sleep(Duration::from_millis(60));
                echo("create 'made.txt', 'x'")
            }
        },
    );
    s.turn(None);
    let events = s.events.lock().unwrap().clone();
    let mut open = Vec::new();
    let mut titles = Vec::new();
    for event in &events {
        match event {
            ToolEvent::Start { id, title, .. } => {
                assert!(!open.contains(id));
                open.push(id.clone());
                titles.push(title.clone());
            }
            ToolEvent::Finish { id, .. } => open.retain(|o| o != id),
            _ => {}
        }
    }
    assert!(open.is_empty(), "{events:?}");
    assert!(titles.contains(&"helper: create made.txt".to_string()));
    assert!(format!("{events:?}").contains("still running in the background"));
    let seen = s.seen.lock().unwrap();
    assert!(seen.iter().any(|m| is_helper(m)));
}
