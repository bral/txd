# `txd` — Sub-Second Transaction Engine for Coding Agents & Humans

**Stop wasting 5 minutes per edit waiting on cold `tsc`, `eslint`, `vitest`, `bun test`, broken specs, DB race conditions, and Husky re-runs.**

`txd` (`v0.3.1`) is a local Rust daemon, CLI, and MCP server that sits between your coding agents (Claude Code, Cursor, Codex, Antigravity, T3 Code), your editor, and Git. It pre-loads transitive callers, test assertions, and `.claude/invariants.yaml` rules before you write a line of code—then formats, lints, typechecks, and runs affected tests inside isolated Copy-on-Write (CoW) slots in milliseconds, minting stage-scoped `TreeSHA` receipts so Git hooks skip already-proven checks **without ever bypassing `gitleaks`, `squawk`, `test:db`, or branch protection.**

---

## 30-Second Quickstart

```sh
# 1. Build & atomically install to ~/.local/bin/txd (codesigns on macOS arm64)
./install.sh

# 2. Attach invisibly to any Git repo or git worktree and wire your tools + hooks
cd /path/to/your-repo
txd init --mcp --hooks --write       # or --cursor / --claude / --codex / --antigravity
```

Run `txd doctor` afterward to verify CoW volume, Node/`tsserver`, linters, runner, MCP configs, and active `core.hooksPath` hooks:

```sh
txd doctor
```

`txd` keeps zero tracked footprint in your source code: per-worktree import/spec graphs live in `<git-dir>/txd_graph.sqlite`, while cross-worktree `stage_receipts`, `symbol_locks`, and ROI `tx_metrics` live in `<git-common-dir>/info/txd/index.sqlite`. Background daemons auto-start under a `flock(2)` singleton lock on first request and shut down cleanly after inactivity (`idle_timeout_secs = 1800`).

See [`docs/getting-started.md`](./docs/getting-started.md) for the full `txd.toml` & stealth `.git/info/txd/config.toml` configuration reference, per-tool setup, and `txd doctor` troubleshooting table.

---

## Dual-Mode Workflow (Agents + Humans)

### 1. Agent MCP Mode (`tx_prepare` → `tx_apply`)

Wire `txd mcp` with zero arguments so every `git worktree` thread auto-binds from `cwd`:

```text
1. tx_prepare(["apps/web/app/routes/admin/packs/PackCard.tsx"])       (~0.2–15ms)
   → Returns full file contents, transitive importers, exported signatures, exact
     expect() assertions from affected specs, active agent symbol locks, and matching
     INV-* rules + required docs from .claude/invariants.yaml.

2. tx_apply({ edits: [...], dry_run: false })                         (~350ms warm)
   → Validates path boundaries (blocks ../ and .git/*), applies 3-tier fuzzy hunk
     patches (exact → CRLF → trailing whitespace, or closest-line miss hints),
     renames, and deletions inside an isolated CoW slot (IDE & dev server never flicker).
   → Enforces .claude/invariants.yaml pre_checks in <0.1ms synchronously.
   → Runs Biome / Prettier, Oxlint, and scoped ESLint.
   → Runs route/schema codegen + warm multi-tsconfig tsserver (skipped cleanly on JS-only repos).
   → Runs ONLY affected suites under per-run process-group timeouts.
   → Atomically swaps verified files (preserving +x bits), incrementally updates the
     graph DB, returns `formatted_files`, and mints stage-scoped TreeSHA receipts.
   → Pass `dry_run: true` to validate through the full pipeline without touching disk.

3. git commit
   → Husky/Git hooks still run gitleaks, squawk, branch guards, and test:db while
     skipping already-proven lint/typecheck/test stages for that exact TreeSHA.
```

MCP tools exposed (`2024-11-05` JSON-RPC 2.0): `tx_prepare`, `tx_apply` (with `dry_run`), `tx_verify`, `tx_status`, and `tx_lock_symbol`.

### 2. Human Editor Mode (`txd verify` → `git commit` + `txd status`)

Edit directly in VS Code, Cursor, Neovim, or Zed—then verify your working tree (or staged index) in one warm pass before committing:

```sh
# Run invariants, check-only lint/formatters, codegen, warm tsserver & affected tests in a CoW slot
# and mint stage-scoped TreeSHA receipts for your working tree (or staged index with --staged):
txd verify
txd verify --staged

# Stage and commit — proven stages skip instantly while gitleaks & safety guards still execute:
git add -A && git commit -m "feat: add tier discount cap"

# Preview a candidate JSON edit without mutating disk:
txd apply --dry-run --json '[{"path":"src/billing/discount.ts","patches":[{"old":"...","new":"..."}]}]'

# Inspect daemon PID, uptime, runner backend, receipts, and cumulative saved-time ROI telemetry:
txd status
```

---

## `v0.3.1` Capability & Stack Matrix

