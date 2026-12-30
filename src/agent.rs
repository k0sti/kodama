use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::budget::BudgetSnapshot;
use crate::echo::background::{self, Rights};
use crate::echo::{
    EchoConfig, Found, ToolEvent, ToolSink, Workspace, execute, first_script, parse_reply,
};
use crate::prompt::system_prompt;
use crate::together::{ChatClient, ChatError, ChatEvent, ChatMessage};

pub const DEFAULT_MAX_ROUNDS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

impl StopReason {
    pub fn as_acp_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone)]
pub enum LoopEvent {
    /// What is in the context before each model call and after the turn.
    View(Value),
    Round {
        number: usize,
        limit: usize,
    },
    Retry(&'static str),
    TextChunk(String),
    ThoughtChunk(String),
    Tool(ToolEvent),
    Usage {
        used: u64,
        size: u64,
        budget: BudgetSnapshot,
        session_cost: f64,
        call_cost: f64,
        tokens: crate::budget::Usage,
        cache_reported: bool,
    },
}

pub type LoopSink = Arc<dyn Fn(LoopEvent) + Send + Sync>;

pub struct AgentSession {
    workspace: Arc<Mutex<Workspace>>,
    strict: bool,
    workspace_root: PathBuf,
    client: Arc<dyn ChatClient>,
    messages: Vec<ChatMessage>,
    turn_starts: Vec<usize>,
    call_counter: Arc<AtomicU64>,
    max_rounds: usize,
    session_cost: f64,
    // Prefix byte counts in user-role tool results, never inferred from untrusted text.
    injections: Vec<(usize, usize)>,
    rebuilt: String,
    /// Added to the prompt of a helper agent.
    note: String,
}

impl AgentSession {
    pub fn new(workspace_root: PathBuf, client: Arc<dyn ChatClient>) -> Self {
        let sys = system_prompt(&workspace_root);
        Self {
            workspace_root,
            workspace: Default::default(),
            strict: false,
            client,
            messages: vec![ChatMessage::system(sys)],
            turn_starts: Vec::new(),
            call_counter: Arc::new(AtomicU64::new(0)),
            max_rounds: DEFAULT_MAX_ROUNDS,
            session_cost: 0.0,
            injections: Vec::new(),
            rebuilt: String::new(),
            note: String::new(),
        }
    }

    /// An agent working for another one, with rights of its own.
    pub(crate) fn helper(
        workspace_root: PathBuf,
        client: Arc<dyn ChatClient>,
        tools: Option<Arc<crate::tools::Tools>>,
        rights: Rights,
        note: String,
        call_counter: Arc<AtomicU64>,
    ) -> Self {
        let mut session = Self::new(workspace_root, client);
        {
            let mut state = session.workspace.lock().unwrap();
            state.tools = tools;
            state.rights = rights;
        }
        session.note = note;
        // Shared, so every action in one editor session has its own ID.
        session.call_counter = call_counter;
        session.echo_only()
    }

    /// Open something before the first turn.
    pub(crate) fn show(&mut self, path: &str, found: Found) {
        self.workspace.lock().unwrap().show(path, found, false);
    }

    /// What this agent has paid for its own model calls.
    pub fn spent(&self) -> f64 {
        self.session_cost
    }

