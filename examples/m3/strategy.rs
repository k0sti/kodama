//! M3 context strategies: flat growing log vs Kodama tree view.
//!
//! Standard library plus `kodama::context::View`. No extra dependencies.

use kodama::context::View;
use std::collections::VecDeque;
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub enum Arm {
    Flat,
    Tree,
}

pub struct Context {
    arm: Arm,
    /// Flat arm: append-only log of rendered entries and close markers.
    log: VecDeque<String>,
    tree: kodama::fading::Context,
    /// Number of overflow/compaction events.
    pub rebuilds: usize,
}

impl Context {
    pub fn new(arm: Arm) -> Self {
        Self {
            arm,
            log: VecDeque::new(),
            tree: kodama::fading::Context::new(4096, 2560).unwrap(),
            rebuilds: 0,
        }
    }

    /// Open `path` under `root`, adding its rendered content to the context.
    pub fn open(&mut self, root: &Path, path: &str) -> Result<(), String> {
        let mut view = View::default();
        view.select(path, false);
        let text = view.render(root)?;
        match self.arm {
            Arm::Flat => self.log.push_back(text),
            Arm::Tree => self.tree.open(path, &text, false),
        }
        Ok(())
    }

    /// Close `path`, marking it in the flat log or removing it from the view.
    pub fn close(&mut self, path: &str) {
        match self.arm {
            Arm::Flat => self.log.push_back(format!("[closed] {path}\n")),
            Arm::Tree => self.tree.close(path),
        }
    }

    /// Render the current context, compacting on overflow past `limit`.
    pub fn render(&mut self, _root: &Path, limit: usize) -> Result<String, String> {
        match self.arm {
            Arm::Flat => self.render_flat(limit),
            Arm::Tree => {
                let text = self.tree.render(limit)?;
                self.rebuilds = self.tree.rebuilds();
                Ok(text)
            }
        }
    }

    fn render_flat(&mut self, limit: usize) -> Result<String, String> {
        let mut text = join(&self.log);
        if text.len() <= limit {
            return Ok(text);
        }
        self.rebuilds += 1;
        let half = limit / 2;
        // Drop oldest entries until half the budget remains; always keep newest.
        while text.len() > half && self.log.len() > 1 {
            self.log.pop_front();
            text = join(&self.log);
        }
        if text.len() > limit {
            return Err(format!("single entry exceeds limit ({})", text.len()));
        }
        Ok(text)
    }
}

fn join(log: &VecDeque<String>) -> String {
    log.iter().map(String::as_str).collect()
}
