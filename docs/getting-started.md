# Getting Started with `txd` (`v0.3.1`)

`txd` is a local transaction engine, CLI, and MCP server that verifies agent and human edits inside isolated Copy-on-Write (CoW) slots before touching your working tree or repeating checks in Git hooks.

This guide covers installation, configuration (`txd.toml` and stealth `.git/info/txd/config.toml`), per-tool MCP setup, stage-scoped Git hooks, human-editor workflows, and troubleshooting with `txd doctor`.

---

## 1. Install `txd`

Prerequisites:
- **macOS (APFS)** for kernel `clonefile(2)` CoW slots, or **Linux** for `FICLONE` ioctl reflinks with automatic `node_modules` hardlink/copy fallback.
- **Rust toolchain (`cargo`)** to build from source.
- **Node.js v20+** (for TypeScript `tsserver` / Vitest / ESLint / Prettier) and/or **Bun** (for `bun test` workspaces).

Build and atomically install `txd` to `~/.local/bin/txd` (override with `TXD_INSTALL_DIR`):

```sh
./install.sh
txd --version
```

On macOS arm64, `install.sh` stages a copy, ad-hoc signs it with `codesign -s - -f`, and swaps it into place with `mv -f` so AMFI never kills an overwritten vnode (`Killed: 9`).

Ensure `~/.local/bin` is on your `PATH`:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

---

## 2. Initialize Your Repository

Run `txd init` inside any Git checkout or `git worktree`:

```sh
cd /path/to/your-repo
txd init --mcp --hooks --write
txd doctor
```

What `txd init` creates without polluting tracked source files:
- `<git-dir>/txd_graph.sqlite` — per-worktree import graph, exported symbol signatures, and test assertions (divergent `git worktree` branches stay isolated).
- `<git-common-dir>/info/txd/index.sqlite` — cross-worktree stage-scoped `TreeSHA` receipts, live agent symbol locks, and cumulative ROI `tx_metrics`.
- `<git-common-dir>/info/txd/shims/git` — optional `PATH` shim that exports `TXD_TREE_SHA` and `TXD_VERIFIED_STAGES` on `git commit` / `git push` without ever setting `core.hooksPath=/dev/null`.

### Per-Tool Setup Flags

| Tool | Command | What It Writes |
| :--- | :--- | :--- |
| **Claude Code** | `txd init --claude` | Non-destructively merges `mcpServers.txd` into `.mcp.json`, writes stealth `<git-common-dir>/info/txd/AGENT_INSTRUCTIONS.md`, and prints the `claude mcp add` command. |
| **Cursor** | `txd init --cursor` | Non-destructively merges `mcpServers.txd` into `.cursor/mcp.json` (preserving existing servers and keys). |
| **OpenAI Codex** | `txd init --codex --write` | Prints the `[mcp_servers.txd]` snippet and idempotently appends it to `~/.codex/config.toml` when `--write` is passed. |
| **Antigravity** | `txd init --antigravity` | Non-destructively merges `mcpServers.txd` into `~/.gemini/config/mcp_config.json` (preserving existing servers and keys). |
| **T3 Code / Generic MCP** | `txd init --mcp` | Non-destructively merges `mcpServers.txd` into `.mcp.json` using zero-arg `["mcp"]` so every `git worktree` thread auto-binds from its `cwd`. |

> **Worktree auto-binding:** Because `mcpServers.txd` omits `--repo`, each T3 Code or `git worktree` session automatically resolves its own worktree root, per-worktree graph DB, and CoW slot pool from `cwd` and auto-starts its singleton daemon on first request.

Manual MCP config snippet (`.mcp.json` or `.cursor/mcp.json`):

```json
{
  "mcpServers": {
    "txd": {
      "command": "/Users/you/.local/bin/txd",
      "args": ["mcp"]
    }
  }
}
```

Manual Codex snippet (`~/.codex/config.toml`):

```toml
[mcp_servers.txd]
command = "/Users/you/.local/bin/txd"
args = ["mcp"]
```

---

## 3. Configuration Reference (`txd.toml` & Stealth `config.toml`)

`txd` works out of the box with zero configuration by auto-detecting your monorepo workspaces (`package.json#workspaces`, `pnpm-workspace.yaml`, `apps/*`, `packages/*`, `server`, `services/*`, `libs/*`), `tsconfig.json` `extends` chains, linters/formatters, and test runner.

