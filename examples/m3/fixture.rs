//! Deterministic M3 fixture and exact-result validator.
//!
//! Standard library only. Builds the miniature crate from embedded strings,
//! applies the expected rename, and validates the exact file set and bytes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const ECHO_RS: &str = "pub mod batch;\npub fn apply_changes(x: i32) -> i32 { x + 1 }\npub fn single(x: i32) -> i32 { apply_changes(x) }\n";

pub const BATCH_RS: &str =
    "use super::apply_changes;\npub fn run(x: i32) -> i32 { apply_changes(x) }\n";

pub const LIB_RS: &str = "pub mod echo;\n#[test]\nfn both_paths() {\n    assert_eq!(echo::single(41), 42);\n    assert_eq!(echo::batch::run(41), 42);\n}\n";

pub const NOTES_TXT: &str = "Historical name: apply_changes\n";

pub const DECOY_COUNT: usize = 16;
pub const DECOY_BYTES: usize = 8 * 1024;

/// Deterministic 8 KiB ASCII decoy body for decoy `n` (0-based).
pub fn decoy_body(n: usize) -> String {
    let mut s = String::with_capacity(DECOY_BYTES);
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ (n as u64).wrapping_mul(0x0100_0000_01b3);
    while s.len() < DECOY_BYTES {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let c = b'a' + (x % 26) as u8;
        s.push(c as char);
    }
    s.truncate(DECOY_BYTES);
    s
}

pub fn decoy_name(n: usize) -> String {
    format!("decoy-{n:02}.txt")
}

/// The exact expected file set and contents after the rename.
pub fn expected_files() -> BTreeMap<PathBuf, String> {
    let mut m = BTreeMap::new();
    m.insert(
        "src/echo.rs".into(),
        ECHO_RS.replace("apply_changes", "apply_replacements"),
    );
    m.insert(
        "src/echo/batch.rs".into(),
        BATCH_RS.replace("apply_changes", "apply_replacements"),
    );
    m.insert("src/lib.rs".into(), LIB_RS.into());
    m.insert("notes.txt".into(), NOTES_TXT.into());
    for n in 0..DECOY_COUNT {
        m.insert(decoy_name(n).into(), decoy_body(n));
    }
    m
}

/// Write the starting fixture into `root` (created if missing).
pub fn write_fixture(root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root.join("src/echo"))?;
    fs::write(root.join("src/echo.rs"), ECHO_RS)?;
    fs::write(root.join("src/echo/batch.rs"), BATCH_RS)?;
    fs::write(root.join("src/lib.rs"), LIB_RS)?;
    fs::write(root.join("notes.txt"), NOTES_TXT)?;
    for n in 0..DECOY_COUNT {
        fs::write(root.join(decoy_name(n)), decoy_body(n))?;
    }
    Ok(())
}

/// Apply the expected rename to both Rust targets.
#[cfg(test)]
fn apply_expected_rename(root: &Path) -> std::io::Result<()> {
    for rel in ["src/echo.rs", "src/echo/batch.rs"] {
        let p = root.join(rel);
        let s = fs::read_to_string(&p)?;
        fs::write(&p, s.replace("apply_changes", "apply_replacements"))?;
    }
    Ok(())
}

/// Collect every regular file under `root` as relative path -> contents.
pub fn collect_files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, String>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                out.insert(rel, fs::read_to_string(&path)?);
            } else {
                return Err(std::io::Error::other(format!(
                    "unexpected file type: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(out)
}

/// Exact-result validation: compare the whole tree against the expected set.
pub fn validate_exact(root: &Path) -> Result<(), String> {
    let actual = collect_files(root).map_err(|e| e.to_string())?;
    let expected = expected_files();
    for (path, want) in &expected {
        match actual.get(path) {
            None => return Err(format!("missing file: {}", path.display())),
            Some(got) if got != want => return Err(format!("changed file: {}", path.display())),
            Some(_) => {}
        }
    }
    for path in actual.keys() {
        if !expected.contains_key(path) {
            return Err(format!("unexpected file: {}", path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
fn temp_root(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("kodama-m3-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir(&root).unwrap();
    root
}

#[test]
fn expected_rename_passes() {
    let root = temp_root("ok");
    write_fixture(&root).unwrap();
    apply_expected_rename(&root).unwrap();
    validate_exact(&root).unwrap();
    let echo = fs::read_to_string(root.join("src/echo.rs")).unwrap();
    assert_eq!(echo.matches("apply_replacements").count(), 2);
    assert_eq!(echo.matches("apply_changes").count(), 0);
    let batch = fs::read_to_string(root.join("src/echo/batch.rs")).unwrap();
    assert_eq!(batch.matches("apply_replacements").count(), 2);
    assert_eq!(batch.matches("apply_changes").count(), 0);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn incomplete_rename_fails() {
    let root = temp_root("partial");
    write_fixture(&root).unwrap();
    let p = root.join("src/echo.rs");
    let s = fs::read_to_string(&p).unwrap();
    fs::write(&p, s.replacen("apply_changes", "apply_replacements", 1)).unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn changed_decoy_fails() {
    let root = temp_root("decoy");
    write_fixture(&root).unwrap();
    apply_expected_rename(&root).unwrap();
    fs::write(root.join(decoy_name(3)), "tampered").unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn unexpected_file_fails() {
    let root = temp_root("extra");
    write_fixture(&root).unwrap();
    apply_expected_rename(&root).unwrap();
    fs::write(root.join("extra.txt"), "x").unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn missing_file_fails() {
    let root = temp_root("missing");
    write_fixture(&root).unwrap();
    apply_expected_rename(&root).unwrap();
    fs::remove_file(root.join("notes.txt")).unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn decoys_are_deterministic_and_sized() {
    for n in 0..DECOY_COUNT {
        let a = decoy_body(n);
        let b = decoy_body(n);
        assert_eq!(a, b);
        assert_eq!(a.len(), DECOY_BYTES);
        assert!(a.is_ascii());
    }
    assert_ne!(decoy_body(0), decoy_body(1));
}

#[cfg(unix)]
#[test]
fn rejects_aliases_and_links() {
    let root = temp_root("aliases");
    write_fixture(&root).unwrap();
    apply_expected_rename(&root).unwrap();
    let alias = root.join(r"src\echo.rs");
    fs::copy(root.join("src/echo.rs"), &alias).unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_file(alias).unwrap();
    std::os::unix::fs::symlink("notes.txt", root.join("link")).unwrap();
    assert!(validate_exact(&root).is_err());
    fs::remove_dir_all(&root).unwrap();
}
