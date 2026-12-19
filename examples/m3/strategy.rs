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
    /// Tree arm: active view; `open` order is recency order.
    view: View,
    /// Number of overflow/compaction events.
    pub rebuilds: usize,
}

impl Context {
    pub fn new(arm: Arm) -> Self {
        Self {
            arm,
            log: VecDeque::new(),
            view: View::default(),
            rebuilds: 0,
        }
    }

    /// Open `path` under `root`, adding its rendered content to the context.
    pub fn open(&mut self, root: &Path, path: &str) -> Result<(), String> {
        match self.arm {
            Arm::Flat => {
                let mut view = View::default();
                view.select(path, false);
                self.log.push_back(view.render(root)?);
            }
            Arm::Tree => self.view.select(path, false),
        }
        Ok(())
    }

    /// Close `path`, marking it in the flat log or removing it from the view.
    pub fn close(&mut self, path: &str) {
        match self.arm {
            Arm::Flat => self.log.push_back(format!("[closed] {path}\n")),
            Arm::Tree => self.view.close(path),
        }
    }

    /// Render the current context, compacting on overflow past `limit`.
    pub fn render(&mut self, root: &Path, limit: usize) -> Result<String, String> {
        match self.arm {
            Arm::Flat => self.render_flat(limit),
            Arm::Tree => self.render_tree(root, limit),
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

    fn render_tree(&mut self, root: &Path, limit: usize) -> Result<String, String> {
        let mut text = self.view.render(root)?;
        if text.len() <= limit {
            return Ok(text);
        }
        self.rebuilds += 1;
        // Evict least recent nodes while over limit, keeping at least one.
        while text.len() > limit && self.view.open.len() > 1 {
            let oldest = self.view.open[0].path.clone();
            self.view.close(&oldest);
            text = self.view.render(root)?;
        }
        if text.len() > limit {
            return Err(format!("single node exceeds limit ({})", text.len()));
        }
        Ok(text)
    }
}

fn join(log: &VecDeque<String>) -> String {
    log.iter().map(String::as_str).collect()
}
