//! MCP server (stdio, JSON-RPC 2.0).
//!
//! This is the agent-facing surface. An agent should never have to guess a
//! shell command: every capability is a typed tool with a JSON schema and a
//! structured result.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::supervisor::Supervisor;

pub async fn serve_stdio(root: PathBuf) -> Result<()> {
    let sup = Arc::new(Supervisor::new(root.clone()));
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}});
                stdout.write_all(format!("{err}\n").as_bytes()).await?;
                stdout.flush().await?;
                continue;
            }
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        // Notifications have no id and must not be answered.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let resp = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sitebox", "version": env!("CARGO_PKG_VERSION") }
            }),
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match call(&root, &sup, name, args).await {
                    Ok(v) => json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                        "isError": false
                    }),
                    Err(e) => json!({
                        "content": [{ "type": "text", "text": format!("{e:#}") }],
                        "isError": true
                    }),
                }
            }
            other => {
                let err = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("unknown method {other}")}});
                stdout.write_all(format!("{err}\n").as_bytes()).await?;
                stdout.flush().await?;
                continue;
            }
        };
        let out = json!({ "jsonrpc": "2.0", "id": id, "result": resp });
        stdout.write_all(format!("{out}\n").as_bytes()).await?;
        stdout.flush().await?;
    }
    Ok(())
}

fn tools() -> Vec<Value> {
    crate::tool_registry::mcp_tools()
}

async fn call(
    root: &std::path::Path,
    sup: &Arc<Supervisor>,
    name: &str,
    args: Value,
) -> Result<Value> {
    let spec = crate::tool_registry::find_mcp(name)
        .ok_or_else(|| anyhow::anyhow!("unknown tool `{name}`"))?;
    match spec.handler {
        crate::tool_registry::Handler::Core(op) => {
            crate::tool_registry::invoke_core(root, sup, op, &args).await
        }
        crate::tool_registry::Handler::Studio => {
            let studio_name = spec
                .studio
                .ok_or_else(|| anyhow::anyhow!("`{name}` has no Studio implementation"))?;
            let st = crate::studio::StudioState::new(
                root.to_path_buf(),
                sup.clone(),
                reqwest::Client::new(),
            );
            crate::studio::tools::execute_stateless(&st, studio_name, &args).await
        }
    }
}

/// Kept as a public helper for callers that used the old MCP module directly.
/// The dashboard owns the live process map, so its doctor view is
/// authoritative (it does not infer running state from lifecycle files).
pub async fn doctor(root: &std::path::Path, sup: &Supervisor) -> Value {
    crate::tool_registry::doctor_with(root, sup, true).await
}
