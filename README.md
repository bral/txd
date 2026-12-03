# `txd` — Sub-Second Transaction Engine for Coding Agents

`txd` is a local daemon and MCP server that sits between **your coding agents** (Claude Code, Codex, Cursor, T3 Code) and **Git**.

It stops agents from breaking unseen tests, waiting on cold CLI boots (`tsc`, `eslint`, `vitest`), corrupting shared local databases during parallel runs, and re-running identical test suites inside Husky `pre-commit` / `pre-push` hooks—**without changing a single tracked file in your repository.**

---

## Why Use `txd`? (Before vs. After Examples)

Coding models generate a 40-line change in 3 seconds, then stall for **3 to 10 minutes** fighting human-paced developer tools. Here are the three concrete loops `txd` eliminates:

### Example 1: Stopping the "Blind Edit → Broken Spec → Husky Re-Run" Loop

**Without `txd` (Standard Single-Agent Workflow — ~4 to 8 minutes):**
```text
1. Agent reads src/billing/discount.ts (unaware checkout.spec.ts relies on its 50% cap)
2. Agent edits discount.ts directly in your live working tree (crashing your Vite dev server)
3. Agent runs `npx vitest run` (cold boot + runs all 70 suites: 42s)
   ✗ FAIL tests/checkout.spec.ts — Expected 5000, received 8000
4. Agent re-edits discount.ts -> runs `npx biome check` -> fails formatting -> fixes formatting (20s)
5. Agent re-runs `npx tsc --noEmit && npx vitest run` (48s) -> PASS
6. Agent runs `git commit` -> Husky pre-commit re-runs Biome + tsc + Vitest ALL OVER AGAIN (48s)
```

**With `txd` (~0.58 seconds of tool verification, 1 pass):**
```text
1. Agent calls `tx_prepare(["src/billing/discount.ts"])` (0.24ms):
   → Returns discount.ts PLUS transitive callers (`checkout.ts`) and exact `expect()` assertions
     from `discount.spec.ts`, `proration.spec.ts`, and `checkout.spec.ts` BEFORE the agent writes code.
2. Agent calls `tx_apply` with unformatted TypeScript edits (410ms total):
   → Clones repo into an off-tree APFS Copy-on-Write slot (your IDE & localhost:3000 never flicker)
   → Auto-formats code via Biome on write (12ms — zero LLM formatting turns)
   → Typechecks edits + callers in warm in-memory `tsserver` (24ms — no cold `tsc` boot)
   → Runs ONLY the 3 affected spec suites in a warm Vitest worker (319ms)
   → Atomically swaps verified files into your repo & records a cryptographic `TreeSHA` receipt
3. Agent runs `git commit` (175ms):
   → `txd` git shim sees the verified `TreeSHA` receipt and safely skips duplicate Husky checks.
   → (If anyone edits a file outside `txd` without verifying, `TreeSHA` misses and Husky runs in full.)
```

---

### Example 2: Running Parallel Agents Without Melting Your Mac or Corrupting Your DB

**Without `txd` (4 Agents in `git worktree` or Duplicate Folders):**
- `git worktree add` drops `.gitignore`d `.env` files, `node_modules`, and generated types—forcing a 3-minute install per agent.
- All 4 agents spawn cold `vitest` pools (`4 × 8 = 32` Node workers), pegging CPU at 100% and swap-thrashing macOS RAM.
- All 4 agents hit the same local SQLite/Postgres test database (`localhost:5432` / `data/test.sqlite`):
  - Agent 1 runs `DELETE FROM accounts;` mid-test.
  - Agent 2's test sees `0 rows`, assumes **its own code is broken**, and spirals into 10 turns of hallucinated "fixes."

**With `txd` (4—or 128—Concurrent Agents on One Repo):**
- **Full-state `14ms` APFS CoW clones:** Clones `node_modules`, `.env`, and build caches instantly at zero extra disk space (`clonefile(2)`).
- **Virtualize state, pool compute:** Each active slot gets its own isolated CoW SQLite/Postgres database and port (`PORT=3101..3106`), while all agents multiplex onto a **bounded pool of warm workers** (`1.76 GB` flat RAM even at **128 simultaneous agents**).
- **Lock-free branch commits:** `--branch agent/feat-101` writes verified commits directly into `.git` via `git hash-object` + `commit-tree` + `update-ref`—your live working directory stays `100%` clean while 4 or 100 agents ship branches concurrently.

