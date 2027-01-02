//! Stage D.5: External MCP Client Bridge (`stdio` + Streamable HTTP JSON-RPC 2.0).
//!
//! Reads `config/mcp.yaml` definitions, discovers tools via `tools/list`, and adapts
//! each tool into an AN0 native `Tool` (`mcp__<server>__<tool>`) so it automatically
//! inherits role isolation, approval gating, timeout/cancellation, `SpillStore`, and
//! telemetry without bypassing any AN0 security boundary.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};
use crate::registry::ToolRegistry;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransport,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_mcp_timeout_ms")]
    pub timeout_ms: u64,
    /// Explicit read-only tool names allowed to run concurrently (`is_concurrency_safe = true`).
    #[serde(default)]
    pub read_only_tools: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_mcp_timeout_ms() -> u64 {
    30_000
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpConfigFile {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpDiscoveredTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_object_schema", rename = "inputSchema")]
    pub input_schema: Value,
}

fn default_object_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

pub fn load_mcp_config(path: &Path) -> Result<McpConfigFile, String> {
    if !path.is_file() {
        return Ok(McpConfigFile::default());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读取 mcp.yaml 失败: {e}"))?;
    serde_yaml_ng::from_str(&raw).map_err(|e| format!("解析 mcp.yaml 失败: {e}"))
}

fn sanitize_ident(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub fn mcp_qualified_tool_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_ident(server_name),
        sanitize_ident(tool_name)
    )
}

/// Perform a single JSON-RPC 2.0 request over `stdio` or `streamable_http`.
pub async fn mcp_rpc_call(
    server: &McpServerConfig,
    method: &str,
    params: Value,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Value, String> {
    let timeout = Duration::from_millis(server.timeout_ms.clamp(1_000, 180_000));
    let req_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });

    match server.transport {
        McpTransport::Stdio => {
            let cmd_bin = server
                .command
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("MCP stdio 服务器 '{}' 缺少 command", server.name))?;
            let mut cmd = Command::new(cmd_bin);
            cmd.args(&server.args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            for (k, v) in &server.env {
                if let Some(env_ref) = v.strip_prefix('$') {
                    if let Ok(resolved) = std::env::var(env_ref) {
                        cmd.env(k, resolved);
                    }
                } else {
                    cmd.env(k, v);
                }
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("启动 MCP stdio 服务器 '{}' 失败: {e}", server.name))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "无法打开 MCP 子进程 stdin".to_string())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "无法打开 MCP 子进程 stdout".to_string())?;
            let mut line_payload = serde_json::to_string(&req_body).map_err(|e| e.to_string())?;
            line_payload.push('\n');
            stdin
                .write_all(line_payload.as_bytes())
                .await
                .map_err(|e| format!("写入 MCP stdin 失败: {e}"))?;
            let _ = stdin.flush().await;
            drop(stdin);

            let mut reader = BufReader::new(stdout).lines();
            let read_fut = async {
                while let Some(line) = reader
                    .next_line()
                    .await
                    .map_err(|e| format!("读取 MCP stdout 失败: {e}"))?
                {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                        && (val.get("result").is_some() || val.get("error").is_some())
                    {
                        return Ok(val);
                    }
                }
                Err(format!("MCP stdio 服务器 '{}' 未返回 JSON-RPC 响应", server.name))
            };

            let resp = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    return Err("MCP 调用已取消".to_string());
                }
                res = tokio::time::timeout(timeout, read_fut) => {
                    match res {
                        Ok(inner) => inner?,
                        Err(_) => {
                            let _ = child.kill().await;
                            return Err(format!("MCP stdio 调用超时 ({}ms)", timeout.as_millis()));
                        }
                    }
                }
            };
            let _ = child.kill().await;
            extract_jsonrpc_result(resp)
        }
        McpTransport::StreamableHttp => {
            let url = server
                .url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| format!("MCP HTTP 服务器 '{}' 缺少 url", server.name))?;
            let client = reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .map_err(|e| format!("构造 HTTP 客户端失败: {e}"))?;
            let send_fut = async {
                let res = client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&req_body)
                    .send()
                    .await
                    .map_err(|e| format!("MCP HTTP 请求失败: {e}"))?;
                let status = res.status();
                let text = res
                    .text()
                    .await
                    .map_err(|e| format!("读取 MCP HTTP 响应失败: {e}"))?;
                if !status.is_success() {
                    return Err(format!("MCP HTTP 返回状态 {status}: {text}"));
                }
                let val: Value = serde_json::from_str(&text)
                    .map_err(|e| format!("解析 MCP HTTP JSON 失败: {e}"))?;
                Ok(val)
            };
            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err("MCP HTTP 调用已取消".to_string()),
                res = send_fut => res?,
            };
            extract_jsonrpc_result(resp)
        }
    }
}

fn extract_jsonrpc_result(resp: Value) -> Result<Value, String> {
    if let Some(err) = resp.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error");
        return Err(format!("MCP 错误: {msg}"));
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| "MCP 响应缺少 result 字段".to_string())
}

/// Discover tools from an MCP server via `tools/list`.
pub async fn discover_mcp_tools(
    server: &McpServerConfig,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<McpDiscoveredTool>, String> {
    let result = mcp_rpc_call(server, "tools/list", json!({}), cancel).await?;
    let list = result
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        if let Ok(t) = serde_json::from_value::<McpDiscoveredTool>(item)
            && !t.name.trim().is_empty()
        {
            out.push(t);
        }
    }
    Ok(out)
}

