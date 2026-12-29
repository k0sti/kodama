//! Chat without tools: one answer per message, with an exact limit on its cost.
//! The wire format of `_meta` is what Kota's launcher settles its ledger by.
use super::{
    ACP_PROTOCOL_VERSION, CancelParams, InitializeParams, JsonRpcIncoming, JsonRpcWriter,
    NewSessionParams, PromptParams, flatten_prompt_blocks,
};
use crate::budget::{CHAT_INPUT_LIMIT, CHAT_OUTPUT_LIMIT, CHAT_TURN_MICRO_USD, Usage};
use crate::together::{ChatClient, ChatError, ChatEvent, ChatMessage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

const SYSTEM: &str = "You are Kodama, a conversational assistant. Reply in text only.";

// The default model's prices in nanodollars per token.
const INPUT: u64 = 300;
const CACHED: u64 = 6;
const OUTPUT: u64 = 1200;

#[derive(Clone)]
struct Session {
    messages: Arc<Mutex<Vec<ChatMessage>>>,
    active: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

struct Outcome {
    stop: &'static str,
    cost_nanos: Option<u64>,
    incomplete: bool,
    exhausted: bool,
}

/// A token is at least one byte. The rest covers the provider's chat template.
fn input_bound(messages: &[ChatMessage]) -> usize {
    messages.iter().fold(1024, |total, m| {
        total + 128 + m.role.len() + m.content.len()
    })
}

fn output_limit(input: usize, micros: u64) -> Option<u32> {
    if input > CHAT_INPUT_LIMIT {
        return None;
    }
    let available = (micros * 1000).checked_sub(input as u64 * INPUT)?;
    let tokens = (available / OUTPUT).min(u64::from(CHAT_OUTPUT_LIMIT));
    (tokens > 0).then_some(tokens as u32)
}

/// None when the provider's report is missing or can't be right.
fn cost(usage: Usage) -> Option<u64> {
    if usage.prompt_tokens == 0 || usage.completion_tokens == 0 {
        return None;
    }
    let uncached = usage.prompt_tokens.checked_sub(usage.cached_tokens)?;
    uncached
        .checked_mul(INPUT)?
        .checked_add(usage.cached_tokens.checked_mul(CACHED)?)?
        .checked_add(usage.completion_tokens.checked_mul(OUTPUT)?)
}

fn answer(
    client: &dyn ChatClient,
    messages: &mut Vec<ChatMessage>,
    text: String,
    micros: u64,
    cancelled: &AtomicBool,
    on_event: &mut dyn FnMut(ChatEvent),
    on_usage: impl FnOnce(&crate::together::ChatResponse),
) -> Result<Outcome, String> {
    messages.push(ChatMessage::user(text));
    let limit = output_limit(input_bound(messages), micros)
        .filter(|_| client.budget().reserve_chat_turn(CHAT_TURN_MICRO_USD));
    let ended = |stop, cost_nanos| Outcome {
        stop,
        cost_nanos,
        incomplete: false,
        exhausted: false,
    };
    let Some(limit) = limit else {
        messages.pop();
        return Ok(Outcome {
            exhausted: true,
            ..ended("refusal", Some(0))
        });
    };
    let reply = match client.chat_limited(limit, messages, cancelled, on_event) {
        Ok(reply) => reply,
        Err(error) => {
            // A partial answer never becomes part of the conversation.
            messages.pop();
            return match error {
                ChatError::Cancelled => Ok(ended("cancelled", None)),
                ChatError::Incomplete => Ok(Outcome {
                    incomplete: true,
                    ..ended("cancelled", None)
                }),
                ChatError::Budget(_) => Ok(Outcome {
                    exhausted: true,
                    ..ended("refusal", Some(0))
                }),
                other => Err(other.to_string()),
            };
        }
    };
    on_usage(&reply);
    let cost = cost(reply.usage);
    let limited = reply.truncated || reply.usage.completion_tokens >= u64::from(limit);
    messages.push(ChatMessage::assistant(reply.text));
    Ok(Outcome {
        exhausted: limited || cost.is_some_and(|cost| cost >= micros * 1000),
        ..ended(if limited { "max_tokens" } else { "end_turn" }, cost)
    })
}

/// Serve chat-only ACP. Replies are plain text and nothing in them ever runs.
pub fn serve_chat<R: BufRead, W: Write + Send + 'static>(
    reader: R,
    writer: W,
    client: Arc<dyn ChatClient>,
) -> std::io::Result<()> {
    let writer = JsonRpcWriter::new(writer);
    let mut sessions = HashMap::<String, Session>::new();
    let mut workers = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request: JsonRpcIncoming = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(e) => {
                writer.send_error(Value::Null, -32700, format!("parse error: {e}"));
                continue;
            }
        };
        workers.retain(|w: &thread::JoinHandle<()>| !w.is_finished());
        if request.method == "session/cancel" {
            if let Ok(params) = serde_json::from_value::<CancelParams>(request.params)
                && let Some(session) = sessions.get(&params.session_id)
                && let Some(flag) = &*session.active.lock().unwrap()
            {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(id) = request.id {
                writer.send_result(id, json!({}));
            }
            continue;
        }
        let Some(id) = request.id else { continue };
        let invalid = |id, problem: String| writer.send_error(id, -32602, problem);
        match request.method.as_str() {
            "initialize" => {
                if let Err(e) = serde_json::from_value::<InitializeParams>(request.params) {
                    invalid(id, format!("invalid initialize params: {e}"));
                    continue;
                }
                if !client.supports_chat_only() {
                    invalid(id, "unsupported chat pricing".into());
                    continue;
                }
                writer.send_result(id, json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "agentCapabilities": {
                        "loadSession": false,
                        "promptCapabilities": {"image":false,"audio":false,"embeddedContext":false},
                        "mcpCapabilities": {"http":false,"sse":false},
                    },
                    "authMethods": [],
                    "agentInfo": {"name":"kodama","title":"Kodama","version":crate::VERSION},
                    "_meta": {"chatOnly":true,"turnBudget":true,"maxTurnMicroUsd":CHAT_TURN_MICRO_USD},
                }));
            }
            "session/new" => {
                if let Err(e) = serde_json::from_value::<NewSessionParams>(request.params) {
                    invalid(id, format!("invalid session/new params: {e}"));
                    continue;
                }
                let name = format!("kodama-session-{}", sessions.len() + 1);
                let session = Session {
                    messages: Arc::new(Mutex::new(vec![ChatMessage::system(SYSTEM)])),
                    active: Arc::default(),
                };
                sessions.insert(name.clone(), session);
                writer.send_result(id, json!({"sessionId":name}));
            }
            "session/prompt" => {
                let params = match serde_json::from_value::<PromptParams>(request.params) {
                    Ok(params) => params,
                    Err(e) => {
                        invalid(id, format!("invalid session/prompt params: {e}"));
                        continue;
                    }
                };
                let Some(session) = sessions.get(&params.session_id).cloned() else {
                    invalid(id, format!("unknown sessionId: {}", params.session_id));
                    continue;
                };
                let Some(micros) = prompt_budget(line) else {
                    invalid(
                        id,
                        "expected _meta.budget_usd in whole microdollars from $0 through $1".into(),
                    );
                    continue;
                };
                let micros = micros.min(CHAT_TURN_MICRO_USD);
                let cancelled = Arc::new(AtomicBool::new(false));
                {
                    let mut active = session.active.lock().unwrap();
                    if active.is_some() {
                        writer.send_error(id, -32000, "session already has an active prompt turn");
                        continue;
                    }
                    *active = Some(cancelled.clone());
                }
                let (writer, client) = (writer.clone(), client.clone());
                workers.push(thread::spawn(move || {
                    let name = params.session_id;
                    let text = flatten_prompt_blocks(&params.prompt);
                    let mut show = |event| {
                        let (kind, text) = match event {
                            ChatEvent::TextDelta(text) => ("agent_message_chunk", text),
                            ChatEvent::ThoughtDelta(text) => ("agent_thought_chunk", text),
                        };
                        writer.send_session_update(
                            &name,
                            json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}),
                        );
                    };
                    let outcome = answer(
                        client.as_ref(),
                        &mut session.messages.lock().unwrap(),
                        text,
                        micros,
                        &cancelled,
                        &mut show,
                        |reply| {
                            writer.send_session_update(
                                &name,
                                json!({
                                    "sessionUpdate":"usage_update",
                                    "used":reply.usage.prompt_tokens,
                                    "size":client.context_window(),
                                    "cost":{"amount":reply.budget.spent_usd,"currency":"USD"},
                                }),
                            );
                        },
                    );
                    *session.active.lock().unwrap() = None;
                    match outcome {
                        Ok(turn) => {
                            let left = turn
                                .cost_nanos
                                .map(|cost| (micros * 1000).saturating_sub(cost));
                            writer.send_result(
                                id,
                                json!({"stopReason":turn.stop,"_meta":{
                                    "budgetMicroUsd":micros,
                                    "turnCostNanoUsd":turn.cost_nanos,
                                    "remainingNanoUsd":left,
                                    "incomplete":turn.incomplete,
                                    "budgetExhausted":turn.exhausted,
                                }}),
                            );
                        }
                        Err(problem) => writer.send_error(id, -32603, problem),
                    }
                }));
            }
            other => writer.send_error(id, -32601, format!("method not found: {other}")),
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

