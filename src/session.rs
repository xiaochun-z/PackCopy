use crate::engine::CopyTask;
use crate::tree::{normalize_rel_path, FileNode};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSession {
    pub source_path: String,
    pub dest_path: String,
    pub expanded_paths: Vec<String>,
    pub unselected_paths: Vec<String>,
    pub compressed_paths: Vec<String>,
    pub completed_paths: Vec<String>,
    pub in_progress: bool,
    pub saved_tasks: Vec<CopyTask>,
}

pub fn session_file_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "packcopy", "packcopy")
        .map(|dirs| dirs.config_dir().join("last_session.json"))
}

impl SavedSession {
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
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| format!("写入会话临时文件失败: {e}"))?;
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path).map_err(|e| format!("保存会话文件失败: {e}"))?;
        Ok(())
    }

    pub fn capture_from_tree(
        source_path: &str,
        dest_path: &str,
        nodes: &[FileNode],
        completed_paths: &HashSet<String>,
        in_progress: bool,
        saved_tasks: Vec<CopyTask>,
    ) -> Self {
        let mut completed: Vec<String> = completed_paths.iter().cloned().collect();
        completed.sort();
        let mut session = Self {
            source_path: source_path.to_string(),
            dest_path: dest_path.to_string(),
            expanded_paths: Vec::new(),
            unselected_paths: Vec::new(),
            compressed_paths: Vec::new(),
            completed_paths: completed,
            in_progress,
            saved_tasks,
        };
        collect_tree_state(nodes, &mut session);
        session
    }

    /// Re-applies saved expand/select/compress choices onto a freshly scanned shallow tree.
    pub fn apply_to_tree(&self, source_root: &Path, nodes: &mut [FileNode]) {
        let expanded: HashSet<&str> = self.expanded_paths.iter().map(|s| s.as_str()).collect();
        let unselected: HashSet<&str> = self.unselected_paths.iter().map(|s| s.as_str()).collect();
        let compressed: HashSet<&str> = self.compressed_paths.iter().map(|s| s.as_str()).collect();
        apply_recursive(source_root, nodes, &expanded, &unselected, &compressed);
    }
}

fn collect_tree_state(nodes: &[FileNode], session: &mut SavedSession) {
    for node in nodes {
        let key = normalize_rel_path(&node.rel_path);
        if !node.selected {
            session.unselected_paths.push(key.clone());
        } else if node.compress {
            session.compressed_paths.push(key.clone());
        }
        if node.is_dir && node.expanded {
            session.expanded_paths.push(key);
        }
        if node.children_loaded && !node.children.is_empty() {
            collect_tree_state(&node.children, session);
        }
    }
}

fn apply_recursive(
    source_root: &Path,
    nodes: &mut [FileNode],
    expanded: &HashSet<&str>,
    unselected: &HashSet<&str>,
    compressed: &HashSet<&str>,
) {
    for node in nodes {
        let key = normalize_rel_path(&node.rel_path);
        if unselected.contains(key.as_str()) {
            node.selected = false;
            node.compress = false;
        } else if compressed.contains(key.as_str()) {
            node.selected = true;
            node.compress = true;
        }
        if node.is_dir && expanded.contains(key.as_str()) {
            node.ensure_children_loaded(source_root);
            node.expanded = true;
            apply_recursive(source_root, &mut node.children, expanded, unselected, compressed);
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
}