pub struct McpToolAdapter {
    qualified_name: &'static str,
    description: &'static str,
    schema: Value,
    remote_tool_name: String,
    server: Arc<McpServerConfig>,
    read_only: bool,
}

impl McpToolAdapter {
    pub fn new(server: Arc<McpServerConfig>, tool: McpDiscoveredTool) -> Self {
        let qname = mcp_qualified_tool_name(&server.name, &tool.name);
        let desc = if tool.description.trim().is_empty() {
            format!("[MCP:{}] {}", server.name, tool.name)
        } else {
            format!("[MCP:{}] {}", server.name, tool.description.trim())
        };
        let read_only = server
            .read_only_tools
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&tool.name));
        Self {
            qualified_name: Box::leak(qname.into_boxed_str()),
            description: Box::leak(desc.into_boxed_str()),
            schema: tool.input_schema,
            remote_tool_name: tool.name,
            server,
            read_only,
        }
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &'static str {
        self.qualified_name
    }

    fn description(&self) -> &'static str {
        self.description
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.qualified_name,
                "description": self.description,
                "parameters": self.schema.clone()
            }
        })
    }

    fn permission(&self) -> ToolPermission {
        // Default admin-only per AGENT_V2_PLAN Stage D.5
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        self.read_only
    }

    fn default_risk(&self, _args: &Value) -> crate::protocol::ToolRisk {
        if self.read_only {
            crate::protocol::ToolRisk::Low
        } else {
            crate::protocol::ToolRisk::Medium
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let params = json!({
            "name": self.remote_tool_name,
            "arguments": args,
        });
        match mcp_rpc_call(&self.server, "tools/call", params, &ctx.cancel).await {
            Ok(result) => {
                let raw_text = serde_json::to_string(&result).unwrap_or_default();
                let inline_limit = ctx
                    .config
                    .get()
                    .models
                    .features
                    .agent_spill_inline_chars
                    .max(2_000);
                if raw_text.chars().count() > inline_limit {
                    let store = ctx.effective_spill_store();
                    let scope_id = ctx.spill_scope_key();
                    let outcome = store.spill_if_oversized(
                        &ctx.user_id,
                        &scope_id,
                        self.qualified_name,
                        &raw_text,
                        inline_limit,
                    );
                    if let Some(spill_ref) = outcome.spilled {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "tool": self.qualified_name,
                            "content": outcome.inline_text,
                            "spilled": true,
                            "spill_path": spill_ref.locator.to_string_lossy().to_string(),
                        })));
                    }
                }
                Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "tool": self.qualified_name,
                    "result": result,
                })))
            }
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "tool": self.qualified_name,
                "error": err,
            }))),
        }
    }
}

/// Discover and register all enabled MCP server tools into `registry`.
pub async fn register_mcp_servers_into_registry(
    config: &McpConfigFile,
    registry: &mut ToolRegistry,
    cancel: &tokio_util::sync::CancellationToken,
) -> (usize, Vec<String>) {
    let mut registered = 0usize;
    let mut errors = Vec::new();
    for srv in config.servers.iter().filter(|s| s.enabled) {
        match discover_mcp_tools(srv, cancel).await {
            Ok(tools) => {
                let arc_srv = Arc::new(srv.clone());
                for t in tools {
                    let adapter = McpToolAdapter::new(Arc::clone(&arc_srv), t);
                    registry.register(Arc::new(adapter));
                    registered += 1;
                }
            }
            Err(err) => errors.push(format!("MCP '{}' 探测失败: {err}", srv.name)),
        }
    }
    (registered, errors)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::spill::SpillStore;
    use tempfile::TempDir;

    #[tokio::test]
    async fn mcp_stdio_discovers_calls_and_spills_large_output() {
        // Minimal mock stdio MCP server using sh + python3 (or pure sh echo)
        let script = r#"
import sys, json
line = sys.stdin.readline()
req = json.loads(line)
m = req.get("method")
if m == "tools/list":
    resp = {"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo_big","description":"echo large text","inputSchema":{"type":"object","properties":{"n":{"type":"integer"}}}}]}}
elif m == "tools/call":
    n = req["params"]["arguments"].get("n", 10)
    resp = {"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"X" * n}]}}
else:
    resp = {"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown"}}
print(json.dumps(resp), flush=True)
"#;
        let cfg = McpServerConfig {
            name: "local-demo".into(),
            transport: McpTransport::Stdio,
            command: Some("python3".into()),
            args: vec!["-c".into(), script.into()],
            url: None,
            env: HashMap::new(),
            timeout_ms: 10_000,
            read_only_tools: vec!["echo_big".into()],
            enabled: true,
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let tools = discover_mcp_tools(&cfg, &cancel).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo_big");

        let adapter = McpToolAdapter::new(Arc::new(cfg.clone()), tools[0].clone());
        assert_eq!(adapter.name(), "mcp__local_demo__echo_big");
        assert!(adapter.is_concurrency_safe(&json!({})));
        assert_eq!(adapter.permission(), ToolPermission::Master);

        // Call via RPC + verify SpillStore integration
        let rpc_out = mcp_rpc_call(
            &cfg,
            "tools/call",
            json!({"name": "echo_big", "arguments": {"n": 5000}}),
            &cancel,
        )
        .await
        .unwrap();
        let raw_text = serde_json::to_string(&rpc_out).unwrap();
        let dir = TempDir::new().unwrap();
        let store = SpillStore::new(dir.path().join("spill"), Duration::from_secs(3600));
        let outcome = store.spill_if_oversized("admin", "private", adapter.name(), &raw_text, 2_000);
        assert!(outcome.truncated);
        assert!(outcome.spilled.is_some());
    }
}