---

### Example 3: Replacing 60-Second LLM "Review Skills" with `12ms` Synchronous Guardrails

Instead of chaining a second "Reviewer Subagent" after every edit (adding 45–90 seconds of LLM-to-LLM latency just to check architectural conventions like *"don't import DB clients inside pure billing modules"* or *"never use `parseFloat` on money"*), `txd` enforces structural guardrails synchronously inside `tx_apply` in **`12.6ms`**—rejecting invalid edits before tests even run.

---

## Coming From Existing Tools? How `txd` Compares (And Composes)

You do **not** replace your coding agent, Git host, or test framework to use `txd`. Here is what changes depending on your current stack:

| If You Currently Use... | What Still Hurts Without `txd` | What Adding `txd` Gives You |
| :--- | :--- | :--- |
| **Claude Code / Codex / Cursor / T3 Code** | Agents edit blind, spawn cold `tsc`/`vitest` processes every turn, and stall on Git hooks. | Works **underneath** all of them via MCP + `PATH` shim. Keep your agent; cut verification wait `10–50×`. |
| **`git worktree` (or Worktree Scripts)** | Shares `.git` objects *only*: misses `.env` & `node_modules`, shares one local DB/port, and spawns $N\times$ duplicate test runners. | `14ms` APFS CoW clones *including* `.env` & `node_modules`, isolated per-slot DBs, and one capped worker pool. |
| **Docker Compose / Devcontainers** | macOS VirtioFS volume mounts slow `node_modules` & test I/O by `3–10×`; images and auth tokens drift from host. | `1×` native Apple Silicon SSD speed + sub-second warm host daemons with kernel `flock(2)` slot cleanup. |
| **Jujutsu (`jj`) / Graphite / GitButler** | Great at managing *commit graphs and stacked branches*, but they don't warm compilers, isolate test DBs, or cache hook proofs. | Orthogonal & complementary: `txd` verifies transactions in `<500ms` before handing clean commits to Git/`jj`/Graphite. |
| **Turborepo / Nx / `lint-staged` / Husky** | Cache at coarse *package* level, cold-boot Node CLIs, mutate unstaged files via `git stash` dances, and re-run checks on `commit`/`push`. | File/symbol-level transitive test selection in RAM + cryptographic `TreeSHA` receipts that skip duplicate hook runs safely. |

---

## Measured Hardware Benchmarks (12-Core Apple Silicon, macOS APFS)

Reproducible locally via `./txd/target/release/txd bench --repo ./demo-repo` and `txd swarm`:

| Benchmark Scenario | Legacy CLI + Git/Husky Stack | `txd` Prototype | Measured Gain |
| :--- | :--- | :--- | :--- |
| **Edit → Format → Typecheck → Specs → Commit** | `7,418 ms` (1 bounce) / `4,195 ms` (1 pass) | **`609 ms`** (`383ms` apply + `226ms` commit) | **`12.2×` faster** (scales to `30–60×` on 200+ suite repos) |
| **Pre-Edit Contract & Spec Lookup (`prepare`)** | Manual `rg` across 15+ files (`30–60s` LLM turns) | **`0.27 ms`** (transitive callers + `expect()` invariants) | Stops blind spec regressions before edit |
| **Architectural Boundary Reject** | `~60,000 ms` serial LLM review skill | **`12.6 ms`** synchronous reject (repo untouched) | `4,700×` faster |
| **Cross-File Caller Type Error Reject** | `~1,100+ ms` cold `tsc --noEmit` | **`62.7 ms`** in-memory `tsserver` check | `17×` faster |
| **16 Concurrent DB-Mutating Agents** | **`14/16` crashed** (`87.5%` fail on shared SQLite DB) | **`16/16` passed in `1.78 s`** (`1.57 GB` RSS) | Zero DB death spirals |
| **128 Simultaneous Swarm Agents (6 Slots)** | Fails immediately (DB corruption + RAM swap thrash) | **`128/128` passed in `12.03 s`** (`638` branches/min · `1.76 GB` RSS) | **`48.6×` faster** than `584.7 s` (`9m 45s`) serial |
| **Unverified Direct Edit + `git commit`** | Blocked by `.husky/pre-commit` | **No `TreeSHA` receipt → Husky enforced** | Zero safety regression |

