# `txd` Crate Architecture (`v0.2.0`)

See the root [`README.md`](../README.md) for "Why Use `txd`?", monorepo & swarm benchmarks, stage-scoped Husky snippets, and MCP setup.

## Module Map (`src/`)

- `main.rs` — CLI subcommands (`init`, `daemon`, `prepare`, `apply`, `mcp`, `bench`, `swarm`, `check-receipt`, `verified-stages`, `shutdown`) with automatic `cwd` worktree resolution.
- `cow.rs` — Darwin `libc::clonefile(2)` Copy-on-Write directory/file cloner and `promote_mutations_atomic` (temp-file + `rename()` writes and atomic file removals).
- `daemon.rs` — Unix domain socket (`~/.txd/socks/<hash>.sock`) JSON-RPC server with auto-spawned background daemon boot, exact-1-match hunk patcher + rename/delete resolver, `biome check --write` + scoped `eslint`, and transaction coordinator.
- `invariants.rs` — Loads `.claude/invariants.yaml` / `.claude/invariants.json` to return `required_docs` and matching `INV-*` rules during `tx_prepare`, and enforces `pre_checks` regexes (`<0.2ms`) synchronously during `tx_apply`.
- `warm_ts.rs` — Multi-`tsconfig` persistent `tsserver.js` bridge: pre-warms one seed file per workspace `tsconfig.json`, respects nearest `include`/`exclude` globs (`TsconfigScope`), sets `scriptKindName` (`TS`/`TSX`), shadows deleted files in RAM, and runs `react-router typegen` when routes change.
- `warm_vitest.rs` — Bounded `flock(2)` CoW Slot Pool supporting both `RunnerBackend::Bun` (workspace `cwd` runs + parallel isolated subprocesses for `*.isolated.ts` with `NODE_ENV=test`, `GIT_*` stripped, and `PRELOAD` rules) and `RunnerBackend::Vitest` (`vitest/node` persistent socket workers).
- `spec_index.rs` & `db.rs` — Monorepo TypeScript/TSX indexer resolving relative imports, `tsconfig.json` `paths` (`~/*`), workspace `package.json` `exports` (`@*/*`), `import()`, and `mock.module()`; dynamically reads `PRELOAD`/`AFFECTS` from `scripts/run-tests.ts`; isolates `import_edges`/`spec_assertions` per worktree in `<git-dir>/txd_graph.sqlite` while sharing `(tree_sha, lockfile_sha, stage)` receipts and Symbol SSI locks in `<git-common-dir>/info/txd/index.sqlite`.
- `git_tree.rs` — Worktree-safe `GitPaths::resolve` (`--show-toplevel`, `--git-dir`, `--git-common-dir`), `list_worktree_dirty_paths` (`git status --porcelain=v1 -z -uall`) for chained uncommitted `tx_apply` slot/receipt sync, lock-free temporary index `write-tree` + `--force-remove` hashing, `commit-tree` + `update-ref` branch writer, and `TXD_VERIFIED_STAGES` `git` shim installer (never `core.hooksPath=/dev/null`).
- `mcp.rs` — Model Context Protocol (`2024-11-05`) JSON-RPC 2.0 stdio server (`tx_prepare`, `tx_apply`, `tx_lock_symbol`).
- `bench.rs` & `swarm.rs` — Automated 9-check benchmark (including hunk patches, renames, deleted-importer checks, `.git`-file worktrees, and safety-hook retention) and 16-to-128 simultaneous agent stress harness.
