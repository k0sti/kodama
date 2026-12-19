//! Multi-file exact edits. Stage every replacement before publishing any.
//! Each rename is atomic. An unrelated reader may observe intermediate states.
use super::{
    BuiltinEnv, ToolDiff, ToolEvent, ToolKind, apply_replacements, resolve_existing_in_root, unique,
};
use koto::prelude::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const LIMIT: usize = 64;
const BYTE_LIMIT: usize = 8 * 1024 * 1024;

pub(super) fn register(prelude: &KMap, env: BuiltinEnv) {
    prelude.add_fn("batch", move |ctx| {
        env.check_cancelled()?;
        let args = ctx.args();
        if args.is_empty() || args.len() > LIMIT * 3 || !args.len().is_multiple_of(3) {
            return Err("batch expects 1–64 path, old, new triples".into());
        }
        let mut edits = Vec::new();
        for triple in args.as_chunks::<3>().0 {
            let [KValue::Str(path), KValue::Str(old), KValue::Str(new)] = triple else {
                return Err("batch arguments must be strings".into());
            };
            edits.push((path.as_str(), old.as_str(), new.as_str()));
        }
        let id = env.next_call_id();
        let mut paths = Vec::new();
        for &(name, _, _) in &edits {
            if !paths.contains(&name) {
                paths.push(name);
            }
        }
        let title = format!("batch ({} edits) {}", edits.len(), paths.join(", "));
        (env.on_tool)(ToolEvent::Start {
            id: id.clone(),
            name: "batch".into(),
            kind: ToolKind::Edit,
            title,
            path: None,
            raw_input: json!({"paths":paths}),
        });
        match run(&env.root, &edits, env.workspace.as_deref(), &env.cancelled) {
            Ok(diffs) => {
                let output = format!(
                    "batch completed ({} edits, {} files)",
                    edits.len(),
                    diffs.len()
                );
                (env.on_tool)(ToolEvent::BatchFinish {
                    id,
                    output: output.clone(),
                    diffs,
                });
                Ok(KValue::Str(output.into()))
            }
            Err(error) => {
                (env.on_tool)(ToolEvent::Finish {
                    id,
                    ok: false,
                    output: error.clone(),
                    diff: None,
                });
                Err(error.into())
            }
        }
    });
}

