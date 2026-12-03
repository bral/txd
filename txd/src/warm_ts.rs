use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct WarmTsServer {
    repo_root: PathBuf,
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    seq: u64,
}

impl WarmTsServer {
    pub fn spawn_and_warm(repo_root: &Path) -> Result<Self, String> {
        let tsserver = repo_root.join("node_modules/typescript/lib/tsserver.js");
        if !tsserver.exists() {
            return Err(format!("tsserver.js not found at {}", tsserver.display()));
        }

        let mut child = Command::new("node")
            .arg(&tsserver)
            .arg("--disableAutomaticTypingAcquisition")
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn tsserver: {e}"))?;

        let stdin = child.stdin.take().ok_or("missing tsserver stdin")?;
        let stdout = child.stdout.take().ok_or("missing tsserver stdout")?;
        let mut srv = Self {
            repo_root: repo_root.to_path_buf(),
            child,
            stdin,
            reader: BufReader::new(stdout),
            seq: 0,
        };

        // Pre-warm TypeScript project graph (loads 250+ .d.ts files once at daemon boot)
        if let Some(seed_ts) = find_first_ts_file(repo_root) {
            let s = seed_ts.to_string_lossy().to_string();
            let _ = srv.request("updateOpen", json!({ "openFiles": [{ "file": s }] }));
            let _ = srv.request("updateOpen", json!({ "closedFiles": [s] }));
        }

        Ok(srv)
    }

    /// Evaluates candidate file contents purely in tsserver RAM across both modified files
    /// and their affected callers in ~10-25ms, then reverts in-memory overrides cleanly.
    pub fn check_in_memory(
        &mut self,
        overrides: &[(PathBuf, String)],
        extra_check_rel_paths: &[String],
    ) -> Result<Vec<String>, String> {
        let mut closed_before = Vec::new();
        let mut open_files = Vec::new();

        for (rel, content) in overrides {
            let abs = self.repo_root.join(rel).to_string_lossy().to_string();
            closed_before.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": content,
                "scriptKindName": "TS"
            }));
        }

        // Open extra dependent files from disk so tsserver checks broken caller signatures too
        let mut opened_dependents = Vec::new();
        for dep_rel in extra_check_rel_paths {
            if overrides.iter().any(|(r, _)| r.to_string_lossy() == *dep_rel) {
                continue;
            }
            let abs_path = self.repo_root.join(dep_rel);
            if abs_path.exists() {
                let abs = abs_path.to_string_lossy().to_string();
                opened_dependents.push((dep_rel.clone(), abs.clone()));
                open_files.push(json!({ "file": abs }));
            }
        }

        // Close any stale open state FIRST; in tsserver `applyChangesInOpenFiles`, passing a file
        // in both `openFiles` and `closedFiles` in one call closes it LAST (reverting to disk!).
        if !closed_before.is_empty() {
            self.request("updateOpen", json!({ "closedFiles": closed_before }))?;
        }
        self.request("updateOpen", json!({ "openFiles": open_files }))?;

        let mut check_targets: Vec<(String, String)> = overrides
            .iter()
            .map(|(r, _)| {
                (
                    r.to_string_lossy().to_string(),
                    self.repo_root.join(r).to_string_lossy().to_string(),
                )
            })
            .collect();
        check_targets.extend(opened_dependents);

        let mut diagnostics = Vec::new();
        for (rel_display, abs) in &check_targets {
            for cmd in ["syntacticDiagnosticsSync", "semanticDiagnosticsSync"] {
                let resp = self.request(cmd, json!({ "file": abs }))?;
                if let Some(arr) = resp.get("body").and_then(|b| b.as_array()) {
                    for d in arr {
                        let line = d["start"]["line"].as_u64().unwrap_or(0);
                        let code = d["code"].as_u64().unwrap_or(0);
                        let text = d["text"].as_str().unwrap_or("type error");
                        diagnostics.push(format!("{rel_display}:{line} [TS{code}] {text}"));
                    }
                }
            }
        }

        // Revert all temporary buffer overrides so tsserver stays synced with disk truth
        let all_closed: Vec<String> = check_targets.into_iter().map(|(_, abs)| abs).collect();
        let _ = self.request("updateOpen", json!({ "closedFiles": all_closed }));

        Ok(diagnostics)
    }

    /// Notify tsserver that promoted files changed on disk so its disk cache refreshes.
    pub fn reload_disk_files(&mut self, rel_paths: &[PathBuf]) -> Result<(), String> {
        for rel in rel_paths {
            let abs = self.repo_root.join(rel);
            if let Ok(content) = fs::read_to_string(&abs) {
                let abs_s = abs.to_string_lossy().to_string();
                let _ = self.request("updateOpen", json!({ "closedFiles": [&abs_s] }));
                let _ = self.request(
                    "updateOpen",
                    json!({ "openFiles": [{ "file": &abs_s, "fileContent": content }] }),
                );
                let _ = self.request("updateOpen", json!({ "closedFiles": [&abs_s] }));
            }
        }
        Ok(())
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        self.seq += 1;
        let target_seq = self.seq;
        let payload = json!({
            "seq": target_seq,
            "type": "request",
            "command": command,
            "arguments": arguments
        });
        writeln!(self.stdin, "{payload}").map_err(|e| format!("tsserver write error: {e}"))?;
        self.stdin
            .flush()
            .map_err(|e| format!("tsserver flush error: {e}"))?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| format!("tsserver read error: {e}"))?;
            if n == 0 {
                return Err("tsserver exited unexpectedly".to_string());
            }
            let trimmed = line.trim();
            if trimmed.starts_with('{') {
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if val["type"] == "response" && val["request_seq"].as_u64() == Some(target_seq) {
                        return Ok(val);
                    }
                }
            }
        }
    }
}

impl Drop for WarmTsServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_first_ts_file(dir: &Path) -> Option<PathBuf> {
    let src = dir.join("src");
    let search = if src.is_dir() { src } else { dir.to_path_buf() };
    walk_for_ts(&search)
}

fn walk_for_ts(dir: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if p.is_dir() {
            if let Some(found) = walk_for_ts(&p) {
                return Some(found);
            }
        } else if name.ends_with(".ts") {
            return Some(p);
        }
    }
    None
}