When you want explicit overrides, `txd` loads two optional TOML files in order:
1. **Tracked repo config:** `<worktree_root>/txd.toml` (shared with the team).
2. **Stealth local override:** `<git-common-dir>/info/txd/config.toml` (untracked, ignored by Git; individual keys override `txd.toml`).

Malformed config files are logged to stderr and ignored without taking down the daemon; a malformed stealth file falls back cleanly to `txd.toml`.

### Full Schema Example

```toml
[daemon]
# Number of pre-warmed CoW slots (default: 2; CLI `--slots N` overrides this).
slots = 4

# Shut down the background daemon after this many idle seconds (default: 1800; 0 disables).
# The environment variable TXD_IDLE_TIMEOUT_SECS overrides this value.
idle_timeout_secs = 1800

# Hard process-group timeout in seconds for each test runner execution (default: 180).
# Timed-out tests are SIGKILLed across their entire process group and the slot recovers.
test_timeout_secs = 180

[lint]
# Omit any key (or leave unset) to auto-detect from repo config files.
# Set `false` to skip a tool even if its config file exists.
# Set `true` to force-enable a tool.
biome = true
prettier = false
oxlint = true
eslint = true

# Optional glob patterns scoping which touched files ESLint checks.
# Defaults to ["apps/web/app/components/**/*.tsx", "apps/web/app/routes/**/*.tsx", "server/src/**/*.ts"]
# when apps/web + server exist, otherwise ["**/*.ts", "**/*.tsx"].
eslint_globs = [
  "apps/web/src/**/*.tsx",
  "packages/api/src/**/*.ts",
]

[test]
# One of: "auto" (default), "vitest", "bun", "jest", or "custom".
# Auto-detection order: explicit `command` -> Bun (scripts/run-tests.ts, bunfig.toml, bun test)
# -> Jest (jest.config.*, package.json jest) -> Vitest.
runner = "auto"

# Required when runner = "custom" (or forces custom runner when set under "auto").
# `{specs}` is replaced with shell-quoted affected spec paths; if omitted, specs are appended.
# command = "npm run test:unit -- {specs}"

# Optional pre-typecheck codegen rules (repeatable table array).
# Built-in triggers already run automatically for React Router (`apps/web/app/routes/**`)
# and Next.js (`next.config.*` + `.next/types` in tsconfig + `app/**/{page,layout,route}.{ts,tsx}`).
[[codegen]]
trigger_globs = ["packages/api/schema/**/*.graphql"]
cwd = "packages/api"
command = ["graphql-codegen", "--config", "codegen.ts"]
output_dir = "src/generated"
```

### Section Summary

| Section / Key | Type | Default | Behavior |
| :--- | :--- | :--- | :--- |
| `[daemon].slots` | `usize` | `2` | CoW slot pool size (overridden by `txd daemon --slots N`). |
| `[daemon].idle_timeout_secs` | `u64` | `1800` | Inactivity shutdown timer (`0` disables; overridden by `TXD_IDLE_TIMEOUT_SECS`). |
| `[daemon].test_timeout_secs` | `u64` | `180` | Per-test-run timeout before `SIGKILL` of the child process group. |
| `[lint].biome` | `bool` | auto | Runs `biome check --write` (on `apply`) or `biome check` (on `verify`). |
| `[lint].prettier` | `bool` | auto | Auto-runs when Biome is absent and Prettier config + binary exist. |
| `[lint].oxlint` | `bool` | auto | Auto-runs when `.oxlintrc.json` + local `oxlint` exist. |
| `[lint].eslint` | `bool` | auto | Auto-runs when ESLint config + local `eslint` exist. |
| `[lint].eslint_globs` | `string[]` | repo-scoped | Glob filter restricting which modified paths invoke ESLint. |
| `[test].runner` | `string` | `"auto"` | `"auto"`, `"vitest"`, `"bun"`, `"jest"`, or `"custom"`. |
| `[test].command` | `string` | none | Shell command for custom runner (`{specs}` placeholder supported). |
| `[[codegen]]` | array | `[]` | `{ trigger_globs, cwd?, command, output_dir? }` run in-slot before `tsserver`. |

---

## 4. Stage-Scoped Git Hooks (Husky & `.git/hooks`)

