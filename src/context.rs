//! A view is ordered selection state, independent of the model transcript.
pub mod mounted;
use crate::echo::resolve_existing_in_root;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use syn::{spanned::Spanned, visit::Visit};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct View {
    pub pinned: Vec<String>,
    pub open: Vec<Node>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub path: String,
    #[serde(default = "one")]
    pub depth: usize,
    #[serde(default)]
    pub filter: Option<String>,
}
fn one() -> usize {
    1
}
impl Node {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.into(),
            depth: 1,
            filter: None,
        }
    }
}

impl View {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_saphyr::from_str(text).map_err(|e| e.to_string())
    }
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| e.to_string())
    }
    pub fn close(&mut self, id: &str) {
        self.pinned.retain(|p| p != id);
        self.open.retain(|n| n.path != id);
    }
    pub fn select(&mut self, id: &str, pin: bool) {
        let pinned = pin || self.pinned.iter().any(|p| p == id);
        self.close(id);
        if pinned {
            self.pinned.push(id.into())
        } else {
            self.open.push(Node::new(id))
        }
    }
    pub fn render(&self, root: &Path) -> Result<String, String> {
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let mut output = String::new();
        for p in &self.pinned {
            output.push_str(&Node::new(p).load(&root)?.render(p, "pinned"));
        }
        for node in &self.open {
            output.push_str(&node.load(&root)?.render(&node.path, "open"));
        }
        Ok(output)
    }
}

pub(crate) struct Selection {
    pub text: String,
    pub snapshot: Option<(PathBuf, String)>,
}
impl Selection {
    pub fn render(&self, id: &str, state: &str) -> String {
        let tokens = self.text.chars().count().div_ceil(4);
        format!("[{state}] {id} (~{tokens} tokens)\n{}\n", self.text)
    }
}

impl Node {
    pub(crate) fn load(&self, root: &Path) -> Result<Selection, String> {
        let (file, anchor) = self
            .path
            .split_once('#')
            .map_or((self.path.as_str(), None), |(p, a)| (p, Some(a)));
        let target = resolve_existing_in_root(root, file)?;
        let mut selection = if target.is_dir() {
            if anchor.is_some() || self.depth > 16 {
                return Err("invalid directory anchor or depth".into());
            }
            let mut rows = Vec::new();
            list(root, &target, self.depth, &mut rows)?;
            Selection {
                text: rows.join("\n"),
                snapshot: None,
            }
        } else {
            if !target.is_file() {
                return Err(format!("not a regular file: {file}"));
            }
            let source = fs::read_to_string(&target).map_err(|e| format!("{file}: {e}"))?;
            let text = match anchor {
                Some(a) => part(&source, a, target.extension().and_then(|s| s.to_str()))
                    .map_err(|e| format!("{}: {e}", self.path))?,
                None => source.clone(),
            };
            Selection {
                text,
                snapshot: Some((target, source)),
            }
        };
        if let Some(filter) = &self.filter {
            selection.text = selection
                .text
                .lines()
                .filter(|l| l.contains(filter))
                .collect::<Vec<_>>()
                .join("\n");
        }
        Ok(selection)
    }
}

fn list(root: &Path, dir: &Path, depth: usize, rows: &mut Vec<String>) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    let summary = dir.join(".summary");
    let summary = if summary.is_file() && !summary.is_symlink() {
        fs::read_to_string(summary).map_err(|e| e.to_string())?
    } else {
        String::new()
    };
    let descriptions: BTreeMap<_, _> = summary
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .collect();
    let mut entries = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let kind = e.file_type().map_err(|e| e.to_string())?;
        if kind.is_symlink() || e.file_name() == ".summary" || e.file_name() == ".git" {
            continue;
        }
        let path = e.path();
        let suffix = if kind.is_dir() { "/" } else { "" };
        let key = format!("{}{suffix}", e.file_name().to_string_lossy());
        let mut row = format!(
            "{}{suffix}",
            path.strip_prefix(root)
                .map_err(|e| e.to_string())?
                .display()
        );
        if let Some(desc) = descriptions.get(key.as_str()) {
            row.push_str("  ");
            row.push_str(desc.trim());
        }
        rows.push(row);
        if kind.is_dir() {
            list(root, &path, depth - 1, rows)?;
        }
    }
    Ok(())
}

/// The part of a text an anchor names. JSON also opens by pointer: `#/items/0`.
pub(crate) fn part(source: &str, anchor: &str, ext: Option<&str>) -> Result<String, String> {
    if anchor.starts_with('/')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(source)
    {
        let found = value
            .pointer(anchor)
            .ok_or_else(|| format!("no JSON value at {anchor}"))?;
        return Ok(match found {
            serde_json::Value::String(text) => text.clone(),
            other => serde_json::to_string_pretty(other).map_err(|e| e.to_string())?,
        });
    }
    section(source, anchor, ext)
}