| Dimension | Supported in `txd v0.3.1` |
| :--- | :--- |
| **Test Runners** | **Vitest v3 & v4** (persistent `vitest/node` socket workers), **`bun test`** (per-workspace `cwd` + sharded `apps/web` chunks + bounded-parallel fresh `*.isolated.ts` subprocesses reading `PRELOAD`/`AFFECTS` from `scripts/run-tests.ts`), **Jest** (`--bail --runTestsByPath`), and **Custom** runners via `txd.toml` (`[test] command = "... {specs}"`). Coordinated across worktrees by a machine-wide `flock(2)` CPU governor (`~/.txd/governor`), with `0`-spec short-circuits for repo-hygiene commits (`.gitignore`, `.husky/*`, `.github/*`, `*.md`, `*.sql`) and hard process-group `SIGKILL` timeouts (`test_timeout_secs`, default `180s`). |
| **Linters & Formatters** | **Biome** (direct native binary bypassing Node wrapper overhead), **Prettier** (auto-enabled when Biome absent, or toggled in `txd.toml`), **Oxlint** (`.oxlintrc.json`), and **ESLint** (warm in-memory `WarmLintWorker` + scoped glob filters via `[lint].eslint_globs`). |
| **Package Managers & Monorepos** | **`pnpm`** (`pnpm-workspace.yaml` with `!` exclusions + `.pnpm` virtual store `tsserver.js`), **`bun`**, **`yarn`**, **`npm`** (`package.json#workspaces`), multi-`tsconfig` `extends` chains + `paths` aliases, workspace `exports`, lazy per-workspace `tsserver` pinning (`isolatedDeclarations` `.d.ts` unchanged fast path), automatic late `node_modules` / workspace symlink CoW syncing, plus JS-only repos (no `typescript` required). |
| **Pre-Typecheck Codegen** | Built-in **React Router 7** (`react-router typegen`), built-in **Next.js** (`next typegen`), and arbitrary **`[[codegen]]`** rules in `txd.toml` / stealth `config.toml`. |
| **Workspaces, Volumes & OS** | Native **`git worktree`** (`.git` file & `core.hooksPath` aware, isolated per-worktree graph DB + shared receipt/lock/metrics DB), **external SSDs** (auto-routes CoW slots to same-volume sibling `.txd-slots` to avoid `EXDEV`), **macOS APFS** (`clonefile(2)`), and **Linux** (`FICLONE` ioctl reflinks + `node_modules` hardlink/copy fallback). |
| **Security & Hardening** | Strict path boundary validator (blocks `../`, absolute paths, NUL bytes, and `.git/*`), singleton `flock(2)` daemon + `boot.lock` cold-start stampede protection, automatic version-mismatch daemon restart, fast `HEAD`/lockfile/invariants/`node_modules` auto-refresh, and incremental graph updates on in-place edits. |

---

## Why Use `txd`? (Before vs. After)

Coding models generate a 40-line change in 3 seconds, then stall for **3 to 10 minutes** fighting human-paced CLI loops:

**Without `txd` (~4 to 8 minutes per change):**
1. Agent reads one file blind, unaware downstream callers or specs depend on its invariants.
2. Agent overwrites the live checkout (crashing HMR), then runs cold `tsc` + full tests (40–90s) and bounces on a lint or spec failure.
3. Agent re-runs checks, then runs `git commit` — Husky re-runs Biome, ESLint, `tsc`, and tests a second time.
4. Parallel agents sharing a local DB (`DELETE FROM accounts;`) corrupt each other's fixtures and thrash RAM.

**With `txd` (1 pass, bounded CoW slots, zero-bounce proofs):**
- **Single-agent inner loop:** `tx_prepare` surfaces callers, assertions, and `INV-*` rules upfront; `tx_apply` validates inside a CoW slot and mints stage-scoped `TreeSHA` receipts.
- **Parallel swarms:** Each active CoW slot gets its own isolated SQLite DB and port while multiplexing onto a bounded pool (`1.76 GB` flat RAM at **128 simultaneous agents**), committing lock-free via `git write-tree` + `commit-tree` + `update-ref` without touching your live working tree.
- **Composes with everything:** Does not replace Git, Jujutsu (`jj`), Graphite, Claude Code, Cursor, Codex, or T3 Code—makes their edit-verify-commit loop an order of magnitude faster.

---

## Measured Hardware Benchmarks (12-Core Apple Silicon, macOS APFS)

### A. Controlled Benchmark & Adversarial QA (`demo-repo`, Vitest v4 — `txd bench --repo ./demo-repo`)

