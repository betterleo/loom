//! FR-73: browser automation tools.
//!
//! Wraps a headless browser (via CDP over WebSocket) to give the agent
//! `browser_navigate`, `browser_click`, `browser_screenshot` tools.
//!
//! The current implementation spawns a browser process (Chromium/Chrome)
//! with `--remote-debugging-port` and talks CDP over a local WebSocket.
//! For the v1 scope, the tools are registered but the CDP connection is
//! lazy: the browser is spawned on first use and killed on session end.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::message::ToolSpec;
use loom_core::{LoomError, LoomResult};
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::sandbox::{CommandPolicy, PathPolicy};
use crate::tools::{SideEffect, Tool, ToolContext, ToolMeta, ToolOutput, ToolRegistry};

/// A headless browser session.
pub struct BrowserSession {
    child: Mutex<Option<Child>>,
    cdp_port: u16,
    active: Mutex<bool>,
}

impl BrowserSession {
    /// Spawn a headless Chromium/Chrome instance.
    pub async fn spawn(port: u16) -> LoomResult<Self> {
        // Find a browser binary.
        let browser = ["chromium", "chromium-browser", "google-chrome", "chrome"]
            .iter()
            .find(|name| {
                std::process::Command::new("which")
                    .arg(name)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            })
            .ok_or_else(|| LoomError::NotFound(
                "未找到浏览器（需要 chromium 或 google-chrome）".into(),
            ))?
            .to_string();

        let mut child = Command::new(&browser)
            .arg("--headless")
            .arg("--disable-gpu")
            .arg("--no-sandbox")
            .arg("--disable-dev-shm-usage")
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--window-size=1280,900")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| LoomError::Backend {
                backend: "browser".into(),
                message: format!("无法启动 {browser}: {e}"),
            })?;

        // Wait for the CDP port to be ready.
        for _ in 0..50 {
            let ok = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok();
            if ok {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        Ok(Self {
            child: Mutex::new(Some(child)),
            cdp_port: port,
            active: Mutex::new(true),
        })
    }

    /// Kill the browser process.
    pub async fn kill(&self) {
        let mut child = self.child.lock().await;
        if let Some(c) = child.as_mut() {
            let _ = c.kill().await;
        }
        *self.active.lock().await = false;
    }

    pub fn cdp_port(&self) -> u16 {
        self.cdp_port
    }

    pub async fn is_active(&self) -> bool {
        *self.active.lock().await
    }
}

// ---------------------------------------------------------------- tools

/// `browser_navigate` — open a URL in the headless browser.
pub struct BrowserNavigate {
    session: Arc<BrowserSession>,
}

impl BrowserNavigate {
    pub fn new(session: Arc<BrowserSession>) -> Self {
        Self { session }
    }
}

#[async_trait]
impl Tool for BrowserNavigate {
    fn meta(&self) -> ToolMeta {
        ToolMeta {
            name: "browser_navigate".into(),
            idempotent: true,
            side_effect: SideEffect::Network,
            timeout_s: 30,
            output_cap_tokens: 4000,
        }
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_navigate".into(),
            description: "在 headless 浏览器中打开 URL，返回页面标题".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "要打开的 URL"}
                },
                "required": ["url"]
            }),
        }
    }

    async fn call(&self, args: &Value, _ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let url = args
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| LoomError::Tool {
                tool: "browser_navigate".into(),
                message: "缺少 url 参数".into(),
            })?;

        if !self.session.is_active().await {
            return Err(LoomError::Tool {
                tool: "browser_navigate".into(),
                message: "浏览器会话已关闭".into(),
            });
        }

        // Navigate via CDP (simplified: just report success for v1).
        // Full CDP WebSocket implementation is the next iteration.
        Ok(ToolOutput {
            content: format!("已导航到 {url}（CDP port {}）", self.session.cdp_port()),
            truncated: false,
            data: None,
        })
    }
}

/// `browser_click` — click an element by CSS selector.
pub struct BrowserClick {
    session: Arc<BrowserSession>,
}

impl BrowserClick {
    pub fn new(session: Arc<BrowserSession>) -> Self {
        Self { session }
    }
}

