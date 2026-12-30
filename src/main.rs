use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use kodama::acp;
use kodama::agent::{AgentSession, LoopEvent, StopReason};
use kodama::budget::{Budget, HARD_SPEND_CAP_USD};
use kodama::echo::ToolEvent;
use kodama::together::{
    ChatClient, DEFAULT_BASE_URL, DEFAULT_MODEL, SecretKey, TogetherClient, TogetherConfig,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") if args.len() == 1 => {
            println!("kodama {}", kodama::VERSION);
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("render") => {
            if wants_help(&args[1..]) {
                print_usage();
                ExitCode::SUCCESS
            } else {
                render_task(&args[1..]).unwrap_or_else(|err| {
                    eprintln!("[kodama] error: {err}");
                    ExitCode::FAILURE
                })
            }
        }
        Some("acp" | "--acp") => {
            if wants_help(&args[1..]) {
                print_usage();
                ExitCode::SUCCESS
            } else {
                match run_acp(&args[1..]) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("[kodama] error: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
        }
        Some("run") => {
            if wants_help(&args[1..]) {
                print_usage();
                ExitCode::SUCCESS
            } else {
                run_task(&args[1..]).unwrap_or_else(|err| {
                    eprintln!("[kodama] error: {err}");
                    ExitCode::FAILURE
                })
            }
        }
        Some("key") if args.len() == 1 => save_key().unwrap_or_else(|err| {
            eprintln!("[kodama] error: {err}");
            ExitCode::FAILURE
        }),
        Some("nexus") if args.len() == 1 => kodama::nexus::run(),
        _ => {
            eprintln!("Unknown arguments. Use `kodama --help` for usage.");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "kodama {} — minimal Echo coding agent over ACP v1\n\
         \n\
         Usage:\n\
           kodama --version\n\
           kodama key    save the model provider's key, read from standard input\n\
           kodama render [--root DIR] --view FILE\n\
           kodama run [--root DIR] [--no-commands] [--mcp FILE] [--rounds N] [OPTIONS] TASK\n\
           kodama acp [--echo-only | --no-tools] [OPTIONS]\n\
         \n\
         Options: [--model <id>] [--key-file <path>] [--base-url <url>] [--max-usd <amount>]\n\
         \n\
         Notes:\n\
           Default model: {DEFAULT_MODEL}\n\
           Hard spend cap: ${HARD_SPEND_CAP_USD:.2} total (cannot be raised by CLI flags)",
        kodama::VERSION
    );
}

/// Whether a subcommand was asked for usage instead of being run.
fn wants_help(args: &[String]) -> bool {
    matches!(args.first().map(String::as_str), Some("--help" | "-h"))
}

/// Which model to use and how much it may spend.
struct Options {
    model: String,
    base_url: String,
    key_file: Option<PathBuf>,
    max_usd: f64,
}

impl Options {
    fn new() -> Self {
        Self {
            model: std::env::var("KODAMA_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into()),
            base_url: std::env::var("KODAMA_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into()),
            key_file: None,
            max_usd: HARD_SPEND_CAP_USD,
        }
    }

    /// Take one flag and its value. Returns whether it was one of these.
    fn take(&mut self, flag: &str, rest: &mut std::slice::Iter<String>) -> Result<bool, String> {
        let mut value = || {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "--model" => self.model = value()?,
            "--base-url" => self.base_url = value()?,
            "--key-file" => self.key_file = Some(value()?.into()),
            "--max-usd" => {
                let raw = value()?;
                let amount: f64 = raw
                    .parse()
                    .map_err(|e| format!("invalid --max-usd value '{raw}': {e}"))?;
                if !amount.is_finite() || amount < 0.0 {
                    return Err(format!(
                        "invalid --max-usd value '{raw}': must be a finite number of 0 or more"
                    ));
                }
                self.max_usd = amount;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn client(self) -> Result<Arc<TogetherClient>, String> {
        let budget = Budget::new(self.max_usd);
        if let Some(mut config) = TogetherConfig::local(&self.model, budget.clone()) {
            config.temperature = Some(0.2);
            return Ok(Arc::new(TogetherClient::new(config)));
        }
        let key_path = match self.key_file {
            Some(path) => path,
            None => SecretKey::default_path()?,
        };
        if !key_path.exists() {
            return Err(format!(
                "there is no model key in {}.\n\
                 Save one from https://api.together.ai with `kodama key`, or use a model on this \
                 computer for free: --model local/NAME, with a name that `ollama list` shows",
                key_path.display()
            ));
        }
        Ok(Arc::new(TogetherClient::new(TogetherConfig {
            base_url: self.base_url,
            model: self.model,
            api_key: SecretKey::from_file(&key_path)?,
            budget,
            max_tokens: None,
            temperature: Some(0.2),
        })))
    }
}

/// Keep the provider's key for later runs.
fn save_key() -> Result<ExitCode, String> {
    eprintln!("Paste your key from https://api.together.ai and press Enter:");
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let path = SecretKey::default_path()?;
    SecretKey::from_string(line)?
        .save(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    eprintln!("Saved in {}.", path.display());
    Ok(ExitCode::SUCCESS)
}

/// Model calls for a task that nobody continues. Money is the real limit: an
/// agent that is cut off can't see how its last checks went.
const RUN_ROUNDS: usize = 50;

/// Do one task without a person and print the answer. Actions go to stderr.
fn run_task(args: &[String]) -> Result<ExitCode, String> {
    let mut options = Options::new();
    let mut root = PathBuf::from(".");
    let mut commands = true;
    let mut servers = None;
    let mut rounds = RUN_ROUNDS;
    let mut task = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--root" => root = rest.next().ok_or("--root requires a value")?.into(),
            "--no-commands" => commands = false,
            "--rounds" => {
                let raw = rest.next().ok_or("--rounds requires a value")?;
                rounds =
                    raw.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                        format!("invalid --rounds value '{raw}': must be 1 or more")
                    })?;
            }
            "--mcp" => servers = Some(PathBuf::from(rest.next().ok_or("--mcp requires a file")?)),
            flag if flag.starts_with("--") => {
                if !options.take(flag, &mut rest)? {
                    return Err(format!("unknown run flag: {flag}"));
                }
            }
            text if task.is_none() => task = Some(text.to_string()),
            _ => return Err("give the task as one quoted argument".into()),
        }
    }
    let mut task = task.ok_or("give a task, or - to read it from standard input")?;
    if task == "-" {
        task = io::read_to_string(io::stdin()).map_err(|e| e.to_string())?;
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let client = options.client()?;
    let mut tools = match servers {
        Some(path) => std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| kodama::tools::Tools::from_config(&text, &root))
            .map_err(|e| format!("{}: {e}", path.display()))?,
        None => kodama::tools::Tools::default(),
    };
    if let Some(path) = std::env::var_os("KODAMA_POLICY").filter(|p| !p.is_empty()) {
        // Nobody can approve anything here, so a rule that asks refuses.
        let policy = kodama::policy::Policy::load(std::path::Path::new(&path));
        tools = tools.with_policy(policy, None);
    }
    let mut agent = AgentSession::new(root, client.clone())
        .with_tools(Arc::new(tools))
        .with_max_rounds(rounds);
    agent = agent.echo_only();
    if commands {
        agent = agent.with_commands();
    }
    let jobs = agent.jobs();
    let show = Arc::new(|event| match event {
        LoopEvent::TextChunk(text) => {
            print!("{text}");
            let _ = io::stdout().flush();
        }
        LoopEvent::Tool(ToolEvent::Start { title, .. }) => eprintln!("[kodama] {title}"),
        LoopEvent::Tool(ToolEvent::Progress(text)) => eprintln!("[kodama] {text}"),
        LoopEvent::Tool(ToolEvent::Finish {
            ok: false, output, ..
        }) => eprintln!("[kodama] failed: {}", output.lines().next().unwrap_or("")),
        _ => {}
    });
    let stop = agent.run_turn(&task, Arc::default(), show)?;
    println!();
    let running = jobs.running();
    if running > 0 {
        eprintln!("[kodama] stopped {running} background jobs that were still running");
    }
    let spent = client.budget().snapshot().spent_usd;
    eprintln!("[kodama] {}, ${spent:.6}", stop.as_acp_str());
    Ok(if stop == StopReason::EndTurn {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Render a view file against a root folder. The two flags may come in either
/// order, and --root defaults to the current folder.
fn render_task(args: &[String]) -> Result<ExitCode, String> {
    let mut root = PathBuf::from(".");
    let mut view = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--root" => root = rest.next().ok_or("--root requires a value")?.into(),
            "--view" => view = Some(rest.next().ok_or("--view requires a value")?),
            flag => return Err(format!("unknown render flag: {flag}")),
        }
    }
    let view = view.ok_or("render needs --view FILE")?;
    let text = std::fs::read_to_string(view)
        .map_err(|e| format!("{view}: {e}"))
        .and_then(|s| kodama::context::View::parse(&s))
        .and_then(|v| v.render(&root))?;
    print!("{text}");
    Ok(ExitCode::SUCCESS)
}

fn run_acp(args: &[String]) -> Result<(), String> {
    let mut options = Options::new();
    let mut echo_only = false;
    let mut chat_only = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--echo-only" => echo_only = true,
            "--no-tools" => chat_only = true,
            flag => {
                if !options.take(flag, &mut rest)? {
                    return Err(format!("unknown acp flag: {flag}"));
                }
            }
        }
    }
    let client = options.client()?;
    eprintln!(
        "[kodama] ACP v1 server ready (model={}, cap=${:.2})",
        client.model(),
        client.budget().snapshot().cap_usd
    );

    let stdin = BufReader::new(io::stdin());
    let stdout = io::stdout();
    if chat_only {
        return acp::serve_chat(stdin, stdout, client).map_err(|e| format!("ACP I/O error: {e}"));
    }
    let mut history = std::env::var_os("KODAMA_STREAM_DIR")
        .filter(|p| !p.is_empty())
        .map(|p| {
            kodama::stream::Streams::new(
                std::path::Path::new(&p),
                if echo_only { "Kodama Echo" } else { "Kodama" },
            )
        });
    // A registered Kota agent's folder: its turns also go to the agent's
    // shared stream, so Kota's web UI sees them and they see web turns.
    if let Some(dir) = std::env::var_os("KODAMA_AGENT_DIR").filter(|p| !p.is_empty()) {
        let agent = kodama::agent_log::AgentLog::open(std::path::Path::new(&dir), "zed")
            .map_err(|e| format!("KODAMA_AGENT_DIR: {e}"))?;
        history = Some(
            history
                .ok_or("KODAMA_AGENT_DIR needs KODAMA_STREAM_DIR")?
                .with_agent(agent),
        );
    }
    acp::serve_with_mcp(stdin, stdout, client, echo_only, |p, _| Ok(p), history)
        .map_err(|e| format!("ACP I/O error: {e}"))
}
