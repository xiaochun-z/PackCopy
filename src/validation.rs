use crate::engine::CopyTask;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

fn key(path: &Path) -> PathBuf {
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_owned()
    }
}

// Resolve existing links/junctions, including when the last components
// haven't been created yet. Don't silently ignore access errors.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    // Most outputs already exist or have an existing parent.
    match path.canonicalize() {
        Ok(real) => return Ok(key(&real)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(real) = parent.canonicalize() {
            if let Err(err) = path.symlink_metadata() {
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(key(&real.join(name)));
                }
                return Err(err);
            }
        }
    }
    let absolute = std::path::absolute(path)?;
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => continue,
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir | Component::Normal(_) => {
                resolved.push(part);
                match resolved.canonicalize() {
                    Ok(real) => resolved = real,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        match resolved.symlink_metadata() {
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                            Err(e) => return Err(e),
                            Ok(_) => return Err(err),
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Component::Prefix(_) => resolved.push(part),
        }
    }
    Ok(key(&resolved))
}

pub fn nested(source: &Path, dest: &Path, tasks: &[CopyTask]) -> io::Result<bool> {
    let source = resolve(source)?;
    let target = resolve(dest)?;
    if target.starts_with(&source) {
        return Ok(true);
    }
    // Copying to a parent can still write back into the source, e.g.
    // source = data/A, item = A, destination = data.
    if source.starts_with(&target) {
        for task in tasks {
            if let Ok(relative) = task.dest.strip_prefix(dest) {
                let output = target.join(key(relative));
                if output.starts_with(&source) || source.starts_with(output) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

// A file output also conflicts with a directory implicit in another output.
pub fn collision<'a>(tasks: &'a [CopyTask], excludes: &[String]) -> Option<&'a Path> {
    let mut active = tasks.iter().filter(|task| !task.excluded(excludes));
    let mut outputs = HashSet::new();
    for task in active.clone() {
        if !outputs.insert(key(&task.dest)) {
            return Some(&task.dest);
        }
    }
    active.find_map(|task| {
        task.dest
            .ancestors()
            .skip(1)
            .find(|parent| outputs.contains(&key(parent)))
    })
}

// Pin resolved outputs for this run. The map includes successful tasks on
// resume so a pending task cannot alias an already published output.
pub struct OutputGuard {
    paths: HashMap<PathBuf, PathBuf>,
    source: Anchor,
    destination: Anchor,
}

// A mount can disappear while the same absolute name still resolves on the
// underlying filesystem. Pin the nearest existing directory without holding
// a handle open that would prevent a removable drive from being ejected.
struct Anchor {
    path: PathBuf,
    id: (u64, u64),
}

impl Anchor {
    fn capture(path: &Path, allow_missing: bool) -> Result<Self, String> {
        let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
        for dir in absolute.ancestors() {
            match directory_id(dir) {
                Ok(id) => {
                    return Ok(Self {
                        path: dir.to_owned(),
                        id,
                    })
                }
                Err(e) if allow_missing && e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
        }
        Err(format!("Unavailable destination: {}", path.display()))
    }

    fn check(&self) -> Result<(), String> {
        match directory_id(&self.path) {
            Ok(id) if id == self.id => Ok(()),
            Ok(_) => Err(format!("Directory changed: {}", self.path.display())),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }
}

#[cfg(unix)]
fn directory_id(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.metadata()?;
    if !meta.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn directory_id(path: &Path) -> io::Result<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    let info = file_info(path)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok((
        info.dwVolumeSerialNumber as u64,
        (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64,
    ))
}

fn real(path: &Path) -> Result<PathBuf, String> {
    resolve(path).map_err(|e| format!("{}: {e}", path.display()))
}

impl OutputGuard {
    pub fn prepare(
        source: &Path,
        dest: &Path,
        tasks: &[CopyTask],
        excludes: &[String],
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let source_anchor = Anchor::capture(source, false)?;
        let destination = Anchor::capture(dest, true)?;
        let source = real(source)?;
        let root = real(dest)?;
        let mut paths = HashMap::new();
        let mut outputs = HashMap::new();
        // Reuse parents only in preflight. Writes always re-resolve the live path.
        let mut parents = HashMap::new();
        for task in tasks.iter().filter(|t| !t.excluded(excludes)) {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let path = match (
                task.dest.parent(),
                task.dest.file_name(),
                task.dest.symlink_metadata(),
            ) {
                (_, _, Ok(meta)) if is_link(&meta) => {
                    return Err(format!(
                        "目标路径是链接 / Destination is a link: {}",
                        task.dest.display()
                    ));
                }
                (Some(parent), Some(name), Err(e)) if e.kind() == io::ErrorKind::NotFound => {
                    let resolved = match parents.entry(parent) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => e.insert(real(parent)?),
                    };
                    resolved.join(key(Path::new(name)))
                }
                _ => real(&task.dest)?,
            };
            if !path.starts_with(&root)
                || path == root
                || path.starts_with(&source)
                || source.starts_with(&path)
            {
                return Err(format!(
                    "Unsafe output: {} → {}",
                    task.dest.display(),
                    path.display()
                ));
            }
            if let Some(previous) = outputs.insert(path.clone(), &task.dest) {
                return Err(format!(
                    "Conflicting outputs: {} / {}",
                    previous.display(),
                    task.dest.display()
                ));
            }
            paths.insert(task.dest.clone(), path);
        }
        for (path, original) in &outputs {
            for parent in path.ancestors().skip(1) {
                if let Some(other) = outputs.get(parent) {
                    return Err(format!(
                        "Conflicting outputs: {} / {}",
                        original.display(),
                        other.display()
                    ));
                }
            }
        }
        let guard = Self {
            paths,
            source: source_anchor,
            destination,
        };
        guard.check_roots()?;
        Ok(guard)
    }

    pub fn check_roots(&self) -> Result<(), String> {
        self.source.check()?;
        self.destination.check()
    }

    pub fn check_path(&self, task: &CopyTask) -> Result<(), String> {
        self.check_roots()?;
        if self.paths.get(&task.dest) != Some(&real(&task.dest)?) {
            return Err(format!("Output path changed: {}", task.dest.display()));
        }
        Ok(())
    }

    // Directory descendants must remain under their original physical root.
    // Do not enumerate the destination or reject unrelated links.
    pub fn check_child(&self, task: &CopyTask, relative: &Path) -> Result<(), String> {
        self.check_roots()?;
        let base = self.paths.get(&task.dest).ok_or("Unplanned destination")?;
        let path = task.dest.join(relative);
        if real(&path)? != base.join(key(relative)) {
            return Err(format!("Unsafe destination link: {}", path.display()));
        }
        Ok(())
    }
}

pub fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // IO_REPARSE_TAG_MOUNT_POINT and symlinks redirect names. Cloud
        // placeholders may also have the reparse bit, so treat them conservatively.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

#[cfg(windows)]
pub fn shared_file(path: &Path) -> io::Result<bool> {
    Ok(file_info(path)?.nNumberOfLinks > 1)
}

#[cfg(windows)]
fn file_info(
    path: &Path,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_READ_ATTRIBUTES,
    };
    let file = std::fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file owns the handle throughout the call, and Windows
    // initializes the output structure on success.
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.assume_init())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn nested(source: &Path, dest: &Path) -> io::Result<bool> {
        super::nested(source, dest, &[])
    }
    use crate::tree::{build_copy_plan, scan_source_root};

    #[test]
    fn archive_conflicts_with_file_or_implicit_directory() {
        for ext in ["zip", "7z"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join("A")).unwrap();
            let archive = root.join(format!("A.{ext}"));
            std::fs::write(&archive, "existing").unwrap();
            let mut nodes = scan_source_root(root).unwrap();
            nodes[0].set_compress_only(true);
            let mut tasks = build_copy_plan(&nodes, root, ext);
            assert_eq!(collision(&tasks, &[]), Some(archive.as_path()));
            assert!(collision(&tasks, &[format!("A.{ext}")]).is_none());
            tasks[1].dest.push("child");
            assert_eq!(collision(&tasks, &[]), Some(archive.as_path()));
            tasks[1].dest = root.join("unrelated");
            assert_eq!(collision(&tasks, &[]), None);
        }
    }

    #[test]
    fn resolves_parent_components_and_missing_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("data");
        std::fs::create_dir(&src).unwrap();
        assert!(nested(&src, &dir.path().join("other/../data/new/sub")).unwrap());
        assert!(!nested(&src, &dir.path().join("data2")).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn resolves_link_to_source() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("alias")).unwrap();
        assert!(nested(&dir.path().join("src"), &dir.path().join("alias/new")).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn drive_root_contains_existing_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().ancestors().last().unwrap();
        assert!(nested(root, dir.path()).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn resolves_junction_before_missing_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let status = std::process::Command::new("cmd.exe")
            .current_dir(dir.path())
            .args(["/d", "/c", "mklink", "/J", "alias", "src"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        assert!(nested(&src, &dir.path().join("alias/new")).unwrap());
    }

    #[test]
    fn parent_destination_must_not_write_back_into_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("A");
        std::fs::create_dir_all(src.join("A")).unwrap();
        let tree = scan_source_root(&src).unwrap();
        let tasks = build_copy_plan(&tree, dir.path(), "zip");
        assert!(super::nested(&src, dir.path(), &tasks).unwrap());
    }

    fn link(root: &Path, name: &str, target: &str) {
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd.exe")
                .current_dir(root)
                .args([
                    "/d",
                    "/c",
                    "mklink",
                    "/J",
                    &name.replace('/', r"\"),
                    &target.replace('/', r"\"),
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join(target), root.join(name)).unwrap();
    }

    fn assert_no_write(src: &Path, dst: &Path, tasks: &[CopyTask]) {
        use crate::config::{AppConfig, ConflictPolicy};
        use crate::engine::{execute_tasks, EngineEvent};
        let (tx, rx) = std::sync::mpsc::channel();
        let config = AppConfig {
            conflict_policy: ConflictPolicy::Overwrite,
            ..Default::default()
        };
        execute_tasks(
            tasks,
            (src, dst, tasks),
            config,
            std::sync::Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx.iter().any(|e| matches!(
            e,
            EngineEvent::AllFinished {
                failed: 1,
                succeeded: 0,
                ..
            }
        )));
    }

    #[test]
    fn physical_outputs_cannot_alias_or_write_into_source() {
        let temp = tempfile::tempdir().unwrap();
        let r = temp.path();
        let src = r.join("src");
        let dst = r.join("out");
        let cancel = AtomicBool::new(false);
        for name in ["a", "b"] {
            std::fs::create_dir_all(src.join(name)).unwrap();
            std::fs::write(src.join(name).join("item"), name).unwrap();
        }
        std::fs::create_dir_all(dst.join("a")).unwrap();
        let mut tree = scan_source_root(&src).unwrap();
        for node in &mut tree {
            node.ensure_children_loaded(&src);
        }
        let tasks = build_copy_plan(&tree, &dst, "zip");
        let guard = OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).unwrap();
        link(r, "out/b", "out/a");
        assert!(guard.check_path(&tasks[1]).is_err());
        assert!(OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).is_err());
        assert_no_write(&src, &dst, &tasks);
        assert!(!dst.join("a/item").exists());
        let second = r.join("second");
        std::fs::create_dir(&second).unwrap();
        link(r, "second/a", "src/b");
        let tasks = build_copy_plan(&tree, &second, "zip");
        assert!(OutputGuard::prepare(&src, &second, &tasks, &[], &cancel).is_err());
        assert_no_write(&src, &second, &tasks);
        assert_eq!(std::fs::read_to_string(src.join("b/item")).unwrap(), "b");
        assert!(!second.join("b/item").exists());
    }

    #[test]
    fn only_relevant_destination_links_block_copy() {
        let temp = tempfile::tempdir().unwrap();
        let r = temp.path();
        let src = r.join("src");
        let dst = r.join("out");
        std::fs::create_dir_all(src.join("a")).unwrap();
        std::fs::create_dir_all(dst.join("a/deep")).unwrap();
        link(r, "out/a/deep/alias", "src");
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
        let cancel = AtomicBool::new(false);
        let guard = OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).unwrap();
        assert!(guard
            .check_child(&tasks[0], Path::new("deep/alias"))
            .is_err());
        std::fs::write(src.join("a/ordinary"), "new").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        crate::engine::execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            Default::default(),
            std::sync::Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx
            .iter()
            .any(|e| matches!(e, crate::engine::EngineEvent::AllFinished { failed: 0, .. })));
        assert_eq!(
            std::fs::read_to_string(dst.join("a/ordinary")).unwrap(),
            "new"
        );
        std::fs::create_dir_all(src.join("a/deep/alias")).unwrap();
        std::fs::write(src.join("a/deep/alias/unsafe"), "unsafe").unwrap();
        assert_no_write(&src, &dst, &tasks);
        assert!(!src.join("unsafe").exists());
    }

    #[test]
    fn overwrite_replaces_only_the_destination_hardlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dst = root.join("dst");
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(root.join("source"), "original").unwrap();
        std::fs::hard_link(root.join("source"), dst.join("item")).unwrap();
        let src = root.join("src");
        std::fs::create_dir_all(src.join("dst")).unwrap();
        std::fs::write(src.join("dst/item"), "new").unwrap();
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), root, "zip");
        let (tx, rx) = std::sync::mpsc::channel();
        let config = crate::config::AppConfig {
            conflict_policy: crate::config::ConflictPolicy::Overwrite,
            ..Default::default()
        };
        crate::engine::execute_tasks(
            &tasks,
            (&src, root, &tasks),
            config,
            std::sync::Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx
            .iter()
            .any(|e| matches!(e, crate::engine::EngineEvent::AllFinished { failed: 0, .. })));
        assert_eq!(std::fs::read_to_string(dst.join("item")).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(root.join("source")).unwrap(),
            "original"
        );
    }

    #[test]
    fn resume_does_not_certify_a_replaced_directory_link() {
        use crate::session::{RunOptions, SavedSession};
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::create_dir(root.join("other")).unwrap();
        let mut nodes = scan_source_root(&src).unwrap();
        nodes[0].ensure_children_loaded(&src);
        let saved = SavedSession {
            saved_tasks: std::sync::Arc::new(build_copy_plan(&nodes, root, "zip")),
            completed_paths: vec!["empty".into()],
            run_options: Some(RunOptions::capture(&Default::default())),
            ..Default::default()
        };
        link(root, "empty", "other");
        assert!(saved.verified_completed().is_empty());
        assert!(
            OutputGuard::prepare(&src, root, &saved.saved_tasks, &[], &AtomicBool::new(false))
                .is_err()
        );
    }

    #[test]
    fn junction_is_reported_and_never_followed() {
        use crate::engine::{execute_tasks, EngineEvent};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        let dst = root.join("out");
        std::fs::create_dir_all(src.join("data")).unwrap();
        std::fs::create_dir(root.join("external")).unwrap();
        std::fs::write(root.join("external/file"), "private").unwrap();
        std::fs::write(src.join("data/ordinary"), "copy me").unwrap();
        link(root, "src/data/link", "external");
        let mut nodes = scan_source_root(&src).unwrap();
        for expanded in [false, true] {
            if expanded {
                nodes[0].ensure_children_loaded(&src);
            }
            let tasks = build_copy_plan(&nodes, &dst, "zip");
            let (tx, rx) = std::sync::mpsc::channel();
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                Default::default(),
                std::sync::Arc::new(AtomicBool::new(false)),
                tx,
                || {},
            );
            let events = rx.iter().collect::<Vec<_>>();
            assert!(events.iter().any(
                |e| matches!(e,EngineEvent::LinkSkipped(path) if path.ends_with("data/link"))
            ));
            assert!(events
                .iter()
                .any(|e| matches!(e, EngineEvent::AllFinished { failed: 0, .. })));
            assert!(dst.join("data/ordinary").exists());
            assert!(!dst.join("data/link").exists());
        }
    }
}
