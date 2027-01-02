//! Studio device transport. Keep enrollment and provider credentials out of
//! the Echo process. Only JSON frames travel over the broker's private pipes.
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use kodama::{budget::Budget, together::*};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncBufReadExt;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::Request},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn request() -> Result<Request<()>> {
    let custom = env::var_os("KOTA_HOME");
    let dir = match &custom {
        Some(p) => PathBuf::from(p).join("config"),
        None => env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or(PathBuf::from(env::var("HOME")?).join(".config"))
            .join("kota"),
    };
    let config: Value = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
    let host = config["server"]
        .as_str()
        .and_then(|v| v.strip_prefix("https://"))
        .ok_or("missing server")?
        .trim_end_matches('/');
    if host.contains(['/', '@', '?', '#'])
        || config["person"].as_str().is_none_or(str::is_empty)
        || !config["name"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("studio"))
    {
        return Err("not enrolled as Studio".into());
    }
    let raw = match fs::read_to_string(dir.join("device.key")) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound && custom.is_none() => {
            keyring::Entry::new("kota", "device")?.get_password()?
        }
        Err(e) => return Err(e.into()),
    };
    let key = k256::schnorr::SigningKey::from_bytes(&hex::decode(raw.trim())?)?;
    let public = hex::encode(key.verifying_key().to_bytes());
    let path = format!("{host}/api/stream/device");
    let tags = json!([["u", format!("https://{path}")], ["method", "GET"]]);
    let at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let id = Sha256::digest(
        json!([0, public, at, 27235, tags, ""])
            .to_string()
            .as_bytes(),
    );
    let mut aux = [0; 32];
    getrandom::fill(&mut aux).map_err(|_| "randomness unavailable")?;
    let sig = key.sign_raw(&id, &aux)?;
    let event = json!({"id":hex::encode(id),"sig":hex::encode(sig.to_bytes()),"kind":27235,
        "created_at":at,"pubkey":public,"tags":tags,"content":""});
    let mut req = format!("wss://{path}").into_client_request()?;
    let auth = STANDARD.encode(event.to_string());
    req.headers_mut()
        .insert("authorization", format!("Nostr {auth}").parse()?);
    Ok(req)
}

async fn relay(req: Request<()>) -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (mut ws, _) = connect_async(req).await?;
    let mut input = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut tick = tokio::time::interval(Duration::from_secs(25));
    let mut waiting = false;
    loop {
        tokio::select! {
            line=input.next_line()=>ws.send(Message::Text(line?.ok_or("closed")?.into())).await?,
            _=tick.tick()=>{
                if waiting {return Err("no pong".into())}
                waiting=true;
                ws.send(Message::Ping(Default::default())).await?;
            }
            msg=ws.next()=>match msg.ok_or("closed")?? {
                Message::Text(s)=>println!("{}",serde_json::from_str::<Value>(&s)?),
                Message::Pong(_)=>{waiting=false;println!("{}",json!({"type":"pong"}));}
                Message::Close(_)=>return Err("closed".into()),
                _=>{}
            }
        }
    }
}

fn model() -> Result<()> {
    let job: Value = serde_json::from_reader(io::stdin())?;
    let msgs: Vec<ChatMessage> = serde_json::from_value(job["messages"].clone())?;
    let bound = job["micros"]
        .as_u64()
        .filter(|n| (1..=15000).contains(n))
        .ok_or("bad limit")?;
    let client = TogetherClient::new(TogetherConfig {
        model: DEFAULT_MODEL.into(),
        base_url: DEFAULT_BASE_URL.into(),
        api_key: SecretKey::from_file(&SecretKey::default_path()?)?,
        budget: Budget::with_logging(bound as f64 / 1e6, false),
        max_tokens: Some(4096),
        temperature: Some(0.2),
    })
    .with_reasoning(false);
    let r = match client.chat(&msgs, &AtomicBool::new(false), &mut |_| {}) {
        Ok(r) => r,
        Err(ChatError::Budget(_)) => {
            println!("{}", json!({"budget":true}));
            return Ok(());
        }
        Err(_) => return Err("provider error".into()),
    };
    let u = r.usage;
    if u.prompt_tokens == 0 || u.completion_tokens == 0 || u.cached_tokens > u.prompt_tokens {
        return Err("missing usage".into());
    }
    let nano = (u.prompt_tokens - u.cached_tokens) * 300
        + u.cached_tokens * 6
        + u.completion_tokens * 1200;
    println!(
        "{}",
        json!({"nano":nano,"choices":[{"finish_reason":if r.truncated {"length"}else{"stop"},"message":{"content":r.text}}]})
    );
    Ok(())
}

fn main() -> std::process::ExitCode {
    match env::args().nth(1).as_deref() {
        Some("view") => {
            let Ok(req) =
                serde_json::from_reader::<_, kodama::context::mounted::Request>(io::stdin())
            else {
                return std::process::ExitCode::FAILURE;
            };
            println!("{}", req.render().unwrap_or_else(|e| json!({"error":e})));
            std::process::ExitCode::SUCCESS
        }
        Some("mounted") => kodama::nexus::run_mounted(),
        Some("nexus") => kodama::nexus::run(),
        Some("model") if model().is_ok() => std::process::ExitCode::SUCCESS,
        Some("relay") => {
            // Never print transport errors, which may contain HTTP headers.
            let Ok(req) = request() else {
                eprintln!("Studio enrollment unavailable");
                return std::process::ExitCode::FAILURE;
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = runtime.block_on(relay(req));
            runtime.shutdown_background();
            std::process::ExitCode::FAILURE
        }
        _ => std::process::ExitCode::FAILURE,
    }
}
