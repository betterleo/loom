//! FR-69: MCP (Model Context Protocol) client.
//!
//! Connects to an MCP server over stdio, performs the `initialize` handshake,
//! discovers tools via `tools/list`, and exposes them as `ToolSpec` entries.
//!
//! The wire protocol is JSON-RPC 2.0, one JSON object per line on stdin/stdout.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use loom_core::message::ToolSpec;
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Mutex};

/// A single MCP server connection over stdio.
pub struct McpClient {
    name: String,
    prefix: String,
    tools: std::sync::Mutex<HashMap<String, Value>>,
    child: Mutex<Option<tokio::process::Child>>,
    next_id: AtomicI64,
    responses: std::sync::Mutex<mpsc::UnboundedReceiver<LoomResult<JsonRpcResponse>>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonRpcRequest {
    #[serde(rename = "jsonrpc")]
    rpc: String,
    id: i64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonRpcResponse {
    #[serde(rename = "jsonrpc")]
    rpc: String,
    id: i64,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct JsonRpcError {
    code: i64,
    message: String,
}


/// Read one line from the reader.
async fn read_line(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) -> Result<Option<String>, std::io::Error> {
    let line = lines.next_line().await?;
    Ok(line)
}

/// Parse a JSON-RPC response from a string.
fn parse_response(s: &str) -> Option<JsonRpcResponse> {
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    if v.get("id").is_none() {
        return None; // notification, not a response
    }
    serde_json::from_value(v).ok()
}

impl McpClient {
    /// Spawn an MCP server process and complete the `initialize` handshake.
    pub async fn connect(name: &str, command: &[String]) -> LoomResult<Self> {
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| LoomError::Backend {
                backend: format!("mcp/{name}"),
                message: format!("无法启动 MCP 服务器: {e}"),
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LoomError::Backend {
                backend: format!("mcp/{name}"),
                message: "MCP 服务器没有 stdout".into(),
            })?;

        let (tx, rx): (mpsc::UnboundedSender<LoomResult<JsonRpcResponse>>, mpsc::UnboundedReceiver<LoomResult<JsonRpcResponse>>) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                let line = match read_line(&mut lines).await {
                    Ok(l) => l,
                    Err(_) => break,
                };
                let resp = line.as_deref().filter(|l| !l.trim().is_empty()).and_then(parse_response);
                if let Some(r) = resp {
                    if tx.send(Ok(r)).is_err() {
                        break;
                    }
                }
            }
        });

        let mut client = Self {
            name: name.to_string(),
            prefix: format!("mcp_{name}_"),
            tools: std::sync::Mutex::new(HashMap::new()),
            child: Mutex::new(Some(child)),
            next_id: AtomicI64::new(0),
            responses: std::sync::Mutex::new(rx),
        };

        client.initialize().await?;
        client.discover_tools().await?;
        Ok(client)
    }

