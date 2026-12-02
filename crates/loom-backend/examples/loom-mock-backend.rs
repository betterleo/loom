//! Scripted OpenAI-compatible endpoint for the acceptance harness.
//!
//! Why a separate process (not the in-process `MockBackend` in loom-agent):
//! acceptance cases run the `loom` **binary** in a clean environment, so the
//! model must live in a different process that the binary talks to over HTTP.
//! The wire contract is exactly the OpenAI-compat surface `OpenAiBackend`
//! speaks (`/v1/chat/completions`, `/v1/models`, `/v1/embeddings`), so the real
//! adapter consumes it unchanged — `kind()` reports the *endpoint* kind
//! (`OpenAiCompat`), never a mock marker.
//!
//! Each chat request pops one reply from a JSON array file (`MOCK_REPLIES`),
//! so a scripted sequence of model turns is fully deterministic. Replies that
//! need to vary with the input (e.g. echo the task) may use `{{CONTENT}}`.
//!
//! Usage:
//!   loom-mock-backend --port 11435 --replies replies.json [--model mock]
//!
//! Reply file shape (JSON array, one entry per model turn):
//!   [
//!     { "content": "...", "finish_reason": "stop",
//!       "tool_calls": [ { "id": "c1", "name": "read_file",
//!                          "arguments": { "path": "a" } } ],
//!       "prompt_tokens": 10, "completion_tokens": 5 },
//!     { "content": "{{CONTENT}}", "thinking": "reasoning trace" }
//!   ]
//! All numeric fields default; missing `content` means an empty answer.

use std::net::SocketAddr;
use std::path::PathBuf;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures_util::stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

#[derive(Parser, Debug)]
struct Args {
    /// Port to listen on (default 11435).
    #[arg(long, default_value_t = 11435)]
    port: u16,
    /// Path to the replies JSON array file.
    #[arg(long)]
    replies: PathBuf,
    /// Model name reported by /v1/models and echoed in responses (default "mock").
    #[arg(long, default_value = "mock")]
    model: String,
}

#[derive(Debug, Deserialize, Default)]
struct ReplySpec {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default = "default_stop")]
    finish_reason: String,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallSpec>>,
    #[serde(default = "default_prompt")]
    prompt_tokens: u64,
    #[serde(default = "default_completion")]
    completion_tokens: u64,
    /// HTTP status to return for this turn (default 200). Lets a case drive
    /// FR-06's degraded path (non-2xx) deterministically.
    #[serde(default = "default_ok")]
    status: u16,
}

fn default_stop() -> String {
    "stop".into()
}
fn default_prompt() -> u64 {
    12
}
fn default_completion() -> u64 {
    8
}
fn default_ok() -> u16 {
    200
}

#[derive(Debug, Deserialize, Default)]
struct ToolCallSpec {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Value,
}

struct MockState {
    model: String,
    replies: Mutex<std::collections::VecDeque<Value>>,
    seen: Mutex<Vec<Vec<Value>>>,
}

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    messages: Vec<Msg>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct Msg {
    #[serde(default)]
    content: Option<Value>,
}

fn content_of(body: &ChatBody) -> String {
    body.messages
        .iter()
        .rev()
        .find(|m| m.content.is_some())
        .and_then(|m| m.content.as_ref().and_then(|c| c.as_str()))
        .unwrap_or("")
        .to_string()
}

fn build_choice(reply: &Value) -> Value {
    let content_raw = reply.get("content").cloned().unwrap_or(Value::String(String::new()));
    let content = if content_raw.is_string() && content_raw.as_str() == Some("") {
        Value::Null
    } else {
        content_raw
    };
    let mut msg = json!({ "role": "assistant", "content": content });
    if let Some(thinking) = reply.get("thinking").and_then(|t| t.as_str()) {
        if !thinking.is_empty() {
            msg["reasoning_content"] = Value::String(thinking.to_string());
        }
    }
    if let Some(calls) = reply.get("tool_calls").and_then(|t| t.as_array()) {
        if !calls.is_empty() {
            let tc: Vec<Value> = calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.get("id").and_then(|i| i.as_str()).unwrap_or("c1"),
                        "type": "function",
                        "function": {
                            "name": c.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                            // OpenAI wire format requires a *string*.
                            "arguments": c.get("arguments").map(|a| a.to_string()).unwrap_or_default(),
                        }
                    })
                })
                .collect();
            msg["tool_calls"] = Value::Array(tc);
        }
    }
    let finish = reply
        .get("finish_reason")
        .and_then(|f| f.as_str())
        .unwrap_or("stop");
    json!({
        "index": 0,
        "message": msg,
        "finish_reason": finish,
    })
}

fn usage_of(reply: &Value) -> Value {
    let p = reply.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(12);
    let c = reply.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(8);
    json!({
        "prompt_tokens": p,
        "completion_tokens": c,
        "total_tokens": p + c,
    })
}

