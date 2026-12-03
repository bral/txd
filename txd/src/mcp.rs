use crate::cli_dx::{collect_status, send_apply_dry_run, send_verify_worktree};
use crate::daemon::{DaemonRequest, FileEdit, send_request};
use crate::git_tree::GitPaths;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::Path;

pub fn run_mcp_stdio(worktree_root: &Path) -> Result<(), String> {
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

        if let Some(response) = handle_mcp_message(worktree_root, &msg) {
            writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn handle_mcp_message(worktree_root: &Path, msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");

    let response = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "txd",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }),
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "tx_prepare",
                        "description": "PREFERRED first step before editing files—replaces multiple manual cat/rg turns. In one sub-15ms call, returns full source for target paths, transitive callers, exported signatures, affected test assertions, active agent symbol locks, and matching INV-* rules + required docs from .claude/invariants.yaml. Always call tx_prepare before tx_apply.",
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
                        "description": "PREFERRED way to edit and verify code—replaces raw file writes plus cold biome/eslint/tsc/vitest/bun test shell loops. Prefer compact { old, new } hunk `patches` (or `delete: true`, `from`/`to` renames, or `content` for new files). Stages edits inside an isolated APFS CoW slot, enforces .claude/invariants.yaml pre_checks, formats with biome, runs scoped eslint, warm multi-tsconfig tsserver, and affected tests, promotes atomically on pass, returns `formatted_files`, and mints stage-scoped TreeSHA receipts for git hooks. Set `dry_run: true` to validate without modifying the live worktree.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "edits": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "path": { "type": "string", "description": "Target repo-relative path for content, patches, or delete" },
                                            "content": { "type": "string", "description": "Full file text (prefer `patches` when editing existing files)" },
                                            "patches": {
                                                "type": "array",
                                                "description": "Preferred surgical hunk replacements ({ old, new }) with 2-3 context lines so each `old` matches uniquely",
                                                "items": {
                                                    "type": "object",
                                                    "properties": {
                                                        "old": { "type": "string" },
                                                        "new": { "type": "string" }
                                                    },
                                                    "required": ["old", "new"]
                                                }
                                            },
                                            "delete": { "type": "boolean", "description": "Set true to delete `path`" },
                                            "from": { "type": "string", "description": "Source path when renaming/moving a file" },
                                            "to": { "type": "string", "description": "Destination path when renaming/moving a file" }
                                        }
                                    }
                                },
                                "dry_run": {
                                    "type": "boolean",
                                    "description": "When true, runs all guardrails, lint, warm typecheck, and affected tests in the isolated CoW slot without promoting changes to the live worktree or creating a branch commit."
                                },
                                "branch": {
                                    "type": "string",
                                    "description": "Optional branch name to commit directly via git commit-tree without touching live worktree"
                                },
                                "message": { "type": "string" },
                                "agent_id": { "type": "string" }
                            },
                            "required": ["edits"]
                        }
                    },
                    {
                        "name": "tx_verify",
                        "description": "Verifies all uncommitted working-tree changes inside an isolated CoW slot (guardrails, lint, warm tsserver typecheck, affected tests) and mints stage-scoped TreeSHA receipts so git commit/push hooks skip already-proven stages. Use instead of running raw tsc/vitest/bun test loops after direct disk edits.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        }
                    },
                    {
                        "name": "tx_status",
                        "description": "Returns txd daemon health (running state, PID, uptime, test runner, CoW slots), verified TreeSHA receipt counts, and cumulative saved-time ROI metrics from SQLite.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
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
            let result = dispatch_tool_call(worktree_root, name, args);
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

    Some(response)
}

fn dispatch_tool_call(worktree_root: &Path, name: &str, args: Value) -> Result<String, String> {
    match name {
        "tx_prepare" => {
            let paths: Vec<String> = serde_json::from_value(
                args.get("paths").cloned().unwrap_or(json!([])),
            )
            .map_err(|e| e.to_string())?;
            let val = send_request(worktree_root, &DaemonRequest::Prepare { paths })?;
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
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let val = if dry_run {
                send_apply_dry_run(worktree_root, edits, branch, message, agent_id)?
            } else {
                send_request(
                    worktree_root,
                    &DaemonRequest::Apply {
                        edits,
                        branch,
                        message,
                        agent_id,
                    },
                )?
            };
            let is_ok = val.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
            let pretty = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
            if is_ok { Ok(pretty) } else { Err(pretty) }
        }
        "tx_verify" => {
            let val = send_verify_worktree(worktree_root)?;
            let is_ok = val.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
            let pretty = serde_json::to_string_pretty(&val).map_err(|e| e.to_string())?;
            if is_ok { Ok(pretty) } else { Err(pretty) }
        }
        "tx_status" => {
            let git_paths = GitPaths::resolve(worktree_root)?;
            let val = collect_status(&git_paths)?;
            serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
        }
        "tx_lock_symbol" => {
            let path = args["path"].as_str().unwrap_or("").to_string();
            let symbol = args["symbol"].as_str().unwrap_or("").to_string();
            let agent_id = args["agent_id"].as_str().unwrap_or("").to_string();
            let val = send_request(
                worktree_root,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn handles_ping_initialize_and_tools_list() {
        let root = PathBuf::from(".");

        let ping = handle_mcp_message(&root, &json!({"jsonrpc":"2.0","id":7,"method":"ping"}))
            .expect("ping response");
        assert_eq!(ping, json!({"jsonrpc":"2.0","id":7,"result":{}}));

        let init =
            handle_mcp_message(&root, &json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
                .expect("init response");
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            json!(env!("CARGO_PKG_VERSION"))
        );

        let list =
            handle_mcp_message(&root, &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
                .expect("tools/list response");
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"tx_prepare"));
        assert!(names.contains(&"tx_apply"));
        assert!(names.contains(&"tx_verify"));
        assert!(names.contains(&"tx_status"));
        assert!(names.contains(&"tx_lock_symbol"));

        let apply_tool = tools.iter().find(|t| t["name"] == "tx_apply").unwrap();
        assert_eq!(
            apply_tool["inputSchema"]["properties"]["dry_run"]["type"],
            json!("boolean")
        );
    }
}
