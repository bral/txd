use crate::spec_index::discover_workspace_packages;
use crate::warm_ts::walk_for_first_ts_matching;
use globset::GlobSet;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const LINT_WORKER_MJS: &str = r#"
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { createRequire } from "node:module";

const writeOut = process.stdout.write.bind(process.stdout);
const send = (obj) => writeOut("TXD:" + JSON.stringify(obj) + "\n");
console.log = (...a) => process.stderr.write(a.join(" ") + "\n");

const [repoRoot, warmSeedRel, ...manifests] = process.argv.slice(1);
process.chdir(repoRoot);

function tryRequireFromRepo(pkgName) {
  for (const manifest of manifests) {
    if (!fs.existsSync(manifest)) continue;
    try {
      return createRequire(manifest)(pkgName);
    } catch {}
  }
  return null;
}

const ts = tryRequireFromRepo("typescript");
const eslintMod = tryRequireFromRepo("eslint");
let eslintInstance = null;
let eslintCfgStamp = "";

function currentEslintCfgStamp() {
  for (const name of [
    "eslint.config.js",
    "eslint.config.mjs",
    "eslint.config.cjs",
    "eslint.config.ts",
    ".eslintrc.js",
    ".eslintrc.json",
    ".eslintrc.cjs",
  ]) {
    try {
      const st = fs.statSync(path.join(repoRoot, name));
      return `${name}:${st.mtimeMs}:${st.size}`;
    } catch {}
  }
  return "";
}

function getEslint() {
  if (!eslintMod || !eslintMod.ESLint) return null;
  const stamp = currentEslintCfgStamp();
  if (!eslintInstance || stamp !== eslintCfgStamp) {
    eslintCfgStamp = stamp;
    eslintInstance = new eslintMod.ESLint({ cwd: repoRoot });
  }
  return eslintInstance;
}

if (ts && typeof ts.transpileDeclaration === "function") {
  try {
    ts.transpileDeclaration("export function _warm(x: number): number { return x; }\n", {
      fileName: "warm.ts",
      compilerOptions: { target: ts.ScriptTarget.ESNext, jsx: ts.JsxEmit.ReactJSX },
    });
  } catch {}
}

if (warmSeedRel) {
  const es = getEslint();
  if (es) {
    for (const rel of warmSeedRel.split("|").filter(Boolean)) {
      const seedAbs = path.join(repoRoot, rel);
      if (fs.existsSync(seedAbs)) {
        try {
          await es.lintText(fs.readFileSync(seedAbs, "utf8"), { filePath: seedAbs, warnIgnored: false });
        } catch {}
      }
    }
  }
}

send({ ready: true });

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of rl) {
  if (!line.trim()) continue;
  let msg;
  try {
    msg = JSON.parse(line);
  } catch (err) {
    send({ ok: false, error: String(err) });
    continue;
  }

  if (msg.cmd === "eslint") {
    const es = getEslint();
    if (!es) {
      send({ ok: false, unavailable: true });
      continue;
    }
    try {
      const results = await Promise.all(
        (msg.files || []).map((f) =>
          es.lintText(f.code, {
            filePath: path.join(repoRoot, f.relPath),
            warnIgnored: false,
          }).then((arr) => ({ relPath: f.relPath, res: arr[0] }))
        )
      );
      const errors = [];
      for (const { relPath, res } of results) {
        for (const m of res?.messages || []) {
          if (m.severity === 2 || m.fatal) {
            const rule = m.ruleId ? ` [${m.ruleId}]` : "";
            errors.push(`${relPath}:${m.line || 0}:${m.column || 0}${rule} ${m.message}`);
          }
        }
      }
      send({ ok: errors.length === 0, errors });
    } catch (err) {
      send({ ok: false, unavailable: true, error: String(err) });
    }
    continue;
  }

  if (msg.cmd === "dts_unchanged") {
    if (!ts || typeof ts.transpileDeclaration !== "function" || !msg.pairs?.length) {
      send({ unchanged: false });
      continue;
    }
    try {
      let unchanged = true;
      for (const p of msg.pairs) {
        const opts = {
          fileName: p.path,
          compilerOptions: { target: ts.ScriptTarget.ESNext, jsx: ts.JsxEmit.ReactJSX },
        };
        const dOld = ts.transpileDeclaration(p.oldCode, opts);
        if (dOld.diagnostics?.length) { unchanged = false; break; }
        const dNew = ts.transpileDeclaration(p.newCode, opts);
        if (dNew.diagnostics?.length || dOld.outputText !== dNew.outputText) {
          unchanged = false;
          break;
        }
      }
      send({ unchanged });
    } catch {
      send({ unchanged: false });
    }
    continue;
  }

  send({ ok: false, error: "unknown cmd" });
}
"#;

