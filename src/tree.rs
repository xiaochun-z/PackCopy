use crate::engine::{CopyTask, TaskKind};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct FileNode {
    pub name: String,
    pub path: PathBuf,
    pub rel_path: PathBuf,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub selected: bool,
    pub compress: bool,
    pub expanded: bool,
    pub children_loaded: bool,
    pub children: Vec<FileNode>,
}

#[derive(Debug, Clone, Default)]
pub struct SelectionSummary {
    pub copy_items: usize,
    pub compress_items: usize,
}

impl FileNode {
    pub fn set_selected_recursive(&mut self, value: bool) {
        self.selected = value;
        if !value {
            self.compress = false;
        }
        for child in &mut self.children {
            child.set_selected_recursive(value);
        }
    }

    pub fn set_compress_only(&mut self, value: bool) {
        self.compress = value;
        if value {
            self.selected = true;
            // A compressed folder becomes a single .7z on the right, so collapse it
            self.expanded = false;
        }
    }

    /// Lazily load direct children of this directory (1 level only).
    pub fn ensure_children_loaded(&mut self, root: &Path) {
        if !self.is_dir || self.children_loaded {
            return;
        }
        self.children = scan_dir_one_level(root, &self.path, self.selected);
        self.children_loaded = true;
    }

    /// Returns true if children are loaded, there is at least one direct subdir,
    /// and every direct subdir is marked for 7z compression.
    pub fn all_direct_subdirs_compressed(&self) -> bool {
        if !self.is_dir || !self.children_loaded {
            return false;
        }
        let mut has_subdir = false;
        for child in &self.children {
            if child.is_dir {
                has_subdir = true;
                if !child.compress {
                    return false;
                }
            }
        }
        has_subdir
    }

    /// Toggle: if all direct subdirs are already compressed, clear them;
    /// otherwise load, expand, and mark every direct subdir for 7z compression.
    pub fn toggle_compress_direct_subdirs(&mut self, root: &Path) {
        if self.all_direct_subdirs_compressed() {
            for child in &mut self.children {
                if child.is_dir {
                    child.compress = false;
                }
            }
        } else {
            self.compress_direct_subdirs(root);
        }
    }

    /// One-click: mark every direct subfolder under this directory for individual 7z compression.
    pub fn compress_direct_subdirs(&mut self, root: &Path) {
        if !self.is_dir {
            return;
        }
        self.selected = true;
        self.compress = false;
        self.ensure_children_loaded(root);
        self.expanded = true;
        for child in &mut self.children {
            if child.is_dir {
                child.set_compress_only(true);
            }
        }
    }

    /// Clear compression flags on all loaded descendants.
    pub fn clear_children_compress(&mut self) {
        for child in &mut self.children {
            child.compress = false;
            child.clear_children_compress();
        }
    }
}

/// Scans ONLY the immediate children of `root` (non-recursive, instant even on whole drives).
pub fn scan_source_root(root: &Path) -> Result<Vec<FileNode>, String> {
    if !root.exists() {
        return Err(format!("源目录不存在: {}", root.display()));
    }
    if !root.is_dir() {
        return Err(format!("源路径不是文件夹: {}", root.display()));
    }
    Ok(scan_dir_one_level(root, root, true))
}

fn scan_dir_one_level(root: &Path, dir: &Path, default_selected: bool) -> Vec<FileNode> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut nodes = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let rel_path = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let Ok(meta) = entry.metadata() else {
            continue;
        };

        let is_dir = meta.is_dir();
        nodes.push(FileNode {
            name,
            path,
            rel_path,
            is_dir,
            size: if is_dir { None } else { Some(meta.len()) },
            selected: default_selected,
            compress: false,
            expanded: false,
            children_loaded: false,
            children: Vec::new(),
        });
    }

    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    nodes
}

pub fn count_dest_entries(dest: &Path) -> usize {
    if !dest.exists() || !dest.is_dir() {
        return 0;
    }
    fs::read_dir(dest)
        .map(|rd| rd.flatten().count())
        .unwrap_or(0)
}

/// Builds the high-level plan from the UI tree without touching the filesystem.
/// `archive_ext` should be `"7z"` when 7-Zip is available, or `"zip"` for built-in ZIP fallback.
/// Unloaded folders that are marked for plain copy become `TaskKind::CopyDir`
/// and are copied directly by the OS native tool on the background worker thread.
pub fn build_copy_plan(nodes: &[FileNode], dest_root: &Path, archive_ext: &str) -> Vec<CopyTask> {
    let mut tasks = Vec::new();
    collect_tasks(nodes, dest_root, archive_ext, &mut tasks);
    tasks
}