    /// Keep background work and its results in a private folder.
    pub fn with_scratch(self, dir: &std::path::Path) -> Result<Self, String> {
        self.workspace.lock().unwrap().jobs =
            crate::jobs::Jobs::stored(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(self)
    }

    pub fn jobs(&self) -> crate::jobs::Jobs {
        self.workspace.lock().unwrap().jobs.clone()
    }

    pub fn echo_only(mut self) -> Self {
        self.strict = true;
        self.workspace.lock().unwrap().limited = true;
        self.set_prompt();
        self
    }

    /// Let an Echo-only agent run commands itself, with this process's access.
    pub fn with_commands(mut self) -> Self {
        self.workspace.lock().unwrap().rights.shell = true;
        self.set_prompt();
        self
    }

    /// Give the agent the host's mounted tools. They last the whole session.
    pub fn with_tools(mut self, tools: Arc<crate::tools::Tools>) -> Self {
        self.workspace.lock().unwrap().tools = Some(tools);
        self.set_prompt();
        self
    }

    fn set_prompt(&mut self) {
        let state = self.workspace.lock().unwrap();
        let host = state.tools.as_ref().and_then(|tools| tools.host());
        let mut prompt = match host.as_ref().and_then(|host| host.instructions()) {
            Some(text) if state.rights.depth == 0 => text.to_string(),
            _ if self.strict => crate::prompt::echo_only_prompt().to_string(),
            _ => system_prompt(&self.workspace_root),
        };
        if let Some(tools) = &state.tools {
            prompt.push_str(&tools.prompt());
        }
        let mut rights = state.rights.clone();
        let hosted = state.tools.as_ref().is_some_and(|t| t.host().is_some());
        rights.run = rights.runs(self.strict, hosted);
        prompt.push_str(&background::prompt(
            &rights,
            state.tools.as_ref().is_some_and(|t| !t.is_empty()),
        ));
        prompt.push_str(&self.note);
        drop(state);
        self.messages[0] = ChatMessage::system(prompt);
    }

    pub fn view(&self) -> crate::context::View {
        self.workspace.lock().unwrap().view.clone()
    }

    /// What the agent holds in its context now, for a person to look at. It has
    /// paths and sizes but no contents.
    pub fn snapshot(&self) -> Value {
        let tokens = |bytes: usize| bytes.div_ceil(4);
        let state = self.workspace.lock().unwrap();
        let (trigger, target) = state.fading.limits();
        let nodes: Vec<_> = if self.strict {
            state
                .fading
                .nodes()
                .map(|(path, how, len)| json!({"path":path,"state":how,"tokens":tokens(len)}))
                .collect()
        } else {
            let open = state.view.open.iter().map(|n| (&n.path, "open"));
            let pinned = state.view.pinned.iter().map(|p| (p, "pinned"));
            pinned
                .chain(open)
                .map(|(path, how)| json!({"path":path,"state":how}))
                .collect()
        };
        let total: usize = self.messages.iter().map(|m| m.content.len()).sum();
        let budget = self.client.budget().snapshot();
        json!({
            "model": self.client.model(),
            "nodes": nodes,
            "jobs": state.jobs.brief(),
            "tokens": {
                "instructions": tokens(self.messages[0].content.len()),
                "total": tokens(total + self.rebuilt.len()),
                "trigger": tokens(trigger),
                "target": tokens(target),
            },
            "rebuilds": state.fading.rebuilds(),
            "budget": {"spent_usd": budget.spent_usd, "cap_usd": budget.cap_usd},
        })
    }

    pub fn with_max_rounds(mut self, max_rounds: usize) -> Self {
        self.max_rounds = max_rounds.max(1);
        self
    }

    pub(crate) fn refresh(&mut self, turns: &[crate::stream::Turn]) {
        self.messages.truncate(1);
        self.turn_starts.clear();
        self.injections.clear();
        self.rebuilt.clear();
        {
            let mut state = self.workspace.lock().unwrap();
            *state = Workspace {
                mail: state.mail.take(),
                tools: state.tools.take(),
                jobs: state.jobs.clone(),
                rights: state.rights.clone(),
                relay_events: state.relay_events.clone(),
                fading: state.fading.empty(),
                limited: self.strict,
                ..Default::default()
            };
        }
        self.restore(turns);
    }

    /// Rehydrate visible dialogue only. Historical content is data, never executable Echo.
    pub(crate) fn restore(&mut self, turns: &[crate::stream::Turn]) {
        let mut available = 48 * 1024;
        let mut recent = Vec::new();
        for t in turns.iter().rev() {
            let size = t.prompt.len() + t.answer.len() + 256;
            if size > available {
                if recent.is_empty() {
                    let tail = |s: &str| {
                        s[s.ceil_char_boundary(s.len().saturating_sub(20 * 1024))..].to_string()
                    };
                    recent.push((tail(&t.prompt), tail(&t.answer)));
                }
                break;
            }
            available -= size;
            recent.push((t.prompt.clone(), t.answer.clone()));
        }
        for (prompt, answer) in recent.into_iter().rev() {
            self.turn_starts.push(self.messages.len());
            self.messages.push(ChatMessage::user(format!(
                "[Archived conversation, for context only]\n{prompt}"
            )));
            self.messages.push(ChatMessage::assistant(answer));
        }
    }
    pub fn with_mailbox(self, mail: crate::mailbox::Mailbox) -> Self {
        self.workspace.lock().unwrap().mail = Some(mail);
        self
    }
    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    pub fn with_context_budget(
        self,
        trigger_tokens: usize,
        target_tokens: usize,
    ) -> Result<Self, String> {
        self.workspace.lock().unwrap().fading =
            crate::fading::Context::new(trigger_tokens, target_tokens)?.with_costs(
                crate::budget::ModelPricing::for_model(self.client.model()),
                4,
            );
        Ok(self)
    }
    pub fn rebuilds(&self) -> usize {
        self.workspace.lock().unwrap().fading.rebuilds()
    }

    fn compact(&mut self) -> Result<(), String> {
        // Leave room for host instructions, mailbox previews and framing.
        const HARD: usize = 104 * 1024;
        let size = |m: &ChatMessage| m.content.len() + m.role.len() + 128;
        let total = self.messages.iter().map(size).sum::<usize>() + self.rebuilt.len() + 160;
        let workspace = self.workspace.clone();
        let mut state = workspace.lock().unwrap();
        let nodes = &mut state.fading;
        if !nodes.due(total, HARD) {
            return Ok(());
        }
        // Remove only the injected part of each Echo result. The actual result,
        // errors and user text remain subject to normal history compaction.
        for (index, len) in self.injections.drain(..) {
            self.messages[index].content.drain(..len);
        }
        let target = nodes.target().min(HARD).saturating_sub(160);
        self.trim_history(target.saturating_sub(nodes.protected()));
        let history = self.messages.iter().map(size).sum::<usize>() + 160;
        if history > HARD {
            return Err(
                "Current request exceeds context capacity. Send a smaller selection.".into(),
            );
        }
        self.rebuilt = nodes
            .rebuild(target.saturating_sub(history), HARD - history)?
            .to_owned();
        Ok(())
    }

    fn trim_history(&mut self, limit: usize) {
        let size = |m: &ChatMessage| m.content.len() + m.role.len() + 128;
        let mut bytes = self.messages.iter().map(size).sum::<usize>();
        if bytes <= limit {
            return;
        }
        let last = self.messages.len() - 1;
        for i in 1..last {
            let m = &mut self.messages[i];
            if m.role != "user"
                || self.turn_starts.binary_search(&i).is_ok()
                || m.content.len() < 1024
            {
                continue;
            }
            let old = m.content.len();
            m.content.truncate(m.content.floor_char_boundary(240));
            m.content
                .push_str("\n[Older tool output shortened. Reopen if needed.]");
            bytes -= old - m.content.len();
            if bytes <= limit {
                return;
            }
        }
        // Remove whole old turns, then oldest action/result pairs within this turn.
        while bytes > limit && self.turn_starts.len() > 1 {
            let end = self.turn_starts[1];
            bytes -= self.messages.drain(1..end).map(|m| size(&m)).sum::<usize>();
            self.turn_starts.remove(0);
            for start in &mut self.turn_starts {
                *start -= end - 1;
            }
        }
        while bytes > limit && self.messages.len() > 4 {
            bytes -= self.messages.drain(2..4).map(|m| size(&m)).sum::<usize>();
        }
        if bytes > limit && self.messages.len() == 4 && self.messages[3].content.len() > 512 {
            let recent = &mut self.messages[3].content;
            let keep = recent.len().saturating_sub(bytes - limit + 100);
            let tail = recent.ceil_char_boundary(recent.len() - keep / 4);
            let head = recent.floor_char_boundary(keep / 2);
            recent.replace_range(
                head..tail,
                "\n[Large tool result shortened. Request smaller line ranges.]\n",
            );
        }
    }

    /// Runs one user prompt through the prompt -> model -> Echo -> feedback loop.
    /// Background work goes on after it, unless the person cancels the turn.
    pub fn run_turn(
        &mut self,
        user_prompt: &str,
        cancelled: Arc<AtomicBool>,
        sink: LoopSink,
    ) -> Result<StopReason, String> {
        let (jobs, relay) = {
            let state = self.workspace.lock().unwrap();
            (state.jobs.clone(), state.relay_events.clone())
        };
        let events = sink.clone();
        let show = sink.clone();
        relay
            .lock()
            .unwrap()
            .start(Arc::new(move |event| events(LoopEvent::Tool(event))));
        let result = self.rounds(user_prompt, cancelled, sink);
        if matches!(result, Ok(StopReason::Cancelled)) {
            jobs.cancel_all();
        }
        relay.lock().unwrap().stop();
        show(LoopEvent::View(self.snapshot()));
        result
    }

    fn rounds(
        &mut self,
        user_prompt: &str,
        cancelled: Arc<AtomicBool>,
        sink: LoopSink,
    ) -> Result<StopReason, String> {
        let (report, opened) = {
            let mut state = self.workspace.lock().unwrap();
            state.done = false;
            state.held_back = false;
            state.plan.clear();
            (
                self.strict && !state.relay,
                std::mem::take(&mut state.injected),
            )
        };
        self.turn_starts.push(self.messages.len());
        if self.strict && !opened.is_empty() {
            self.injections.push((self.messages.len(), opened.len()));
        }
        self.messages.push(ChatMessage::user(opened + user_prompt));

        let mut incomplete = false;
        let mut script_failures = 0;
        let mut last_failure = String::new();
        for round in 0..self.max_rounds {
            if cancelled.load(Ordering::SeqCst) {
                return Ok(StopReason::Cancelled);
            }

            if round > 0 && !self.strict {
                // Separate streamed assistant text across Echo rounds cleanly.
                sink(LoopEvent::TextChunk("\n\n".to_string()));
            }

            let news = {
                let state = self.workspace.lock().unwrap();
                (!state.relay)
                    .then(|| state.jobs.news(round == 0))
                    .flatten()
            };
            if let Some(news) = news
                && let Some(last) = self.messages.last_mut()
            {
                last.content.push_str("\n\n");
                last.content.push_str(&news);
            }
            if self.strict {
                self.compact()?;
            }
            sink(LoopEvent::View(self.snapshot()));
            let stream_sink = sink.clone();
            let strict = self.strict;
            let mut on_chat_event = move |ev: ChatEvent| match ev {
                _ if strict => {}
                ChatEvent::TextDelta(chunk) => stream_sink(LoopEvent::TextChunk(chunk)),
                ChatEvent::ThoughtDelta(chunk) => stream_sink(LoopEvent::ThoughtChunk(chunk)),
            };

            let preview = {
                let s = self.workspace.lock().unwrap();
                if s.relay {
                    None
                } else {
                    s.mail.as_ref().and_then(|m| m.preview())
                }
            };
            let count = self.messages.len();
            if let Some(text) = preview {
                self.messages.push(ChatMessage::user(text));
            }
            // Keep turn-local reminders out of future turns and the saved transcript.
            if self.strict && round > 0 {
                let reminder = match self.max_rounds - round {
                    1 => Some(
                        "Last round. Use finish to report verified progress, incomplete work and any blocker. No more tool calls.",
                    ),
                    3 => Some(
                        "Three rounds left including this one. Reserve the last for finish. Verify any edits.",
                    ),
                    _ if round == 4 => Some(
                        "Four rounds used. Check the original request. Avoid scanning adjacent ranges when find_lines can locate the relevant code. If blocked, report the blocker.",
                    ),
                    _ => None,
                };
                if let Some(text) = reminder {
                    self.messages.push(ChatMessage::user(text));
                }
            }
            if report {
                sink(LoopEvent::Round {
                    number: round + 1,
                    limit: self.max_rounds,
                });
            }
            // Keep the system prompt separate. File contents have user-level
            // authority and a stable position across calls between rebuilds.
            let prefix = !self.rebuilt.is_empty() && !self.workspace.lock().unwrap().relay;
            if prefix {
                self.messages
                    .insert(1, ChatMessage::user(self.rebuilt.clone()));
            }
            let result = self
                .client
                .chat(&self.messages, &cancelled, &mut on_chat_event);
            if prefix {
                self.messages.remove(1);
            }
            self.messages.truncate(count);
            let response = match result {
                Ok(resp) => resp,
                Err(ChatError::Cancelled) => return Ok(StopReason::Cancelled),
                Err(ChatError::Budget(err)) => {
                    sink(LoopEvent::TextChunk(format!("\n\n[Kodama] {err}\n")));
                    return Ok(StopReason::Refusal);
                }
                Err(err) => return Err(err.to_string()),
            };

            self.session_cost += response.cost_usd;
            sink(LoopEvent::Usage {
                session_cost: self.session_cost,
                call_cost: response.cost_usd,
                tokens: response.usage,
                cache_reported: response.cache_reported,
                used: response.usage.prompt_tokens,
                size: self.client.context_window(),
                budget: response.budget,
            });

            let assistant_text = response.text;
            self.messages
                .push(ChatMessage::assistant(assistant_text.clone()));

            // Even a closed fence may be just the first action of a truncated answer.
            let reply = if response.truncated {
                Default::default()
            } else {
                parse_reply(&assistant_text)
            };
            let mut blocks = reply.scripts;
            let mut file = reply.file;
            if response.truncated && !self.strict {
                self.messages.pop();
                sink(LoopEvent::TextChunk(
                    "\n[Kodama] Output limit reached. No commands from this response ran.".into(),
                ));
                return Ok(StopReason::MaxTurnRequests);
            }
            // Models like to write the next steps too, before they have seen a result.
            let mut dropped = false;
            if self.strict
                && !response.truncated
                && blocks.len() != 1
                && let Some((script, kept)) = first_script(&assistant_text)
            {
                if let Some(message) = self.messages.last_mut() {
                    message.content = kept.into();
                }
                (blocks, file, dropped) = (vec![script], None, true);
            }
            if self.strict && blocks.len() != 1 {
                self.messages.pop();
                if incomplete {
                    let reason = if response.truncated {
                        "Provider output limit reached on retry."
                    } else {
                        "Expected exactly one complete Echo block on retry."
                    };
                    sink(LoopEvent::TextChunk(format!(
                        "{reason} Neither rejected response ran. Retry with a smaller edit."
                    )));
                    return Ok(StopReason::MaxTurnRequests);
                }
                incomplete = true;
                if report {
                    sink(LoopEvent::Retry(if response.truncated {
                        "Output limit reached"
                    } else {
                        "Incomplete Echo response"
                    }));
                }
                let retry = if response.truncated {
                    "Output limit reached. Nothing in that response ran. Start again with just the first small action (<200 tokens), close the echo fence and wait. Split files across create and append calls."
                } else {
                    "Expected exactly one complete fenced echo block. Nothing in that response ran and no file was changed. Do that step again in one closed block under 500 tokens, and write long files in parts with create and append. Only an answer that needed no work goes straight to finish."
                };
                self.messages.push(ChatMessage::user(retry));
                continue;
            }
            if blocks.is_empty() {
                return Ok(StopReason::EndTurn);
            }

            incomplete = false;
            let tool_sink: ToolSink = {
                let sink = sink.clone();
                Arc::new(move |ev| sink(LoopEvent::Tool(ev)))
            };

            let echo_cfg = EchoConfig {
                workspace_root: self.workspace_root.clone(),
                client: self.client.clone(),
                cancelled: cancelled.clone(),
                call_counter: self.call_counter.clone(),
                on_tool: tool_sink,
            };

            if round + 1 == self.max_rounds {
                // There is no round left to read it in.
                self.workspace.lock().unwrap().held_back = true;
            }
            let mut feedback = String::new();
            for (idx, block) in blocks.iter().enumerate() {
                if cancelled.load(Ordering::SeqCst) {
                    return Ok(StopReason::Cancelled);
                }
                let output = sink.clone();
                let mut outcome = execute(
                    block,
                    &echo_cfg,
                    Some(self.workspace.clone()),
                    Arc::new(move |text| output(LoopEvent::TextChunk(text))),
                    file.take(),
                );
                let mut state = self.workspace.lock().unwrap();
                let injected = std::mem::take(&mut state.injected);
                // open returns the selected text to Koto and also injects a labeled copy.
                if outcome
                    .return_value
                    .as_ref()
                    .is_some_and(|v| !v.is_empty() && injected.contains(v))
                {
                    outcome.return_value = None;
                }
                if outcome.cancelled || cancelled.load(Ordering::SeqCst) {
                    return Ok(StopReason::Cancelled);
                }
                if state.done {
                    return Ok(StopReason::EndTurn);
                }
                if self.strict && !injected.is_empty() {
                    self.injections.push((self.messages.len(), injected.len()));
                }
                feedback.push_str(&injected);
                drop(state);
                if blocks.len() > 1 {
                    feedback.push_str(&format!("[Echo block {} result]\n", idx + 1));
                } else {
                    feedback.push_str("[Echo result]\n");
                }
                feedback.push_str(&outcome.format_for_model());
                if self.strict && outcome.error.is_some() && outcome.tool_calls == 0 {
                    if last_failure != *block {
                        last_failure.clone_from(block);
                        script_failures = 0;
                    }
                    script_failures += 1;
                    if script_failures >= 3 {
                        self.messages.push(ChatMessage::user(feedback));
                        sink(LoopEvent::TextChunk("Stopped after the same Echo script failed three times before calling a tool. Earlier edits may already be saved.".into()));
                        return Ok(StopReason::MaxTurnRequests);
                    }
                    if report && round + 1 < self.max_rounds {
                        sink(LoopEvent::Retry("Echo script error"));
                    }
                    feedback.push_str("\nSimplify the script. For literal braces use target with a file fence, or a Koto raw string. Never insert placeholders. Reopen the affected lines before retrying an edit.\n");
                } else {
                    script_failures = 0;
                }
            }

            if dropped {
                feedback.push_str("Only the first echo block of your reply ran. The others did not, so do those steps now, one block in each reply.\n");
            }
            let snap = self.client.budget().snapshot();
            feedback.push_str(&format!(
                "[Budget: spent ${:.6} / ${:.2}, remaining ${:.6}]\n",
                snap.spent_usd, snap.cap_usd, snap.remaining_usd
            ));

            self.messages.push(ChatMessage::user(feedback));
        }

        Ok(StopReason::MaxTurnRequests)
    }
}