async fn chat_completions(
    State(st): State<Arc<MockState>>,
    Json(body): Json<ChatBody>,
) -> Response {
    let content = content_of(&body);
    let model = body.model.as_deref().unwrap_or(&st.model);

    // Pop the next scripted reply (raw JSON so the endpoint's status is respected).
    let raw = st.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
        json!({
            "content": "[mock] 没有更多预设回复",
            "finish_reason": "stop",
            "prompt_tokens": 12,
            "completion_tokens": 8
        })
    });
    let seen_msgs: Vec<Value> = body
        .messages
        .iter()
        .map(|m| json!({ "role": "user", "content": m.content }))
        .collect();
    st.seen.lock().unwrap().push(seen_msgs);

    let status = StatusCode::from_u16(
        raw.get("status").and_then(|s| s.as_u64()).map(|s| s as u16).unwrap_or(200),
    )
    .unwrap_or(StatusCode::OK);

    // `content` here is the request's content (computed above); it is the
    // substitution source for `{{CONTENT}}`.
    let mut reply = raw.clone();
    if let Some(c) = reply.get("content").and_then(|c| c.as_str()) {
        reply["content"] = Value::String(c.replace("{{CONTENT}}", &content));
    }
    if let Some(t) = reply.get("thinking").and_then(|t| t.as_str()) {
        reply["thinking"] = Value::String(t.replace("{{CONTENT}}", &content));
    }
    let content = reply
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();

    if body.stream {
        // One SSE frame with the full content, then the usage frame, then [DONE].
        // (OpenAiBackend's incremental parser accumulates deltas across frames.)
        let model = model.to_string();
        let chunks = stream::iter(vec![
            format!(
                "data: {}\n\n",
                json!({ "model": model,
                    "choices": [ { "index": 0, "delta": { "role": "assistant", "content": &content } } ] })
            ),
            format!(
                "data: {}\n\n",
                json!({ "model": model,
                    "choices": [ { "index": 0, "delta": {}, "finish_reason": &raw["finish_reason"] } ],
                    "usage": usage_of(&reply) })
            ),
            "data: [DONE]\n\n".to_string(),
        ]);
        // axum's Body::from_stream wants Item = Result<Bytes, E>; map strings on.
        let stream = futures_util::StreamExt::map(chunks, |s| Ok::<_, std::io::Error>(s.into_bytes()));
        let resp = Response::builder()
            .status(status)
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        return Response::from(resp);
    }

    let model = model.to_string();
    let v = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [ build_choice(&reply) ],
        "usage": usage_of(&reply),
    });
    (status, Json(v)).into_response()
}

async fn list_models(State(st): State<Arc<MockState>>) -> Response {
    let v = json!({
        "object": "list",
        "data": [ { "id": st.model, "object": "model", "created": 0,
                    "max_model_len": 32768 } ],
    });
    Json(v).into_response()
}

/// Debug: dump the messages the mock has received, so a case can assert the
/// request actually reached the backend.
async fn list_seen(State(st): State<Arc<MockState>>) -> Response {
    let seen = st.seen.lock().unwrap().clone();
    Json(json!({ "count": seen.len(), "last": seen.last() })).into_response()
}

async fn embeddings(State(_st): State<Arc<MockState>>, Json(body): Json<Value>) -> Response {
    let input = body
        .get("input")
        .cloned()
        .unwrap_or(Value::Null);
    let list = if input.is_array() {
        input.as_array().unwrap().clone()
    } else {
        vec![input]
    };
    let data: Vec<Value> = list
        .iter()
        .enumerate()
        .map(|(i, _)| {
            // Deterministic 8-dim vector; the i-th dim is 1.0 so different
            // inputs differ (enough for the vector channel to be exercised).
            let mut vec = vec![0.1f32; 8];
            let d = (i % 8) as usize;
            vec[d] = 1.0;
            json!({ "object": "embedding", "index": i, "embedding": vec })
        })
        .collect();
    Json(json!({ "object": "list", "data": data,
        "usage": { "prompt_tokens": 0, "total_tokens": 0 } }))
        .into_response()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let text = std::fs::read_to_string(&args.replies)?;
    let arr: Vec<Value> = serde_json::from_str(&text)?;
    if arr.is_empty() {
        anyhow::bail!("replies 文件为空：{}", args.replies.display());
    }
    let state = Arc::new(MockState {
        model: args.model.clone(),
        replies: Mutex::new(arr.into_iter().collect()),
        seen: Mutex::new(vec![]),
    });

    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/models", get(list_models))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/__seen", get(list_seen))
        .with_state(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = TcpListener::bind(addr).await?;
    // Signal readiness on a line the case can wait on, then serve.
    println!("READY {addr}");
    std::io::Write::flush(&mut std::io::stdout()).ok();
    axum::serve(listener, app).await?;
    Ok(())
}
