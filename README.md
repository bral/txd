# `txd` — Sub-Second Transaction Engine for Coding Agents

`txd` is a local Rust daemon, CLI, and MCP server that sits between **your coding agents** (Claude Code, Codex, Cursor, T3 Code) and **Git**.

It stops agents from editing blind, waiting on cold CLI boots (`tsc`, `eslint`, `vitest`, `bun test`), leaking mocks across isolated suites, corrupting shared local databases during parallel runs, and re-running already-verified checks inside Husky hooks—**without changing tracked source files or disabling repository safety gates.**

---

## Why Use `txd`? (Before vs. After Examples)

Coding models generate a 40-line change in 3 seconds, then stall for **3 to 10 minutes** fighting human-paced developer tools. Here are the three concrete loops `txd` eliminates:

### Example 1: Stopping the "Blind Edit → Broken Spec → Husky Re-Run" Loop

**Without `txd` (Standard Single-Agent Workflow — ~4 to 8 minutes):**
```text
1. Agent reads src/billing/discount.ts (unaware checkout.spec.ts relies on its 50% cap)
2. Agent overwrites full 800-line file directly in your live checkout (crashing Vite HMR)
3. Agent runs full test suite cold (40–90s)
   ✗ FAIL tests/checkout.spec.ts — Expected 5000, received 8000
4. Agent re-edits -> runs `biome check` & `eslint` -> fails lint/formatting -> fixes (25s)
5. Agent re-runs `bun run typecheck && bun test` (55s) -> PASS
6. Agent runs `git commit` -> Husky pre-commit re-runs Biome + ESLint + tsc + tests AGAIN (55s)
```

**With `txd` (1 Pass, Stage-Scoped `TreeSHA` Proofs):**
```text
1. Agent calls `tx_prepare(["apps/web/app/routes/admin/packs/PackCard.tsx"])` (0.2–15ms):
   → Returns transitive callers, exact `expect()` assertions from `pack-card.test.tsx` &
     `pack-release.test.tsx`, required architecture docs, and matching `INV-*` rules from
     `.claude/invariants.yaml` BEFORE the agent writes a line of code.
2. Agent calls `tx_apply` with compact `{ old, new }` hunk patches (or renames/deletes):
   → Stages mutations in an off-tree APFS Copy-on-Write slot (your IDE & dev server never flicker)
   → Enforces `.claude/invariants.yaml` `pre_checks` regexes synchronously in ~0.1ms
   → Runs `biome check --write` + scoped `eslint` on touched components/routes
   → Runs `react-router typegen` (when routes change) + warm multi-`tsconfig` `tsserver` (`TS` & `TSX`)
   → Runs ONLY affected suites (`bun test` per workspace `cwd` + fresh subprocesses for `*.isolated.ts`,
     or warm `vitest/node` workers)
   → Atomically swaps verified files into your checkout and records stage-scoped receipts:
     `(TreeSHA, LockfileSHA) -> {biome-check, eslint, typecheck, tests:affected}`
3. Agent runs `git commit`:
   → Husky still runs `gitleaks`, branch protection, migration `squawk`, `test:db`, and AI review hooks—
     while skipping ONLY the lint/typecheck/test stages `txd` already proved for that exact `TreeSHA`.
```

---

### Example 2: Running Parallel Agents Without Melting Your Mac or Corrupting Your DB

**Without `txd` (Multiple Agents in `git worktree` or Duplicate Folders):**
- `git worktree add` drops `.gitignore`d `.env` files, `node_modules`, and generated route types.
- Concurrent agents spawn unbounded test pools, pegging CPU at 100% and swap-thrashing macOS RAM.
- Agents sharing a local SQLite database or port step on each other mid-test (`DELETE FROM accounts;`), hallucinating death-spiral "fixes" for race conditions they didn't cause.

**With `txd` (`git worktree`-Native + Bounded CoW Slot Pool):**
- **Worktree `.git`-file aware:** Resolves `--show-toplevel`, `--git-dir`, and `--git-common-dir` natively—works seamlessly inside T3 Code `git worktree` checkouts where `.git` is a plain file.
- **Virtualize state, pool compute:** Each active CoW slot gets its own isolated SQLite DB and port (`PORT=3101..3106`), while multiplexing onto a **bounded pool of slots** (`1.76 GB` flat RAM even at **128 simultaneous agents**).
- **Lock-free branch commits:** `--branch agent/feat-101` writes verified commits directly via `git update-index --force-remove` + `write-tree` + `commit-tree` + `update-ref` without touching your live checkout.

