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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolLock {
    pub target_path: String,
    pub symbol_name: String,
    pub agent_id: String,
    pub locked_at_ms: u64,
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

    pub fn insert_import_edge(&self, importer: &str, imported: &str) -> Result<(), String> {
        self.graph
            .execute(
                "INSERT OR IGNORE INTO import_edges (importer_path, imported_path) VALUES (?1, ?2)",
                params![importer, imported],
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

    /// Computes transitive reverse-import cone (BFS) for `seed_paths` (including deleted targets!).
    pub fn transitive_dependents(
        &self,
        seed_paths: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let mut visited = std::collections::BTreeSet::new();
        let mut queue = std::collections::VecDeque::new();
        for p in seed_paths {
            if visited.insert(p.clone()) {
                queue.push_back(p.clone());
            }
        }

        let mut stmt = self
            .graph
            .prepare("SELECT importer_path FROM import_edges WHERE imported_path = ?1")
            .map_err(|e| e.to_string())?;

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

        let mut sources = Vec::new();
        let mut specs = Vec::new();
        for path in visited {
            if is_test_file_path(&path) {
                specs.push(path);
            } else {
                sources.push(path);
            }
        }
        Ok((sources, specs))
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
        let mut stmt = self
            .shared
            .prepare(
                "SELECT agent_id, locked_at_ms FROM symbol_locks WHERE target_path = ?1 AND symbol_name = ?2",
            )
            .map_err(|e| e.to_string())?;
        if let Ok((holder, ts)) = stmt.query_row(params![target_path, symbol_name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        }) {
            if holder != agent_id {
                return Ok(Some(SymbolLock {
                    target_path: target_path.to_string(),
                    symbol_name: symbol_name.to_string(),
                    agent_id: holder,
                    locked_at_ms: ts,
                }));
            }
        }

        let now = now_ms();
        self.shared
            .execute(
                "INSERT OR REPLACE INTO symbol_locks (target_path, symbol_name, agent_id, locked_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![target_path, symbol_name, agent_id, now as i64],
            )
            .map_err(|e| e.to_string())?;
        Ok(None)
    }

    pub fn locks_for_paths(&self, paths: &[String]) -> Result<Vec<SymbolLock>, String> {
        let mut out = Vec::new();
        let mut stmt = self
            .shared
            .prepare(
                "SELECT target_path, symbol_name, agent_id, locked_at_ms FROM symbol_locks WHERE target_path = ?1",
            )
            .map_err(|e| e.to_string())?;
        for p in paths {
            let rows = stmt
                .query_map(params![p], |r| {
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

    pub fn release_agent_locks(&self, agent_id: &str) -> Result<(), String> {
        self.shared
            .execute("DELETE FROM symbol_locks WHERE agent_id = ?1", params![agent_id])
            .map_err(|e| e.to_string())?;
        Ok(())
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
    .map_err(|e| e.to_string())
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
         );",
    )
    .map_err(|e| e.to_string())
}

pub fn is_test_file_path(path: &str) -> bool {
    path.ends_with(".spec.ts")
        || path.ends_with(".spec.tsx")
        || path.ends_with(".test.ts")
        || path.ends_with(".test.tsx")
        || path.ends_with(".isolated.ts")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