/// A text that fits in one node, or its start and how to open the rest.
pub(crate) fn outline(path: &str, text: &str) -> String {
    const WHOLE: usize = 24 * 1024;
    if text.len() <= WHOLE {
        return text.into();
    }
    let head = &text[..text.floor_char_boundary(8 * 1024)];
    let mut out = format!(
        "{head}\n[First {} of {} bytes, {} lines. Open '{path}#L1-200' or search it with find_lines.",
        head.len(),
        text.len(),
        text.lines().count()
    );
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => {
            let keys: Vec<_> = map.keys().take(40).map(|k| format!("#/{k}")).collect();
            out.push_str(&format!(" JSON parts: {}", keys.join(" ")));
        }
        Ok(serde_json::Value::Array(items)) => {
            out.push_str(&format!(" JSON parts: #/0 to #/{}", items.len() - 1));
        }
        _ => {}
    }
    out + "]"
}

fn section(source: &str, anchor: &str, ext: Option<&str>) -> Result<String, String> {
    Ok(source[section_range(source, anchor, ext)?].to_string())
}

pub(crate) fn section_range(
    source: &str,
    anchor: &str,
    ext: Option<&str>,
) -> Result<std::ops::Range<usize>, String> {
    let lines: Vec<_> = source.lines().collect();
    let mut offsets = vec![0];
    for line in source.split_inclusive('\n') {
        offsets.push(offsets.last().unwrap() + line.len());
    }
    let range = |start: usize, end: usize| {
        let last = offsets[end - 1];
        offsets[start]..last + lines[end - 1].len()
    };
    if let Some(raw) = anchor.strip_prefix('L') {
        let (a, b) = raw.split_once('-').unwrap_or((raw, raw));
        if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
            if a == 0 || b < a || b > lines.len() {
                return Err(format!("invalid line range ({} lines)", lines.len()));
            }
            return Ok(range(a - 1, b));
        }
    }
    if ext == Some("rs") {
        let name = anchor.strip_prefix("fn ").ok_or("expected fn NAME")?;
        let file = syn::parse_file(source).map_err(|e| e.to_string())?;
        let mut functions = Functions {
            name,
            spans: vec![],
        };
        functions.visit_file(&file);
        let [span] = functions.spans.as_slice() else {
            return Err("missing or ambiguous function".into());
        };
        let bytes = span.byte_range();
        if source.get(bytes.clone()).is_none()
            || source.get(bytes.clone()) != span.source_text().as_deref()
        {
            return Err("function source unavailable".into());
        }
        return Ok(bytes);
    }
    if !matches!(ext, Some("md" | "markdown")) {
        return Err("expected #Lstart-end".into());
    }
    let mut headings = vec![];
    let mut fence = None;
    for (i, line) in lines.iter().enumerate() {
        let text = line.trim_start_matches(' ');
        if line.len() - text.len() > 3 {
            continue;
        }
        if let Some((marker, width)) = fence {
            let rest = text.trim_start_matches(marker);
            if text.len() - rest.len() >= width && rest.trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ ('`' | '~')) = text.chars().next() {
            let width = text.len() - text.trim_start_matches(marker).len();
            if width >= 3 {
                fence = Some((marker, width));
            }
            continue;
        }
        let title = text.trim_start_matches('#');
        let level = text.len() - title.len();
        if (1..=6).contains(&level) && title.starts_with(char::is_whitespace) {
            headings.push((i, level, title.trim()));
        }
    }
    let mut matches = headings.iter().filter(|h| h.2 == anchor);
    let &(start, level, _) = matches.next().ok_or("missing heading")?;
    if matches.next().is_some() {
        return Err("ambiguous heading".into());
    }
    let end = headings
        .iter()
        .find(|h| h.0 > start && h.1 <= level)
        .map_or(lines.len(), |h| h.0);
    Ok(range(start, end))
}

struct Functions<'a> {
    name: &'a str,
    spans: Vec<proc_macro2::Span>,
}
impl<'ast> Visit<'ast> for Functions<'_> {
    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        if f.sig.ident == self.name {
            self.spans.push(f.span());
        }
        syn::visit::visit_item_fn(self, f);
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if f.sig.ident == self.name {
            self.spans.push(f.span());
        }
        syn::visit::visit_impl_item_fn(self, f);
    }
}
