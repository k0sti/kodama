//! Prompt visibility for Echo selections. Rebuilds use the snapshot the agent
//! actually saw. Reopening is the only way to read a newer file version.
use crate::budget::ModelPricing;

#[derive(Clone)]
struct Node {
    path: String,
    text: String,
    pinned: bool,
    age: u8,
}

#[derive(Clone)]
pub struct Context {
    trigger: usize,
    target: usize,
    nodes: Vec<Node>,
    prefix: String,
    rebuilds: usize,
    reads: usize,
    pricing: ModelPricing,
}

impl Default for Context {
    fn default() -> Self {
        Self::new(20 * 1024, 12 * 1024).unwrap()
    }
}

impl Context {
    /// Estimate four bytes per token. max_bytes at render time is a hard ceiling.
    pub fn new(trigger_tokens: usize, target_tokens: usize) -> Result<Self, String> {
        if target_tokens == 0 || target_tokens >= trigger_tokens || trigger_tokens > usize::MAX / 4
        {
            return Err("expected 0 < target tokens < trigger tokens".into());
        }
        Ok(Self {
            trigger: trigger_tokens * 4,
            target: target_tokens * 4,
            nodes: vec![],
            prefix: String::new(),
            rebuilds: 0,
            reads: 4,
            pricing: ModelPricing::DEEPSEEK_V4_1_FLASH,
        })
    }
    pub(crate) fn empty(&self) -> Self {
        Self::new(self.trigger / 4, self.target / 4)
            .unwrap()
            .with_costs(self.pricing, self.reads)
    }
    pub fn with_costs(mut self, pricing: ModelPricing, expected_reads: usize) -> Self {
        self.pricing = pricing;
        self.reads = expected_reads;
        self
    }
    /// Every node in the context: its path, how much of it is left, and its size.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = (&str, &'static str, usize)> {
        self.nodes.iter().map(|n| {
            let state = match n.age {
                _ if n.pinned => "pinned",
                0 => "open",
                1 => "excerpt",
                _ => "faded",
            };
            (n.path.as_str(), state, n.text.len())
        })
    }
    pub(crate) fn limits(&self) -> (usize, usize) {
        (self.trigger, self.target)
    }
    pub fn rebuilds(&self) -> usize {
        self.rebuilds
    }
    pub fn open(&mut self, path: &str, rendered: &str, pin: bool) {
        let pinned = pin || self.nodes.iter().any(|n| n.path == path && n.pinned);
        self.close(path);
        self.nodes.push(Node {
            path: path.into(),
            text: rendered.into(),
            pinned,
            age: 0,
        });
        self.prefix.push_str(rendered);
    }
    pub fn close(&mut self, path: &str) {
        self.nodes.retain(|n| n.path != path)
    }
    pub fn render(&mut self, max_bytes: usize) -> Result<String, String> {
        if self.due(self.prefix.len(), max_bytes) {
            self.rebuild(self.target, max_bytes)?;
        }
        Ok(self.prefix.clone())
    }
    pub(crate) fn target(&self) -> usize {
        self.target
    }
    pub(crate) fn due(&self, total: usize, hard: usize) -> bool {
        if total >= self.trigger || total > hard {
            return true;
        }
        // Price only known redundant bytes (closed or superseded selections).
        // The common four-byte/token and per-million factors cancel.
        let retained: usize = self.nodes.iter().map(|n| n.text.len()).sum();
        let stale = self.prefix.len().saturating_sub(retained);
        let read = self.pricing.cached_input_per_million;
        let miss = (self.pricing.input_per_million - read).max(0.0);
        stale as f64 * read * self.reads as f64 > total.saturating_sub(stale) as f64 * miss
            && stale >= 4096
    }

    pub(crate) fn pin_fits(&self, path: &str, len: usize) -> bool {
        // Leave room under the host ceiling for one 32 KiB open, plus dialogue.
        len + self
            .nodes
            .iter()
            .filter(|n| n.pinned && n.path != path)
            .map(|n| n.text.len())
            .sum::<usize>()
            <= 48 * 1024
    }
    pub(crate) fn protected(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.pinned)
            .map(|n| n.text.len())
            .sum::<usize>()
            + self
                .nodes
                .iter()
                .rev()
                .find(|n| !n.pinned)
                .map_or(0, |n| n.text.len())
    }
    pub(crate) fn rebuild_saved(
        &mut self,
        ages: &mut std::collections::BTreeMap<String, u8>,
    ) -> Result<&str, String> {
        for node in &mut self.nodes {
            node.age = ages.get(&node.path).copied().unwrap_or_default();
        }
        self.rebuild(self.target, 64 * 1024)?;
        *ages = self.nodes.iter().map(|n| (n.path.clone(), n.age)).collect();
        Ok(&self.prefix)
    }
    pub(crate) fn rebuild(&mut self, target: usize, hard: usize) -> Result<&str, String> {
        let required = self.protected();
        if required > hard {
            return Err("Pinned selections and newest node exceed the available context. Close a pin or use a shorter range.".into());
        }
        let mut free = target.min(hard).saturating_sub(required);
        let latest = self.nodes.iter().rposition(|n| !n.pinned);
        for (i, node) in self.nodes.iter_mut().enumerate().rev() {
            if node.pinned || Some(i) == latest {
                continue;
            }
            node.age = node.age.saturating_add(1);
            // No model calls for summaries. Keep a labelled UTF-8 excerpt,
            // then just the path, then omit the node until explicitly reopened.
            if node.age == 1 {
                let end = node.text.floor_char_boundary(node.text.len().min(128));
                let excerpt = format!("[excerpt] {} ...\n", &node.text[..end]);
                if excerpt.len() < node.text.len() {
                    node.text = excerpt;
                }
            }
            if node.age >= 2 || node.text.len() > free {
                node.age = node.age.max(2);
                node.text = format!("[faded] {}\n", node.path);
            }
            if node.text.len() > free {
                node.age = 3;
            }
            if node.age < 3 {
                free -= node.text.len();
            }
        }
        self.nodes.retain(|n| n.age < 3);
        self.prefix.clear();
        for pinned in [true, false] {
            for n in self.nodes.iter().filter(|n| n.pinned == pinned) {
                self.prefix.push_str(&n.text);
            }
        }
        self.rebuilds += 1;
        Ok(&self.prefix)
    }
}
