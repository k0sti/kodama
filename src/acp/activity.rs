//! One transient ACP status row per Echo turn. Never part of model history.
use super::{JsonRpcWriter, Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub(super) struct Activity {
    id: String,
    start: Instant,
    round: usize,
    limit: usize,
    retries: usize,
    cost: f64,
    opened: bool,
}

impl Activity {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: format!("kodama-turn-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            start: Instant::now(),
            round: 0,
            limit: 0,
            retries: 0,
            cost: 0.0,
            opened: false,
        }
    }
    pub fn round(&mut self, w: &JsonRpcWriter, sid: &str, number: usize, limit: usize) {
        self.round = number;
        self.limit = limit;
        self.update(w, sid, "model", "Waiting for model", "in_progress");
    }
    pub fn retry(&mut self, w: &JsonRpcWriter, sid: &str, reason: &str) {
        self.retries += 1;
        self.update(w, sid, "retry", reason, "in_progress");
    }
    pub fn charge(&mut self, w: &JsonRpcWriter, sid: &str, amount: f64) {
        self.cost += amount;
        if self.opened {
            self.update(w, sid, "echo", "Processing response", "in_progress");
        }
    }
    pub fn progress(&mut self, w: &JsonRpcWriter, sid: &str, text: &str) {
        if w.notices {
            w.send_session_update(
                sid,
                json!({"sessionUpdate":"notice","severity":"info","title":text}),
            );
        } else {
            self.update(w, sid, "progress", text, "in_progress");
        }
    }
    pub fn finish(&mut self, w: &JsonRpcWriter, sid: &str, reason: &str) {
        if !self.opened {
            return;
        }
        let (label, status) = match reason {
            "end_turn" => ("Finished", "completed"),
            "cancelled" => ("Cancelled", "failed"),
            "max_turn_requests" => ("Turn stopped", "failed"),
            _ => ("Stopped", "failed"),
        };
        self.update(w, sid, "end", label, status);
    }
    fn update(&mut self, w: &JsonRpcWriter, sid: &str, phase: &str, label: &str, status: &str) {
        let elapsed = self.start.elapsed();
        let mut title = format!(
            "{label} · {}/{} · {:.1}s · \u{24}{:.6}",
            self.round,
            self.limit,
            elapsed.as_secs_f64(),
            self.cost
        );
        if self.retries > 0 {
            title.push_str(&format!(" · retries {}", self.retries));
        }
        let mut update = json!({
            "sessionUpdate": if self.opened{"tool_call_update"}else{"tool_call"},
            "toolCallId": self.id,"title":title,"status":status,
            "_meta":{"kodama.dev/activity":{"phase":phase,"label":label,"round":self.round,"limit":self.limit,"retries":self.retries,"elapsed_ms":elapsed.as_millis(),"turn_usd":self.cost}}
        });
        if !self.opened {
            update["kind"] = Value::from("other");
            update["name"] = Value::from("kodama_turn");
            self.opened = true;
        }
        w.send_session_update(sid, update);
    }
}