// Read the original decimal lexeme. A Value converted through f64 could round
// a fractional microdollar up to the next whole microdollar.
fn prompt_budget(line: &str) -> Option<u64> {
    #[derive(Deserialize)]
    struct Request {
        params: Params,
    }
    #[derive(Deserialize)]
    struct Params {
        #[serde(default)]
        _meta: Meta,
    }
    #[derive(Deserialize, Default)]
    struct Meta {
        #[serde(default)]
        budget_usd: Amount,
    }
    #[derive(Default)]
    struct Amount(Option<Box<serde_json::value::RawValue>>);
    impl<'de> Deserialize<'de> for Amount {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            Deserialize::deserialize(d).map(|raw| Self(Some(raw)))
        }
    }
    let req: Request = serde_json::from_str(line).ok()?;
    let Some(raw) = req.params._meta.budget_usd.0 else {
        return Some(crate::budget::CHAT_TURN_MICRO_USD);
    };
    let number = raw.get();
    if !number.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let (mantissa, exp) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{frac}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    let base = significant.trim_end_matches('0');
    let shift = exp
        .parse::<i64>()
        .ok()?
        .checked_add(6)?
        .checked_sub(frac.len() as i64)?
        .checked_add((significant.len() - base.len()) as i64)?;
    if !(0..=6).contains(&shift) {
        return None;
    }
    let micros = base
        .parse::<u64>()
        .ok()?
        .checked_mul(10u64.pow(shift as u32))?;
    (micros <= 1_000_000).then_some(micros)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_prompt_amounts() {
        let parse = |value: &str| {
            prompt_budget(&format!(
                r#"{{"params":{{"_meta":{{"budget_usd":{value}}}}}}}"#
            ))
        };
        for raw in [
            "null",
            "true",
            r#""0.015""#,
            "-1",
            "1.000001",
            "1e-7",
            "0.0149999999999999999999",
            "{}",
            "[]",
        ] {
            assert_eq!(parse(raw), None, "{raw}");
        }
        assert_eq!(parse("0.0150000"), Some(15000));
        assert_eq!(parse("0"), Some(0));
        assert_eq!(parse("10e-7"), Some(1));
        assert_eq!(parse("1"), Some(1000000));
        assert_eq!(prompt_budget(r#"{"params":{}}"#), Some(15000));
    }

    #[test]
    fn a_limit_covers_history_and_at_least_one_token() {
        assert_eq!(output_limit(1329, 400), Some(1));
        assert_eq!(output_limit(1330, 400), None);
        assert_eq!(output_limit(32768, 15000), Some(4096));
        assert_eq!(output_limit(32769, 15000), None);
        let odd = Usage {
            prompt_tokens: 2,
            cached_tokens: 3,
            completion_tokens: 1,
        };
        assert_eq!((cost(Usage::default()), cost(odd)), (None, None));
    }
}
