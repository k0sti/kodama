use std::io::{self, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use kodama::acp;
use kodama::budget::{Budget, HARD_SPEND_CAP_USD};
use kodama::together::{
    DEFAULT_BASE_URL, DEFAULT_MODEL, SecretKey, TogetherClient, TogetherConfig,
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
            if let [root_flag, root, view_flag, view] = &args[1..]
                && root_flag == "--root"
                && view_flag == "--view"
            {
                match std::fs::read_to_string(view)
                    .map_err(|e| e.to_string())
                    .and_then(|s| kodama::context::View::parse(&s))
                    .and_then(|v| v.render(std::path::Path::new(root)))
                {
                    Ok(text) => {
                        print!("{text}");
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        ExitCode::FAILURE
                    }
                }
            } else {
                eprintln!("usage: kodama render --root DIR --view FILE");
                ExitCode::FAILURE
            }
        }
        Some("acp" | "--acp") => match run_acp(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("[kodama] error: {err}");
                ExitCode::FAILURE
            }
        },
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
           kodama render --root DIR --view FILE\n\
           kodama acp [--echo-only | --no-tools] [--model <id>] [--key-file <path>] [--base-url <url>] [--max-usd <amount>]\n\
         \n\
         Notes:\n\
           Default model: {DEFAULT_MODEL}\n\
           Hard spend cap: ${HARD_SPEND_CAP_USD:.2} total (cannot be raised by CLI flags)",
        kodama::VERSION
    );
}

fn run_acp(args: &[String]) -> Result<(), String> {
    let mut model = std::env::var("KODAMA_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
    let mut base_url =
        std::env::var("KODAMA_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());
    let mut key_file: Option<PathBuf> = None;
    let mut echo_only = false;
    let mut chat_only = false;
    let mut max_usd = HARD_SPEND_CAP_USD;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--echo-only" => echo_only = true,
            "--no-tools" => chat_only = true,
            "--model" => {
                i += 1;
                model = args
                    .get(i)
                    .ok_or_else(|| "--model requires a value".to_string())?
                    .clone();
            }
            "--base-url" => {
                i += 1;
                base_url = args
                    .get(i)
                    .ok_or_else(|| "--base-url requires a value".to_string())?
                    .clone();
            }
            "--key-file" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| "--key-file requires a value".to_string())?;
                key_file = Some(PathBuf::from(p));
            }
            "--max-usd" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--max-usd requires a value".to_string())?;
                max_usd = raw
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --max-usd value '{raw}': {e}"))?;
            }
            other => return Err(format!("unknown acp flag: {other}")),
        }
        i += 1;
    }

    let key_path = match key_file {
        Some(p) => p,
        None => SecretKey::default_path()?,
    };
    let api_key = SecretKey::from_file(&key_path)?;
    let budget = Budget::new(max_usd);

    eprintln!(
        "[kodama] ACP v1 server ready (model={}, cap=${:.2})",
        model,
        budget.snapshot().cap_usd
    );

    let client = Arc::new(TogetherClient::new(TogetherConfig {
        base_url,
        model,
        api_key,
        budget,
        max_tokens: None,
        temperature: Some(0.2),
    }));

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
