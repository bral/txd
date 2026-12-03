use globset::{Glob, GlobMatcher};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvariantBrief {
    pub id: String,
    pub title: String,
    pub severity: String,
    pub detection: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvariantGuidance {
    pub required_docs: Vec<String>,
    pub active_invariants: Vec<InvariantBrief>,
}

struct CompiledPreCheck {
    id: String,
    fail_invariant: String,
    file_matchers: Vec<GlobMatcher>,
    requires_present: Vec<Regex>,
    requires_absent: Vec<Regex>,
    message: String,
}

struct CompiledMode {
    triggers: Vec<GlobMatcher>,
    invariants: Vec<InvariantBrief>,
}

pub struct InvariantEngine {
    docs_rules: Vec<(String, Vec<GlobMatcher>)>,
    modes: Vec<CompiledMode>,
    pre_checks: Vec<CompiledPreCheck>,
    has_repo_invariants: bool,
}

impl InvariantEngine {
    /// Loads `.claude/invariants.yaml` or `.claude/invariants.json` from `repo_root` if present.
    pub fn load(repo_root: &Path) -> Self {
        let yaml_path = repo_root.join(".claude/invariants.yaml");
        let json_path = repo_root.join(".claude/invariants.json");

        if json_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&json_path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    return Self::from_json_value(&val);
                }
            }
        }
        if yaml_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&yaml_path) {
                if let Ok(val) = serde_yaml::from_str::<Value>(&raw) {
                    return Self::from_yaml_value(&val);
                }
            }
        }

        Self {
            docs_rules: Vec::new(),
            modes: Vec::new(),
            pre_checks: Vec::new(),
            has_repo_invariants: false,
        }
    }

    fn from_json_value(val: &Value) -> Self {
        let docs_rules = parse_docs_map(val.get("docs"));
        let mut modes = Vec::new();
        let mut pre_checks = Vec::new();

        if let Some(modes_obj) = val.get("modes").and_then(|m| m.as_object()) {
            for (_mode_name, mode_val) in modes_obj {
                let triggers = compile_globs_array(mode_val.get("triggers"));
                let mut invariants = Vec::new();
                if let Some(inv_arr) = mode_val.get("invariants").and_then(|i| i.as_array()) {
                    for inv in inv_arr {
                        invariants.push(parse_inv_brief(inv));
                    }
                }
                if let Some(pc_arr) = mode_val.get("pre_checks").and_then(|p| p.as_array()) {
                    for pc in pc_arr {
                        if let Some(compiled) = compile_pre_check(pc) {
                            pre_checks.push(compiled);
                        }
                    }
                }
                modes.push(CompiledMode {
                    triggers,
                    invariants,
                });
            }
        }

        Self {
            docs_rules,
            modes,
            pre_checks,
            has_repo_invariants: true,
        }
    }

    fn from_yaml_value(val: &Value) -> Self {
        let docs_rules = parse_docs_map(val.get("docs"));

        // Collect top-level `invariants` by mode and tags
        let mut all_invs: Vec<(String, Vec<String>, InvariantBrief)> = Vec::new();
        if let Some(arr) = val.get("invariants").and_then(|i| i.as_array()) {
            for inv in arr {
                let mode = inv["mode"].as_str().unwrap_or("").to_string();
                let tags: Vec<String> = inv
                    .get("tags")
                    .and_then(|t| t.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                all_invs.push((mode, tags, parse_inv_brief(inv)));
            }
        }

        let mut modes = Vec::new();
        if let Some(modes_obj) = val.get("modes").and_then(|m| m.as_object()) {
            for (mode_name, mode_val) in modes_obj {
                let triggers = compile_globs_array(mode_val.get("triggers"));
                let include_tags: BTreeSet<String> = mode_val
                    .get("include_tags")
                    .and_then(|t| t.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let invariants = all_invs
                    .iter()
                    .filter(|(m, tags, _)| {
                        m == mode_name
                            || m == "all"
                            || tags.iter().any(|t| include_tags.contains(t))
                    })
                    .map(|(_, _, b)| b.clone())
                    .collect();

                modes.push(CompiledMode {
                    triggers,
                    invariants,
                });
            }
        }

        let mut pre_checks = Vec::new();
        if let Some(pc_obj) = val.get("pre_checks").and_then(|p| p.as_object()) {
            for (_group, arr_val) in pc_obj {
                if let Some(arr) = arr_val.as_array() {
                    for pc in arr {
                        if let Some(compiled) = compile_pre_check(pc) {
                            pre_checks.push(compiled);
                        }
                    }
                }
            }
        }

        Self {
            docs_rules,
            modes,
            pre_checks,
            has_repo_invariants: true,
        }
    }

    /// Returns matching `INV-*` briefs and required `docs:` targets for `paths` prior to editing.
    pub fn prepare_guidance(&self, paths: &[String]) -> InvariantGuidance {
        if !self.has_repo_invariants {
            return InvariantGuidance::default();
        }

        let mut required_docs = BTreeSet::new();
        for (doc_path, globs) in &self.docs_rules {
            if paths
                .iter()
                .any(|p| globs.iter().any(|g| g.is_match(p)))
            {
                required_docs.insert(doc_path.clone());
            }
        }

        let mut inv_map: BTreeMap<String, InvariantBrief> = BTreeMap::new();
        for mode in &self.modes {
            if paths
                .iter()
                .any(|p| mode.triggers.iter().any(|g| g.is_match(p)))
            {
                for inv in &mode.invariants {
                    inv_map.entry(inv.id.clone()).or_insert_with(|| inv.clone());
                }
            }
        }

        InvariantGuidance {
            required_docs: required_docs.into_iter().collect(),
            active_invariants: inv_map.into_values().collect(),
        }
    }

    /// Runs deterministic `<1ms` regex `pre_checks` from `.claude/invariants.{yaml,json}`
    /// (plus default fallback guardrails when a repo has no `.claude/invariants.*`).
    pub fn check_files(&self, edits: &[(String, String)]) -> Vec<String> {
        let mut errors = Vec::new();

        if self.has_repo_invariants {
            for (path, content) in edits {
                for pc in &self.pre_checks {
                    if !pc.file_matchers.iter().any(|g| g.is_match(path)) {
                        continue;
                    }

                    // Special case matching sovereign-decks migration line-level `-- INTENTIONAL:` rule:
                    // if checking SQL migrations for `-- INTENTIONAL:`, enforce it per matching line!
                    let is_line_scoped_sql = path.ends_with(".sql")
                        && pc
                            .requires_absent
                            .iter()
                            .any(|r| r.as_str().contains("INTENTIONAL"));

                    if is_line_scoped_sql {
                        for (idx, line) in content.lines().enumerate() {
                            let all_present = pc.requires_present.iter().all(|r| r.is_match(line));
                            let none_absent = pc.requires_absent.iter().all(|r| !r.is_match(line));
                            if all_present && none_absent {
                                errors.push(format!(
                                    "{path}:{} [{} / {}] {}",
                                    idx + 1,
                                    pc.id,
                                    pc.fail_invariant,
                                    pc.message
                                ));
                            }
                        }
                    } else {
                        let all_present = !pc.requires_present.is_empty()
                            && pc.requires_present.iter().all(|r| r.is_match(content));
                        let none_absent = pc.requires_absent.iter().all(|r| !r.is_match(content));
                        if all_present && none_absent {
                            errors.push(format!(
                                "{path}: [{} / {}] {}",
                                pc.id, pc.fail_invariant, pc.message
                            ));
                        }
                    }
                }
            }
        } else {
            // Fallback demo-repo rules when `.claude/invariants.*` is absent
            for (path, content) in edits {
                if path.starts_with("src/billing/") && content.contains("db/client") {
                    errors.push(format!(
                        "{path}: [ARCH_BOUNDARY] src/billing/* must remain pure domain math; do not import db/client directly"
                    ));
                }
                if path.starts_with("src/billing/") && content.contains("parseFloat(") {
                    errors.push(format!(
                        "{path}: [MONEY_SAFETY] integer cents required in src/billing/*; parseFloat() is forbidden"
                    ));
                }
            }
        }

        errors
    }
}

fn parse_docs_map(docs_val: Option<&Value>) -> Vec<(String, Vec<GlobMatcher>)> {
    let mut out = Vec::new();
    if let Some(obj) = docs_val.and_then(|d| d.as_object()) {
        for (doc_name, patterns) in obj {
            let matchers = compile_globs_array(Some(patterns));
            if !matchers.is_empty() {
                out.push((doc_name.clone(), matchers));
            }
        }
    }
    out
}

fn compile_globs_array(val: Option<&Value>) -> Vec<GlobMatcher> {
    let mut out = Vec::new();
    if let Some(arr) = val.and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(pat) = item.as_str() {
                if let Ok(g) = Glob::new(pat) {
                    out.push(g.compile_matcher());
                }
            }
        }
    }
    out
}

