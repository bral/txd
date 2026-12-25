use crate::git_tree::GitPaths;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecAssertion {
    pub spec_path: String,
    pub test_title: String,
    pub assertions: Vec<String>,
}

/// Default TTL after which an un-released symbol lock from a crashed/abandoned agent expires.
pub const SYMBOL_LOCK_TTL_MS: u64 = 30 * 60 * 1000;

struct TxRollbackGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> TxRollbackGuard<'a> {
    fn begin_immediate(conn: &'a Connection) -> Result<Self, String> {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<(), String> {
        self.conn
            .execute_batch("COMMIT")
            .map_err(|e| e.to_string())?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TxRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolLock {
    pub target_path: String,
    pub symbol_name: String,
    pub agent_id: String,
    pub locked_at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsSummary {
    pub total_prepares: u64,
    pub total_applies: u64,
    pub passed_applies: u64,
    pub pre_test_catches: u64,
    pub avg_apply_ms: f64,
    pub total_elapsed_ms: f64,
    pub total_estimated_saved_ms: f64,
}

/// Split SQLite storage:
/// - `graph` (`<git_dir>/txd_graph.sqlite`): per-worktree `import_edges`, `exported_symbols`, `spec_assertions`.
/// - `shared` (`<common_dir>/info/txd/index.sqlite`): cross-worktree `stage_receipts` and `symbol_locks`.
pub struct StateDb {
    graph: Connection,
    shared: Connection,
}

impl StateDb {
    pub fn open(git_paths: &GitPaths) -> Result<Self, String> {
        let graph_path = git_paths.graph_db_path();
        let shared_path = git_paths.shared_db_path();
        if let Some(parent) = graph_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if let Some(parent) = shared_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let graph = Connection::open(&graph_path).map_err(|e| e.to_string())?;
        init_graph_schema(&graph)?;
        let shared = Connection::open(&shared_path).map_err(|e| e.to_string())?;
        init_shared_schema(&shared)?;
        Ok(Self { graph, shared })
    }

    pub fn open_shared_only(shared_path: &Path) -> Result<Self, String> {
        let graph = Connection::open_in_memory().map_err(|e| e.to_string())?;
        init_graph_schema(&graph)?;
        let shared = Connection::open(shared_path).map_err(|e| e.to_string())?;
        init_shared_schema(&shared)?;
        Ok(Self { graph, shared })
    }

    pub fn clear_graph(&self) -> Result<(), String> {
        self.graph
            .execute_batch(
                "DELETE FROM import_edges;
                 DELETE FROM exported_symbols;
                 DELETE FROM spec_assertions;",
            )
            .map_err(|e| e.to_string())
    }

    pub fn clear_file_graph_entries(&self, rel_path: &str) -> Result<(), String> {
        self.graph
            .execute(
                "DELETE FROM import_edges WHERE importer_path = ?1",
                params![rel_path],
            )
            .map_err(|e| e.to_string())?;
        self.graph
            .execute(
                "DELETE FROM exported_symbols WHERE file_path = ?1",
                params![rel_path],
            )
            .map_err(|e| e.to_string())?;
        self.graph
            .execute(
                "DELETE FROM spec_assertions WHERE spec_path = ?1",
                params![rel_path],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(test)]
    pub fn insert_import_edge(&self, importer: &str, imported: &str) -> Result<(), String> {
        self.insert_import_edge_kind(importer, imported, false, false)
    }

    pub fn insert_import_edge_kind(
        &self,
        importer: &str,
        imported: &str,
        is_type_only: bool,
        is_reexport: bool,
    ) -> Result<(), String> {
        self.graph
            .execute(
                "INSERT INTO import_edges (importer_path, imported_path, is_type_only, is_reexport)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(importer_path, imported_path) DO UPDATE SET
                     is_type_only = MIN(import_edges.is_type_only, excluded.is_type_only),
                     is_reexport  = MAX(import_edges.is_reexport, excluded.is_reexport)",
                params![
                    importer,
                    imported,
                    if is_type_only { 1i64 } else { 0i64 },
                    if is_reexport { 1i64 } else { 0i64 }
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn insert_export(&self, file_path: &str, symbol: &str, sig: &str) -> Result<(), String> {
        self.graph
            .execute(
                "INSERT OR REPLACE INTO exported_symbols (file_path, symbol_name, signature) VALUES (?1, ?2, ?3)",
                params![file_path, symbol, sig],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn insert_spec_assertion(
        &self,
        spec_path: &str,
        title: &str,
        assertions: &[String],
    ) -> Result<(), String> {
        let json = serde_json::to_string(assertions).map_err(|e| e.to_string())?;
        self.graph
            .execute(
                "INSERT OR REPLACE INTO spec_assertions (spec_path, test_title, assertions) VALUES (?1, ?2, ?3)",
                params![spec_path, title, json],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn all_indexed_specs(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .graph
            .prepare("SELECT DISTINCT spec_path FROM spec_assertions ORDER BY spec_path")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    /// Computes transitive reverse-import cone (BFS) for `seed_paths` (including deleted targets!):
    /// - `specs` follows ONLY runtime edges (`is_type_only = 0`) so erased `import type { Env }`
    ///   edges on app-root hubs (`server/src/index.ts`) never pull in unrelated runtime test suites.
    /// - `sources` and `typecheck_cone` follow `is_type_only = 1` edges from `seed_paths` and their
    ///   barrel `is_reexport = 1` closure, plus all `is_type_only = 0` edges transitively.
    ///   `typecheck_cone` retains test files in `type_visited` so `tsserver` checks type-only test importers.
    pub fn transitive_dependents(
        &self,
        seed_paths: &[String],
    ) -> Result<(Vec<String>, Vec<String>, Vec<String>), String> {
        let mut runtime_visited: std::collections::BTreeSet<String> =
            seed_paths.iter().cloned().collect();
        let mut rt_stmt = self
            .graph
            .prepare(
                "SELECT importer_path FROM import_edges
                 WHERE imported_path = ?1 AND is_type_only = 0",
            )
            .map_err(|e| e.to_string())?;
        let rt_seeds: Vec<String> = runtime_visited.iter().cloned().collect();
        expand_importers_bfs(&mut rt_stmt, &mut runtime_visited, rt_seeds)?;

        // Compute `reexport_closure` of `seed_paths` (`export * from` / `export { ... } from` / `export type`)
        let mut reexport_closure: std::collections::BTreeSet<String> =
            seed_paths.iter().cloned().collect();
        let mut re_stmt = self
            .graph
            .prepare(
                "SELECT importer_path FROM import_edges
                 WHERE imported_path = ?1 AND is_reexport = 1",
            )
            .map_err(|e| e.to_string())?;
        let re_seeds: Vec<String> = reexport_closure.iter().cloned().collect();
        expand_importers_bfs(&mut re_stmt, &mut reexport_closure, re_seeds)?;

        // Step across `is_type_only = 1` edges ONLY from `reexport_closure`, then `is_type_only = 0` after.
        let mut type_visited = runtime_visited.clone();
        let mut post_seeds = Vec::new();
        let mut ty_stmt = self
            .graph
            .prepare(
                "SELECT importer_path FROM import_edges
                 WHERE imported_path = ?1 AND is_type_only = 1",
            )
            .map_err(|e| e.to_string())?;

        for origin in &reexport_closure {
            if type_visited.insert(origin.clone()) {
                post_seeds.push(origin.clone());
            }
            let rows = ty_stmt
                .query_map(params![origin], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for row in rows {
                let imp = row.map_err(|e| e.to_string())?;
                if type_visited.insert(imp.clone()) {
                    post_seeds.push(imp);
                }
            }
        }
        expand_importers_bfs(&mut rt_stmt, &mut type_visited, post_seeds)?;

        let sources: Vec<String> = type_visited
            .iter()
            .filter(|p| !is_test_file_path(p))
            .cloned()
            .collect();
        let specs: Vec<String> = runtime_visited
            .into_iter()
            .filter(|p| is_test_file_path(p))
            .collect();
        let typecheck_cone: Vec<String> = type_visited.into_iter().collect();
        Ok((sources, specs, typecheck_cone))
    }

    pub fn exports_for_file(&self, file_path: &str) -> Result<Vec<(String, String)>, String> {
        let mut stmt = self
            .graph
            .prepare(
                "SELECT symbol_name, signature FROM exported_symbols WHERE file_path = ?1 ORDER BY symbol_name",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![file_path], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn assertions_for_specs(&self, spec_paths: &[String]) -> Result<Vec<SpecAssertion>, String> {
        let mut out = Vec::new();
        let mut stmt = self
            .graph
            .prepare(
                "SELECT test_title, assertions FROM spec_assertions WHERE spec_path = ?1 ORDER BY rowid",
            )
            .map_err(|e| e.to_string())?;
        for sp in spec_paths {
            let rows = stmt
                .query_map(params![sp], |r| {
                    let title: String = r.get(0)?;
                    let raw: String = r.get(1)?;
                    Ok((title, raw))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (test_title, raw) = row.map_err(|e| e.to_string())?;
                let assertions: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
                out.push(SpecAssertion {
                    spec_path: sp.clone(),
                    test_title,
                    assertions,
                });
            }
        }
        Ok(out)
    }

    /// Records verified stage names (e.g. `biome-check`, `eslint`, `typecheck`, `tests:affected`, `tests:all`)
    /// bound to `(tree_sha, lockfile_sha)`.
    pub fn record_stage_receipts(
        &self,
        tree_sha: &str,
        lockfile_sha: &str,
        stages: &[String],
        specs_executed: usize,
    ) -> Result<(), String> {
        let now = now_ms() as i64;
        for stage in stages {
            self.shared
                .execute(
                    "INSERT OR REPLACE INTO stage_receipts
                     (tree_sha, lockfile_sha, stage, specs_executed, verified_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![tree_sha, lockfile_sha, stage, specs_executed as i64, now],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn has_stage_receipt(
        &self,
        tree_sha: &str,
        lockfile_sha: &str,
        stage: Option<&str>,
    ) -> Result<bool, String> {
        match stage {
            Some(st) => {
                // `tests:all` also satisfies `tests:affected`
                if st == "tests:affected" {
                    let mut stmt = self
                        .shared
                        .prepare(
                            "SELECT 1 FROM stage_receipts
                             WHERE tree_sha = ?1 AND lockfile_sha = ?2
                               AND stage IN ('tests:affected', 'tests:all')
                             LIMIT 1",
                        )
                        .map_err(|e| e.to_string())?;
                    stmt.exists(params![tree_sha, lockfile_sha])
                        .map_err(|e| e.to_string())
                } else {
                    let mut stmt = self
                        .shared
                        .prepare(
                            "SELECT 1 FROM stage_receipts
                             WHERE tree_sha = ?1 AND lockfile_sha = ?2 AND stage = ?3
                             LIMIT 1",
                        )
                        .map_err(|e| e.to_string())?;
                    stmt.exists(params![tree_sha, lockfile_sha, st])
                        .map_err(|e| e.to_string())
                }
            }
            None => {
                let mut stmt = self
                    .shared
                    .prepare(
                        "SELECT 1 FROM stage_receipts
                         WHERE tree_sha = ?1 AND lockfile_sha = ?2
                         LIMIT 1",
                    )
                    .map_err(|e| e.to_string())?;
                stmt.exists(params![tree_sha, lockfile_sha])
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub fn verified_stages(&self, tree_sha: &str, lockfile_sha: &str) -> Result<Vec<String>, String> {
        let mut stmt = self
            .shared
            .prepare(
                "SELECT stage FROM stage_receipts
                 WHERE tree_sha = ?1 AND lockfile_sha = ?2
                 ORDER BY stage",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![tree_sha, lockfile_sha], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn acquire_symbol_lock(
        &self,
        target_path: &str,
        symbol_name: &str,
        agent_id: &str,
    ) -> Result<Option<SymbolLock>, String> {
        self.acquire_symbol_lock_at(
            target_path,
            symbol_name,
            agent_id,
            now_ms(),
            SYMBOL_LOCK_TTL_MS,
        )
    }

    pub fn acquire_symbol_lock_at(
        &self,
        target_path: &str,
        symbol_name: &str,
        agent_id: &str,
        now: u64,
        ttl_ms: u64,
    ) -> Result<Option<SymbolLock>, String> {
        let cutoff = now.saturating_sub(ttl_ms);
        let tx = TxRollbackGuard::begin_immediate(&self.shared)?;
        let changed = self
            .shared
            .execute(
                "INSERT INTO symbol_locks (target_path, symbol_name, agent_id, locked_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(target_path, symbol_name) DO UPDATE SET
                     agent_id = excluded.agent_id,
                     locked_at_ms = excluded.locked_at_ms
                 WHERE symbol_locks.agent_id = excluded.agent_id
                    OR symbol_locks.locked_at_ms <= ?5",
                params![target_path, symbol_name, agent_id, now as i64, cutoff as i64],
            )
            .map_err(|e| e.to_string())?;

        if changed > 0 {
            tx.commit()?;
            return Ok(None);
        }

        let (holder, ts) = self
            .shared
            .query_row(
                "SELECT agent_id, locked_at_ms FROM symbol_locks WHERE target_path = ?1 AND symbol_name = ?2",
                params![target_path, symbol_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .map_err(|e| e.to_string())?;
        tx.commit()?;
        Ok(Some(SymbolLock {
            target_path: target_path.to_string(),
            symbol_name: symbol_name.to_string(),
            agent_id: holder,
            locked_at_ms: ts,
        }))
    }

    pub fn locks_for_paths(&self, paths: &[String]) -> Result<Vec<SymbolLock>, String> {
        self.locks_for_paths_at(paths, now_ms(), SYMBOL_LOCK_TTL_MS)
    }

    pub fn locks_for_paths_at(
        &self,
        paths: &[String],
        now: u64,
        ttl_ms: u64,
    ) -> Result<Vec<SymbolLock>, String> {
        let cutoff = now.saturating_sub(ttl_ms);
        let mut out = Vec::new();
        let mut stmt = self
            .shared
            .prepare(
                "SELECT target_path, symbol_name, agent_id, locked_at_ms
                 FROM symbol_locks
                 WHERE target_path = ?1 AND locked_at_ms > ?2
                 ORDER BY symbol_name",
            )
            .map_err(|e| e.to_string())?;
        for p in paths {
            let rows = stmt
                .query_map(params![p, cutoff as i64], |r| {
                    Ok(SymbolLock {
                        target_path: r.get(0)?,
                        symbol_name: r.get(1)?,
                        agent_id: r.get(2)?,
                        locked_at_ms: r.get::<_, i64>(3)? as u64,
                    })
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
        }
        Ok(out)
    }

    /// Returns all active (non-expired) symbol locks on `paths` held by an agent other than `agent_id`.
    /// When `agent_id` is `None` (anonymous apply), every active lock on `paths` conflicts.
    pub fn conflicting_locks_for_paths(
        &self,
        paths: &[String],
        agent_id: Option<&str>,
    ) -> Result<Vec<SymbolLock>, String> {
        let locks = self.locks_for_paths(paths)?;
        Ok(locks
            .into_iter()
            .filter(|l| agent_id.is_none_or(|aid| l.agent_id != aid))
            .collect())
    }

    pub fn release_agent_locks(&self, agent_id: &str) -> Result<(), String> {
        self.shared
            .execute("DELETE FROM symbol_locks WHERE agent_id = ?1", params![agent_id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn record_tx_metric(
        &self,
        op: &str,
        ok: bool,
        stage_failed: Option<&str>,
        elapsed_ms: f64,
        estimated_saved_ms: f64,
        specs_run: usize,
    ) -> Result<(), String> {
        let now = now_ms() as i64;
        self.shared
            .execute(
                "INSERT INTO tx_metrics
                 (op, ok, stage_failed, elapsed_ms, estimated_saved_ms, specs_run, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    op,
                    if ok { 1i64 } else { 0i64 },
                    stage_failed,
                    elapsed_ms,
                    estimated_saved_ms,
                    specs_run as i64,
                    now
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn query_metrics_summary(&self) -> Result<MetricsSummary, String> {
        let mut stmt = self
            .shared
            .prepare(
                "SELECT
                     COALESCE(SUM(CASE WHEN op = 'prepare' THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN op IN ('apply', 'apply_dry_run', 'verify_worktree', 'verify_staged') THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN op IN ('apply', 'apply_dry_run', 'verify_worktree', 'verify_staged') AND ok = 1 THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE
                         WHEN ok = 0
                          AND stage_failed IS NOT NULL
                          AND stage_failed NOT IN ('specs', 'specs_runner', 'git_branch', 'git_tree', 'promote', 'slot_stage', 'git_status', 'git_index', 'spec_graph')
                         THEN 1 ELSE 0
                     END), 0),
                     COALESCE(AVG(CASE WHEN op IN ('apply', 'apply_dry_run', 'verify_worktree', 'verify_staged') THEN elapsed_ms END), 0.0),
                     COALESCE(SUM(elapsed_ms), 0.0),
                     COALESCE(SUM(estimated_saved_ms), 0.0)
                 FROM tx_metrics",
            )
            .map_err(|e| e.to_string())?;
        stmt.query_row([], |r| {
            Ok(MetricsSummary {
                total_prepares: r.get::<_, i64>(0)? as u64,
                total_applies: r.get::<_, i64>(1)? as u64,
                passed_applies: r.get::<_, i64>(2)? as u64,
                pre_test_catches: r.get::<_, i64>(3)? as u64,
                avg_apply_ms: r.get::<_, f64>(4)?,
                total_elapsed_ms: r.get::<_, f64>(5)?,
                total_estimated_saved_ms: r.get::<_, f64>(6)?,
            })
        })
        .map_err(|e| e.to_string())
    }
}

fn init_graph_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;

         CREATE TABLE IF NOT EXISTS import_edges (
             importer_path TEXT NOT NULL,
             imported_path TEXT NOT NULL,
             is_type_only  INTEGER NOT NULL DEFAULT 0,
             is_reexport   INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (importer_path, imported_path)
         );
         CREATE INDEX IF NOT EXISTS idx_import_imported ON import_edges(imported_path);

         CREATE TABLE IF NOT EXISTS exported_symbols (
             file_path   TEXT NOT NULL,
             symbol_name TEXT NOT NULL,
             signature   TEXT NOT NULL,
             PRIMARY KEY (file_path, symbol_name)
         );

         CREATE TABLE IF NOT EXISTS spec_assertions (
             spec_path   TEXT NOT NULL,
             test_title  TEXT NOT NULL,
             assertions  TEXT NOT NULL,
             PRIMARY KEY (spec_path, test_title)
         );",
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "ALTER TABLE import_edges ADD COLUMN is_type_only INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE import_edges ADD COLUMN is_reexport INTEGER NOT NULL DEFAULT 0",
        [],
    );
    Ok(())
}

fn init_shared_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;

         CREATE TABLE IF NOT EXISTS stage_receipts (
             tree_sha       TEXT NOT NULL,
             lockfile_sha   TEXT NOT NULL,
             stage          TEXT NOT NULL,
             specs_executed INTEGER NOT NULL,
             verified_at_ms INTEGER NOT NULL,
             PRIMARY KEY (tree_sha, lockfile_sha, stage)
         );

         CREATE TABLE IF NOT EXISTS symbol_locks (
             target_path  TEXT NOT NULL,
             symbol_name  TEXT NOT NULL,
             agent_id     TEXT NOT NULL,
             locked_at_ms INTEGER NOT NULL,
             PRIMARY KEY (target_path, symbol_name)
         );

         CREATE TABLE IF NOT EXISTS tx_metrics (
             id                 INTEGER PRIMARY KEY AUTOINCREMENT,
             op                 TEXT NOT NULL,
             ok                 INTEGER NOT NULL,
             stage_failed       TEXT,
             elapsed_ms         REAL NOT NULL,
             estimated_saved_ms REAL NOT NULL,
             specs_run          INTEGER NOT NULL,
             recorded_at_ms     INTEGER NOT NULL
         );",
    )
    .map_err(|e| e.to_string())
}

pub fn is_test_file_path(path: &str) -> bool {
    path.ends_with(".spec.ts")
        || path.ends_with(".spec.tsx")
        || path.ends_with(".spec.js")
        || path.ends_with(".spec.jsx")
        || path.ends_with(".test.ts")
        || path.ends_with(".test.tsx")
        || path.ends_with(".test.js")
        || path.ends_with(".test.jsx")
        || path.ends_with(".isolated.ts")
        || path.starts_with("__tests__/")
        || path.contains("/__tests__/")
}

fn expand_importers_bfs(
    stmt: &mut rusqlite::Statement<'_>,
    visited: &mut std::collections::BTreeSet<String>,
    seeds: Vec<String>,
) -> Result<(), String> {
    let mut queue: std::collections::VecDeque<String> = seeds.into_iter().collect();
    while let Some(cur) = queue.pop_front() {
        let rows = stmt
            .query_map(params![cur], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let dep = row.map_err(|e| e.to_string())?;
            if visited.insert(dep.clone()) {
                queue.push_back(dep);
            }
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_in_memory_db() -> StateDb {
        let graph = Connection::open_in_memory().unwrap();
        init_graph_schema(&graph).unwrap();
        let shared = Connection::open_in_memory().unwrap();
        init_shared_schema(&shared).unwrap();
        StateDb { graph, shared }
    }

    #[test]
    fn test_is_test_file_path_variants() {
        for valid in [
            "src/a.spec.ts",
            "src/a.spec.tsx",
            "src/a.spec.js",
            "src/a.spec.jsx",
            "src/a.test.ts",
            "src/a.test.tsx",
            "src/a.test.js",
            "src/a.test.jsx",
            "server/tests/foo.isolated.ts",
            "__tests__/unit.ts",
            "__tests__/nested/helper.js",
            "packages/web/src/__tests__/card.tsx",
        ] {
            assert!(is_test_file_path(valid), "expected test path: {valid}");
        }

        for non_test in [
            "src/a.ts",
            "src/a.tsx",
            "src/a.js",
            "src/a.jsx",
            "src/testing.ts",
            "src/my__tests__/file.ts",
            "src/__tests__foo/bar.ts",
            "tests/helpers.ts",
        ] {
            assert!(
                !is_test_file_path(non_test),
                "expected non-test path: {non_test}"
            );
        }
    }

    #[test]
    fn test_clear_file_graph_entries_scoped_per_file() {
        let db = open_in_memory_db();
        db.insert_import_edge("src/a.ts", "src/shared.ts").unwrap();
        db.insert_import_edge("src/b.ts", "src/shared.ts").unwrap();
        db.insert_import_edge("src/b.ts", "src/a.ts").unwrap();
        db.insert_export("src/a.ts", "foo", "export function foo()").unwrap();
        db.insert_export("src/b.ts", "bar", "export function bar()").unwrap();
        db.insert_spec_assertion("tests/a.spec.ts", "works", &["expect(1).toBe(1)".into()])
            .unwrap();
        db.insert_spec_assertion("tests/b.spec.ts", "stays", &["expect(2).toBe(2)".into()])
            .unwrap();

        db.clear_file_graph_entries("src/a.ts").unwrap();
        // `src/a.ts` outgoing edges & exports cleared, `src/b.ts` edges & exports intact
        assert!(db.exports_for_file("src/a.ts").unwrap().is_empty());
        assert_eq!(db.exports_for_file("src/b.ts").unwrap().len(), 1);
        let (deps_shared, _, _) = db
            .transitive_dependents(&["src/shared.ts".to_string()])
            .unwrap();
        assert!(deps_shared.contains(&"src/b.ts".to_string()));
        assert!(!deps_shared.contains(&"src/a.ts".to_string()));
        // Inbound edge from `src/b.ts` -> `src/a.ts` preserved (only `importer_path = ?1` deleted)
        let (deps_a, _, _) = db.transitive_dependents(&["src/a.ts".to_string()]).unwrap();
        assert!(deps_a.contains(&"src/b.ts".to_string()));

        db.clear_file_graph_entries("tests/a.spec.ts").unwrap();
        assert_eq!(db.all_indexed_specs().unwrap(), vec!["tests/b.spec.ts"]);
    }

    #[test]
    fn test_tx_metrics_summary_empty_and_populated() {
        let db = open_in_memory_db();
        let empty = db.query_metrics_summary().unwrap();
        assert_eq!(empty.total_prepares, 0);
        assert_eq!(empty.total_applies, 0);
        assert_eq!(empty.passed_applies, 0);
        assert_eq!(empty.pre_test_catches, 0);
        assert_eq!(empty.avg_apply_ms, 0.0);
        assert_eq!(empty.total_elapsed_ms, 0.0);
        assert_eq!(empty.total_estimated_saved_ms, 0.0);

        db.record_tx_metric("prepare", true, None, 4.0, 0.0, 0)
            .unwrap();
        db.record_tx_metric("prepare", true, None, 6.0, 0.0, 0)
            .unwrap();
        db.record_tx_metric("apply", true, None, 100.0, 3000.0, 3)
            .unwrap();
        db.record_tx_metric("apply", false, Some("typecheck"), 50.0, 2450.0, 0)
            .unwrap();
        db.record_tx_metric("apply", false, Some("guardrails"), 10.0, 2490.0, 0)
            .unwrap();
        db.record_tx_metric("apply", false, Some("specs"), 240.0, 0.0, 2)
            .unwrap();
        db.record_tx_metric("verify_worktree", true, None, 100.0, 3500.0, 4)
            .unwrap();

        let summary = db.query_metrics_summary().unwrap();
        assert_eq!(summary.total_prepares, 2);
        assert_eq!(summary.total_applies, 5);
        assert_eq!(summary.passed_applies, 2);
        assert_eq!(summary.pre_test_catches, 2);
        assert!((summary.avg_apply_ms - 100.0).abs() < 1e-6);
        assert!((summary.total_elapsed_ms - 510.0).abs() < 1e-6);
        assert!((summary.total_estimated_saved_ms - 11440.0).abs() < 1e-6);
    }

    #[test]
    fn test_type_only_edges_do_not_leak_across_non_edited_app_hub() {
        let db = open_in_memory_db();
        // preview-image.ts -> packs.ts -> index.ts (runtime)
        db.insert_import_edge_kind("server/routes/packs.ts", "server/lib/preview.ts", false, false)
            .unwrap();
        db.insert_import_edge_kind("server/index.ts", "server/routes/packs.ts", false, false)
            .unwrap();
        db.insert_import_edge_kind("server/tests/packs.isolated.ts", "server/routes/packs.ts", false, false)
            .unwrap();

        // Unrelated route & test only do `import type { Env } from '../index'`
        db.insert_import_edge_kind("server/routes/admin.ts", "server/index.ts", true, false)
            .unwrap();
        db.insert_import_edge_kind("server/tests/admin.isolated.ts", "server/routes/admin.ts", false, false)
            .unwrap();
        db.insert_import_edge_kind("server/tests/jwt.isolated.ts", "server/index.ts", true, false)
            .unwrap();

        // 1. Editing preview.ts reaches packs + index + packs.isolated, NOT admin or jwt!
        let (srcs, specs, tc_cone) = db
            .transitive_dependents(&["server/lib/preview.ts".to_string()])
            .unwrap();
        assert_eq!(
            srcs,
            vec![
                "server/index.ts",
                "server/lib/preview.ts",
                "server/routes/packs.ts"
            ]
        );
        assert_eq!(specs, vec!["server/tests/packs.isolated.ts"]);
        assert!(!tc_cone.contains(&"server/tests/jwt.isolated.ts".to_string()));

        // 2. Editing server/index.ts directly checks `import type { Env }` consumers (including test files!) in `typecheck_cone`, without running `jwt.isolated.ts` at runtime!
        let (idx_srcs, idx_specs, idx_tc_cone) = db
            .transitive_dependents(&["server/index.ts".to_string()])
            .unwrap();
        assert!(idx_srcs.contains(&"server/routes/admin.ts".to_string()));
        assert!(idx_specs.is_empty());
        assert!(idx_tc_cone.contains(&"server/tests/jwt.isolated.ts".to_string()));

        // 3. Barrel re-exports (`packages/core/index.ts` re-exporting `packages/core/types.ts`) propagate `import type`!
        db.insert_import_edge_kind("packages/core/index.ts", "packages/core/types.ts", true, true)
            .unwrap();
        db.insert_import_edge_kind("apps/web/card.tsx", "packages/core/index.ts", true, false)
            .unwrap();
        let (type_srcs, _, _) = db
            .transitive_dependents(&["packages/core/types.ts".to_string()])
            .unwrap();
        assert!(type_srcs.contains(&"apps/web/card.tsx".to_string()));
    }

    #[test]
    fn test_acquire_symbol_lock_atomic_across_concurrent_connections() {
        let dir = std::env::temp_dir().join(format!(
            "txd_db_lock_race_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("shared.sqlite");
        // Initialize schema once so concurrent connections start cleanly on WAL.
        let _init = StateDb::open_shared_only(&db_path).unwrap();
        drop(_init);

        for round in 0..10 {
            let symbol = format!("sym_{round}");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let mut handles = Vec::new();
            for i in 0..8 {
                let p = db_path.clone();
                let b = std::sync::Arc::clone(&barrier);
                let sym = symbol.clone();
                handles.push(std::thread::spawn(move || {
                    let db = StateDb::open_shared_only(&p).unwrap();
                    let agent = format!("agent-{i}");
                    b.wait();
                    let res = db.acquire_symbol_lock("src/a.ts", &sym, &agent).unwrap();
                    (agent, res)
                }));
            }
            let mut winners = Vec::new();
            for h in handles {
                let (agent, res) = h.join().unwrap();
                if res.is_none() {
                    winners.push(agent);
                }
            }
            assert_eq!(
                winners.len(),
                1,
                "round {round}: expected exactly 1 lock winner across 8 concurrent connections, got {winners:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_symbol_lock_ttl_expiry_and_conflict_filtering() {
        let db = open_in_memory_db();
        let t0: u64 = 10_000_000;
        let ttl = SYMBOL_LOCK_TTL_MS;

        // Agent A acquires at t0; re-entrant acquire refreshes timestamp.
        assert!(
            db.acquire_symbol_lock_at("src/a.ts", "foo", "agent-a", t0, ttl)
                .unwrap()
                .is_none()
        );
        assert!(
            db.acquire_symbol_lock_at("src/a.ts", "foo", "agent-a", t0 + 1000, ttl)
                .unwrap()
                .is_none()
        );

        // Agent B is blocked right before TTL expires.
        let conflict = db
            .acquire_symbol_lock_at("src/a.ts", "foo", "agent-b", t0 + 1000 + ttl - 1, ttl)
            .unwrap()
            .expect("expected active lock conflict before TTL");
        assert_eq!(conflict.agent_id, "agent-a");
        assert_eq!(conflict.locked_at_ms, t0 + 1000);

        // Once TTL elapses, locks_for_paths_at hides the stale lock and Agent B atomically takes over.
        assert!(
            db.locks_for_paths_at(&["src/a.ts".to_string()], t0 + 1000 + ttl, ttl)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.acquire_symbol_lock_at("src/a.ts", "foo", "agent-b", t0 + 1000 + ttl, ttl)
                .unwrap()
                .is_none()
        );

        // Live lock conflict filtering: owner allowed, other agent and anonymous (None) blocked.
        let now = now_ms();
        assert!(
            db.acquire_symbol_lock_at("src/b.ts", "bar", "owner-1", now, ttl)
                .unwrap()
                .is_none()
        );
        assert!(
            db.conflicting_locks_for_paths(&["src/b.ts".to_string()], Some("owner-1"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.conflicting_locks_for_paths(&["src/b.ts".to_string()], Some("other-2"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.conflicting_locks_for_paths(&["src/b.ts".to_string()], None)
                .unwrap()
                .len(),
            1
        );
    }
}