pub struct WarmLintWorker {
    repo_root: PathBuf,
    warm_seed: String,
    manifests: Vec<PathBuf>,
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
}

impl WarmLintWorker {
    pub fn try_spawn(repo_root: &Path, eslint_matcher: Option<&GlobSet>) -> Option<Self> {
        let mut dirs = vec![repo_root.to_path_buf()];
        dirs.extend(discover_workspace_packages(repo_root));

        let has_tooling = repo_root.join("node_modules/.pnpm").is_dir()
            || dirs.iter().any(|d| {
                d.join("node_modules/typescript").exists()
                    || d.join("node_modules/.bin/tsc").exists()
                    || d.join("node_modules/eslint").exists()
                    || d.join("node_modules/.bin/eslint").exists()
            });
        if !has_tooling {
            return None;
        }

        let manifests: Vec<PathBuf> = dirs
            .iter()
            .map(|d| d.join("package.json"))
            .filter(|p| p.is_file())
            .collect();
        if manifests.is_empty() {
            return None;
        }

        let warm_seed = dirs
            .iter()
            .filter_map(|d| {
                walk_for_first_ts_matching(d, repo_root, &|p| {
                    p.strip_prefix(repo_root)
                        .ok()
                        .is_some_and(|r| eslint_matcher.is_none_or(|m| m.is_match(r)))
                })
            })
            .filter_map(|p| {
                p.strip_prefix(repo_root)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
            })
            .collect::<Vec<_>>()
            .join("|");

        Self::spawn_inner(repo_root, &warm_seed, &manifests).ok()
    }

    fn spawn_inner(
        repo_root: &Path,
        warm_seed: &str,
        manifests: &[PathBuf],
    ) -> Result<Self, String> {
        let mut cmd = Command::new("node");
        cmd.args(["--input-type=module", "-e", LINT_WORKER_MJS, "--"])
            .arg(repo_root)
            .arg(warm_seed)
            .args(manifests)
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn warm lint worker: {e}"))?;
        let stdin = child.stdin.take().ok_or("missing lint worker stdin")?;
        let stdout = child.stdout.take().ok_or("missing lint worker stdout")?;

        let mut srv = Self {
            repo_root: repo_root.to_path_buf(),
            warm_seed: warm_seed.to_string(),
            manifests: manifests.to_vec(),
            child,
            stdin,
            reader: BufReader::new(stdout),
        };
        let ready = srv.read_framed_json()?;
        if ready.get("ready").and_then(|b| b.as_bool()) != Some(true) {
            return Err("warm lint worker failed handshake".to_string());
        }
        Ok(srv)
    }