pub fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn collect_tasks(
    nodes: &[FileNode],
    dest_root: &Path,
    archive_ext: &str,
    tasks: &mut Vec<CopyTask>,
) {
    for node in nodes {
        if !node.selected {
            continue;
        }
        let source_rel = normalize_rel_path(&node.rel_path);
        if node.compress {
            let parent_rel = node.rel_path.parent().unwrap_or_else(|| Path::new(""));
            let archive_name = format!("{}.{}", node.name, archive_ext);
            let dest = dest_root.join(parent_rel).join(&archive_name);
            let rel_display = if parent_rel.as_os_str().is_empty() {
                archive_name
            } else {
                parent_rel.join(&archive_name).to_string_lossy().to_string()
            };
            tasks.push(CopyTask {
                source: node.path.clone(),
                dest,
                rel_display,
                source_rel,
                kind: TaskKind::Compress,
                estimated_bytes: node.size.unwrap_or(0),
            });
        } else if node.is_dir {
            if node.children_loaded {
                if node.children.is_empty() {
                    tasks.push(CopyTask {
                        source: node.path.clone(),
                        dest: dest_root.join(&node.rel_path),
                        rel_display: node.rel_path.to_string_lossy().to_string(),
                        source_rel,
                        kind: TaskKind::CreateDir,
                        estimated_bytes: 0,
                    });
                } else {
                    collect_tasks(&node.children, dest_root, archive_ext, tasks);
                }
            } else {
                // Not expanded in UI: defer directory copy to background worker thread
                tasks.push(CopyTask {
                    source: node.path.clone(),
                    dest: dest_root.join(&node.rel_path),
                    rel_display: node.rel_path.to_string_lossy().to_string(),
                    source_rel,
                    kind: TaskKind::CopyDir,
                    estimated_bytes: 0,
                });
            }
        } else {
            tasks.push(CopyTask {
                source: node.path.clone(),
                dest: dest_root.join(&node.rel_path),
                rel_display: node.rel_path.to_string_lossy().to_string(),
                source_rel,
                kind: TaskKind::CopyFile,
                estimated_bytes: node.size.unwrap_or(0),
            });
        }
    }
}

pub fn summarize_selection(nodes: &[FileNode]) -> SelectionSummary {
    let mut summary = SelectionSummary::default();
    summarize_recursive(nodes, &mut summary);
    summary
}

fn summarize_recursive(nodes: &[FileNode], summary: &mut SelectionSummary) {
    for node in nodes {
        if !node.selected {
            continue;
        }
        if node.compress {
            summary.compress_items += 1;
        } else if node.is_dir && node.children_loaded {
            if node.children.is_empty() {
                summary.copy_items += 1;
            } else {
                summarize_recursive(&node.children, summary);
            }
        } else {
            summary.copy_items += 1;
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;

    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shallow_scan_lazy_expand_and_compress_subdirs() {
        let base = std::env::temp_dir().join(format!("packcopy_tree_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("backup/2025-01")).unwrap();
        fs::create_dir_all(base.join("backup/2025-02")).unwrap();
        fs::write(base.join("backup/2025-01/file.txt"), "abc").unwrap();
        fs::write(base.join("backup/readme.txt"), "hello").unwrap();
        fs::write(base.join("top.txt"), "top").unwrap();

        // Shallow scan only reads top level
        let mut nodes = scan_source_root(&base).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].name, "backup");
        assert!(nodes[0].is_dir);
        assert!(!nodes[0].children_loaded);
        assert!(nodes[0].children.is_empty());

        // One-click compress direct subdirs loads children, expands backup, and marks only subdirs
        nodes[0].compress_direct_subdirs(&base);
        assert!(nodes[0].children_loaded);
        assert!(nodes[0].expanded);
        assert!(!nodes[0].compress);
        assert_eq!(nodes[0].children.len(), 3);
        for child in &nodes[0].children {
            if child.is_dir {
                assert!(child.compress);
                assert!(!child.expanded);
            } else {
                assert!(!child.compress);
            }
        }

        // Toggle again clears compression on all direct subdirs
        assert!(nodes[0].all_direct_subdirs_compressed());
        nodes[0].toggle_compress_direct_subdirs(&base);
        assert!(!nodes[0].all_direct_subdirs_compressed());
        assert!(nodes[0].children.iter().all(|c| !c.compress));

        // Compressing a folder collapses it automatically
        nodes[0].set_compress_only(true);
        assert!(nodes[0].compress);
        assert!(!nodes[0].expanded);

        let _ = fs::remove_dir_all(&base);
    }
}
