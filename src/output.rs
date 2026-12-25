use crate::failure::TaskError;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use tempfile::{Builder, TempPath};

#[cfg(test)]
thread_local! {
    pub static NEXT_SYNC_ERROR: std::cell::Cell<Option<std::io::ErrorKind>> = const { std::cell::Cell::new(None) };
}

// A successful buffered write can still fail on writeback. Check before
// committing the staging file, while the previous output is still intact.
pub fn sync_data(file: &File) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(kind) = NEXT_SYNC_ERROR.take() {
        return Err(kind.into());
    }
    file.sync_data()
}

pub fn create(dest: &Path) -> Result<(File, TempPath), TaskError> {
    let mut builder = Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    staged(&mut builder, dest)
}

fn staged(builder: &mut Builder<'_, '_>, dest: &Path) -> Result<(File, TempPath), TaskError> {
    builder
        .prefix(".packcopy-")
        .suffix(".tmp")
        .tempfile_in(dest.parent().unwrap_or(Path::new(".")))
        .map(|f| f.into_parts())
        .map_err(|e| TaskError::io(dest, e))
}

// A failed commit must leave the previous destination intact. TempPath cleans
// up only the unique staging file owned by this operation.
pub fn commit(tmp: TempPath, dest: &Path, overwrite: bool) -> Result<(), TaskError> {
    let result = if overwrite {
        tmp.persist(dest)
    } else {
        tmp.persist_noclobber(dest)
    };
    #[cfg(windows)]
    if let Err(err) = result {
        if overwrite && err.error.kind() == std::io::ErrorKind::PermissionDenied {
            return replace_readonly(err.path, dest).map_err(|e| TaskError::io(dest, e));
        }
        return Err(TaskError::io(dest, err.error));
    }
    result.map_err(|e| TaskError::io(dest, e.error))
}

// Windows won't replace a read-only destination. Only retry for a regular
// file on an explicit overwrite, and restore the original attributes on failure.
#[cfg(windows)]
fn replace_readonly(tmp: TempPath, dest: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    let meta = dest.symlink_metadata()?;
    let permissions = meta.permissions();
    if !meta.is_file()
        || meta.file_attributes() & 0x400 != 0
        || !permissions.readonly()
        || crate::validation::shared_file(dest)?
    {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut writable = permissions.clone();
    #[allow(clippy::permissions_set_readonly_false)]
    // Windows-only attribute, never Unix mode bits.
    writable.set_readonly(false);
    std::fs::set_permissions(dest, writable)?;
    if let Err(err) = tmp.persist(dest) {
        std::fs::set_permissions(dest, permissions)?;
        return Err(err.error);
    }
    Ok(())
}

pub fn save_json(dest: &Path, json: &str) -> Result<(), String> {
    let (mut file, tmp) = staged(&mut Builder::new(), dest).map_err(|e| e.message)?;
    file.write_all(json.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| TaskError::io(dest, e).message)?;
    drop(file);
    commit(tmp, dest, true).map_err(|e| e.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn no_clobber_checks_at_commit_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("data");
        let (file, tmp) = create(&dest).unwrap();
        drop(file);
        fs::write(&dest, "old").unwrap();
        assert!(commit(tmp, &dest, false).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn locked_staging_file_cannot_destroy_previous_output() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("data");
        fs::write(&dest, "old").unwrap();
        let (file, tmp) = create(&dest).unwrap();
        drop(file);
        let _lock = File::options().read(true).share_mode(1).open(&tmp).unwrap();
        assert!(commit(tmp, &dest, true).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "old");
    }

    #[cfg(windows)]
    #[test]
    fn readonly_overwrite_and_failed_commit_restore_attributes() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("data");
        fs::write(&dest, "old").unwrap();
        let mut permissions = fs::metadata(&dest).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&dest, permissions).unwrap();
        let (file, tmp) = create(&dest).unwrap();
        drop(file);
        let lock = File::options().read(true).share_mode(1).open(&tmp).unwrap();
        assert!(commit(tmp, &dest, true).is_err());
        drop(lock);
        assert!(fs::metadata(&dest).unwrap().permissions().readonly());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "old");
        let (mut file, tmp) = create(&dest).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        commit(tmp, &dest, true).unwrap();
        assert_eq!(fs::read_to_string(dest).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn output_respects_umask_but_json_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("output");
        let reference = dir.path().join("reference");
        fs::write(&reference, "data").unwrap();
        let (file, tmp) = create(&dest).unwrap();
        drop(file);
        commit(tmp, &dest, false).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&reference), mode(&dest));
        save_json(&dest, "{}").unwrap();
        assert_eq!(mode(&dest) & 0o077, 0);
    }
}
