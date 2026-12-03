# `txd` — Zero-Bounce Agentic Inner-Loop Daemon & CoW Slot Governor

Working prototype proving sub-second, zero-bounce agentic verification on existing Git + TypeScript + Vitest + Husky repositories on macOS APFS—with **zero tracked repository modifications**.

## What `txd` Replaces

| Pain Point | Legacy Agent Loop | `txd` Prototype |
| :--- | :--- | :--- |
| **Blind edits breaking existing specs** | Agent edits file blind → discovers broken downstream spec 45s later | `txd prepare` injects transitive callers + existing `expect()` assertions in **`<3ms`** before edit |
| **Cold linter & style repair turns** | Agent spawns `biome`/`eslint`, fails formatting, burns another LLM turn | `txd apply` runs `biome format` over stdin in **`~12ms`** automatically on write |
| **Cold `tsc --noEmit` (`2–10s`)** | Re-parses 250+ `.d.ts` files on every turn | Persistent warm `tsserver` checks in-memory overrides across callers in **`~10–25ms`** |
| **Full test suite + shared DB crashes** | Cold `vitest run` (`1–45s`) + concurrent agents corrupt shared SQLite/Postgres | Bounded `flock(2)` CoW Slot Pool runs **only transitive affected specs** in warm Vitest (**`~110ms`**) against isolated per-slot databases |
| **Redundant Husky `pre-commit`/`pre-push`** | Re-runs full lint + `tsc` + test suite again on `git commit` | `PATH` `git` shim checks SQLite for exact `git write-tree` SHA receipt in **`~4ms`**; unverified edits still trigger full Husky |
| **Parallel multi-agent branch locks** | `git worktree` drops `.env`/`node_modules` and collides on `.git/index.lock` | `--branch <name>` commits verified trees directly via `git hash-object` + `commit-tree` + `update-ref` without touching live working tree |

## Quickstart on Any TypeScript + Vitest Repo

```zsh
# 1. Attach invisibly (writes strictly inside .git/info/txd/ — invisible to git status)
./target/release/txd init --repo /path/to/your-repo

# 2. Start warm daemon (2 CoW slots + warm tsserver)
./target/release/txd daemon --repo /path/to/your-repo --slots 2

# 3. Pre-flight contract & transitive spec inspection before editing
./target/release/txd prepare src/billing/discount.ts --repo /path/to/your-repo

# 4. Atomic format + typecheck + affected-spec verify + receipt-signed promote
./target/release/txd apply --repo /path/to/your-repo \
  --json '[{"path":"src/billing/discount.ts","content":"..."}]'

# 5. Parallel branch mode (commits verified branch without touching live working tree!)
./target/release/txd apply --repo /path/to/your-repo \
  --branch agent/feat-101 --message "feat: verified change" \
  --json '[{"path":"src/orders/checkout.ts","content":"..."}]'

# 6. Run full automated benchmark & torture suite against demo-repo
./target/release/txd bench --repo ../demo-repo
```

## Wiring Into Claude Code / Codex / Cursor / T3 Code (MCP)

Add to `.mcp.json` or agent MCP settings:

```json
{
  "mcpServers": {
    "txd": {
      "command": "/abs/path/to/txd/target/release/txd",
      "args": ["mcp", "--repo", "/abs/path/to/repo"]
    }
  }
}
```

And prepend `.git/info/txd/shims` to the agent shell `PATH` so `git commit` / `git push` automatically honor verified `TreeSHA` receipts.