---

### Example 3: `.claude/invariants.yaml` Pre-Flight Guidance & `0.1ms` Synchronous Blocks

Instead of burning 60 seconds on a post-edit Reviewer Subagent to catch known repo violations (like client-side Supabase mutations `INV-080` or unannotated `ON DELETE CASCADE` SQL rules), `txd` loads `.claude/invariants.yaml` / `.claude/invariants.json` automatically:
1. **`tx_prepare`** surfaces `required_docs` (e.g. `docs/SECURITY.md`) and active `INV-*` rules matching the target file paths *before* the agent edits.
2. **`tx_apply`** compiles `pre_checks` regexes once in Rust and blocks violations synchronously in **`0.10ms`** before Biome, `tsserver`, or tests ever run.

---

## Coming From Existing Tools? How `txd` Compares (And Composes)

You do **not** replace your coding agent, Git host, or test framework to use `txd`:

| If You Currently Use... | What Still Hurts Without `txd` | What Adding `txd` Gives You |
| :--- | :--- | :--- |
| **Claude Code / Codex / Cursor / T3 Code** | Agents edit blind, pass 800-line full files, cold-boot CLIs every turn, and stall on hooks. | Drop-in MCP tools (`tx_prepare`, `tx_apply` hunk patches/deletes/renames) + auto-spawned background daemon. |
| **`bun test` + `*.isolated.ts` Monorepos** | Shared workers leak `mock.module()` WASM mocks; root runs miss `apps/web` `happy-dom` `bunfig.toml`. | Runs workspace suites from their own `cwd` (`NODE_ENV=test`, `GIT_*` stripped) and `*.isolated.ts` in parallel fresh subprocesses using preload rules from `scripts/run-tests.ts`. |
| **`git worktree` (T3 Code Worktree Threads)** | `.git` is a file (breaking naive `.git/` path joins); multiple worktrees still cold-boot compilers & hooks. | Full `git rev-parse --git-dir` / `--git-common-dir` support + zero-arg `txd mcp` auto-detection from `cwd`. |
| **Husky `pre-commit` / `pre-push` + `gitleaks`** | Blanket hook bypasses (`--no-verify` or `hooksPath=/dev/null`) silently skip `gitleaks`, `squawk`, `test:db`, and `review-hook.ts`. | Stage-scoped `(TreeSHA, LockfileSHA)` receipts skip *only* proven stages (`biome-check`, `eslint`, `typecheck`, `tests:affected`, `tests:all`). |
| **Jujutsu (`jj`) / Graphite / GitButler** | Manage *commit graphs and stacked branches*, not warm compilers, invariant gates, or test isolation. | Complementary: `txd` proves transactions fast, then hands verified trees/commits to Git/`jj`/Graphite. |

---

## Measured Hardware Benchmarks (12-Core Apple Silicon, macOS APFS)

### A. Production Monorepo Verification (`sovereign-decks`: Bun + React Router 7 + Hono + 5 `tsconfig`s)

| Monorepo Operation | Measured `txd v0.2.0` Result | Details Verified |
| :--- | :--- | :--- |
| **Full Monorepo Index (`txd init`)** | **`562 ms`** | `2,912` import edges (`~/*` paths, `@sovereign-decks/*` exports, `mock.module()`, `import()`) & `3,903` spec blocks |
| **Warm `tx_prepare` (`PackCard.tsx` / `funnel.ts`)** | **`3.3 – 15.0 ms`** | Returns `59` `.isolated.ts`/`.test.ts` or `.test.tsx` suites + `docs/SECURITY.md` + `18` `INV-*` rules |
| **`PC-SEC-001` (`INV-080`) Invariant Reject** | **`0.10 ms`** | Blocks client-side `supabase.from(...).insert(...)` synchronously; live repo untouched |
| **`.tsx` Route Patch (`PackCard.tsx`)** | **`379 ms` specs** (`1.55s` `tsserver` + `typegen`) | Hunk patch → `biome check --write` → `eslint` → `react-router typegen` → `tsserver` (`TSX`) → `bun test` (`cwd: apps/web`, `happy-dom`) |
| **Isolated Server Suite (`jwt.isolated.ts`)** | **`124.5 ms` specs** | Runs in isolated fresh `bun test` subprocess with `NODE_ENV=test`, `GIT_*` stripped, and `PRELOAD` rules from `scripts/run-tests.ts` |
| **Stage-Scoped Receipt Check (`check-receipt`)** | **`< 3 ms`** | `typecheck` → `0`, `tests:affected` → `0`, `tests:all` → `1` (ensuring `pre-push` full suite + `gitleaks` still run) |

