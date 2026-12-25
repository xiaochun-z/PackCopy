use crate::config::{AppConfig, ConflictPolicy};
use crate::engine::{CopyTask, TaskKind};
use crate::tree::{normalize_rel_path, FileNode, SelectionState};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSession {
    pub source_path: String,
    pub dest_path: String,
    #[serde(flatten)]
    pub selection: SelectionState,
    pub completed_paths: Vec<String>,
    pub in_progress: bool,
    pub saved_tasks: Arc<Vec<CopyTask>>,
    pub run_options: Option<RunOptions>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunOptions {
    #[serde(default)]
    staged_directories: bool,
    conflict_policy: ConflictPolicy,
    #[serde(default)]
    pub verify_copies: bool,
    exclude_enabled: bool,
    exclude_patterns: String,
}

impl RunOptions {
    pub fn capture(config: &AppConfig) -> Self {
        Self {
            staged_directories: true,
            conflict_policy: config.conflict_policy,
            verify_copies: config.verify_copies,
            exclude_enabled: config.exclude_enabled,
            exclude_patterns: config.exclude_patterns.clone(),
        }
    }

    pub fn apply(&self, config: &mut AppConfig) {
        config.conflict_policy = self.conflict_policy;
        config.verify_copies = self.verify_copies;
        config.exclude_enabled = self.exclude_enabled;
        config.exclude_patterns.clone_from(&self.exclude_patterns);
    }
}

pub fn session_file_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "packcopy", "packcopy")
        .map(|dirs| dirs.config_dir().join("last_session.json"))
}

impl SavedSession {
    pub fn resume_policy(&self) -> ConflictPolicy {
        self.run_options
            .as_ref()
            .map_or(ConflictPolicy::Skip, |o| o.conflict_policy)
    }

    // Retain repair_only in the saved plan if another cancellation occurs
    // before the repair has finished.
    pub fn mark_repairs(&mut self) {
        let done: HashSet<_> = self.completed_paths.iter().collect();
        let legacy = !self
            .run_options
            .as_ref()
            .is_some_and(|o| o.staged_directories);
        // Keep the shared plan intact unless a directory actually needs a new flag.
        for index in 0..self.saved_tasks.len() {
            let task = &self.saved_tasks[index];
            if task.kind != TaskKind::CopyDir {
                continue;
            }
            // Snapshots without run options may list unrelated or skipped outputs.
            let completed = self.run_options.is_some() && done.contains(&task.source_rel);
            if legacy && !completed && !task.verify_legacy {
                Arc::make_mut(&mut self.saved_tasks)[index].verify_legacy = true;
            } else if completed && !task.repair_only {
                Arc::make_mut(&mut self.saved_tasks)[index].repair_only = true;
            }
        }
    }

    pub fn verified_completed(&self) -> HashSet<String> {
        // Older snapshots mixed prior runs and skipped items into completed_paths.
        if self.run_options.is_none() {
            return HashSet::new();
        }
        let done: HashSet<_> = self.completed_paths.iter().collect();
        self.saved_tasks
            .iter()
            .filter(|t| {
                t.kind != TaskKind::CopyDir
                    && done.contains(&t.source_rel)
                    && t.dest.symlink_metadata().is_ok_and(|meta| {
                        !crate::validation::is_link(&meta)
                            && if t.kind == TaskKind::CreateDir {
                                meta.is_dir()
                            } else {
                                meta.is_file()
                            }
                    })
            })
            .map(|t| t.source_rel.clone())
            .collect()
    }

    pub fn load() -> Option<Self> {
        let path = session_file_path()?;
        let content = fs::read_to_string(path).ok()?;
        serde_json::from_str(&content).ok()
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = session_file_path() else {
            return Err("无法确定会话文件目录".to_string());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建会话目录失败: {e}"))?;
        }
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化会话失败: {e}"))?;
        crate::output::save_json(&path, &json)
    }

    pub fn capture_from_tree(
        source_path: &str,
        dest_path: &str,
        nodes: &[FileNode],
        completed_paths: &HashSet<String>,
        in_progress: bool,
        saved_tasks: impl Into<Arc<Vec<CopyTask>>>,
    ) -> Self {
        let mut completed: Vec<String> = completed_paths.iter().cloned().collect();
        completed.sort();
        let mut session = Self {
            source_path: source_path.to_string(),
            dest_path: dest_path.to_string(),
            selection: SelectionState::default(),
            completed_paths: completed,
            in_progress,
            saved_tasks: saved_tasks.into(),
            run_options: None,
        };
        collect_tree_state(nodes, &mut session.selection);
        session
    }

    pub fn apply_to_tree(&self, source_root: &Path, nodes: &mut [FileNode]) {
        self.selection.apply_to_tree(source_root, nodes);
    }
}

