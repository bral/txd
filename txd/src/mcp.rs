use crate::daemon::{DaemonRequest, FileEdit, send_request};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::Path;

/// Runs a JSON-RPC 2.0 Model Context Protocol (MCP) server over stdio,
/// exposing `tx_prepare`, `tx_apply`, and `tx_lock_symbol` to Claude Code, Codex, Cursor, or T3 Code.
pub fn run_mcp_stdio(repo_root: &Path) -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) if !l.trim().is_empty() => l,
            Ok(_) => continue,
            Err(_) => break,
        };

        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // Ignore notifications (no id) such as notifications/initialized
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "txd", "version": "0.1.0" }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        {
                            "name": "tx_prepare",
                            "description": "Call BEFORE editing files. Returns file source, transitive callers, active agent symbol locks, and all existing Vitest expect() spec assertions covering those files.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "paths": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "description": "Repo-relative file paths to inspect prior to editing"
                                    }
                                },
                                "required": ["paths"]
                            }
                        },
                        {
                            "name": "tx_apply",
                            "description": "Atomically formats (Biome), checks types (warm tsserver), and runs ONLY affected specs in an isolated CoW workspace + DB slot. Promotes on pass and signs a Git TreeSHA receipt.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "edits": {
                                        "type": "array",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "path": { "type": "string" },
                                                "content": { "type": "string" }
                                            },
                                            "required": ["path", "content"]
                                        }
                                    },
                                    "branch": {
                                        "type": "string",
                                        "description": "Optional branch name to commit directly via git commit-tree without touching live working directory"
                                    },
                                    "message": { "type": "string" },
                                    "agent_id": { "type": "string" }
                                },
                                "required": ["edits"]
                            }
                        },
                        {
                            "name": "tx_lock_symbol",
                            "description": "Acquires a live Serializable Snapshot Isolation (SSI) intent lock on a file symbol so concurrent agents detect collisions immediately.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "symbol": { "type": "string" },
                                    "agent_id": { "type": "string" }
                                },
                                "required": ["path", "symbol", "agent_id"]
                            }
                        }
                    ]
                }
            }),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let result = dispatch_tool_call(repo_root, name, args);
                match result {
                    Ok(text) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }
                    }),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn dispatch_tool_call(repo_root: &Path, name: &str, args: Value) -> Result<String, String> {
    match name {
        "tx_prepare" => {
            let paths: Vec<String> = serde_json::from_value(
                args.get("paths").cloned().unwrap_or(json!([])),
            )
            .map_err(|e| e.to_string())?;
            let val = send_request(repo_root, &DaemonRequest::Prepare { paths })?;
            serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
        }
        "tx_apply" => {
            let edits: Vec<FileEdit> = serde_json::from_value(
                args.get("edits").cloned().unwrap_or(json!([])),
            )
            .map_err(|e| e.to_string())?;
            let branch = args.get("branch").and_then(|v| v.as_str()).map(String::from);
            let message = args
                .get("message")
                .and_then(|v| v.as_str())
                .map(String::from);
            let agent_id = args
                .get("agent_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let val = send_request(
                repo_root,
                &DaemonRequest::Apply {
                    edits,
                    branch,
                    message,
                    agent_id,
                },
            )?;
            let is_ok = val.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
            let pretty = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
            if is_ok { Ok(pretty) } else { Err(pretty) }
        }
        "tx_lock_symbol" => {
            let path = args["path"].as_str().unwrap_or("").to_string();
            let symbol = args["symbol"].as_str().unwrap_or("").to_string();
            let agent_id = args["agent_id"].as_str().unwrap_or("").to_string();
            let val = send_request(
                repo_root,
                &DaemonRequest::LockSymbol {
                    path,
                    symbol,
                    agent_id,
                },
            )?;
            serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown tool: {other}")),
    }
}
