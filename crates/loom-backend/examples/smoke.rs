//! Live smoke test against the configured backends.
//! Run with: cargo run -p loom-backend --example smoke

use std::sync::Arc;

use loom_backend::{build, BackendConfig, ChatBackend};
use loom_core::message::{ChatRequest, Message, ToolSpec};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut targets: Vec<Arc<dyn ChatBackend>> = vec![];
    let mut cfg = BackendConfig::ollama();
    cfg.api_key = std::env::var("LOOM_API_KEY").ok();
    targets.push(build(&cfg)?);

    let mut omlx = BackendConfig::omlx();
    omlx.base_url = std::env::var("LOOM_OMLX_URL").unwrap_or_else(|_| "http://127.0.0.1:8100/v1".into());
    omlx.api_key = std::env::var("LOOM_API_KEY").ok();
    if omlx.api_key.is_some() {
        targets.push(build(&omlx)?);
    }

    for b in targets {
        println!("\n=== {} ({}) ===", b.kind().as_str(), b.base_url());
        match b.list_models().await {
            Ok(models) => {
                println!("模型 {} 个:", models.len());
                for m in models.iter().take(6) {
                    println!(
                        "  - {:<52} ctx={:?} {:?}",
                        m.name, m.context_limit, m.family
                    );
                }
                let Some(first) = models.first() else { continue };
                let env_key = match b.kind() {
                    loom_backend::BackendKind::Ollama => "LOOM_SMOKE_MODEL",
                    loom_backend::BackendKind::OpenAiCompat | loom_backend::BackendKind::Mock => {
                        "LOOM_OMLX_MODEL"
                    }
                };
                let model = std::env::var(env_key).unwrap_or_else(|_| {
                    match b.kind() {
                        loom_backend::BackendKind::Ollama => first.name.clone(),
                        loom_backend::BackendKind::OpenAiCompat | loom_backend::BackendKind::Mock => {
                            models
                                .iter()
                                .find(|m| m.name.contains("Coder"))
                                .or_else(|| models.iter().find(|m| m.family.as_deref() == Some("llm")))
                                .map(|m| m.name.clone())
                                .unwrap_or_else(|| first.name.clone())
                        }
                    }
                });
                println!("选用模型: {model}");

                match b.probe(&model).await {
                    Ok(p) => println!("画像: {}", p.describe()),
                    Err(e) => println!("画像失败: {e}"),
                }

                let req = ChatRequest {
                    model: model.clone(),
                    messages: vec![Message::user("用一句话说明你在测试中。")],
                    max_tokens: Some(48),
                    temperature: Some(0.0),
                    ..Default::default()
                };
                match b.chat(&req).await {
                    Ok(r) => println!(
                        "chat ok: {:?} / {} tok / {:.1}s / queue={:?}\n  {}",
                        r.finish_reason,
                        r.usage.total_tokens,
                        r.usage.seconds,
                        r.usage.queue_position,
                        r.message.content.chars().take(120).collect::<String>()
                    ),
                    Err(e) => println!("chat 失败: {e}"),
                }

                let tool_req = ChatRequest {
                    model,
                    messages: vec![Message::user("Read file src/main.rs. Use the tool.")],
                    tools: vec![ToolSpec {
                        name: "read_file".into(),
                        description: "Read a file".into(),
                        parameters: json!({
                            "type": "object",
                            "properties": {"path": {"type": "string"}},
                            "required": ["path"]
                        }),
                    }],
                    max_tokens: Some(128),
                    temperature: Some(0.0),
                    ..Default::default()
                };
                match b.chat(&tool_req).await {
                    Ok(r) => println!(
                        "tools ok: calls={:?} content={}",
                        r.message.tool_calls.iter().map(|c| (c.name.clone(), c.arguments.clone())).collect::<Vec<_>>(),
                        r.message.content.chars().take(60).collect::<String>()
                    ),
                    Err(e) => println!("tools 失败: {e}"),
                }
            }
            Err(e) => println!("列模型失败: {e}"),
        }
    }
    Ok(())
}