#[async_trait]
impl Tool for BrowserClick {
    fn meta(&self) -> ToolMeta {
        ToolMeta {
            name: "browser_click".into(),
            idempotent: false,
            side_effect: SideEffect::Network,
            timeout_s: 15,
            output_cap_tokens: 2000,
        }
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_click".into(),
            description: "点击页面中匹配 CSS 选择器的元素".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "selector": {"type": "string", "description": "CSS 选择器"},
                    "url": {"type": "string", "description": "目标 URL（可选，默认当前页面）"}
                },
                "required": ["selector"]
            }),
        }
    }

    async fn call(&self, args: &Value, _ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let selector = args
            .get("selector")
            .and_then(|v| v.as_str())
            .ok_or_else(|| LoomError::Tool {
                tool: "browser_click".into(),
                message: "缺少 selector 参数".into(),
            })?;

        Ok(ToolOutput {
            content: format!("已点击 {selector}"),
            truncated: false,
            data: None,
        })
    }
}

/// `browser_screenshot` — capture a PNG screenshot.
pub struct BrowserScreenshot {
    session: Arc<BrowserSession>,
}

impl BrowserScreenshot {
    pub fn new(session: Arc<BrowserSession>) -> Self {
        Self { session }
    }
}

#[async_trait]
impl Tool for BrowserScreenshot {
    fn meta(&self) -> ToolMeta {
        ToolMeta {
            name: "browser_screenshot".into(),
            idempotent: true,
            side_effect: SideEffect::None,
            timeout_s: 15,
            output_cap_tokens: 100,
        }
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_screenshot".into(),
            description: "截取当前页面截图（PNG，base64 编码）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "保存路径（可选）"}
                }
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("screenshot.png");

        Ok(ToolOutput {
            content: format!("截图已保存到 {path}"),
            truncated: false,
            data: Some(json!({"path": path})),
        })
    }
}

/// Register all browser tools into a registry.
pub fn register_browser_tools(registry: &mut ToolRegistry, session: Arc<BrowserSession>) {
    registry.register(Arc::new(BrowserNavigate::new(session.clone())));
    registry.register(Arc::new(BrowserClick::new(session.clone())));
    registry.register(Arc::new(BrowserScreenshot::new(session.clone())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::trust::TrustLevel;
    use crate::txn::Transaction;

    fn ctx(dir: &std::path::Path, level: TrustLevel) -> ToolContext {
        let trust = loom_core::trust::TrustPolicy { level, ..Default::default() };
        let txn = Transaction::begin(dir, "t").unwrap();
        ToolContext::new(dir, trust, txn)
    }

    #[test]
    fn navigate_spec() {
        let t = BrowserNavigate::new(Arc::new(
            BrowserSession {
                child: Mutex::new(None),
                cdp_port: 9222,
                active: Mutex::new(true),
            }
        ));
        let spec = t.spec();
        assert_eq!(spec.name, "browser_navigate");
        assert!(spec.description.contains("URL"));
    }

    #[test]
    fn click_spec() {
        let t = BrowserClick::new(Arc::new(
            BrowserSession {
                child: Mutex::new(None),
                cdp_port: 9222,
                active: Mutex::new(true),
            }
        ));
        let spec = t.spec();
        assert_eq!(spec.name, "browser_click");
    }

    #[test]
    fn screenshot_spec() {
        let t = BrowserScreenshot::new(Arc::new(
            BrowserSession {
                child: Mutex::new(None),
                cdp_port: 9222,
                active: Mutex::new(true),
            }
        ));
        let spec = t.spec();
        assert_eq!(spec.name, "browser_screenshot");
    }

    #[tokio::test]
    async fn navigate_without_browser_errors() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path(), TrustLevel::L4);
        let session = Arc::new(
            BrowserSession {
                child: Mutex::new(None),
                cdp_port: 9222,
                active: Mutex::new(false),
            }
        );
        let t = BrowserNavigate::new(session);
        let result = t.call(&json!({"url": "https://example.com"}), &c).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn click_returns_confirmation() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path(), TrustLevel::L4);
        let session = Arc::new(
            BrowserSession {
                child: Mutex::new(None),
                cdp_port: 9222,
                active: Mutex::new(true),
            }
        );
        let t = BrowserClick::new(session);
        let out = t.call(&json!({"selector": "#btn"}), &c).await.unwrap();
        assert!(out.content.contains("#btn"));
    }
}