/// Replace complete files in one Echo batch. Each tuple supplies a relative
/// path, the exact nonempty contents last read, and the proposed contents.
/// The same staging and rollback limits as the Echo batch tool apply.
pub fn replace_files(root: &Path, edits: &[(&str, &str, &str)]) -> Result<Vec<ToolDiff>, String> {
    if edits.is_empty() || edits.len() > LIMIT {
        return Err("expected 1–64 files".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut state = super::Workspace::default();
    let mut remaining = BYTE_LIMIT;
    for &(path, old, _) in edits {
        remaining = remaining
            .checked_sub(old.len())
            .ok_or("batch exceeds 8 MiB")?;
        if Path::new(path).is_absolute() {
            return Err("expected relative file path".into());
        }
        let path = resolve_existing_in_root(&root, path)?;
        if old.is_empty() || state.versions.insert(path, old.into()).is_some() {
            return Err("invalid or duplicate snapshot".into());
        }
    }
    run(
        &root,
        edits,
        Some(&std::sync::Mutex::new(state)),
        &std::sync::atomic::AtomicBool::new(false),
    )
}

fn run(
    root: &Path,
    edits: &[(&str, &str, &str)],
    workspace: Option<&std::sync::Mutex<super::Workspace>>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Vec<ToolDiff>, String> {
    let mut groups = BTreeMap::new();
    let mut remaining = BYTE_LIMIT;
    for &(name, old, new) in edits {
        let path = resolve_existing_in_root(root, name)?;
        remaining = remaining
            .checked_sub(new.len())
            .ok_or("batch exceeds 8 MiB")?;
        groups.entry(path).or_insert_with(Vec::new).push((old, new));
    }
    let mut files = Vec::new();
    for (path, pairs) in groups {
        let name = path.strip_prefix(root).unwrap().display().to_string();
        let plan = (|| -> Result<_, String> {
            let (lock, old) = snapshot(&path, remaining).map_err(|e| e.to_string())?;
            remaining -= old.len();
            if let Some(workspace) = workspace {
                let state = workspace.lock().unwrap();
                let seen = state
                    .versions
                    .get(&path)
                    .ok_or("open or read before batch")?;
                if seen != &old {
                    return Err("stale file, reopen before retrying".into());
                }
            }
            let mut changes = Vec::new();
            for (needle, text) in pairs {
                changes.push((unique(&old, needle)?, text));
            }
            let new = apply_replacements(&old, changes)?;
            Ok(Plan {
                path,
                lock,
                old,
                new,
            })
        })()
        .map_err(|e| format!("{name}: {e}"))?;
        files.push(plan);
    }
    commit(&files, |_| {
        if cancelled.load(Ordering::SeqCst) {
            Err(io::Error::other("cancelled"))
        } else {
            Ok(())
        }
    })?;
    if let Some(workspace) = workspace {
        let mut state = workspace.lock().unwrap();
        for f in &files {
            state.versions.insert(f.path.clone(), f.new.clone());
        }
    }
    Ok(files
        .into_iter()
        .map(|f| ToolDiff {
            path: f.path.to_string_lossy().into_owned(),
            old_text: f.old,
            new_text: f.new,
        })
        .collect())
}

struct Plan {
    path: PathBuf,
    lock: File,
    old: String,
    new: String,
}

fn snapshot(path: &Path, remaining: usize) -> io::Result<(File, String)> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("expected regular file"));
    }
    let file = File::open(path)?;
    file.try_lock()
        .map_err(|e| io::Error::other(format!("file busy: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Err(io::Error::other("batch refuses hard-linked files"));
        }
    }
    let mut old = String::new();
    (&file)
        .take(remaining as u64 + 1)
        .read_to_string(&mut old)?;
    if old.len() > remaining {
        return Err(io::Error::other("batch exceeds 8 MiB"));
    }
    Ok((file, old))
}

fn verify(path: &Path, lock: &File, expected: &str) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != expected.len() as u64 || path.canonicalize()? != path {
        return Err(io::Error::other("stale path"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let locked = lock.metadata()?;
        if (meta.dev(), meta.ino()) != (locked.dev(), locked.ino()) {
            return Err(io::Error::other("file replaced"));
        }
    }
    #[cfg(not(unix))]
    let _ = lock;
    if fs::read(path)? != expected.as_bytes() {
        return Err(io::Error::other("stale content"));
    }
    Ok(())
}

// Only take ownership after create_new/hard_link succeeds.
struct Temporary(PathBuf);
impl Temporary {
    fn retain(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

struct Staged<'a> {
    plan: &'a Plan,
    replacement: File,
    temp: Temporary,
    backup: Option<Temporary>,
}

impl<'a> Staged<'a> {
    fn prepare(plan: &'a Plan) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = format!(
            ".kodama-batch-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = plan.path.with_file_name(format!("{base}.tmp"));
        let mut options = File::options();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut replacement = options.open(&path)?;
        let temp = Temporary(path);
        replacement.try_lock().map_err(io::Error::other)?;
        replacement.write_all(plan.new.as_bytes())?;
        replacement.set_permissions(plan.lock.metadata()?.permissions())?;
        replacement.sync_all()?;
        let backup = plan.path.with_file_name(format!("{base}.bak"));
        fs::hard_link(&plan.path, &backup)?;
        let backup = Temporary(backup);
        verify(&backup.0, &plan.lock, &plan.old)?;
        Ok(Self {
            plan,
            replacement,
            temp,
            backup: Some(backup),
        })
    }

    fn publish(&self) -> io::Result<()> {
        verify(&self.temp.0, &self.replacement, &self.plan.new)?;
        verify(&self.plan.path, &self.plan.lock, &self.plan.old)?;
        fs::rename(&self.temp.0, &self.plan.path)
    }

    fn rollback(&mut self) -> Result<(), String> {
        let backup = self.backup.take().unwrap();
        let result = verify(&self.plan.path, &self.replacement, &self.plan.new)
            .and_then(|_| verify(&backup.0, &self.plan.lock, &self.plan.old))
            .and_then(|_| fs::rename(&backup.0, &self.plan.path));
        if let Err(e) = result {
            let recovery = backup.retain();
            let error = format!(
                "{}: {e}, check backup at {}",
                self.plan.path.display(),
                recovery.display()
            );
            return Err(error);
        }
        Ok(())
    }
}

fn commit(
    files: &[Plan],
    mut checkpoint: impl FnMut(usize) -> io::Result<()>,
) -> Result<(), String> {
    let mut staged = Vec::new();
    for f in files.iter().filter(|f| f.old != f.new) {
        staged.push(
            Staged::prepare(f).map_err(|e| format!("cannot stage {}: {e}", f.path.display()))?,
        );
    }
    for f in files {
        verify(&f.path, &f.lock, &f.old).map_err(|e| format!("{}: {e}", f.path.display()))?;
    }
    let mut published = 0;
    let result = (|| -> io::Result<()> {
        for entry in &staged {
            checkpoint(published)?;
            entry
                .publish()
                .map_err(|e| io::Error::other(format!("{}: {e}", entry.plan.path.display())))?;
            published += 1;
        }
        checkpoint(published)?;
        for entry in &staged {
            verify(&entry.plan.path, &entry.replacement, &entry.plan.new)?;
        }
        for f in files.iter().filter(|f| f.old == f.new) {
            verify(&f.path, &f.lock, &f.old)?;
        }
        Ok(())
    })();
    if let Err(reason) = result {
        let mut failures = Vec::new();
        for entry in staged[..published].iter_mut().rev() {
            if let Err(e) = entry.rollback() {
                failures.push(e);
            }
        }
        if failures.is_empty() {
            return Err(format!(
                "batch aborted, {published} files rolled back: {reason}"
            ));
        }
        return Err(format!(
            "batch aborted ({reason}), recovery required: {}",
            failures.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(name: &str) -> (PathBuf, Vec<Plan>) {
        let dir =
            std::env::temp_dir().join(format!("kodama-transaction-{}-{name}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let files = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.join(name);
                fs::write(&path, "draft").unwrap();
                let (lock, old) = snapshot(&path, BYTE_LIMIT).unwrap();
                Plan {
                    path,
                    lock,
                    old,
                    new: "done".into(),
                }
            })
            .collect();
        (dir, files)
    }
    #[test]
    fn cancellation_after_first_rename_rolls_back() {
        let (dir, files) = fixture("cancel");
        let err = commit(&files, |i| {
            if i == 1 {
                assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "done");
                assert!(snapshot(&dir.join("a"), BYTE_LIMIT).is_err());
                return Err(io::Error::other("cancelled"));
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("cancelled"));
        for f in &files {
            assert_eq!(fs::read_to_string(&f.path).unwrap(), "draft");
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn stale_second_file_aborts_and_preserves_outside_edit() {
        let (dir, files) = fixture("stale");
        let err = commit(&files, |i| {
            if i == 1 {
                fs::write(dir.join("b"), "other")?;
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("stale"));
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "draft");
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "other");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn rollback_conflict_retains_original() {
        let (dir, files) = fixture("conflict");
        let err = commit(&files, |i| {
            if i == 1 {
                fs::write(dir.join("a"), "concurrent")?;
                return Err(io::Error::other("write failure"));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "concurrent");
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "draft");
        let backup = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|f| f.path())
            .find(|p| p.extension().is_some_and(|e| e == "bak"))
            .unwrap();
        assert!(err.contains(&backup.display().to_string()));
        assert_eq!(fs::read_to_string(backup).unwrap(), "draft");
        fs::remove_dir_all(dir).unwrap();
    }
}