### B. Controlled Benchmark & 128-Agent Swarm (`demo-repo` — `./txd/target/release/txd bench`)

| Benchmark Scenario | Legacy CLI + Git/Husky Stack | `txd v0.2.0` | Measured Gain |
| :--- | :--- | :--- | :--- |
| **Edit → Lint → Typecheck → Specs → Commit** | `7,860 ms` (1 bounce) / `4,345 ms` (1 pass) | **`627 ms`** (`428ms` apply + `198ms` commit) | **`12.5×` faster** |
| **Pre-Edit Contract & Spec Lookup (`prepare`)** | Manual `rg` across 15+ files (`30–60s` LLM turns) | **`0.17 ms`** | Stops blind spec regressions before edit |
| **Deleted-File Importer Type Error** | Caught late in cold `tsc` or CI | **Caught in RAM** (`delete_importer_caught: true`) | Deleted buffers shadowed in `tsserver` |
| **16 Concurrent DB-Mutating Agents** | **`14/16` crashed** (`87.5%` fail on shared SQLite DB) | **`16/16` passed in `1.78 s`** (`1.57 GB` RSS) | Zero DB death spirals |
| **128 Simultaneous Swarm Agents (6 Slots)** | Fails immediately (DB corruption + RAM swap thrash) | **`128/128` passed in `12.03 s`** (`638` branches/min · `1.76 GB` RSS) | **`48.6×` faster** than `584.7 s` serial |

---

## Quickstart & Integration

### Prerequisites
- **macOS (APFS)** — uses Darwin `clonefile(2)` kernel CoW
- **Rust (`cargo`)**, **Node.js (`v22+`)** (for `tsserver` / `eslint`), **`bun`** or **`vitest`**, **`biome`**

### 1. Build & Run the Benchmark Suite

```zsh
cargo build --release --manifest-path txd/Cargo.toml

# Run 9-check benchmark (patches, renames, deletes, worktree .git file, safety hook retention, 4x parallel):
./txd/target/release/txd bench --repo ./demo-repo

# Fire 16 → 32 → 64 → 128 simultaneous agents across 6 warm CoW slots:
./txd/target/release/txd swarm --repo ./demo-repo --slots 6
```

### 2. Initialize on a Repo or T3 Code Worktree