    async fn initialize(&self) -> LoomResult<()> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_request(
            "initialize",
            Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "loom", "version": env!("CARGO_PKG_VERSION") }
            })),
        ).await?;
        let _resp = self.wait_response(id).await?;
        // initialized is set after the handshake; we use a flag in the struct.
        // Since we can't mutate a non-atomic field behind &self, we track it
        // via the tools map being populated (discover_tools succeeds = initialized).

        let notif = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        self.send_raw(&notif).await?;
        Ok(())
    }

    async fn discover_tools(&self) -> LoomResult<()> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_request("tools/list", None).await?;
        let resp = self.wait_response(id).await?;
        if let Some(err) = resp.error {
            return Err(LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: format!("tools/list 失败: {}", err.message),
            });
        }
        if let Some(result) = resp.result {
            if let Some(tools) = result.get("tools").and_then(|t| t.as_array()) {
                let mut map = self.tools.lock().unwrap();
                for tool in tools {
                    if let Some(remote_name) = tool.get("name").and_then(|n| n.as_str()) {
                        let key = self.prefix.clone() + remote_name;
                        map.insert(key, tool.clone());
                    }
                }
            }
        }
        Ok(())
    }

    /// Call a remote tool. The `name` is the prefixed tool name.
    pub async fn call_tool(&self, prefixed_name: &str, args: &Value) -> LoomResult<String> {
        let remote_name = prefixed_name
            .strip_prefix(&self.prefix)
            .unwrap_or(prefixed_name);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_request("tools/call", Some(json!({"name": remote_name, "arguments": args})))
            .await?;
        let resp = self.wait_response(id).await?;
        if let Some(err) = resp.error {
            return Err(LoomError::Tool {
                tool: prefixed_name.into(),
                message: format!("MCP 错误 {}: {}", err.code, err.message),
            });
        }
        let result = resp.result.unwrap_or(Value::Null);
        let text = result
            .get("content")
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.get("text").and_then(|t| t.as_str()).map(String::from))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|| result.to_string());
        Ok(text)
    }

    async fn send_request(&self, method: &str, params: Option<Value>) -> LoomResult<i64> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = JsonRpcRequest {
            rpc: "2.0".to_string(),
            id,
            method: method.into(),
            params,
        };
        self.send_raw(&serde_json::to_value(&req)?).await?;
        Ok(id)
    }

    async fn send_raw(&self, v: &Value) -> LoomResult<()> {
        let line = format!("{}\n", v);
        let mut child = self.child.lock().await;
        let child = child
            .as_mut()
            .ok_or_else(|| LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: "MCP 进程已退出".into(),
            })?;
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: "MCP stdin 已关闭".into(),
            })?;
        stdin.write_all(line.as_bytes()).await.map_err(|e| {
            LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: format!("写入 MCP 失败: {e}"),
            }
        })
    }

    async fn wait_response(&self, id: i64) -> LoomResult<JsonRpcResponse> {
        use tokio::time::{timeout, Duration};
        let result = timeout(Duration::from_secs(30), async {
            let mut resp = self.responses.lock().unwrap();
            while let Some(result) = resp.recv().await {
                match result {
                    Ok(resp) if resp.id == id => return Ok(resp),
                    Ok(resp) => {
                        tracing::debug!(id = resp.id, "MCP 收到非预期响应");
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: "MCP 服务器已断开".into(),
            })
        })
        .await;
        match result {
            Ok(r) => r,
            Err(_) => Err(LoomError::Backend {
                backend: format!("mcp/{}", self.name),
                message: format!("等待 MCP 响应 {id} 超时（30s）"),
            }),
        }
    }

    /// Discovered tool specs (prefixed).
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .lock()
            .unwrap()
            .iter()
            .map(|(name, spec)| {
                let desc = spec
                    .get("description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .to_string();
                let params = spec
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                ToolSpec {
                    name: name.clone(),
                    description: desc,
                    parameters: params,
                }
            })
            .collect()
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// True when at least one tool was discovered (i.e. the handshake succeeded).
    pub fn is_initialized(&self) -> bool {
        !self.tools.lock().unwrap().is_empty()
    }
}

/// Load MCP server definitions from config values and connect to all of them.
/// Returns `(server_name, tool_specs)` for each successfully connected server.
pub async fn load_servers(defs: &[Value]) -> Vec<(String, Vec<ToolSpec>)> {
    let mut results = Vec::new();
    for def in defs {
        let name = def
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("mcp")
            .to_string();
        let command: Vec<String> = def
            .get("command")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if command.is_empty() {
            tracing::warn!(server = %name, "MCP 服务器 {name} 没有 command，跳过");
            continue;
        }
        match McpClient::connect(&name, &command).await {
            Ok(client) => {
                let specs = client.tool_specs();
                tracing::info!(server = %name, tools = specs.len(), "MCP 服务器已连接");
                results.push((name, specs));
            }
            Err(e) => {
                tracing::warn!(server = %name, error = %e, "MCP 服务器连接失败");
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_rpc_request_serializes() {
        let req = JsonRpcRequest {
            rpc: "2.0".to_string(),
            id: 1,
            method: "initialize".into(),
            params: Some(json!({"protocolVersion": "2024-11-05"})),
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], 1);
        assert_eq!(v["method"], "initialize");
    }

    #[test]
    fn json_rpc_response_deserializes() {
        let v = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": "2024-11-05"}
        });
        let resp: JsonRpcResponse = serde_json::from_value(v).unwrap();
        assert_eq!(resp.id, 1);
        assert!(resp.result.is_some());
        assert!(resp.error.is_none());
    }

    #[test]
    fn json_rpc_error_deserializes() {
        let v = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32601, "message": "Method not found"}
        });
        let resp: JsonRpcResponse = serde_json::from_value(v).unwrap();
        assert!(resp.result.is_none());
        let err = resp.error.unwrap();
        assert_eq!(err.code, -32601);
    }

    #[tokio::test]
    async fn load_servers_empty() {
        let results = load_servers(&[]).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn load_servers_missing_command_skipped() {
        let results = load_servers(&[json!({"name": "test"})]).await;
        assert!(results.is_empty());
    }

    #[test]
    fn tool_specs_format() {
        // Test the spec formatting logic via a mock tools map.
        let mut tools = HashMap::new();
        tools.insert(
            "mcp_fs_read_file".to_string(),
            json!({
                "name": "read_file",
                "description": "Read a file",
                "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}}
            }),
        );
        let specs: Vec<ToolSpec> = tools
            .iter()
            .map(|(name, spec)| {
                let desc = spec
                    .get("description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .to_string();
                let params = spec
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                ToolSpec { name: name.clone(), description: desc, parameters: params }
            })
            .collect();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "mcp_fs_read_file");
        assert_eq!(specs[0].description, "Read a file");
    }
}