`txd` **never** sets `core.hooksPath=/dev/null` and **never** bypasses security or database gates. Instead, verified transactions stamp `(TreeSHA, LockfileSHA, stage)` receipts in SQLite (`biome-check`, `prettier`, `oxlint`, `eslint`, `typecheck`, `tests:affected`, `tests:all`).

Inspect existing hooks or wire them automatically:

```sh
# Dry-run inspection + copyable snippet:
txd init --hooks

# Inject `# txd:stage-guard` into `.husky/pre-commit`, or create `.git/hooks/pre-commit` if none exists:
txd init --hooks --write
```

What `txd init --hooks --write` guarantees:
- **Idempotent:** Safe to run repeatedly; skips hooks that already contain `# txd:stage-guard`.
- **Non-destructive:** Never overwrites an existing custom `.git/hooks/pre-commit`.
- **Security-first:** Never wraps `gitleaks`, `squawk`, `trufflehog`, branch guards, `test:db`, `test:e2e`, `audit`, `migrate`, `invariant`, or `review-hook` commands.

The injected helper checks both the `TXD_VERIFIED_STAGES` environment variable (set by the optional `PATH` git shim) and direct `txd check-receipt` lookup, and auto-verifies staged trees once via `txd verify --staged`. **Important:** Always evaluate `txd_stage_verified` in the **parent shell** before spawning background subshells (`( ... ) &`), never inside a subshell where `TXD_AUTO_VERIFIED=1` cannot persist across stages:

```sh
# txd:stage-guard
# Always call txd_stage_verified in the parent shell: if ! txd_stage_verified "<stage>"; then ( ... ) & fi
TXD_BIN="${TXD_BIN:-$(command -v txd 2>/dev/null || true)}"
[ -z "$TXD_BIN" ] && [ -x "$HOME/.local/bin/txd" ] && TXD_BIN="$HOME/.local/bin/txd"
STAGED_TREE_SHA="$(git write-tree 2>/dev/null || true)"
TXD_AUTO_VERIFIED="${TXD_SKIP_AUTO_VERIFY:-0}"
txd_stage_verified() {
  if [ -n "${TXD_TREE_SHA:-}" ] && [ "$TXD_TREE_SHA" = "$STAGED_TREE_SHA" ]; then
    case ",${TXD_VERIFIED_STAGES:-}," in *",$1,"*) return 0 ;; esac
  fi
  [ -n "$TXD_BIN" ] && [ -n "$STAGED_TREE_SHA" ] || return 1
  "$TXD_BIN" check-receipt "$STAGED_TREE_SHA" --stage "$1" >/dev/null 2>&1 && return 0
  if [ "$TXD_AUTO_VERIFIED" = "0" ]; then
    TXD_AUTO_VERIFIED=1
    "$TXD_BIN" verify --staged || exit $?
    "$TXD_BIN" check-receipt "$STAGED_TREE_SHA" --stage "$1" >/dev/null 2>&1 && return 0
  fi
  return 1
}

# Security, secret scanning, and migration gates stay unwrapped above:
gitleaks protect --staged

if ! txd_stage_verified "biome-check"; then
  npx @biomejs/biome check --no-errors-on-unmatched .
fi
if ! txd_stage_verified "typecheck"; then
  npx tsc --noEmit
fi
if ! txd_stage_verified "tests:affected"; then
  (
    npm test
  ) &
fi
wait
```

For `.husky/pre-push`, guard the full suite with `--stage "tests:all"` while keeping DB/E2E/review hooks active:

```sh
PUSH_TREE_SHA="$(git rev-parse "${local_sha}^{tree}" 2>/dev/null || true)"
if [ -n "$TXD_BIN" ] && [ -n "$PUSH_TREE_SHA" ] && "$TXD_BIN" check-receipt "$PUSH_TREE_SHA" --stage "tests:all"; then
  echo "⚡ [txd] Verified tests:all receipt for tree ${PUSH_TREE_SHA%"${PUSH_TREE_SHA#????????????}"}"
else
  bun run test </dev/null
fi
```

---

## 5. Human Editor & CLI Workflow

`txd` speeds up human edits just as much as agent edits.

### Verify Manual Edits Before Committing (`txd verify`)

Edit files in your IDE as usual, then run:

```sh
txd verify
git add -A
git commit -m "feat: add billing cap"
```

