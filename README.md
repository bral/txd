# `txd` — Zero-Bounce Agentic Inner-Loop Daemon & CoW Slot Governor

Sub-second, zero-bounce transaction daemon, Copy-on-Write slot governor, and Model Context Protocol (MCP) server for AI coding agents working on Git + TypeScript + Vitest + Husky repositories.

## Measured Hardware Benchmarks (macOS APFS, M-Series)

| Metric | Legacy CLI + Husky Loop | `txd` Daemon + Receipt Shim | Gain |
| :--- | :--- | :--- | :--- |
| **Edit → Format → Typecheck → Specs → Git Commit** | `6,645.6 ms` (1 bounce) / `3,348.7 ms` (1 pass) | **`585.2 ms`** (`410ms` apply + `175ms` commit) | **`11.4×` faster** (scales to `30–60×` on large repos) |
| **Pre-Edit Contract & Spec Injection (`prepare`)** | Manual `rg` across 15+ files (`30–60s` LLM turns) | **`0.24 ms`** (transitive callers + `expect()` invariants) | Prevents blind spec regressions upfront |
| **Architectural Layer Guardrail Reject** | `~60,000 ms` serial LLM review skill | **`12.7 ms`** synchronous reject (repo untouched) | `4,700×` faster |
| **Cross-File Caller Type Error Reject** | `~1,100+ ms` cold `tsc --noEmit` | **`69.5 ms`** in-memory `tsserver` check | `16×` faster |
| **4 Concurrent DB-Mutating Agents** | **`0/4` passed** (SQLite row corruption / `SQLITE_BUSY`) | **`4/4` passed in `482.3 ms` total** (2 CoW slots → 4 branches) | True parallel isolation on flat RAM |
| **128 Simultaneous Swarm Agents** | **`14/16` crashed** already at 16 agents (`87.5%` fail) | **`128/128` passed in `12.03 s`** (`638` branches/min · `1.76 GB` RSS) | **`48.6×` faster** than `584.7 s` serial |
| **Unverified Direct Edit Safety Check** | Blocked by `.husky/pre-commit` | **No matching `TreeSHA` receipt → Husky enforced** | Zero safety regression |

## Repository Structure

- [`txd/`](./txd) — Rust daemon, CLI, APFS `clonefile(2)` CoW sandbox manager, bounded `flock(2)` slot pool, warm `tsserver` + `vitest/node` bridges, lock-free `git commit-tree` branch writer, `PATH` receipt shim, and JSON-RPC 2.0 MCP server.
- [`demo-repo/`](./demo-repo) — 7-suite TypeScript 5.9 + `node:sqlite` + Vitest 3.2 + Biome 2.6 + Husky benchmark fixture with stateful ledger integration specs.
- [`docs/agentic-sdlc-blueprint.md`](./docs/agentic-sdlc-blueprint.md) — End-to-end architectural assessment of why Git and Pull Requests bottleneck agents, the 12-phase SDLC breakdown, and the 3-horizon roadmap toward a post-Git MVCC AST database.
- [`docs/poc-implementation-spec.md`](./docs/poc-implementation-spec.md) — Low-level syscall, SQLite WAL schema, IPC framing, and resource-governor implementation notes.

## Quickstart

### 1. Build & Run the Automated 5-Scenario Benchmark Suite

Requires macOS (APFS), Rust (`cargo`), Node.js (`v22.5+` for built-in `node:sqlite`), `biome`, and `bun` (or `npm`):

```zsh
cargo build --release --manifest-path txd/Cargo.toml
./txd/target/release/txd bench --repo ./demo-repo

# Fire 16 → 32 → 64 → 128 simultaneous agents across 6 warm CoW slots:
./txd/target/release/txd swarm --repo ./demo-repo --slots 6
```

### 2. Attach Invisibly to Any Existing TypeScript + Vitest Repository

`txd` stores repo-local metadata strictly inside `.git/info/txd/` (natively ignored by Git—zero `.gitignore`, `package.json`, or workflow edits required):

```zsh
# Index import graph & spec assertions + generate receipt-gated git shim
./txd/target/release/txd init --repo /path/to/your-repo

# Start warm background daemon (2 bounded CoW slots + warm tsserver)
./txd/target/release/txd daemon --repo /path/to/your-repo --slots 2

# Pre-flight contract & transitive spec assertion lookup before editing
./txd/target/release/txd prepare src/billing/discount.ts --repo /path/to/your-repo

# Atomic multi-file format + typecheck + affected-spec run + TreeSHA receipt
./txd/target/release/txd apply --repo /path/to/your-repo \
  --json '[{"path":"src/billing/discount.ts","content":"..."}]'
```

### 3. Connect via MCP (Claude Code, Codex, Cursor, T3 Code)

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
