use crate::git_tree::GitPaths;
use serde::Deserialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct RepoConfig {
    pub daemon: DaemonConfig,
    pub lint: LintConfig,
    pub test: TestConfig,
    pub codegen: Vec<CodegenRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct DaemonConfig {
    pub slots: Option<usize>,
    pub idle_timeout_secs: u64,
    pub test_timeout_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            slots: None,
            idle_timeout_secs: 1800,
            test_timeout_secs: 90,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct LintConfig {
    pub biome: Option<bool>,
    pub prettier: Option<bool>,
    pub oxlint: Option<bool>,
    pub eslint: Option<bool>,
    pub eslint_globs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct TestConfig {
    pub runner: String,
    pub command: Option<String>,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            runner: "auto".to_string(),
            command: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct CodegenRule {
    pub trigger_globs: Vec<String>,
    pub cwd: Option<String>,
    pub command: Vec<String>,
    pub output_dir: Option<String>,
}

impl RepoConfig {
    /// Loads optional tracked `<worktree_root>/txd.toml`, then overlays optional stealth
    /// `<common_dir>/info/txd/config.toml`. Stealth keys override tracked keys where set.
    #[allow(dead_code)]
    pub fn load(git_paths: &GitPaths) -> Self {
        let tracked_path = git_paths.worktree_root.join("txd.toml");
        let stealth_path = git_paths.common_dir.join("info/txd/config.toml");

        let mut merged = load_toml_table(&tracked_path).unwrap_or_default();
        if let Some(stealth) = load_toml_table(&stealth_path) {
            merge_tables(&mut merged, stealth);
        }

        match toml::Value::Table(merged).try_into::<RepoConfig>() {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("txd: failed to apply merged config: {err}");
                RepoConfig::default()
            }
        }
    }
}

fn load_toml_table(path: &Path) -> Option<toml::Table> {
    if !path.is_file() {
        return None;
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("txd: failed to read config {}: {err}", path.display());
            return None;
        }
    };
    let value: toml::Value = match toml::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("txd: ignoring malformed config {}: {err}", path.display());
            return None;
        }
    };
    // Validate each file independently so malformed fields in one layer never drop the other.
    if let Err(err) = value.clone().try_into::<RepoConfig>() {
        eprintln!("txd: ignoring invalid config {}: {err}", path.display());
        return None;
    }
    value.as_table().cloned()
}

fn merge_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_sub)), toml::Value::Table(overlay_sub)) => {
                merge_tables(base_sub, overlay_sub);
            }
            (_, val) => {
                base.insert(key, val);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_temp_git_paths(tag: &str) -> (PathBuf, GitPaths) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "txd_cfg_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&root);
        let worktree_root = root.join("wt");
        let common_dir = root.join("git_common");
        fs::create_dir_all(&worktree_root).unwrap();
        fs::create_dir_all(common_dir.join("info/txd")).unwrap();
        let gp = GitPaths {
            worktree_root,
            git_dir: common_dir.clone(),
            common_dir,
        };
        (root, gp)
    }

    #[test]
    fn defaults_when_no_config_files_exist() {
        let (root, gp) = make_temp_git_paths("defaults");
        let cfg = RepoConfig::load(&gp);
        assert_eq!(cfg.daemon.slots, None);
        assert_eq!(cfg.daemon.idle_timeout_secs, 1800);
        assert_eq!(cfg.daemon.test_timeout_secs, 90);
        assert_eq!(cfg.lint.biome, None);
        assert_eq!(cfg.lint.prettier, None);
        assert_eq!(cfg.lint.oxlint, None);
        assert_eq!(cfg.lint.eslint, None);
        assert!(cfg.lint.eslint_globs.is_empty());
        assert_eq!(cfg.test.runner, "auto");
        assert_eq!(cfg.test.command, None);
        assert!(cfg.codegen.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stealth_overrides_tracked_per_field() {
        let (root, gp) = make_temp_git_paths("merge");
        fs::write(
            gp.worktree_root.join("txd.toml"),
            r#"
[daemon]
slots = 4
idle_timeout_secs = 600
test_timeout_secs = 120

[lint]
biome = true
prettier = false
eslint_globs = ["apps/web/**"]

[test]
runner = "jest"

[[codegen]]
trigger_globs = ["schema/*.graphql"]
cwd = "packages/api"
command = ["graphql-codegen"]
output_dir = "src/generated"
"#,
        )
        .unwrap();

        fs::write(
            gp.common_dir.join("info/txd/config.toml"),
            r#"
[daemon]
slots = 8

[lint]
prettier = true
oxlint = true

[test]
runner = "custom"
command = "npm test -- {specs}"
"#,
        )
        .unwrap();

        let cfg = RepoConfig::load(&gp);
        assert_eq!(cfg.daemon.slots, Some(8));
        assert_eq!(cfg.daemon.idle_timeout_secs, 600);
        assert_eq!(cfg.daemon.test_timeout_secs, 120);
        assert_eq!(cfg.lint.biome, Some(true));
        assert_eq!(cfg.lint.prettier, Some(true));
        assert_eq!(cfg.lint.oxlint, Some(true));
        assert_eq!(cfg.lint.eslint, None);
        assert_eq!(cfg.lint.eslint_globs, vec!["apps/web/**"]);
        assert_eq!(cfg.test.runner, "custom");
        assert_eq!(cfg.test.command.as_deref(), Some("npm test -- {specs}"));
        assert_eq!(cfg.codegen.len(), 1);
        assert_eq!(cfg.codegen[0].trigger_globs, vec!["schema/*.graphql"]);
        assert_eq!(cfg.codegen[0].cwd.as_deref(), Some("packages/api"));
        assert_eq!(cfg.codegen[0].command, vec!["graphql-codegen"]);
        assert_eq!(cfg.codegen[0].output_dir.as_deref(), Some("src/generated"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn malformed_stealth_falls_back_to_tracked_and_malformed_tracked_falls_back_to_defaults() {
        let (root, gp) = make_temp_git_paths("malformed");
        fs::write(
            gp.worktree_root.join("txd.toml"),
            "[daemon]\nslots = 3\n",
        )
        .unwrap();
        fs::write(
            gp.common_dir.join("info/txd/config.toml"),
            "[daemon\nnot valid toml ==",
        )
        .unwrap();

        let cfg = RepoConfig::load(&gp);
        assert_eq!(cfg.daemon.slots, Some(3));
        assert_eq!(cfg.daemon.test_timeout_secs, 90);

        fs::write(gp.worktree_root.join("txd.toml"), "invalid = [unclosed").unwrap();
        let cfg2 = RepoConfig::load(&gp);
        assert_eq!(cfg2, RepoConfig::default());
        let _ = fs::remove_dir_all(root);
    }
}
