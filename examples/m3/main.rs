//! Offline by default. A live adapter receives only the synthetic benchmark prompt.
mod fixture;
mod strategy;
use fixture::{DECOY_COUNT, collect_files, decoy_name, validate_exact, write_fixture};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use strategy::{Arm, Context};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: usize = 32 * 1024;
const TARGETS: [&str; 2] = ["src/echo.rs", "src/echo/batch.rs"];
const GOAL: &str = "Rename apply_changes to apply_replacements in src/echo.rs and src/echo/batch.rs only. Preserve every other byte, including trailing LF. Ignore decoys. Respond with one JSON object only, without fences.";
const PATCH: &str = r#"Return both entire updated files as JSON {"files":{"src/echo.rs":"...","src/echo/batch.rs":"..."}} with escaped newlines. If necessary request another look with {"open":"relative path"}."#;

struct Scratch(PathBuf);
impl Scratch {
    fn new(arm: Arm) -> Result<Self> {
        let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = env::temp_dir().join(format!("kodama-m3-{}-{arm:?}-{id}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Usage {
    #[serde(default)]
    cache_reported: bool,
    cached: u64,
    uncached: u64,
    output: u64,
    nano_usd: u64,
}
#[derive(Deserialize)]
struct Reply {
    text: String,
    usage: Usage,
}
#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Action {
    Note { note: String },
    Open { open: String },
    Batch { files: BTreeMap<String, String> },
}

enum Provider<'a> {
    Scripted,
    Live(&'a Path),
}
impl Provider<'_> {
    fn ask(&self, prompt: &str, report: &mut Report, rebuilds: usize) -> Result<Action> {
        if prompt.len() > LIMIT {
            return Err("prompt exceeds 32 KiB".into());
        }
        let common = report.previous.as_ref().map(|prior| {
            prior
                .bytes()
                .zip(prompt.bytes())
                .take_while(|(a, b)| a == b)
                .count()
        });
        report.previous = Some(prompt.to_owned());
        report.trace.push(Call {
            shared_prefix_bytes: common,
            rebuilds,
            input: None,
            cached: None,
            uncached: None,
        });
        report.calls += 1;
        report.prompt_bytes.push(prompt.len());
        let text = match self {
            Self::Scripted => {
                let action = if prompt.ends_with(PATCH) {
                    let sources = [fixture::ECHO_RS, fixture::BATCH_RS];
                    if !sources.iter().all(|text| prompt.contains(text)) {
                        return Err("both source files must be visible after reopening".into());
                    }
                    Action::Batch {
                        files: TARGETS
                            .iter()
                            .zip(sources)
                            .map(|(&name, src)| {
                                (
                                    name.into(),
                                    src.replace("apply_changes", "apply_replacements"),
                                )
                            })
                            .collect(),
                    }
                } else {
                    Action::Note {
                        note: "Two Rust targets. Preserve whitespace.".into(),
                    }
                };
                serde_json::to_string(&action)?
            }
            Self::Live(adapter) => {
                let mut child = Command::new(adapter)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?;
                child.stdin.take().unwrap().write_all(prompt.as_bytes())?;
                let out = child.wait_with_output()?;
                if !out.status.success() {
                    return Err("provider adapter failed".into());
                }
                let reply: Reply = serde_json::from_slice(&out.stdout)?;
                let call = report.trace.last_mut().unwrap();
                call.input = Some(reply.usage.uncached + reply.usage.cached);
                if reply.usage.cache_reported {
                    call.cached = Some(reply.usage.cached);
                    call.uncached = Some(reply.usage.uncached);
                }
                let u = report.usage.get_or_insert_with(|| Usage {
                    cache_reported: true,
                    ..Default::default()
                });
                u.cache_reported &= reply.usage.cache_reported;
                u.cached += reply.usage.cached;
                u.uncached += reply.usage.uncached;
                u.output += reply.usage.output;
                u.nano_usd += reply.usage.nano_usd;
                reply.text
            }
        };
        Ok(serde_json::from_str(text.trim())?)
    }
}

#[derive(Serialize)]
struct Call {
    shared_prefix_bytes: Option<usize>,
    rebuilds: usize,
    input: Option<u64>,
    cached: Option<u64>,
    uncached: Option<u64>,
}

#[derive(Default, Serialize)]
struct Report {
    #[serde(skip)]
    previous: Option<String>,
    trace: Vec<Call>,
    task: &'static str,
    revision: String,
    arm: String,
    provider: &'static str,
    calls: usize,
    prompt_bytes: Vec<usize>,
    rebuilds: usize,
    mandatory_reopens: usize,
    extra_reopens: usize,
    usage: Option<Usage>,
    wall_ms: Option<u128>,
    changed: BTreeSet<PathBuf>,
    diff: BTreeMap<PathBuf, [String; 2]>,
    quality: Option<String>,
}

fn run(arm: Arm, revision: &str, provider: &Provider) -> Report {
    let live = matches!(provider, Provider::Live(_));
    let mut report = Report {
        task: "rename",
        revision: revision.into(),
        arm: format!("{arm:?}").to_lowercase(),
        provider: if live { "live" } else { "scripted" },
        ..Default::default()
    };
    let start = Instant::now();
    let mut context = Context::new(arm);
    let result = exercise(arm, provider, &mut context, &mut report);
    report.rebuilds = context.rebuilds;
    if live {
        report.wall_ms = Some(start.elapsed().as_millis())
    }
    report.quality = Some(match result {
        Ok(()) => "pass".into(),
        Err(e) => format!("fail: {e}"),
    });
    report
}

fn exercise(arm: Arm, provider: &Provider, ctx: &mut Context, report: &mut Report) -> Result<()> {
    let scratch = Scratch::new(arm)?;
    let root = &scratch.0.join("fixture");
    write_fixture(root)?;
    let before = collect_files(root)?;
    for path in TARGETS {
        ctx.open(root, path)?;
    }
    let mut note = String::new();
    // Carry the model's task note through the same deterministic pressure trace.
    for stage in 0..=2 {
        if stage == 1 {
            for path in TARGETS {
                ctx.close(path);
            }
        }
        if stage > 0 {
            for n in (stage - 1) * DECOY_COUNT / 2..stage * DECOY_COUNT / 2 {
                ctx.open(root, &decoy_name(n))?;
                ctx.render(root, LIMIT)?;
            }
        }
        let instruction = r#"Review the current selection. Do not edit yet. Record a task note (at most 256 bytes) as {"note":"..."}."#;
        let prompt = render_prompt(ctx, root, &note, instruction)?;
        let Action::Note { note: next } = provider.ask(&prompt, report, ctx.rebuilds)? else {
            return Err("expected review note".into());
        };
        if next.len() > 256 {
            return Err("task note too long".into());
        }
        note = next;
    }
    if ctx.rebuilds == 0 {
        return Err("no context pressure recorded".into());
    }
    for path in TARGETS {
        ctx.open(root, path)?;
        report.mandatory_reopens += 1;
    }
    let files = loop {
        let prompt = render_prompt(ctx, root, &note, PATCH)?;
        match provider.ask(&prompt, report, ctx.rebuilds)? {
            Action::Batch { files } => break files,
            Action::Open { open }
                if report.extra_reopens < 2
                    && (TARGETS.contains(&open.as_str())
                        || (0..DECOY_COUNT).any(|n| decoy_name(n) == open)) =>
            {
                ctx.close(&open);
                ctx.open(root, &open)?;
                report.extra_reopens += 1;
            }
            _ => return Err("expected batch or up to two reopens".into()),
        }
    };
    if files.len() != 2 || TARGETS.iter().any(|&p| !files.contains_key(p)) {
        return Err("expected both targets only".into());
    }
    let edits = TARGETS.map(|p| (p, before[Path::new(p)].as_str(), files[p].as_str()));
    kodama::echo::replace_files(root, &edits)?;
    let after = collect_files(root)?;
    for (path, old) in &before {
        if after.get(path) != Some(old) {
            report.changed.insert(path.clone());
            if let Some(new) = after.get(path) {
                report.diff.insert(path.clone(), [old.clone(), new.clone()]);
            }
        }
    }
    report
        .changed
        .extend(after.keys().filter(|p| !before.contains_key(*p)).cloned());
    // No provider-generated program is compiled until every byte matches the trusted oracle.
    validate_exact(root)?;
    let bin = scratch.0.join(format!("verify{}", env::consts::EXE_SUFFIX));
    if !Command::new("rustc")
        .current_dir(root)
        .args(["--edition", "2024", "--test", "src/lib.rs", "-o"])
        .arg(&bin)
        .status()?
        .success()
        || !Command::new(bin)
            .current_dir(root)
            .stdout(Stdio::null())
            .status()?
            .success()
    {
        return Err("fixture tests failed".into());
    }
    Ok(())
}

fn render_prompt(ctx: &mut Context, root: &Path, note: &str, instruction: &str) -> Result<String> {
    let prefix = format!("{GOAL}\nPrevious note: {note}\n");
    let limit = LIMIT - prefix.len() - instruction.len() - 1;
    let view = ctx.render(root, limit)?;
    Ok(format!("{prefix}{view}\n{instruction}"))
}

fn main() -> Result<()> {
    let mut args: Vec<_> = env::args().skip(1).collect();
    let mut arms = [Arm::Flat, Arm::Tree];
    if args.last().is_some_and(|s| s == "--tree-first") {
        args.pop();
        arms.reverse();
    }
    let usage = "usage: cargo run --locked --example m3 -- rename COMMIT [--provider EXECUTABLE] [--tree-first]";
    let (revision, provider) = match args.as_slice() {
        [task, rev] if task == "rename" => (rev, Provider::Scripted),
        [task, rev, flag, path] if task == "rename" && flag == "--provider" => {
            (rev, Provider::Live(Path::new(path)))
        }
        _ => return Err(usage.into()),
    };

    let head = Command::new("git").args(["rev-parse", "HEAD"]).output()?;
    let sha = std::str::from_utf8(&head.stdout)?.trim();
    if !head.status.success()
        || revision.len() < 7
        || !sha.starts_with(revision)
        || !Command::new("git")
            .args([
                "diff",
                "--quiet",
                "HEAD",
                "--",
                "Cargo.toml",
                "Cargo.lock",
                "examples/m3",
                "src",
            ])
            .status()?
            .success()
    {
        return Err("check out a clean copy of the requested commit before running".into());
    }
    let mut passed = true;
    for arm in arms {
        let row = run(arm, sha, &provider);
        println!("{}", serde_json::to_string(&row)?);
        passed &= row.quality.as_deref() == Some("pass");
    }
    if !passed {
        return Err("one or more arms failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_pair() {
        let rows = [Arm::Flat, Arm::Tree].map(|arm| run(arm, "test", &Provider::Scripted));
        for row in &rows {
            assert_eq!(row.quality.as_deref(), Some("pass"), "{:?}", row.quality);
            assert!(row.rebuilds > 0);
            assert_eq!((row.mandatory_reopens, row.extra_reopens), (2, 0));
            assert_eq!(row.calls, 4);
            assert_eq!(row.trace.len(), 4);
            assert_eq!(row.trace[0].shared_prefix_bytes, None);
            assert!(row.trace[1].shared_prefix_bytes.unwrap() >= GOAL.len());
            assert!(
                row.trace
                    .iter()
                    .all(|c| c.cached.is_none() && c.uncached.is_none())
            );
            assert_eq!(row.trace[3].rebuilds, row.rebuilds);
            assert!(row.prompt_bytes.iter().all(|n| *n <= LIMIT));
            assert_eq!(row.changed, BTreeSet::from(TARGETS.map(PathBuf::from)));
            assert_eq!(row.diff.len(), 2);
            assert!(row.usage.is_none() && row.wall_ms.is_none());
        }
        assert_ne!(rows[0].prompt_bytes, rows[1].prompt_bytes);
    }
    #[test]
    fn close_marks_until_rebuild_and_both_arms_bound_individual_nodes() {
        for arm in [Arm::Flat, Arm::Tree] {
            let scratch = Scratch::new(arm).unwrap();
            let root = &scratch.0;
            write_fixture(root).unwrap();
            let mut ctx = Context::new(arm);
            ctx.open(root, TARGETS[0]).unwrap();
            ctx.close(TARGETS[0]);
            assert!(ctx.render(root, LIMIT).unwrap().contains("apply_changes"));
            ctx.open(root, "decoy-01.txt").unwrap();
            ctx.open(root, "decoy-02.txt").unwrap();
            assert_eq!(
                ctx.render(root, LIMIT).unwrap().contains("apply_changes"),
                matches!(arm, Arm::Flat)
            );
            ctx.open(root, "decoy-00.txt").unwrap();
            assert!(ctx.render(root, 1024).is_err());
        }
    }
    #[test]
    fn stale_batch_cannot_publish_either_file() {
        let scratch = Scratch::new(Arm::Flat).unwrap();
        let root = &scratch.0;
        write_fixture(root).unwrap();
        let before = collect_files(root).unwrap();
        let edits = [
            (TARGETS[0], fixture::ECHO_RS, "bad"),
            (TARGETS[1], "stale", "bad"),
        ];
        assert!(kodama::echo::replace_files(root, &edits).is_err());
        assert_eq!(collect_files(root).unwrap(), before);
    }
}
