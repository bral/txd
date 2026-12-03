# `txd` Crate Architecture

See the root [`README.md`](../README.md) for "Why Use `txd`?", tool comparisons, benchmarks, and quickstart instructions.

## Module Map (`src/`)

- `main.rs` — CLI subcommands (`init`, `daemon`, `prepare`, `apply`, `mcp`, `bench`, `swarm`, `check-receipt`, `shutdown`).
- `cow.rs` — Darwin `libc::clonefile(2)` ~14ms full-tree Copy-on-Write cloner and atomic `rename()` file promoter.
- `daemon.rs` — Unix domain socket (`~/.txd/socks/<hash>.sock`) JSON-RPC server, Biome write-time formatter semaphore, structural guardrails, and transaction coordinator.
- `warm_ts.rs` — Persistent `node_modules/typescript/lib/tsserver.js` daemon bridge evaluating unsaved buffer overrides across callers in RAM.
- `warm_vitest.rs` — Bounded `flock(2)` CoW Slot Pool multiplexing concurrent agents onto persistent `vitest/node` workers with isolated SQLite DBs and ports.
- `spec_index.rs` & `db.rs` — Sub-15ms TypeScript import/export/spec-assertion indexer, transitive reverse-import BFS cone, `TreeSHA` verification receipts, and live cross-agent Symbol SSI locks.
- `git_tree.rs` — Lock-free `GIT_INDEX_FILE` `write-tree` hashing, `git commit-tree` + `update-ref` parallel branch writer, and conditional Husky-bypass `git` shim generator.
- `mcp.rs` — Model Context Protocol (`2024-11-05`) JSON-RPC 2.0 stdio server (`tx_prepare`, `tx_apply`, `tx_lock_symbol`).
- `bench.rs` & `swarm.rs` — Automated 5-scenario benchmark and 16-to-128 simultaneous agent stress harness.