`txd init` keeps zero tracked footprint: per-worktree import/spec graphs live in `<git-dir>/txd_graph.sqlite` (so divergent T3 worktree branches never clobber each other's graph), while content-addressed `stage_receipts` and cross-agent `symbol_locks` live in `<git-common-dir>/info/txd/index.sqlite`. Chained uncommitted `tx_apply` calls automatically sync dirty working-tree files across slots and compute combined `TreeSHA` receipts (failing closed if any unverified manual edit exists). `txd prepare`, `txd apply`, and `txd mcp` **auto-detect the active repo/worktree from `cwd`** when `--repo` is omitted and **auto-spawn the background daemon** on first request:

```zsh
cd /path/to/your-repo-or-worktree
/abs/path/to/txd init

# Pre-flight context: callers, affected specs (.test.ts, .test.tsx, .isolated.ts), docs & INV-* rules
/abs/path/to/txd prepare server/src/routes/funnel.ts
```

### 3. `tx_apply` Mutation Modes (Patches, Full Content, Deletions, Renames)

`tx_apply` (via MCP or CLI `--json`) accepts any mix of compact hunk patches, renames, deletions, and new-file writes in one atomic transaction:

```json
[
  {
    "path": "apps/web/app/routes/admin/packs/PackCard.tsx",
    "patches": [
      {
        "old": "const formatPrice = (cents: number | null) =>\n\tcents === null ? 'Not set' : `$${(cents / 100).toFixed(2)}`",
        "new": "export const formatPackPrice = (cents: number | null): string =>\n\tcents === null ? 'Not set' : `$${(cents / 100).toFixed(2)}`\nconst formatPrice = formatPackPrice"
      }
    ]
  },
  { "from": "server/src/lib/legacy-helper.ts", "to": "server/src/lib/helper.ts" },
  { "path": "server/src/lib/dead-code.ts", "delete": true }
]
```

> **Note on `biome check --write` + follow-up patches:** Each `patches[].old` hunk must match **exactly 1** location (0-match and >1-match ambiguous hunks fail fast). Because `tx_apply` runs `biome check --write`, `ApplyResponse` returns `formatted_files: [{ path, content }]`—agents sending follow-up hunk patches on the same file should read `formatted_files` (or re-call `tx_prepare`) so line formatting matches.

### 4. Wire Into Claude Code, Codex, Cursor, or T3 Code via MCP

Omit `--repo` so each T3 Code `git worktree` thread automatically binds to its own checkout:

```json
{
  "mcpServers": {
    "txd": {
      "command": "/abs/path/to/txd/target/release/txd",
      "args": ["mcp"]
    }
  }
}
```

### 5. Stage-Scoped Husky Integration (Preserves `gitleaks`, `squawk`, `test:db` & `review-hook`)

`txd` **never** sets `core.hooksPath=/dev/null`. Instead, you can query `txd check-receipt` (or `TXD_VERIFIED_STAGES` when `.git/info/txd/shims` is on `PATH`) inside `.husky/pre-commit` and `.husky/pre-push` so security, migration, DB, and AI review gates always run while skipping only stages `txd` already proved for the exact staged `TreeSHA` + lockfile hash:

```sh
# Helper for .husky/pre-commit and .husky/pre-push:
TXD_BIN="${TXD_BIN:-$(command -v txd 2>/dev/null || true)}"
STAGED_TREE_SHA="$(git write-tree 2>/dev/null || true)"
txd_stage_verified() {
  case ",${TXD_VERIFIED_STAGES:-}," in *",$1,"*) return 0 ;; esac
  [ -n "$TXD_BIN" ] && [ -n "$STAGED_TREE_SHA" ] && "$TXD_BIN" check-receipt "$STAGED_TREE_SHA" --stage "$1"
}

# Security, branch guards, generate:invariants, and squawk ALWAYS run above this line!

if ! txd_stage_verified "biome-check"; then
  npx @biomejs/biome check --no-errors-on-unmatched $STAGED_FILES
fi

if ! txd_stage_verified "eslint"; then
  [ -n "$STAGED_TSX" ] && npx eslint $STAGED_TSX
  [ -n "$STAGED_SERVER_TS" ] && npx eslint $STAGED_SERVER_TS
fi

if ! txd_stage_verified "typecheck"; then
  bun run typecheck
fi

if ! txd_stage_verified "tests:affected"; then
  bun scripts/run-tests.ts --changed
fi
```

And in `.husky/pre-push` (keeping `run_invariant_guard_check`, `bun run test:db`, and `review-hook.ts` active):

```sh
PUSH_TREE_SHA="$(git rev-parse "${local_sha}^{tree}" 2>/dev/null || true)"
if [ -n "$TXD_BIN" ] && [ -n "$PUSH_TREE_SHA" ] && "$TXD_BIN" check-receipt "$PUSH_TREE_SHA" --stage "tests:all"; then
  echo "⚡ [txd] Verified tests:all receipt for tree ${PUSH_TREE_SHA%"${PUSH_TREE_SHA#????????????}"}"
else
  bun run test </dev/null
fi
```

---

## Current Scope & Deliberate Non-Goals (`v0.2.0`)

- **OS:** macOS APFS (`clonefile(2)`). Linux `OverlayFS` / Btrfs `FICLONERANGE` backend is not yet wired.
- **Test Runners:** Supports both **`bun test`** (per-workspace `cwd` + parallel per-file `*.isolated.ts` subprocesses + dynamic `PRELOAD`/`AFFECTS` import from `scripts/run-tests.ts`) and persistent **`vitest/node`** workers.
- **Per-Slot Postgres Cloning (Skipped Intentionally):** Per-slot SQLite CoW cloning is active; per-slot local Supabase/Postgres cloning is intentionally omitted since inner-loop unit/isolated suites run without Postgres and `bun run test:db` runs once at `pre-push`.

## Architecture Docs

- [`docs/agentic-sdlc-blueprint.md`](./docs/agentic-sdlc-blueprint.md) — First-principles analysis of agentic inner/outer loop bottlenecks and the 3-horizon MVCC architecture.
- [`docs/poc-implementation-spec.md`](./docs/poc-implementation-spec.md) — APFS `clonefile(2)` invariants, SQLite `stage_receipts` schema, `tsserver` IPC notes, and slot-pool design.
