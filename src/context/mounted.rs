//! A host can mount independent roots and virtual nodes in one Echo view.
//! Only the host chooses mounts. The selection, filtering and rendering stay here.
use super::{Node, Selection, View};
use crate::{echo::resolve_existing_in_root, fading::Context};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Saved {
    view: View,
    ages: BTreeMap<String, u8>,
}

#[derive(Deserialize)]
pub struct Request {
    roots: BTreeMap<String, PathBuf>,
    pinned: Vec<(String, String)>,
    folded: Vec<(String, String)>,
    saved: Saved,
    command: String,
    input: Value,
}

impl Request {
    fn load(&self, n: &Node, pin: bool) -> Result<(Selection, bool), String> {
        let id = &n.path;
        if let Some((_, body)) = self.pinned.iter().find(|(path, _)| path == id) {
            return Ok((
                Selection {
                    text: body.clone(),
                    snapshot: None,
                },
                false,
            ));
        }
        let parent = format!("{id}/");
        let children: Vec<_> = self
            .pinned
            .iter()
            .map(|(p, _)| p)
            .chain(self.roots.keys())
            .filter(|p| p.starts_with(&parent))
            .collect();
        if !children.is_empty() {
            let text = children
                .into_iter()
                .filter(|p| n.filter.as_ref().is_none_or(|f| p.contains(f)))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                return Err("nothing found".into());
            }
            return Ok((
                Selection {
                    text,
                    snapshot: None,
                },
                true,
            ));
        }
        let (prefix, dir) = self
            .roots
            .iter()
            .filter(|(p, _)| id == *p || id.starts_with(&format!("{p}/")))
            .max_by_key(|(p, _)| p.len())
            .ok_or("Unknown root. Use open_repo to mount another repository.")?;
        if id == "me/inbox" && !dir.exists() {
            return Ok((
                Selection {
                    text: "No inbox files.".to_owned(),
                    snapshot: None,
                },
                true,
            ));
        }
        let root = dir.canonicalize().map_err(|e| e.to_string())?;
        let rel = id.strip_prefix(prefix).unwrap().trim_start_matches('/');
        let rel = if rel.is_empty() { "." } else { rel };
        let file = rel.split('#').next().unwrap();
        if file.split('/').any(|p| {
            matches!(p, ".git" | "target" | "node_modules" | ".." | "") || p.starts_with(".env")
        }) {
            return Err("Excluded path".into());
        }
        let target = resolve_existing_in_root(&root, file)?;
        let canonical = target.strip_prefix(&root).map_err(|_| "Outside mount")?;
        if canonical.components().any(|c| {
            let p = c.as_os_str().to_string_lossy();
            matches!(p.as_ref(), ".git" | "target" | "node_modules") || p.starts_with(".env")
        }) {
            return Err("Excluded target".into());
        }
        if target.is_file() && target.metadata().map_err(|e| e.to_string())?.len() > 2_000_000 {
            return Err("Large file. Use a scoped command instead.".into());
        }
        let mut local = n.clone();
        local.path = rel.to_owned();
        local.depth = 1;
        let mut selection = local.load(&root)?;
        if target.is_dir() {
            selection.text = selection
                .text
                .lines()
                .filter(|l| !l.ends_with("target/") && !l.ends_with("node_modules/"))
                .take(100)
                .map(|l| format!("{prefix}/{l}"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if n.filter.is_some() && selection.text.is_empty() {
            return Err("nothing found".into());
        }
        // Two pins plus the newest open must fit the next prompt even
        // after their files grow. Leave room for host pins, state and reply.
        let limit = if pin { 5200 } else { 14000 };
        if selection.text.len() > limit {
            selection
                .text
                .truncate(selection.text.floor_char_boundary(limit - 100));
            selection
                .text
                .push_str("\n[clipped: select #Lstart-end or filter]");
        }
        Ok((selection, target.is_dir()))
    }

    pub fn render(mut self) -> Result<Value, String> {
        let rebuild = self.command == "rebuild";
        let mut rows = vec![];
        let mut text = String::new();
        if !rebuild {
            let path = self.input["path"]
                .as_str()
                .ok_or("Expected path")?
                .trim_end_matches('/')
                .to_owned();
            if path
                .split('#')
                .next()
                .unwrap()
                .split('/')
                .any(|p| matches!(p, "" | "." | ".."))
                || path.len() > 400
                || path.chars().any(char::is_control)
            {
                return Err("Invalid path".into());
            }
            let fixed = self.pinned.iter().any(|(p, _)| p == &path);
            if fixed && self.command == "close" {
                return Err("Protected pin".into());
            }
            let mut node = Node::new(&path);
            node.filter = self.input["filter"].as_str().map(String::from);
            if self.command == "search" && node.filter.as_deref().is_none_or(str::is_empty) {
                return Err("Search needs a literal filter".into());
            }
            let view = &mut self.saved.view;
            let pin = fixed || self.command == "pin" || view.pinned.contains(&path);
            if pin && node.filter.is_some() {
                return Err("Use a separate unpinned selection for a filter".into());
            }
            if self.command == "close" {
                if !view.pinned.contains(&path) && !view.open.iter().any(|n| n.path == path) {
                    return Err("Not open".into());
                }
                view.close(&path);
                self.saved.ages.remove(&path);
                rows.push(row(&path, "closed", "", false));
                text = format!("[closed] {path} (removed on rebuild)\n");
            } else {
                if !fixed {
                    view.select(&path, pin);
                    if view.pinned.len() > 2 {
                        return Err("Close another pin first (2 extra pins)".into());
                    }
                    if view.open.len() + view.pinned.len() > 10 {
                        // Same order as fading. Keep all pins and make room for this selection.
                        let oldest = view.open.remove(0).path;
                        self.saved.ages.remove(&oldest);
                        rows.push(row(&oldest, "dropped", "", false));
                        text.push_str(&format!("[dropped] {oldest} (oldest selection)\n"));
                    }
                    if !pin {
                        *view.open.last_mut().unwrap() = node.clone()
                    }
                    self.saved.ages.remove(&path);
                }
                let (s, dir) = self.load(&node, pin)?;
                let state = if pin { "pinned" } else { "open" };
                rows.push(row(&path, state, &s.text, dir));
                text.push_str(&s.render(&path, state));
            }
        } else {
            for (p, body) in &self.pinned {
                rows.push(row(p, "pinned", body, false));
                text.push_str(
                    &Selection {
                        text: body.clone(),
                        snapshot: None,
                    }
                    .render(p, "pinned"),
                );
            }
            let mut ctx = Context::default();
            let mut loaded = vec![];
            let view = &self.saved.view;
            for (n, pin) in view
                .pinned
                .iter()
                .map(|p| (Node::new(p), true))
                .chain(view.open.iter().cloned().map(|n| (n, false)))
            {
                let p = &n.path;
                let Ok((s, dir)) = self.load(&n, pin) else {
                    rows.push(row(p, "dropped", "", false));
                    continue;
                };
                ctx.open(p, &s.render(p, if pin { "pinned" } else { "open" }), pin);
                loaded.push((n, s, dir));
            }
            text.push_str(ctx.rebuild_saved(&mut self.saved.ages)?);
            for (n, s, dir) in loaded {
                let p = &n.path;
                let state = match self.saved.ages.get(p) {
                    None => "dropped",
                    Some(0) if view.pinned.contains(p) => "pinned",
                    Some(0) => "open",
                    _ => "folded",
                };
                rows.push(row(p, state, &s.text, dir));
            }
            for (p, summary) in &self.folded {
                if !rows.iter().any(|r| r["path"] == *p) {
                    rows.push(row(p, "folded", summary, true));
                    text.push_str(
                        &Selection {
                            text: summary.clone(),
                            snapshot: None,
                        }
                        .render(p, "folded"),
                    );
                }
            }
            self.saved
                .view
                .open
                .retain(|n| self.saved.ages.contains_key(&n.path));
            self.saved
                .view
                .pinned
                .retain(|p| self.saved.ages.contains_key(p));
        }
        Ok(json!({"text":text,"rows":rows,"saved":self.saved}))
    }
}

fn row(path: &str, state: &str, body: &str, dir: bool) -> Value {
    json!({"path":path,"state":state,"kind":if dir{"directory"}else{"file"},
        "size":body.len(),"summary":body.lines().next().unwrap_or("").chars().take(100).collect::<String>(),"body":body})
}

#[test]
fn over_capacity_drops_oldest_unpinned_selection() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let mut saved = json!({});
    for i in 0..11 {
        let path = format!("src/context.rs#L1-{}", i + 1);
        let request: Request = serde_json::from_value(json!({
            "roots":{"repo":dir},"pinned":[],"folded":[],"saved":saved,
            "command":if i==0 {"pin"} else {"open"},"input":{"path":format!("repo/{path}")}
        }))
        .unwrap();
        let result = request.render().unwrap();
        if i == 10 {
            assert_eq!(result["rows"][0]["path"], "repo/src/context.rs#L1-2");
            assert_eq!(result["rows"][0]["state"], "dropped");
            assert_eq!(
                result["saved"]["view"]["pinned"][0],
                "repo/src/context.rs#L1-1"
            );
        }
        saved = result["saved"].clone();
    }
}
