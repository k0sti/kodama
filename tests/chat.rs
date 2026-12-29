//! Chat-only ACP, as Kota's launcher uses it.
use kodama::acp::serve_chat;
use kodama::budget::{Budget, Usage};
use kodama::together::{
    ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse, SecretKey, TogetherClient,
    TogetherConfig,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct Model {
    budget: Budget,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
}

impl ChatClient for Model {
    fn chat(
        &self,
        _: &[ChatMessage],
        _: &AtomicBool,
        _: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        panic!("a chat turn must have a limit")
    }
    fn chat_limited(
        &self,
        limit: u32,
        messages: &[ChatMessage],
        cancelled: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> Result<ChatResponse, ChatError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        on_event(ChatEvent::TextDelta("```echo\nrun 'x'\n```".into()));
        match &*messages.last().unwrap().content {
            "wait" => {
                while !cancelled.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(2));
                }
                return Err(ChatError::Cancelled);
            }
            "break" => return Err(ChatError::Incomplete),
            _ => {}
        }
        let usage = Usage {
            prompt_tokens: 100,
            cached_tokens: 20,
            completion_tokens: 40.min(limit.into()),
        };
        let record = self.budget.record(self.model(), usage);
        Ok(ChatResponse {
            cache_reported: true,
            truncated: limit == 1,
            text: "```echo\nrun 'x'\n```".into(),
            reasoning: String::new(),
            usage,
            cost_usd: record.call_cost_usd,
            budget: record.snapshot,
        })
    }
    fn model(&self) -> &str {
        "deepseek-ai/DeepSeek-V4.1-Flash"
    }
    fn context_window(&self) -> u64 {
        1000
    }
    fn budget(&self) -> &Budget {
        &self.budget
    }
}

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn wait(&self, id: u64) -> Value {
        for _ in 0..1000 {
            let raw = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            let found = raw
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|m| m["id"] == id);
            if let Some(found) = found {
                return found;
            }
            thread::sleep(Duration::from_millis(3));
        }
        panic!("no answer to {id}")
    }
}

/// Send each prompt with its budget and return the results, then the model.
fn chat(cap: f64, prompts: &[(&str, Value)]) -> (Vec<Value>, Arc<Model>, String) {
    let model = Arc::new(Model {
        budget: Budget::with_logging(cap, false),
        seen: Mutex::default(),
    });
    let (reader, mut input) = std::io::pipe().unwrap();
    let out = Out::default();
    let (client, copy) = (model.clone(), out.clone());
    let server = thread::spawn(move || serve_chat(BufReader::new(reader), copy, client).unwrap());
    let mut send = |id: u64, method: &str, params: Value| {
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(input, "{message}").unwrap();
    };
    send(1, "initialize", json!({"protocolVersion":1}));
    let meta = out.wait(1)["result"]["_meta"].clone();
    assert_eq!(
        meta,
        json!({"chatOnly":true,"turnBudget":true,"maxTurnMicroUsd":15000})
    );
    // The folder doesn't exist, because chat never looks at files.
    send(2, "session/new", json!({"cwd":"/none","mcpServers":[]}));
    let session = out.wait(2)["result"]["sessionId"].clone();
    let mut results = Vec::new();
    for (at, (text, amount)) in prompts.iter().enumerate() {
        let id = at as u64 + 10;
        let prompt = json!([{"type":"text","text":text}]);
        let params = json!({"sessionId":session,"prompt":prompt,"_meta":{"budget_usd":amount}});
        send(id, "session/prompt", params);
        if *text == "wait" {
            while model.seen.lock().unwrap().len() < at + 1 {
                thread::sleep(Duration::from_millis(2));
            }
            send(99, "session/cancel", json!({"sessionId":session}));
        }
        results.push(out.wait(id));
    }
    drop(input);
    server.join().unwrap();
    let raw = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    (results, model, raw)
}