---

## Quickstart (60 Seconds, Zero Repo Footprint)

### Prerequisites
- **macOS (APFS)** — uses Darwin `clonefile(2)` kernel B-tree CoW (Linux `OverlayFS` / `FICLONERANGE` planned next)
- **Rust (`cargo`)**, **Node.js (`v22.5+`)**, **`biome`** (`brew install biome`)

### 1. Build & Run the Included Benchmark & 128-Agent Swarm Suite

```zsh
cargo build --release --manifest-path txd/Cargo.toml

# Run 5-scenario correctness, stopwatch & safety-fallback benchmark:
./txd/target/release/txd bench --repo ./demo-repo

# Fire 16 → 32 → 64 → 128 simultaneous agents across 6 warm CoW slots:
./txd/target/release/txd swarm --repo ./demo-repo --slots 6
```

### 2. Use Stealthily on Your Own TypeScript + Vitest Repo

`txd init` writes strictly inside `.git/info/txd/` (which Git natively ignores and never pushes). Your teammates, `package.json`, `.gitignore`, and CI pipelines require **zero changes**:

```zsh
# 1. Index import/spec graph & install receipt-gated git shim in .git/info/txd/shims
./txd/target/release/txd init --repo /path/to/your-repo

# 2. Start warm background daemon (e.g. 4 bounded CoW slots + warm tsserver)
./txd/target/release/txd daemon --repo /path/to/your-repo --slots 4

# 3. Inspect callers, active SSI locks, and existing spec assertions before editing
./txd/target/release/txd prepare src/billing/discount.ts --repo /path/to/your-repo

# 4a. Working-tree mode (solo agent): format + typecheck + affected specs + atomic promote
./txd/target/release/txd apply --repo /path/to/your-repo \
  --json '[{"path":"src/billing/discount.ts","content":"..."}]'

# 4b. Parallel branch mode (multi-agent): commit verified branch without touching checkout
./txd/target/release/txd apply --repo /path/to/your-repo \
  --branch agent/ticket-104 --message "feat: add loyalty discount" \
  --json '[{"path":"src/billing/discount.ts","content":"..."}]'
```

### 3. Wire Into Claude Code, Codex, Cursor, or T3 Code via MCP

Add `txd` to `.mcp.json` (or your agent's global MCP config) and prepend `.git/info/txd/shims` to the agent `PATH`:

```json
{
  "mcpServers": {
    "txd": {
      "command": "/abs/path/to/txd/target/release/txd",
      "args": ["mcp", "--repo", "/abs/path/to/your-repo"]
    }
  }
}
```

Uninstalling is a single `rm -rf .git/info/txd ~/.txd`—every promoted change is standard Git.

---

## Current Prototype Scope & Limitations (`v0.1.0`)

- **OS:** macOS APFS (`clonefile(2)`). Linux `OverlayFS` / Btrfs `FICLONERANGE` backend is not yet wired.
- **Language / Test Runner:** TypeScript (`tsserver` + `biome`) and `vitest` (`vitest/node` warm worker). Python (`pyright` + `ruff` + `pytest` worker) and Rust (`rust-analyzer` + `cargo-nextest`) follow the same slot architecture.
- **Import Resolver:** Currently resolves relative `./` and `../` ESM/TS specifiers; `tsconfig.json` `paths` aliases (e.g. `@/*`) and file deletions inside `tx_apply` are next on the roadmap.

## Deep-Dive Architecture Docs

- [`docs/agentic-sdlc-blueprint.md`](./docs/agentic-sdlc-blueprint.md) — First-principles breakdown of why Pull Requests and Git bottleneck autonomous agents across all 12 SDLC phases, and the 3-horizon climb toward a post-Git MVCC AST database.
- [`docs/poc-implementation-spec.md`](./docs/poc-implementation-spec.md) — Syscall benchmarks, SQLite WAL schema, `tsserver`/`vitest` IPC quirks, and slot-governor design notes.