fn collect_tree_state(nodes: &[FileNode], session: &mut SelectionState) {
    for node in nodes {
        if !node.selected || node.compress || (node.is_dir && node.expanded) {
            let key = normalize_rel_path(&node.rel_path);
            if node.is_dir && node.expanded {
                session.expanded_paths.push(key.clone());
            }
            if !node.selected {
                session.unselected_paths.push(key);
            } else if node.compress {
                session.compressed_paths.push(key);
            }
        }
        if let Some(pending) = &node.deferred {
            session
                .expanded_paths
                .extend_from_slice(&pending.expanded_paths);
            session
                .unselected_paths
                .extend_from_slice(&pending.unselected_paths);
            session
                .compressed_paths
                .extend_from_slice(&pending.compressed_paths);
        }
        if node.children_loaded && !node.children.is_empty() {
            collect_tree_state(&node.children, session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::scan_source_root;

    #[test]
    fn test_session_capture_and_restore_tree_state() {
        let base =
            std::env::temp_dir().join(format!("packcopy_session_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("backup/sub1")).unwrap();
        fs::create_dir_all(base.join("backup/sub2")).unwrap();
        fs::create_dir_all(base.join("skip_me")).unwrap();

        let mut nodes = scan_source_root(&base).unwrap();
        for node in &mut nodes {
            if node.name == "backup" {
                node.compress_direct_subdirs(&base);
            } else if node.name == "skip_me" {
                node.set_selected_recursive(false);
            }
        }

        let mut completed = HashSet::new();
        completed.insert("backup/sub1".to_string());

        let session = SavedSession::capture_from_tree(
            &base.to_string_lossy(),
            "E:\\dst",
            &nodes,
            &completed,
            true,
            Vec::new(),
        );
        assert_eq!(session.completed_paths, vec!["backup/sub1".to_string()]);

        let mut fresh = scan_source_root(&base).unwrap();
        session.apply_to_tree(&base, &mut fresh);

        let backup = fresh.iter().find(|n| n.name == "backup").unwrap();
        assert!(backup.expanded);
        assert!(!backup.compress);
        assert_eq!(backup.children.len(), 2);
        assert!(backup.children.iter().all(|c| c.compress && !c.expanded));

        let skip_me = fresh.iter().find(|n| n.name == "skip_me").unwrap();
        assert!(!skip_me.selected);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collapsed_ancestors_preserve_deep_overrides() {
        use crate::tree::build_copy_plan;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("A/B")).unwrap();
        fs::write(root.join("A/B/no"), "skip").unwrap();
        fs::write(root.join("A/B/yes"), "pack").unwrap();
        let mut tree = scan_source_root(root).unwrap();
        tree[0].ensure_children_loaded(root);
        let b = &mut tree[0].children[0];
        b.ensure_children_loaded(root);
        b.children[0].set_selected_recursive(false);
        b.children[1].set_compress_only(true);
        let saved =
            SavedSession::capture_from_tree("src", "dst", &tree, &HashSet::new(), false, vec![]);
        let mut restored = scan_source_root(root).unwrap();
        saved.apply_to_tree(root, &mut restored);
        assert!(!restored[0].expanded && !restored[0].children[0].expanded);
        let tasks = build_copy_plan(&restored, root, "zip");
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dest.ends_with("A/B/yes.zip"));
    }

    #[test]
    fn resume_requires_current_run_and_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a"), "data").unwrap();
        let nodes = scan_source_root(root).unwrap();
        let tasks = crate::tree::build_copy_plan(&nodes, root, "zip");
        let mut saved = SavedSession::capture_from_tree(
            "src",
            "dst",
            &nodes,
            &HashSet::from(["a".into()]),
            true,
            tasks,
        );
        assert!(saved.verified_completed().is_empty());
        let original = AppConfig {
            verify_copies: true,
            conflict_policy: ConflictPolicy::Overwrite,
            exclude_enabled: true,
            exclude_patterns: "*.tmp".into(),
            ..Default::default()
        };
        saved.run_options = Some(RunOptions::capture(&original));
        let restored: SavedSession =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert!(restored.verified_completed().contains("a"));
        let mut config = AppConfig::default();
        restored.run_options.as_ref().unwrap().apply(&mut config);
        assert_eq!(config.conflict_policy, ConflictPolicy::Overwrite);
        assert!(config.verify_copies);
        assert_eq!(config.active_exclude_patterns(), vec!["*.tmp"]);
        fs::remove_file(root.join("a")).unwrap();
        assert!(restored.verified_completed().is_empty());
    }

    #[test]
    fn failed_restore_preserves_choices_on_retry_and_resave() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let a = root.join("A");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("skip"), "no").unwrap();
        fs::write(a.join("pack"), "yes").unwrap();
        let saved = SavedSession {
            selection: SelectionState {
                unselected_paths: vec!["A/skip".into()],
                compressed_paths: vec!["A/pack".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut nodes = scan_source_root(root).unwrap();
        fs::rename(&a, root.join("moved")).unwrap();
        saved.apply_to_tree(root, &mut nodes);
        assert!(nodes[0].scan_error().is_some());
        let again =
            SavedSession::capture_from_tree("src", "dst", &nodes, &HashSet::new(), false, vec![]);
        assert_eq!(
            again.selection.unselected_paths,
            saved.selection.unselected_paths
        );
        assert_eq!(
            again.selection.compressed_paths,
            saved.selection.compressed_paths
        );
        fs::rename(root.join("moved"), &a).unwrap();
        let mut rescanned = scan_source_root(root).unwrap();
        again.apply_to_tree(root, &mut rescanned);
        let after_rescan = crate::tree::build_copy_plan(&rescanned, root, "zip");
        assert_eq!(after_rescan.len(), 1);
        assert!(after_rescan[0].dest.ends_with("A/pack.zip"));
        nodes[0].ensure_children_loaded(root);
        let tasks = crate::tree::build_copy_plan(&nodes, root, "zip");
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dest.ends_with("A/pack.zip"));
    }

    #[test]
    fn legacy_selection_json_uses_same_keys() {
        let old = r#"{"source_path":"data","unselected_paths":["A/tmp"],"compressed_paths":["B"]}"#;
        let saved: SavedSession = serde_json::from_str(old).unwrap();
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["unselected_paths"][0], "A/tmp");
        assert_eq!(json["compressed_paths"][0], "B");
        assert!(json.get("selection").is_none());
    }
}