fn parse_inv_brief(inv: &Value) -> InvariantBrief {
    InvariantBrief {
        id: inv["id"].as_str().unwrap_or("INV").to_string(),
        title: inv["title"].as_str().unwrap_or("").to_string(),
        severity: inv["severity"].as_str().unwrap_or("warn").to_string(),
        detection: inv["detection"].as_str().unwrap_or("").trim().to_string(),
    }
}

fn compile_pre_check(pc: &Value) -> Option<CompiledPreCheck> {
    let id = pc["id"].as_str()?.to_string();
    let fail_invariant = pc["fail_invariant"].as_str().unwrap_or("INV").to_string();
    let file_matchers = compile_globs_array(pc.get("files"));
    if file_matchers.is_empty() {
        return None;
    }

    let requires_present = pc
        .get("requires_present")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.as_str().and_then(|p| Regex::new(&format!("(?i){p}")).ok()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let requires_absent = pc
        .get("requires_absent")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.as_str().and_then(|p| Regex::new(&format!("(?i){p}")).ok()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let message = pc["message"]
        .as_str()
        .unwrap_or("invariant pre-check failed")
        .to_string();

    Some(CompiledPreCheck {
        id,
        fail_invariant,
        file_matchers,
        requires_present,
        requires_absent,
        message,
    })
}