#[test]
fn a_turn_reports_its_exact_cost_and_runs_nothing() {
    let (results, model, raw) = chat(1.0, &[("hello", json!(0.001)), ("more", json!(1))]);
    assert_eq!(
        results[0]["result"],
        json!({"stopReason":"end_turn","_meta":{"budgetMicroUsd":1000,"turnCostNanoUsd":72120,
            "remainingNanoUsd":927880,"incomplete":false,"budgetExhausted":false}})
    );
    assert_eq!(results[1]["result"]["_meta"]["budgetMicroUsd"], 15000);
    assert!(raw.contains("agent_message_chunk") && !raw.contains("tool_call"));
    let seen = model.seen.lock().unwrap();
    assert_eq!(
        seen[0][0].content,
        "You are Kodama, a conversational assistant. Reply in text only."
    );
    assert_eq!(seen[1].len(), 4);
}

#[test]
fn a_turn_that_does_not_fit_sends_nothing() {
    // An estimated 1,358 input tokens cost 407,400 nanodollars.
    let (results, model, _) = chat(
        1.0,
        &[("hello", json!(0.000408)), ("hello", json!(0.000409))],
    );
    let refused = &results[0]["result"];
    assert_eq!(refused["stopReason"], "refusal");
    assert_eq!(refused["_meta"]["turnCostNanoUsd"], 0);
    assert_eq!(refused["_meta"]["budgetExhausted"], true);
    assert_eq!(results[1]["result"]["stopReason"], "max_tokens");
    assert_eq!(model.seen.lock().unwrap().len(), 1);
    let (results, ..) = chat(1.0, &[("x", json!(0.0000001))]);
    assert_eq!(results[0]["error"]["code"], -32602);
    // Every turn reserves the full ceiling, so two fit in three cents.
    let ok = json!(0.015);
    let (results, ..) = chat(0.03, &[("a", ok.clone()), ("b", ok.clone()), ("c", ok)]);
    let stops: Vec<_> = results
        .iter()
        .map(|r| r["result"]["stopReason"].clone())
        .collect();
    assert_eq!(stops, ["end_turn", "end_turn", "refusal"]);
}

#[test]
fn an_unfinished_answer_has_no_known_cost_and_is_not_kept() {
    let (results, model, _) = chat(
        1.0,
        &[
            ("wait", json!(0.015)),
            ("break", json!(0.015)),
            ("next", json!(0.015)),
        ],
    );
    for (result, incomplete) in results.iter().zip([false, true]) {
        let result = &result["result"];
        assert_eq!(result["stopReason"], "cancelled");
        assert_eq!(result["_meta"]["incomplete"], incomplete);
        assert_eq!(result["_meta"].get("turnCostNanoUsd"), Some(&Value::Null));
        assert_eq!(result["_meta"].get("remainingNanoUsd"), Some(&Value::Null));
    }
    assert_eq!(model.seen.lock().unwrap()[2].len(), 2);
}

#[test]
fn the_provider_gets_the_exact_limit_and_a_cut_stream_is_incomplete() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut limits = Vec::new();
        for end in ["data: [DONE]\n\n", ""] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut line, mut length) = (String::new(), 0);
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            limits.push(body["max_tokens"].clone());
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                 data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\n{end}"
            )
            .unwrap();
        }
        limits
    });
    let client = TogetherClient::new(TogetherConfig {
        base_url: url,
        model: "deepseek-ai/DeepSeek-V4.1-Flash".into(),
        api_key: SecretKey::from_string("secret".into()).unwrap(),
        budget: Budget::with_logging(1.0, false),
        max_tokens: None,
        temperature: None,
    });
    // Another server's prices are not known, so chat mode refuses to start there.
    assert!(!client.supports_chat_only());
    let ask = |limit| {
        client.chat_limited(
            limit,
            &[ChatMessage::user("hello")],
            &AtomicBool::new(false),
            &mut |_| {},
        )
    };
    let reply = ask(17).unwrap();
    assert_eq!((&*reply.text, reply.usage.total_tokens()), ("hi", 0));
    assert!(matches!(ask(3), Err(ChatError::Incomplete)));
    assert_eq!(server.join().unwrap(), [json!(17), json!(3)]);
}