| Benchmark Scenario | Legacy CLI + Git/Husky Stack | `txd v0.3.0` | Measured Gain |
| :--- | :--- | :--- | :--- |
| **Edit → Lint → Typecheck → Specs → Commit** | `5,745 ms` (1 bounce) / `3,310 ms` (1 pass) | **`523 ms`** (`347ms` apply + `176ms` commit) | **`11.0×` faster** (`6.3×` vs 1 pass) |
| **Pre-Edit Contract & Spec Lookup (`prepare`)** | Manual `rg` across 15+ files (`30–60s` LLM turns) | **`0.16 ms`** | Transitive callers + spec assertions before edit |
| **`.claude/invariants.yaml` Guardrail Reject** | Late post-edit review / CI (`30–60s`) | **`0.04 ms`** | Synchronous regex reject; disk untouched |
| **Warm Typecheck / Deleted-Importer Reject** | Cold `tsc --noEmit` (`~1.5–4s`) | **`30–170 ms`** | Deleted files shadowed in `tsserver` RAM |
| **4 Concurrent DB-Mutating Agents** | **`4/4` crashed** on shared SQLite DB | **`4/4` passed in `529 ms`** | Zero DB contention |
| **128 Simultaneous Swarm Agents (6 Slots)** | Fails immediately (DB corruption + RAM swap thrash) | **`128/128` passed in `12.03 s`** (`638` branches/min · `1.76 GB` RSS) | **`48.6×` faster** than `584.7 s` serial |
| **6 Adversarial QA Assertions** | — | **6/6 pass** | Path traversal blocked, CRLF/whitespace fuzzy hunks + `closest lines L`, dry-run clean disk, `VerifyWorktree` receipt + Husky safety guard, 6-thread cold-start stampede (1 PID), 1s timeout kill + slot recovery |

### B. Production Monorepo Verification (`sovereign-decks`: Bun + React Router 7 + Hono + 5 `tsconfig`s)

| Monorepo Operation | Measured Result | Details Verified |
| :--- | :--- | :--- |
| **Full Monorepo Index (`txd init`)** | **`562 ms`** | `2,912` import edges (`~/*` paths, `@sovereign-decks/*` exports, `mock.module()`, `import()`) & `3,903` spec blocks |
| **Warm `tx_prepare` (`PackCard.tsx` / `funnel.ts`)** | **`3.3 – 15.0 ms`** | Returns affected `.isolated.ts` / `.test.ts` / `.test.tsx` suites + `docs/SECURITY.md` + matching `INV-*` rules |
| **`PC-SEC-001` (`INV-080`) Invariant Reject** | **`0.10 ms`** | Blocks client-side `supabase.from(...).insert(...)` synchronously; live repo untouched |
| **`.tsx` Route Patch (`PackCard.tsx`)** | **`379 ms` specs** | Hunk patch → `biome check --write` → scoped `eslint` → `react-router typegen` → `tsserver` (`TSX`) → `bun test` (`cwd: apps/web`) + incremental graph update |
| **Isolated Server Suite (`jwt.isolated.ts`)** | **`124.5 ms` specs** | Fresh `bun test` subprocess with `NODE_ENV=test`, `GIT_*` stripped, and `PRELOAD` rules from `scripts/run-tests.ts` |
| **Stage-Scoped Receipt Check (`check-receipt`)** | **`< 3 ms`** | `typecheck` → `0`, `tests:affected` → `0`, `tests:all` → `1` (ensuring `pre-push` full suite + `gitleaks` still run) |

---

## CLI Command Reference

```text
txd init            [--mcp] [--cursor] [--claude] [--codex] [--antigravity] [--hooks] [--write] [--repo <dir>]
txd doctor          [--json] [--repo <dir>]
txd verify          [--staged] [--json] [--repo <dir>]
txd status          [--json] [--repo <dir>]
txd prepare         <path>... [--repo <dir>]
txd apply           --json '[...]' [--dry-run] [--branch <name>] [--message <msg>] [--agent-id <id>] [--repo <dir>]
txd check-receipt   <tree_sha> [--stage <stage>] [--repo <dir>]
txd verified-stages <tree_sha> [--repo <dir>]
txd clean           [--all] [--repo <dir>]
txd uninstall       [--repo <dir>]
txd daemon          [--repo <dir>] [--slots <N>]
txd shutdown        [--repo <dir>]
txd mcp             [--repo <dir>]
txd bench           [--repo <dir>]
txd swarm           [--repo <dir>] [--agents <N>] [--slots <K>]
txd help            [<subcommand>]
txd --version
```

## Documentation & Architecture

- [`docs/getting-started.md`](./docs/getting-started.md) — Complete onboarding guide: `txd.toml` & stealth `config.toml` reference, Claude Code / Cursor / Codex / Antigravity / T3 Code setup, Husky stage-guard hooks, human workflow, and `txd doctor` troubleshooting.
- [`txd/README.md`](./txd/README.md) — Rust crate architecture and `src/` module map (`v0.3.1`).
- [`docs/agentic-sdlc-blueprint.md`](./docs/agentic-sdlc-blueprint.md) — First-principles analysis of agentic inner/outer loop bottlenecks and the 3-horizon MVCC architecture.
- [`docs/poc-implementation-spec.md`](./docs/poc-implementation-spec.md) — CoW slot invariants, SQLite `stage_receipts` schema, `tsserver` IPC notes, and slot-pool design.