    fn read_framed_json(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("warm lint worker EOF".to_string());
            }
            if let Some(payload) = line.trim().strip_prefix("TXD:") {
                return serde_json::from_str(payload).map_err(|e| e.to_string());
            }
        }
    }

    fn send_rpc(&mut self, payload: &Value) -> Result<Value, String> {
        if let Ok(v) = self.send_rpc_once(payload) {
            return Ok(v);
        }
        self.kill_quiet();
        *self = Self::spawn_inner(&self.repo_root, &self.warm_seed, &self.manifests)?;
        self.send_rpc_once(payload)
    }

    fn send_rpc_once(&mut self, payload: &Value) -> Result<Value, String> {
        let line = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        writeln!(self.stdin, "{line}").map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())?;
        self.read_framed_json()
    }

    /// Runs ESLint in-memory (~7-15ms). Returns `Some(Ok(()))` on pass, `Some(Err(diag))` on lint
    /// rule failure, or `None` if the warm worker cannot service ESLint (caller falls back to CLI).
    pub fn lint_eslint_in_memory(&mut self, files: &[(&str, &str)]) -> Option<Result<(), String>> {
        if files.is_empty() {
            return Some(Ok(()));
        }
        let items: Vec<Value> = files
            .iter()
            .map(|(rel, code)| json!({ "relPath": rel, "code": code }))
            .collect();
        let resp = self.send_rpc(&json!({ "cmd": "eslint", "files": items })).ok()?;
        if resp.get("unavailable").and_then(|b| b.as_bool()) == Some(true) {
            return None;
        }
        if resp.get("ok").and_then(|b| b.as_bool()) == Some(true) {
            return Some(Ok(()));
        }
        let lines: Vec<&str> = resp
            .get("errors")
            .and_then(|a| a.as_array())?
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        (!lines.is_empty()).then(|| Err(lines.join("\n")))
    }

    /// Returns `true` iff every modified `.ts`/`.tsx` file emitted zero isolated-declaration
    /// diagnostics before and after and produced identical `.d.ts` text.
    pub fn declarations_unchanged(&mut self, pairs: &[(&str, &str, &str)]) -> bool {
        if pairs.is_empty() {
            return false;
        }
        let items: Vec<Value> = pairs
            .iter()
            .map(|(path, old_code, new_code)| {
                json!({ "path": path, "oldCode": old_code, "newCode": new_code })
            })
            .collect();
        self.send_rpc(&json!({ "cmd": "dts_unchanged", "pairs": items }))
            .ok()
            .and_then(|v| v.get("unchanged").and_then(|b| b.as_bool()))
            .unwrap_or(false)
    }

    fn kill_quiet(&mut self) {
        let pid = self.child.id() as i32;
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for WarmLintWorker {
    fn drop(&mut self) {
        self.kill_quiet();
    }
}

/// Resolves the native Mach-O/ELF `@biomejs/cli-<platform>-<arch>/biome` binary directly,
/// bypassing the `#!/usr/bin/env node` wrapper at `node_modules/.bin/biome` (~100ms Node startup).
pub fn resolve_fast_biome_bin(slot_repo: &Path) -> PathBuf {
    let wrapper = slot_repo.join("node_modules/.bin/biome");
    if let Some(pkg) = biome_platform_pkg() {
        if let Ok(canon) = fs::canonicalize(&wrapper) {
            // `.../@biomejs/biome/bin/biome` -> 3rd ancestor is `.../@biomejs/` across npm, pnpm, and Bun
            if let Some(bin) = canon.ancestors().nth(3).map(|p| p.join(pkg).join("biome")) {
                if bin.is_file() {
                    return bin;
                }
            }
        }
        let direct = slot_repo.join("node_modules/@biomejs").join(pkg).join("biome");
        if direct.is_file() {
            return direct;
        }
    }
    if wrapper.is_file() {
        wrapper
    } else {
        PathBuf::from("biome")
    }
}

fn biome_platform_pkg() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Some("cli-darwin-arm64");
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Some("cli-darwin-x64");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Some("cli-linux-x64");
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return Some("cli-linux-arm64");
    #[allow(unreachable_code)]
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn resolves_native_biome_binary_across_store_layouts() {
        let Some(pkg) = biome_platform_pkg() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("txd_biome_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store_at = root.join("node_modules/.bun/@biomejs+biome@2.6.3/node_modules/@biomejs");
        let wrapper_target = store_at.join("biome/bin/biome");
        let native_target = store_at.join(pkg).join("biome");
        fs::create_dir_all(wrapper_target.parent().unwrap()).unwrap();
        fs::create_dir_all(native_target.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        fs::write(&wrapper_target, "#!/usr/bin/env node\n").unwrap();
        fs::write(&native_target, "mach-o-stub").unwrap();
        symlink(&wrapper_target, root.join("node_modules/.bin/biome")).unwrap();

        let resolved = resolve_fast_biome_bin(&root);
        assert_eq!(resolved, fs::canonicalize(&native_target).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_worker_handles_workspace_dts_and_eslint_plus_respawn() {
        let root = std::env::temp_dir().join(format!("txd_warm_lint_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let pkg_dir = root.join("packages/api");
        fs::create_dir_all(pkg_dir.join("src")).unwrap();
        fs::create_dir_all(pkg_dir.join("node_modules/typescript")).unwrap();
        fs::create_dir_all(pkg_dir.join("node_modules/eslint")).unwrap();

        fs::write(root.join("package.json"), r#"{"workspaces":["packages/*"]}"#).unwrap();
        fs::write(pkg_dir.join("package.json"), r#"{"name":"@demo/api"}"#).unwrap();
        fs::write(pkg_dir.join("src/seed.ts"), "export const x: number = 1;\n").unwrap();

        // Minimal typescript + eslint stubs exercising workspace `createRequire`, console.log noise,
        // isolated-declaration diagnostics, and ESLint severity filtering.
        fs::write(
            pkg_dir.join("node_modules/typescript/index.js"),
            r#"
module.exports = {
  ScriptTarget: { ESNext: 99 },
  JsxEmit: { ReactJSX: 4 },
  transpileDeclaration(code) {
    console.log("noisy plugin log that must not corrupt stdout framing");
    if (code.includes("IMPLICIT_EXT")) {
      return { outputText: "", diagnostics: [{ code: 9007 }] };
    }
    const sig = code.replace(/\{[\s\S]*\}/g, ";");
    return { outputText: sig, diagnostics: [] };
  }
};
"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("node_modules/eslint/index.js"),
            r#"
class ESLint {
  async lintText(code) {
    const messages = code.includes("FORBIDDEN")
      ? [{ severity: 2, line: 1, column: 7, ruleId: "no-forbidden", message: "bad token" }]
      : [{ severity: 1, line: 1, column: 1, ruleId: "warn-only", message: "ignored warning" }];
    return [{ messages }];
  }
}
module.exports = { ESLint };
"#,
        )
        .unwrap();

        let mut worker =
            WarmLintWorker::try_spawn(&root, None).expect("worker spawns from workspace");

        assert!(worker.declarations_unchanged(&[(
            "packages/api/src/seed.ts",
            "export function add(a: number): number { return a + 1 }",
            "export function add(a: number): number { return a + 2 }"
        )]));
        assert!(!worker.declarations_unchanged(&[(
            "packages/api/src/seed.ts",
            "export function add(a: number): number { return a + 1 }",
            "export function add(a: string): number { return 0 }"
        )]));
        assert!(!worker.declarations_unchanged(&[(
            "packages/api/src/seed.ts",
            "export function add() { return IMPLICIT_EXT() }",
            "export function add() { return IMPLICIT_EXT() }"
        )]));

        assert_eq!(
            worker.lint_eslint_in_memory(&[("packages/api/src/seed.ts", "const ok = 1;\n")]),
            Some(Ok(()))
        );
        let err = worker
            .lint_eslint_in_memory(&[("packages/api/src/seed.ts", "const FORBIDDEN = 1;\n")])
            .unwrap()
            .unwrap_err();
        assert!(err.contains("packages/api/src/seed.ts:1:7 [no-forbidden] bad token"));

        // Verify automatic respawn when child process dies
        worker.kill_quiet();
        assert_eq!(
            worker.lint_eslint_in_memory(&[("packages/api/src/seed.ts", "const ok = 2;\n")]),
            Some(Ok(()))
        );

        drop(worker);
        let _ = fs::remove_dir_all(&root);
    }
}