`txd verify` copies your dirty/deleted working-tree files into a CoW slot, runs invariant pre-checks, check-only lint/formatters, codegen, warm `tsserver`, and affected tests, then stamps stage-scoped receipts for the exact working-tree `TreeSHA`. Your `git commit` hook keeps security checks running while skipping already-proven lint/typecheck/test stages.

Add `--json` for machine-readable output (`txd verify --json`).

### Preview Candidate Edits Without Mutating Disk (`txd apply --dry-run`)

Validate a hunk patch, rename, deletion, or new file through the full pipeline without changing the working tree or creating a branch:

```sh
txd apply --dry-run --json '[{
  "path": "src/billing/discount.ts",
  "patches": [{
    "old": "const maxPct = input.tier === \"enterprise\" ? 100 : 50;",
    "new": "const maxPct = input.tier === \"enterprise\" ? 100 : 60;"
  }]
}]'
```

The response includes `ok`, `verified_stages`, `affected_specs_run`, `formatted_files`, and stage timings while leaving disk files completely untouched.

### Inspect Daemon Health & Saved-Time Telemetry (`txd status`)

```sh
txd status
txd status --json
```

Shows live daemon PID, uptime, Unix socket path, active runner backend (`bun`, `vitest`, `jest`, or `custom`), CoW slot count, verified tree/stage receipt counts, and cumulative ROI metrics (`transactions`, `passed`, `estimated_saved_ms`, average apply latency) even when the daemon is stopped.

### Cleanup & Uninstall

```sh
# Stop this repo's daemon and delete its CoW slot directory:
txd clean

# Stop all txd daemons on this machine and wipe ~/.txd/slots:
txd clean --all

# Stop this repo's daemon and remove its slots, graph DB, and stealth .git/info/txd directory
# (tracked .mcp.json / .cursor/mcp.json files are never modified):
txd uninstall
```

---

## 6. Troubleshooting (`txd doctor`)

Run `txd doctor` (or `txd doctor --json`) in your repository root. Every check reports `ok`, `warn`, or `fail`:

| Check ID | Status | Cause | Fix |
| :--- | :--- | :--- | :--- |
| `platform_cow` | `warn` on macOS | Repository sits on a non-APFS volume (e.g. ExFAT/HFS+). | Move the repo onto an APFS volume for ~14ms `clonefile(2)` CoW slots. |
| `slot_volume` | `ok` (external SSD) | Repo is on a different volume than `$HOME`. | Handled automatically: `txd` routes CoW slots to a same-volume sibling `.txd-slots/<hash>` directory to avoid `EXDEV`. |
| `git_worktree` | `warn` | Stealth PATH shims or graph DB not installed yet. | Run `txd init` inside the repo/worktree. |
| `typescript_node` | `fail` / `warn` | `node` missing on `PATH` or `typescript/lib/tsserver.js` not installed (`node_modules` missing). | Install Node.js v20+ and run `bun install` / `pnpm install` / `npm install`. JS-only repos without `tsconfig.json` run cleanly without `tsserver`. |
| `linters_formatters` | `warn` | No `biome.json`, `.prettierrc*`, `.oxlintrc.json`, or `eslint.config.*` detected. | Expected if you use no JS linter, or configure explicit toggles under `[lint]` in `txd.toml`. |
| `test_runner` | `warn` | No `scripts/run-tests.ts`, `bunfig.toml`, `vitest.config.*`, `jest.config.*`, or `[test]` in `txd.toml` found. | Add a runner config or set `[test] runner = "custom"` + `command = "..."` in `txd.toml`. |
| `mcp_hooks` | `warn` | Missing `.mcp.json` / `.cursor/mcp.json` / `~/.gemini/config/mcp_config.json` or unwired active Git hooks (`core.hooksPath` respected). | Run `txd init --mcp --hooks --write` (or `--cursor` / `--claude` / `--codex --write` / `--antigravity`). |
| Daemon stale version | auto-handled | You upgraded `txd` while an older daemon was still running. | `txd` automatically detects version mismatches via `Ping`, shuts down the old daemon under `boot.lock`, and starts the new version. You can also force a restart with `txd shutdown`. |
| Test hangs forever | auto-handled | A test entered an infinite loop or hung on an open socket. | `txd` kills the entire test process group after `[daemon].test_timeout_secs` (default `180s`), restarts the worker if needed, and keeps the slot healthy for the next transaction. |
