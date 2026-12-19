use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::budget::BudgetSnapshot;
use crate::echo::{EchoConfig, ToolEvent, ToolSink, Workspace, execute, extract_echo_blocks};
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
    TextChunk(String),
    ThoughtChunk(String),
    Tool(ToolEvent),
    Usage {
        used: u64,
        size: u64,
        budget: BudgetSnapshot,
    },
}

pub type LoopSink = Arc<dyn Fn(LoopEvent) + Send + Sync>;

pub struct AgentSession {
    workspace: Arc<Mutex<Workspace>>,
    strict: bool,
    workspace_root: PathBuf,
    client: Arc<dyn ChatClient>,
    messages: Vec<ChatMessage>,
    call_counter: Arc<AtomicU64>,
    max_rounds: usize,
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
            call_counter: Arc::new(AtomicU64::new(0)),
            max_rounds: DEFAULT_MAX_ROUNDS,
        }
    }

    pub fn echo_only(mut self) -> Self {
        self.strict = true;
        self.workspace.lock().unwrap().limited = true;
        self.messages[0] = ChatMessage::system(crate::prompt::echo_only_prompt());
        self
    }

    pub fn view(&self) -> crate::context::View {
        self.workspace.lock().unwrap().view.clone()
    }

    pub fn with_max_rounds(mut self, max_rounds: usize) -> Self {
        self.max_rounds = max_rounds.max(1);
        self
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Runs one user prompt through the prompt -> model -> Echo -> feedback loop.
    pub fn run_turn(
        &mut self,
        user_prompt: &str,
        cancelled: Arc<AtomicBool>,
        sink: LoopSink,
    ) -> Result<StopReason, String> {
        self.workspace.lock().unwrap().done = false;
        self.messages.push(ChatMessage::user(user_prompt));

        for round in 0..self.max_rounds {
            if cancelled.load(Ordering::SeqCst) {
                return Ok(StopReason::Cancelled);
            }

            if round > 0 && !self.strict {
                // Separate streamed assistant text across Echo rounds cleanly.
                sink(LoopEvent::TextChunk("\n\n".to_string()));
            }

            let stream_sink = sink.clone();
            let strict = self.strict;
            let mut on_chat_event = move |ev: ChatEvent| match ev {
                _ if strict => {}
                ChatEvent::TextDelta(chunk) => stream_sink(LoopEvent::TextChunk(chunk)),
                ChatEvent::ThoughtDelta(chunk) => stream_sink(LoopEvent::ThoughtChunk(chunk)),
            };

            let response = match self
                .client
                .chat(&self.messages, &cancelled, &mut on_chat_event)
            {
                Ok(resp) => resp,
                Err(ChatError::Cancelled) => return Ok(StopReason::Cancelled),
                Err(ChatError::Budget(err)) => {
                    sink(LoopEvent::TextChunk(format!("\n\n[Kodama] {err}\n")));
                    return Ok(StopReason::Refusal);
                }
                Err(err) => return Err(err.to_string()),
            };

            sink(LoopEvent::Usage {
                used: response.budget.last_context_tokens,
                size: self.client.context_window(),
                budget: response.budget,
            });

            let assistant_text = response.text;
            self.messages
                .push(ChatMessage::assistant(assistant_text.clone()));

            let blocks = extract_echo_blocks(&assistant_text);
            if blocks.is_empty() && self.strict {
                self.messages.push(ChatMessage::user(
                    "Return a fenced echo block. Use finish with the answer to end this turn.",
                ));
                continue;
            }
            if blocks.is_empty() {
                return Ok(StopReason::EndTurn);
            }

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

            let mut feedback = String::new();
            for (idx, block) in blocks.iter().enumerate() {
                if cancelled.load(Ordering::SeqCst) {
                    return Ok(StopReason::Cancelled);
                }
                let output = sink.clone();
                let outcome = execute(
                    block,
                    &echo_cfg,
                    Some(self.workspace.clone()),
                    Arc::new(move |text| output(LoopEvent::TextChunk(text))),
                );
                let mut state = self.workspace.lock().unwrap();
                feedback.push_str(&std::mem::take(&mut state.injected));
                if outcome.cancelled || cancelled.load(Ordering::SeqCst) {
                    return Ok(StopReason::Cancelled);
                }
                if state.done {
                    return Ok(StopReason::EndTurn);
                }
                drop(state);
                if blocks.len() > 1 {
                    feedback.push_str(&format!("[Echo block {} result]\n", idx + 1));
                } else {
                    feedback.push_str("[Echo result]\n");
                }
                feedback.push_str(&outcome.format_for_model());
            }

            let snap = self.client.budget().snapshot();
            feedback.push_str(&format!(
                "[Budget: spent ${:.6} / ${:.2}, remaining ${:.6}]\n",
                snap.spent_usd, snap.cap_usd, snap.remaining_usd
            ));

            sink(LoopEvent::Usage {
                used: snap.last_context_tokens,
                size: self.client.context_window(),
                budget: snap,
            });

            self.messages.push(ChatMessage::user(feedback));
        }

        Ok(StopReason::MaxTurnRequests)
    }
}
