//! A provider that is busy: when it is asked again, and when not.
use kodama::budget::Budget;
use kodama::together::{
    ChatClient, ChatError, ChatMessage, ChatResponse, SecretKey, TogetherClient, TogetherConfig,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const DONE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n\
    data: {\"choices\":[],\"usage\":{\"prompt_tokens\":900000,\"completion_tokens\":900000}}\n\ndata: [DONE]\n\n";
const BROKEN: &str = "data: {\"error\":{\"code\":429,\"message\":\"Rate limit exceeded\"},\
    \"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n";

/// Gives these answers one after the other, each a head and a body, and the last one from then on.
fn provider(answers: Vec<(String, &'static str)>) -> (TogetherClient, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let at = count.fetch_add(1, Ordering::SeqCst);
            let (head, body) = &answers[at.min(answers.len() - 1)];
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 {head}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    let client = TogetherClient::new(TogetherConfig {
        base_url,
        model: "z-ai/glm-5.3:free".into(),
        api_key: SecretKey::from_string("secret".into()).unwrap(),
        budget: Budget::with_logging(0.01, false),
        max_tokens: None,
        temperature: None,
    });
    (client, asked)
}

fn ask(client: &TogetherClient, cancelled: &AtomicBool) -> Result<ChatResponse, ChatError> {
    client.chat(&[ChatMessage::user("Hi")], cancelled, &mut |_| {})
}

const STREAM: &str = "200 OK\r\nContent-Type: text/event-stream";

#[test]
fn it_asks_again_and_a_free_model_costs_nothing() {
    let (client, asked) = provider(vec![
        ("429 Too Many Requests\r\nRetry-After: 1".into(), "slowly"),
        (STREAM.into(), BROKEN),
        (STREAM.into(), DONE),
    ]);
    let start = Instant::now();
    let told = ask(&client, &AtomicBool::new(false)).unwrap();
    assert_eq!(told.text, "Hello");
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    assert!(start.elapsed() >= Duration::from_secs(1));
    // As many tokens would cost far more than the budget with a paid model.
    assert_eq!(client.budget().snapshot().spent_usd, 0.0);
    assert!(ask(&client, &AtomicBool::new(false)).is_ok());
}

#[test]
fn it_does_not_wait_for_tomorrow_nor_ask_what_can_never_be() {
    let tomorrow = std::time::SystemTime::now() + Duration::from_secs(20 * 3600);
    let tomorrow = tomorrow.duration_since(std::time::UNIX_EPOCH).unwrap();
    let busy = "429 Too Many Requests\r\n";
    for (head, why) in [
        (
            format!("{busy}X-RateLimit-Reset: {}", tomorrow.as_millis()),
            "again in 1200 min: HTTP 429: no more today",
        ),
        (format!("{busy}X-Should-Retry: false"), "HTTP 429"),
        ("401 Unauthorized\r\nRetry-After: 1".into(), "HTTP 401"),
    ] {
        let (client, asked) = provider(vec![(head, "no more today")]);
        let error = ask(&client, &AtomicBool::new(false)).err().unwrap();
        assert!(error.to_string().contains(why), "{error}");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn a_wait_can_be_cancelled() {
    let (client, _) = provider(vec![(
        "429 Too Many Requests\r\nRetry-After: 60".into(),
        "",
    )]);
    let cancelled = Arc::new(AtomicBool::new(false));
    let later = cancelled.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        later.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let error = ask(&client, &cancelled).err().unwrap();
    assert!(matches!(error, ChatError::Cancelled), "{error}");
    assert!(start.elapsed() < Duration::from_secs(5));
}
