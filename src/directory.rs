//! Stream a tree without a recursive pre-scan. Only a completed file ever
//! acquires its final name, even when the process is killed during a copy.
use crate::config::{matches_exclude_pattern, AppConfig, ConflictPolicy};
use crate::engine::{CopyTask, EngineEvent};
use crate::failure::TaskError;
use crate::tree::normalize_rel_path;
use crate::validation::{is_link, OutputGuard};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};
use std::time::{Duration, Instant};

pub struct DirectoryCopy<'a> {
    pub task: &'a CopyTask,
    pub config: &'a AppConfig,
    pub excludes: &'a [String],
    pub guard: &'a OutputGuard,
    pub cancel: &'a AtomicBool,
    pub tx: &'a Sender<EngineEvent>,
    pub repaint: &'a dyn Fn(),
}

impl DirectoryCopy<'_> {
    pub fn run(&self) -> Result<String, TaskError> {
        let mut progress = Progress::default();
        self.walk(Path::new(""), &mut progress)?;
        let lang = self.config.effective_lang();
        let mut summary = match lang {
            crate::i18n::Lang::Zh => format!(
                "{}：拷贝 {}，已存在 {}",
                self.task.rel_display, progress.copied, progress.existing
            ),
            crate::i18n::Lang::En => format!(
                "{}: {} copied, {} existing",
                self.task.rel_display, progress.copied, progress.existing
            ),
        };
        if self.config.verify_copies {
            summary.push_str(&match lang {
                crate::i18n::Lang::Zh => format!("，BLAKE3 校验通过 {}", progress.copied),
                crate::i18n::Lang::En => format!(", {} verified with BLAKE3", progress.copied),
            });
        }
        Ok(summary)
    }

    fn walk(&self, relative: &Path, progress: &mut Progress) -> Result<(), TaskError> {
        let src = self.task.source.join(relative);
        let dest = self.task.dest.join(relative);
        self.guard.check_child(self.task, relative)?;
        let entries = fs::read_dir(&src).map_err(|e| TaskError::io(&src, e))?;
        fs::create_dir_all(&dest).map_err(|e| TaskError::io(&dest, e))?;
        for entry in entries {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let entry = entry.map_err(|e| TaskError::io(&src, e))?;
            let name = entry.file_name();
            if matches_exclude_pattern(&name.to_string_lossy(), self.excludes) {
                continue;
            }
            let rel = relative.join(&name);
            let source = entry.path();
            let target = dest.join(&name);
            let meta = entry.metadata().map_err(|e| TaskError::io(&source, e))?;
            if is_link(&meta) {
                let _ = self.tx.send(EngineEvent::LinkSkipped(source));
                continue;
            }
            let existing = match target.symlink_metadata() {
                Ok(m)
                    if is_link(&m)
                        || m.is_dir() != meta.is_dir()
                        || (!m.is_file() && !m.is_dir()) =>
                {
                    return Err(format!(
                        "Unsafe destination or type mismatch: {}",
                        target.display()
                    )
                    .into())
                }
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(TaskError::io(&target, e)),
            };
            if meta.is_dir() {
                self.walk(&rel, progress)?;
                continue;
            }
            if !meta.is_file() {
                return Err(format!("Unsupported file: {}", source.display()).into());
            }
            let overwrite = self.config.conflict_policy == ConflictPolicy::Overwrite;
            if existing && !overwrite {
                if self.task.verify_legacy
                    && !same_contents(&source, &target, self.cancel)
                        .map_err(|e| TaskError::io(&target, e))?
                {
                    return Err(format!("旧版续传文件内容不同，已保留目标，请核对 / Legacy resume mismatch (destination preserved): {}",target.display()).into());
                }
                progress.existing += 1;
                continue;
            }
            // No link in the current directory may redirect staging or commit.
            self.guard.check_child(self.task, relative)?;
            let (file, tmp) = crate::output::create(&target)?;
            let verify = self.config.verify_copies;
            let mut emit = |fraction: f32, checking: bool| {
                if progress
                    .last
                    .is_none_or(|last| last.elapsed() >= Duration::from_millis(80))
                {
                    progress.last = Some(Instant::now());
                    let label = if checking { "BLAKE3 " } else { "" };
                    let overall = if checking {
                        (1.0 + 2.0 * fraction) / 3.0
                    } else if verify {
                        fraction / 3.0
                    } else {
                        fraction
                    };
                    let _ = self.tx.send(EngineEvent::TaskProgress {
                        item_fraction: overall.clamp(0., 1.),
                        detail: format!("{}  {label}{:.0}%", rel.display(), fraction * 100.),
                        active_sub_rel: Some(format!(
                            "{}/{}",
                            self.task.source_rel,
                            normalize_rel_path(&rel)
                        )),
                    });
                    (self.repaint)();
                }
            };
            stage(&source, file, &tmp, &mut |copied, total| {
                if copied > 0 {
                    emit(copied as f32 / total.max(1) as f32, false);
                }
                !self.cancel.load(Ordering::Relaxed)
            })
            .map_err(|e| TaskError::io(&target, e))?;
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let staged = tmp
                .symlink_metadata()
                .map_err(|e| TaskError::io(&target, e))?;
            if !staged.is_file() || is_link(&staged) || meta.len() != staged.len() {
                return Err(format!("Source size changed: {}", source.display()).into());
            }
            // CopyFileExW closes its own handles and preserves read-only attributes.
            // Never clear those attributes just to reopen a file for flushing.
            #[cfg(windows)]
            if !staged.permissions().readonly() {
                File::options()
                    .write(true)
                    .open(&tmp)
                    .and_then(|file| crate::output::sync_data(&file))
                    .map_err(|e| TaskError::io(&target, e))?;
            }
            if verify {
                crate::engine::verify_copy(&source, &tmp, meta.len(), self.cancel, |fraction| {
                    emit(fraction, true);
                })?;
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".into());
                }
            }
            self.guard.check_child(self.task, relative)?;
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            crate::output::commit(tmp, &target, overwrite)?;
            progress.copied += 1;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Progress {
    last: Option<Instant>,
    copied: usize,
    existing: usize,
}

// An old session did not record which existing files were there before the
// operation. Refuse to overwrite them or silently certify a partial copy.
fn same_contents(src: &Path, dst: &Path, cancel: &AtomicBool) -> io::Result<bool> {
    let mut a = File::open(src)?;
    let mut b = File::open(dst)?;
    let size = a.metadata()?.len();
    if size != b.metadata()?.len() {
        return Ok(false);
    }
    let mut left = vec![0; size.clamp(1, 256 * 1024) as usize];
    let mut right = vec![0; left.len()];
    let mut remaining = size;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(remaining == 0 && b.read(&mut right)? == 0);
        }
        if n as u64 > remaining {
            return Ok(false);
        }
        remaining -= n as u64;
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

#[cfg(windows)]
fn stage(
    src: &Path,
    file: File,
    tmp: &Path,
    report: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        CopyFileExW, PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };
    unsafe extern "system" fn progress(
        total: i64,
        done: i64,
        _: i64,
        _: i64,
        _: u32,
        _: u32,
        _: HANDLE,
        _: HANDLE,
        data: *const c_void,
    ) -> u32 {
        // CopyFileExW invokes callbacks synchronously while report is borrowed.
        let notify = unsafe { &mut *data.cast_mut().cast::<&mut dyn FnMut(u64, u64) -> bool>() };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            notify(done as u64, total as u64)
        }))
        .unwrap_or(false)
        {
            PROGRESS_CONTINUE
        } else {
            PROGRESS_CANCEL
        }
    }
    drop(file);
    let wide = |p: &Path| -> io::Result<Vec<u16>> {
        Ok(p.canonicalize()?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect())
    };
    let from = wide(src)?;
    let to = wide(tmp)?;
    let mut callback = report;
    // Both nul-terminated names and the callback context outlive the call.
    let ok = unsafe {
        CopyFileExW(
            from.as_ptr(),
            to.as_ptr(),
            Some(progress),
            std::ptr::addr_of_mut!(callback).cast(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn stage(
    src: &Path,
    mut file: File,
    _: &Path,
    report: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut source = File::open(src)?;
    let meta = source.metadata()?;
    file.set_permissions(fs::Permissions::from_mode(
        meta.permissions().mode() & 0o777,
    ))?;
    let mut buffer = vec![0; meta.len().clamp(1, 1024 * 1024) as usize];
    let mut done = 0;
    loop {
        let n = source.read(&mut buffer)?;
        if n as u64 > meta.len() - done || (n == 0 && done != meta.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Source size changed",
            ));
        }
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n])?;
        done += n as u64;
        if !report(done, meta.len()) {
            return Err(io::ErrorKind::Interrupted.into());
        }
    }
    file.flush()?;
    file.set_modified(meta.modified()?)?;
    crate::output::sync_data(&file)
}
