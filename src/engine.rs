use crate::config::{matches_exclude_pattern, AppConfig, ConflictPolicy};
use crate::failure::{StopReason, TaskError};
use crate::i18n::Lang;
use crate::power::SleepInhibitor;
use crate::tree::format_bytes;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskKind {
    CopyFile,
    CopyDir,
    Compress,
    CreateDir,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyTask {
    pub source: PathBuf,
    pub dest: PathBuf,
    pub rel_display: String,
    #[serde(default)]
    pub source_rel: String,
    pub kind: TaskKind,
    pub estimated_bytes: u64,
    #[serde(default)]
    pub repair_only: bool,
    #[serde(default)]
    pub verify_legacy: bool,
}

impl CopyTask {
    pub fn excluded(&self, patterns: &[String]) -> bool {
        !patterns.is_empty()
            && self
                .source_rel
                .split('/')
                .any(|seg| !seg.is_empty() && matches_exclude_pattern(seg, patterns))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskResultStatus {
    Succeeded,
    Skipped,
    Failed,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Started {
        total_tasks: usize,
        total_bytes: u64,
    },
    TaskStarted {
        label: String,
        source_rel: String,
        kind: TaskKind,
    },
    TaskProgress {
        item_fraction: f32,
        detail: String,
        active_sub_rel: Option<String>,
    },
    TaskFinished {
        status: TaskResultStatus,
        source_rel: String,
        dest: PathBuf,
    },
    AllFinished {
        succeeded: usize,
        skipped: usize,
        failed: usize,
        cancelled: bool,
        stopped: Option<StopReason>,
    },
    LinkSkipped(PathBuf),
    Log(String),
}

#[cfg(test)]
pub fn execute_tasks<F>(
    tasks: &[CopyTask],
    scope: (&Path, &Path, &[CopyTask]),
    config: AppConfig,
    cancel: Arc<AtomicBool>,
    tx: Sender<EngineEvent>,
    repaint: F,
) where
    F: Fn() + Send + Sync + 'static,
{
    let (source, dest, plan) = scope;
    match crate::validation::OutputGuard::prepare(
        source,
        dest,
        plan,
        &config.active_exclude_patterns(),
        &cancel,
    ) {
        Ok(guard) => execute_prepared(tasks.iter(), guard, config, cancel, tx, repaint),
        Err(e) => {
            let _ = tx.send(EngineEvent::Log(e));
            let _ = tx.send(EngineEvent::AllFinished {
                succeeded: 0,
                skipped: 0,
                failed: 1,
                cancelled: false,
                stopped: None,
            });
        }
    }
}

pub fn execute_prepared<'a, F>(
    tasks: impl ExactSizeIterator<Item = &'a CopyTask> + Clone,
    guard: crate::validation::OutputGuard,
    config: AppConfig,
    cancel: Arc<AtomicBool>,
    tx: Sender<EngineEvent>,
    repaint: F,
) where
    F: Fn() + Send + Sync + 'static,
{
    let _sleep_guard = SleepInhibitor::acquire();
    let repaint = Arc::new(repaint);
    let lang = config.effective_lang();

    let _ = tx.send(EngineEvent::Log(match lang {
        Lang::Zh => "已开启防休眠保护，任务完成后自动恢复系统休眠设置。".to_string(),
        Lang::En => "Sleep inhibition active; normal sleep will resume when done.".to_string(),
    }));

    let total_tasks = tasks.len();
    let total_bytes: u64 = tasks.clone().map(|t| t.estimated_bytes).sum();

    let _ = tx.send(EngineEvent::Started {
        total_tasks,
        total_bytes,
    });
    repaint();

    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut cancelled = false;
    let mut stopped = None;
    let excludes = config.active_exclude_patterns();

    let repair_config = AppConfig {
        conflict_policy: ConflictPolicy::Skip,
        ..config.clone()
    };
    for task in tasks {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = tx.send(EngineEvent::Log("任务已由用户取消。".to_string()));
            break;
        }

        let action_label = match (lang, task.kind) {
            (Lang::Zh, TaskKind::CopyFile) => format!("拷贝文件 {}", task.rel_display),
            (Lang::Zh, TaskKind::CopyDir) => format!("拷贝目录 {}", task.rel_display),
            (Lang::Zh, TaskKind::Compress) => format!("压缩 {}", task.rel_display),
            (Lang::Zh, TaskKind::CreateDir) => format!("创建目录 {}", task.rel_display),
            (Lang::En, TaskKind::CopyFile) => format!("Copy {}", task.rel_display),
            (Lang::En, TaskKind::CopyDir) => format!("Copy Dir {}", task.rel_display),
            (Lang::En, TaskKind::Compress) => format!("Pack {}", task.rel_display),
            (Lang::En, TaskKind::CreateDir) => format!("Create Dir {}", task.rel_display),
        };

        let _ = tx.send(EngineEvent::TaskStarted {
            label: action_label.clone(),
            source_rel: task.source_rel.clone(),
            kind: task.kind,
        });
        repaint();

        if task
            .source
            .symlink_metadata()
            .is_ok_and(|m| crate::validation::is_link(&m))
        {
            skipped += 1;
            let _ = tx.send(EngineEvent::LinkSkipped(task.source.clone()));
            let _ = tx.send(EngineEvent::TaskFinished {
                dest: task.dest.clone(),
                status: TaskResultStatus::Skipped,
                source_rel: task.source_rel.clone(),
            });
            repaint();
            continue;
        }
        if task.excluded(&excludes) {
            skipped += 1;
            let msg = match lang {
                Lang::Zh => format!("按排除规则跳过: {}", task.rel_display),
                Lang::En => format!("Excluded: {}", task.rel_display),
            };
            let _ = tx.send(EngineEvent::TaskFinished {
                dest: task.dest.clone(),
                status: TaskResultStatus::Skipped,
                source_rel: task.source_rel.clone(),
            });
            let _ = tx.send(EngineEvent::Log(msg));
            repaint();
            continue;
        }

        let destination = guard
            .check_path(task)
            .map_err(TaskError::from)
            .and_then(|_| {
                if !matches!(task.kind, TaskKind::CopyFile | TaskKind::Compress) {
                    return Ok(false);
                }
                match task.dest.symlink_metadata() {
                    Ok(m) if m.is_file() && !crate::validation::is_link(&m) => {
                        Ok(config.conflict_policy == ConflictPolicy::Skip)
                    }
                    Ok(_) => Err(match lang {
                        Lang::Zh => format!("目标已存在且不是普通文件：{}", task.dest.display()),
                        Lang::En => format!("Expected a regular file at {}", task.dest.display()),
                    }
                    .into()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(TaskError::io(&task.dest, e)),
                }
            });
        if matches!(destination, Ok(true)) {
            skipped += 1;
            let msg = match lang {
                Lang::Zh => format!("跳过已存在: {}", task.rel_display),
                Lang::En => format!("Skipped existing: {}", task.rel_display),
            };
            let _ = tx.send(EngineEvent::TaskFinished {
                dest: task.dest.clone(),
                status: TaskResultStatus::Skipped,
                source_rel: task.source_rel.clone(),
            });
            let _ = tx.send(EngineEvent::Log(msg));
            repaint();
            continue;
        }

        let result = destination.and_then(|_| match task.kind {
            TaskKind::CreateDir => execute_create_dir(task),
            TaskKind::CopyFile => execute_copy_file(task, &config, &cancel, &tx, &repaint, &guard),
            TaskKind::CopyDir => crate::directory::DirectoryCopy {
                task,
                config: if task.repair_only {
                    &repair_config
                } else {
                    &config
                },
                excludes: &excludes,
                guard: &guard,
                cancel: &cancel,
                tx: &tx,
                repaint: repaint.as_ref(),
            }
            .run(),
            TaskKind::Compress => execute_compress(task, &config, &cancel, &tx, &repaint, &guard),
        });

        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = tx.send(EngineEvent::Log(format!("已取消: {}", task.rel_display)));
            repaint();
            break;
        }

        match result {
            Ok(msg) => {
                succeeded += 1;
                let _ = tx.send(EngineEvent::TaskFinished {
                    dest: task.dest.clone(),
                    status: TaskResultStatus::Succeeded,
                    source_rel: task.source_rel.clone(),
                });
                let _ = tx.send(EngineEvent::Log(msg));
            }
            Err(err) => {
                failed += 1;
                stopped = err
                    .stop
                    .or_else(|| guard.check_roots().err().map(|_| StopReason::Offline));
                let msg = format!("失败 [{}]: {}", task.rel_display, err.message);
                let _ = tx.send(EngineEvent::TaskFinished {
                    dest: task.dest.clone(),
                    status: TaskResultStatus::Failed,
                    source_rel: task.source_rel.clone(),
                });
                let _ = tx.send(EngineEvent::Log(msg));
                if stopped.is_some() {
                    break;
                }
            }
        }
        repaint();
    }

    let _ = tx.send(EngineEvent::AllFinished {
        succeeded,
        skipped,
        failed,
        cancelled,
        stopped,
    });
    repaint();
}

fn execute_create_dir(task: &CopyTask) -> Result<String, TaskError> {
    check_source_type(&task.source, true)?;
    fs::create_dir_all(&task.dest).map_err(|e| TaskError::io(&task.dest, e))?;
    Ok(format!("已创建空目录: {}", task.rel_display))
}

fn check_source_type(path: &Path, directory: bool) -> Result<(), TaskError> {
    let meta = path
        .symlink_metadata()
        .map_err(|e| TaskError::io(path, e))?;
    let expected = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !expected || crate::validation::is_link(&meta) {
        return Err(format!(
            "源类型不支持或已变化 / Unsupported or changed source: {}",
            path.display()
        )
        .into());
    }
    Ok(())
}

// Check each read before writing, so a growing log cannot keep a job alive forever.
fn checked_read(
    src: &mut impl Read,
    buf: &mut [u8],
    remaining: &mut u64,
    path: &Path,
) -> Result<usize, TaskError> {
    let n = src.read(buf).map_err(|e| TaskError::io(path, e))?;
    if n as u64 > *remaining || (n == 0 && *remaining != 0) {
        return Err(format!("源文件大小已变化 / Source size changed: {}", path.display()).into());
    }
    *remaining -= n as u64;
    Ok(n)
}

/// Reopen both files after staging. This also works with native CopyFileExW,
/// which doesn't expose the copied bytes to its progress callback.
pub(crate) fn verify_copy(
    source: &Path,
    staged: &Path,
    size: u64,
    cancel: &AtomicBool,
    mut report: impl FnMut(f32),
) -> Result<(), TaskError> {
    report(0.0);
    let mut buf = vec![0; size.clamp(1, 1024 * 1024) as usize];
    let mut digest = |path: &Path, phase: f32| -> Result<blake3::Hash, TaskError> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        check_source_type(path, false)?;
        let mut file = File::open(path).map_err(|e| TaskError::io(path, e))?;
        let mut hasher = blake3::Hasher::new();
        let mut remaining = size;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let n = checked_read(&mut file, &mut buf, &mut remaining, path)?;
            if n == 0 {
                return Ok(hasher.finalize());
            }
            hasher.update(&buf[..n]);
            report((phase + (size - remaining) as f32 / size as f32) / 2.0);
        }
    };
    if digest(source, 0.0)? != digest(staged, 1.0)? {
        return Err(format!("BLAKE3 校验失败 / Checksum mismatch: {}", source.display()).into());
    }
    Ok(())
}

fn execute_copy_file<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
    guard: &crate::validation::OutputGuard,
) -> Result<String, TaskError>
where
    F: Fn() + Send + Sync + 'static,
{
    if let Some(parent) = task.dest.parent() {
        fs::create_dir_all(parent).map_err(|e| TaskError::io(parent, e))?;
    }

    check_source_type(&task.source, false)?;
    let mut src_file = File::open(&task.source).map_err(|e| TaskError::io(&task.source, e))?;
    let total_size = src_file
        .metadata()
        .map(|m| m.len())
        .map_err(|e| TaskError::io(&task.source, e))?;
    let (mut dst_file, tmp_path) = crate::output::create(&task.dest)?;

    // Keep the sequential 4 MiB cap. Even an empty file needs a real EOF probe.
    let mut buf = vec![0u8; total_size.clamp(1, 4 * 1024 * 1024) as usize];
    let mut remaining = total_size;
    let start = Instant::now();
    let mut last_emit = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(dst_file);
            return Err("已取消".into());
        }

        let n = checked_read(&mut src_file, &mut buf, &mut remaining, &task.source)?;
        if n == 0 {
            break;
        }
        dst_file
            .write_all(&buf[..n])
            .map_err(|e| TaskError::io(&task.dest, e))?;
        let copied = total_size - remaining;

        if last_emit.elapsed() >= Duration::from_millis(60) {
            let frac = if total_size == 0 {
                1.0
            } else {
                (copied as f32 / total_size as f32).clamp(0.0, 1.0)
            };
            let secs = start.elapsed().as_secs_f64().max(0.001);
            let speed = (copied as f64 / secs) as u64;
            let detail = format!(
                "{} / {} ({}/s)",
                format_bytes(copied),
                format_bytes(total_size),
                format_bytes(speed)
            );
            let _ = tx.send(EngineEvent::TaskProgress {
                item_fraction: if config.verify_copies {
                    frac / 3.0
                } else {
                    frac
                },
                detail,
                active_sub_rel: None,
            });
            repaint();
            last_emit = Instant::now();
        }
    }

    crate::output::sync_data(&dst_file).map_err(|e| TaskError::io(&task.dest, e))?;
    drop(dst_file);
    drop(src_file);

    if config.verify_copies {
        verify_copy(&task.source, &tmp_path, total_size, cancel, |fraction| {
            if fraction == 0.0 || last_emit.elapsed() >= Duration::from_millis(80) {
                let label = match config.effective_lang() {
                    Lang::Zh => "BLAKE3 校验中",
                    Lang::En => "Verifying BLAKE3",
                };
                let _ = tx.send(EngineEvent::TaskProgress {
                    item_fraction: (1.0 + 2.0 * fraction) / 3.0,
                    detail: format!("{label} {:.0}%", fraction * 100.0),
                    active_sub_rel: None,
                });
                repaint();
                last_emit = Instant::now();
            }
        })?;
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    guard.check_path(task)?;
    crate::output::commit(
        tmp_path,
        &task.dest,
        config.conflict_policy == ConflictPolicy::Overwrite,
    )?;

    let label = match (config.effective_lang(), config.verify_copies) {
        (Lang::Zh, true) => "已拷贝并通过 BLAKE3 校验",
        (Lang::En, true) => "Copied and verified with BLAKE3",
        (Lang::Zh, false) => "已拷贝",
        (Lang::En, false) => "Copied",
    };
    Ok(format!(
        "{label}: {} ({})",
        task.rel_display,
        format_bytes(total_size)
    ))
}

fn read_7z_errors(mut stderr: impl Read) -> String {
    // Drain the pipe even after the diagnostic budget is spent, or 7z may block.
    const LIMIT: usize = 64 * 1024;
    let mut bytes = Vec::new();
    let _ = stderr
        .by_ref()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes);
    let _ = std::io::copy(&mut stderr, &mut std::io::sink());
    let truncated = bytes.len() > LIMIT;
    bytes.truncate(LIMIT);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str("\n… (truncated)");
    }
    text
}

fn execute_compress<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
    guard: &crate::validation::OutputGuard,
) -> Result<String, TaskError>
where
    F: Fn() + Send + Sync + 'static,
{
    let target_is_zip = task
        .dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false);

    if target_is_zip {
        return execute_compress_zip(task, config, cancel, tx, repaint, guard);
    }
    config.validate_7z_args()?;

    if let Some(parent) = task.dest.parent() {
        fs::create_dir_all(parent).map_err(|e| TaskError::io(parent, e))?;
    }

    // 7z needs a non-existent output path, otherwise it tries to update an archive.
    let staging = tempfile::Builder::new()
        .prefix(".packcopy-")
        .tempdir_in(task.dest.parent().unwrap_or(Path::new(".")))
        .map_err(|e| TaskError::io(&task.dest, e))?;
    let tmp_archive = tempfile::TempPath::try_from_path(staging.path().join("archive.7z"))
        .map_err(|e| e.to_string())?;

    let mut cmd = Command::new(config.seven_zip_path.trim());
    cmd.arg("a")
        .arg("-t7z")
        .arg(format!("-mx={}", config.compression_level.min(9)))
        .arg("-m0=lzma2")
        .arg(if config.solid_archive {
            "-ms=on"
        } else {
            "-ms=off"
        })
        .arg(if config.multithread {
            "-mmt=on"
        } else {
            "-mmt=off"
        });

    if config.max_memory_percent > 0 && config.max_memory_percent < 100 {
        cmd.arg(format!("-mmemuse=p{}", config.max_memory_percent));
    }

    cmd.arg("-bsp1")
        .arg("-bso0")
        .arg("-bse2")
        .arg("-sccUTF-8")
        .arg("-y");

    for pat in config.active_exclude_patterns() {
        cmd.arg(format!("-xr!{pat}"));
    }

    for arg in config.extra_args.split_whitespace() {
        cmd.arg(arg);
    }

    cmd.arg("--")
        .arg(tmp_archive.as_os_str())
        .arg(&task.source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "启动 7z 失败（请检查设置中的 7z 路径 `{}`）: {e}",
            config.seven_zip_path
        )
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let tx_prog = tx.clone();
    let repaint_prog = Arc::clone(repaint);
    let stdout_handle = thread::spawn(move || {
        let Some(mut out) = stdout else { return };
        let mut buf = [0u8; 256];
        let mut accum: Vec<u8> = Vec::with_capacity(512);
        let mut last_pct: Option<u32> = None;

        while let Ok(n) = out.read(&mut buf) {
            if n == 0 {
                break;
            }
            accum.extend_from_slice(&buf[..n]);

            if let Some(pct) = extract_latest_percent(&accum) {
                if last_pct != Some(pct) {
                    last_pct = Some(pct);
                    let frac = (pct as f32 / 100.0).clamp(0.0, 1.0);
                    let _ = tx_prog.send(EngineEvent::TaskProgress {
                        item_fraction: frac,
                        detail: format!("7z 压缩中 {}%", pct),
                        active_sub_rel: None,
                    });
                    repaint_prog();
                }
            }
            if accum.len() > 512 {
                let drop_n = accum.len() - 64;
                accum.drain(..drop_n);
            }
        }
    });

    let stderr_handle = thread::spawn(move || stderr.map(read_7z_errors).unwrap_or_default());

    let exit_status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err("已取消".into());
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(60)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("等待 7z 进程出错: {e}").into());
            }
        }
    };

    let _ = stdout_handle.join();
    let err_output = stderr_handle.join().unwrap_or_default();

    if !exit_status.success() {
        let code_desc = match exit_status.code() {
            Some(1) => "警告(部分文件被占用或无权限读取)",
            Some(2) => "致命错误",
            Some(7) => "命令行参数错误",
            Some(8) => "内存不足",
            Some(255) => "被用户中止",
            _ => "未知错误",
        };
        let detail = err_output
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        let message = if detail.is_empty() {
            format!("7z 退出码 {:?} ({code_desc})", exit_status.code())
        } else {
            format!("7z 退出码 {:?} ({code_desc}): {detail}", exit_status.code())
        };
        // 7z does not expose a portable OS error for a full destination.
        return Err(TaskError {
            message,
            stop: (exit_status.code() == Some(2)).then_some(StopReason::Archive),
        });
    }

    let archive = tmp_archive
        .symlink_metadata()
        .map_err(|e| TaskError::io(&task.dest, e))?;
    if !archive.is_file() || crate::validation::is_link(&archive) || archive.len() == 0 {
        return Err("7z 未生成有效文件 / Missing or empty 7z output".into());
    }
    let compressed_size = archive.len();
    File::options()
        .write(true)
        .open(&tmp_archive)
        .and_then(|f| crate::output::sync_data(&f))
        .map_err(|e| TaskError::io(&task.dest, e))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    guard.check_path(task)?;
    crate::output::commit(
        tmp_archive,
        &task.dest,
        config.conflict_policy == ConflictPolicy::Overwrite,
    )?;

    let ratio_note = if task.estimated_bytes > 0 {
        let pct = (compressed_size as f64 / task.estimated_bytes as f64) * 100.0;
        format!(
            "{} -> {} ({:.1}%)",
            format_bytes(task.estimated_bytes),
            format_bytes(compressed_size),
            pct
        )
    } else {
        format_bytes(compressed_size)
    };

    Ok(format!("已压缩: {} [{}]", task.rel_display, ratio_note))
}

// A deflated entry can grow. Reserve ZIP64 fields up front using the zlib-rs
// worst-case 9 bits per literal plus room for block framing. Stored sizes are exact.
fn needs_zip64(size: u64, deflate: bool) -> bool {
    let limit = u32::MAX as u64;
    size >= limit || (deflate && size + size.div_ceil(8) + 64 >= limit)
}

fn execute_compress_zip<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
    guard: &crate::validation::OutputGuard,
) -> Result<String, TaskError>
where
    F: Fn() + Send + Sync + 'static,
{
    let dest_path = task.dest.clone();

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| TaskError::io(parent, e))?;
    }

    let level = config.compression_level.min(9);
    let options = if level == 0 {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level as i64))
    };

    let excludes = config.active_exclude_patterns();
    // Keep one native path per entry. Generate the archive name only when writing.
    let mut files_to_pack = Vec::new();
    let base = task
        .source
        .parent()
        .ok_or("Missing archive source parent")?;
    if task.source.is_dir() {
        collect_zip_entries(
            &task.source,
            &excludes,
            cancel,
            &mut files_to_pack,
            &|path| {
                let _ = tx.send(EngineEvent::LinkSkipped(path));
            },
        )?;
    } else {
        let size = fs::metadata(&task.source)
            .map_err(|e| TaskError::io(&task.source, e))?
            .len();
        files_to_pack.push((task.source.clone(), Some(size)));
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }

    let total_bytes = files_to_pack
        .iter()
        .filter_map(|(_, size)| *size)
        .try_fold(0u64, u64::checked_add)
        .ok_or("ZIP input size overflow")?;
    let (out_file, tmp_archive) = crate::output::create(&dest_path)?;
    // Preserve seekable local headers, including sizes for Stored and ZIP64 entries.
    let mut zip = ZipWriter::new(std::io::BufWriter::with_capacity(256 * 1024, out_file));
    let mut processed_bytes: u64 = 0;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut last_emit = Instant::now();
    let _ = tx.send(EngineEvent::TaskProgress {
        item_fraction: 0.0,
        detail: format!("ZIP 压缩中 0% (0 B / {})", format_bytes(total_bytes)),
        active_sub_rel: None,
    });
    repaint();

    for (abs_path, file_size) in files_to_pack {
        if cancel.load(Ordering::Relaxed) {
            drop(zip);
            return Err("已取消".into());
        }

        check_source_type(&abs_path, file_size.is_none())?;
        let relative = abs_path.strip_prefix(base).map_err(|e| e.to_string())?;
        let rel_zip_name = relative
            .to_str()
            .ok_or_else(|| format!("Invalid ZIP name: {}", abs_path.display()))?;
        #[cfg(windows)]
        let rel_zip_name = rel_zip_name.replace('\\', "/");
        #[cfg(windows)]
        let rel_zip_name = rel_zip_name.as_str();
        #[cfg(unix)]
        if rel_zip_name.contains('\\') {
            return Err(format!("Ambiguous ZIP name: {rel_zip_name}").into());
        }
        let Some(file_size) = file_size else {
            zip.add_directory(format!("{rel_zip_name}/"), options)
                .map_err(|e| TaskError::zip(&dest_path, e))?;
            continue;
        };

        // ZipWriter handles archive offsets separately from individual ZIP64 files.
        let entry_options = options.large_file(needs_zip64(file_size, level != 0));
        zip.start_file(rel_zip_name, entry_options)
            .map_err(|e| TaskError::zip(&dest_path, e))?;

        let mut src = File::open(&abs_path).map_err(|e| TaskError::io(&abs_path, e))?;
        let mut remaining = file_size;
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(src);
                drop(zip);
                return Err("已取消".into());
            }
            let n = checked_read(&mut src, &mut buf, &mut remaining, &abs_path)?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| TaskError::io(&dest_path, e))?;
            processed_bytes += n as u64;

            if last_emit.elapsed() >= Duration::from_millis(80) {
                let frac = if total_bytes == 0 {
                    1.0
                } else {
                    (processed_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
                };
                let pct = (frac * 100.0) as u32;
                let _ = tx.send(EngineEvent::TaskProgress {
                    item_fraction: frac,
                    detail: format!(
                        "ZIP 压缩中 {}% ({} / {})",
                        pct,
                        format_bytes(processed_bytes),
                        format_bytes(total_bytes)
                    ),
                    active_sub_rel: None,
                });
                repaint();
                last_emit = Instant::now();
            }
        }
    }

    let mut out_file = zip.finish().map_err(|e| TaskError::zip(&dest_path, e))?;
    out_file.flush().map_err(|e| TaskError::io(&dest_path, e))?;
    crate::output::sync_data(out_file.get_ref()).map_err(|e| TaskError::io(&dest_path, e))?;
    drop(out_file);

    let compressed_size = fs::metadata(&tmp_archive)
        .map_err(|e| TaskError::io(&dest_path, e))?
        .len();
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    guard.check_path(task)?;
    crate::output::commit(
        tmp_archive,
        &dest_path,
        config.conflict_policy == ConflictPolicy::Overwrite,
    )?;

    let ratio_note = if total_bytes > 0 {
        let pct = (compressed_size as f64 / total_bytes as f64) * 100.0;
        format!(
            "{} -> {} ({:.1}%)",
            format_bytes(total_bytes),
            format_bytes(compressed_size),
            pct
        )
    } else {
        format_bytes(compressed_size)
    };

    Ok(format!(
        "已 ZIP 压缩: {} [{}]",
        task.rel_display, ratio_note
    ))
}

fn collect_zip_entries(
    dir: &Path,
    excludes: &[String],
    cancel: &Arc<AtomicBool>,
    out: &mut Vec<(PathBuf, Option<u64>)>,
    skipped_link: &dyn Fn(PathBuf),
) -> Result<(), TaskError> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| TaskError::io(dir, e))? {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let entry = entry.map_err(|e| TaskError::io(dir, e))?;
        if excludes.is_empty()
            || !matches_exclude_pattern(&entry.file_name().to_string_lossy(), excludes)
        {
            entries.push(entry);
        }
    }
    entries.sort_by_cached_key(|e| e.file_name());
    let before = out.len();
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let path = entry.path();
        let meta = entry.metadata().map_err(|e| TaskError::io(&path, e))?;
        if crate::validation::is_link(&meta) {
            skipped_link(path);
            continue;
        }
        if meta.is_dir() {
            collect_zip_entries(&path, excludes, cancel, out, skipped_link)?;
        } else if meta.is_file() {
            out.push((path, Some(meta.len())));
        } else {
            return Err(format!("Unsupported file: {}", path.display()).into());
        }
    }
    if out.len() == before {
        out.push((dir.to_path_buf(), None));
    }
    Ok(())
}

fn extract_latest_percent(bytes: &[u8]) -> Option<u32> {
    for i in (0..bytes.len()).rev() {
        if bytes[i] == b'%' {
            // Support both integer ("42%") and decimal ("42.5%") percentages
            let mut end = i;
            let mut start = i;
            let mut saw_dot = false;
            while start > 0 {
                let b = bytes[start - 1];
                if b.is_ascii_digit() {
                    start -= 1;
                } else if b == b'.' && !saw_dot {
                    saw_dot = true;
                    end = start - 1;
                    start -= 1;
                } else {
                    break;
                }
            }
            let int_end = if saw_dot { end } else { i };
            if start < int_end {
                if let Ok(s) = std::str::from_utf8(&bytes[start..int_end]) {
                    if let Ok(val) = s.parse::<u32>() {
                        if val <= 100 {
                            return Some(val);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{build_copy_plan, scan_source_root};
    use std::sync::mpsc;

    #[test]
    fn delayed_write_failure_preserves_existing_output_and_stops_only_for_volume_errors() {
        use std::io::ErrorKind;
        for (kind, reason) in [
            (ErrorKind::StorageFull, Some(StopReason::Full)),
            (ErrorKind::QuotaExceeded, Some(StopReason::Full)),
            (ErrorKind::ReadOnlyFilesystem, Some(StopReason::ReadOnly)),
            (ErrorKind::PermissionDenied, None),
        ] {
            for mode in [TaskKind::CopyFile, TaskKind::CopyDir, TaskKind::Compress] {
                let root = tempfile::tempdir().unwrap();
                let src = root.path().join("src");
                let dst = root.path().join("out");
                fs::create_dir(&src).unwrap();
                fs::create_dir(&dst).unwrap();
                let directory = mode == TaskKind::CopyDir;
                if directory {
                    fs::create_dir(src.join("a")).unwrap();
                    fs::create_dir(dst.join("a")).unwrap();
                }
                fs::write(
                    src.join(if directory { "a/data" } else { "a" }),
                    "replacement",
                )
                .unwrap();
                fs::write(src.join("b"), "later").unwrap();
                let mut nodes = scan_source_root(&src).unwrap();
                nodes[0].set_compress_only(mode == TaskKind::Compress);
                let tasks = build_copy_plan(&nodes, &dst, "zip");
                let target = if directory {
                    dst.join("a/data")
                } else {
                    tasks[0].dest.clone()
                };
                fs::write(&target, "previous").unwrap();
                let config = AppConfig {
                    conflict_policy: ConflictPolicy::Overwrite,
                    ..Default::default()
                };
                let (tx, rx) = mpsc::channel();
                crate::output::NEXT_SYNC_ERROR.set(Some(kind));
                execute_tasks(
                    &tasks,
                    (&src, &dst, &tasks),
                    config,
                    Arc::new(AtomicBool::new(false)),
                    tx,
                    || {},
                );
                assert!(matches!(rx.iter().last(), Some(EngineEvent::AllFinished {
                    failed: 1, stopped, cancelled: false, ..
                }) if stopped == reason));
                assert_eq!(fs::read(&target).unwrap(), b"previous");
                if directory {
                    assert_eq!(fs::read_dir(dst.join("a")).unwrap().count(), 1);
                }
                assert_eq!(dst.join("b").exists(), reason.is_none());
                assert_eq!(
                    fs::read_dir(&dst).unwrap().count(),
                    1 + usize::from(reason.is_none())
                );
            }
        }
    }

    #[test]
    fn unplugged_or_replaced_root_stops_before_creating_any_output() {
        for replace in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let src = root.path().join("src");
            let dst = root.path().join("out");
            fs::create_dir(&src).unwrap();
            fs::create_dir(&dst).unwrap();
            fs::write(src.join("a"), "first").unwrap();
            fs::write(src.join("b"), "second").unwrap();
            let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
            let cancel = Arc::new(AtomicBool::new(false));
            let guard =
                crate::validation::OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).unwrap();
            fs::rename(&dst, root.path().join("detached")).unwrap();
            if replace {
                fs::create_dir(&dst).unwrap();
            }
            let (tx, rx) = mpsc::channel();
            execute_prepared(tasks.iter(), guard, AppConfig::default(), cancel, tx, || {});
            assert!(matches!(
                rx.iter().last(),
                Some(EngineEvent::AllFinished {
                    succeeded: 0,
                    failed: 1,
                    stopped: Some(StopReason::Offline),
                    ..
                })
            ));
            assert_eq!(dst.exists(), replace);
            assert!(!dst.join("a").exists() && !dst.join("b").exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_destination_preserves_old_data_and_allows_next_task() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("out");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("a"), "replacement").unwrap();
        fs::write(src.join("b"), "next").unwrap();
        fs::write(dst.join("a"), "original").unwrap();
        let lock = File::options()
            .read(true)
            .share_mode(1)
            .open(dst.join("a"))
            .unwrap();
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
        let config = AppConfig {
            conflict_policy: ConflictPolicy::Overwrite,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        drop(lock);
        assert!(matches!(
            rx.iter().last(),
            Some(EngineEvent::AllFinished {
                succeeded: 1,
                failed: 1,
                stopped: None,
                ..
            })
        ));
        assert_eq!(fs::read(dst.join("a")).unwrap(), b"original");
        assert_eq!(fs::read(dst.join("b")).unwrap(), b"next");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
    }

    #[test]
    fn test_extract_percent() {
        assert_eq!(extract_latest_percent(b"  5% 12% 48%"), Some(48));
        assert_eq!(extract_latest_percent(b"100%"), Some(100));
        assert_eq!(extract_latest_percent(b"  45.8%"), Some(45));
        assert_eq!(extract_latest_percent(b"no percent here"), None);

        // Regression test: Chinese / non-UTF8 bytes mixed with progress never panic
        let mut mixed = Vec::new();
        mixed.extend_from_slice(
            "  0% + backup\\中文技术资料目录\\长文件名测试"
                .repeat(20)
                .as_bytes(),
        );
        mixed.extend_from_slice(&[0xD6, 0xD0, 0xCE, 0xC4]); // raw GBK bytes
        mixed.extend_from_slice(b"\r 67% + file.bin");
        let drop_n = mixed.len() - 64;
        mixed.drain(..drop_n);
        assert_eq!(extract_latest_percent(&mixed), Some(67));
    }

    #[test]
    fn test_copy_and_7z_compress_end_to_end() {
        let base = std::env::temp_dir().join(format!("packcopy_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("cold_dir")).unwrap();
        fs::create_dir_all(src.join("hot_dir")).unwrap();
        fs::write(
            src.join("cold_dir/a.txt"),
            "hello cold archive ".repeat(200),
        )
        .unwrap();
        fs::write(src.join("hot_dir/b.txt"), "hello hot file").unwrap();

        let mut tree = scan_source_root(&src).unwrap();
        for node in &mut tree {
            if node.name == "cold_dir" {
                node.set_compress_only(true);
            }
        }

        let tasks = build_copy_plan(&tree, &dst, "7z");
        assert_eq!(tasks.len(), 2);

        let config = AppConfig {
            exclude_enabled: true,
            exclude_patterns: "*.tmp".into(),
            ..Default::default()
        };
        let tool = config.seven_zip_path.clone();
        fs::write(src.join("cold_dir/excluded.tmp"), "omit").unwrap();
        if std::env::var_os("PACKCOPY_LARGE_TEST").is_some() {
            for i in 0..2000 {
                fs::write(src.join(format!("cold_dir/{i}.txt")), i.to_string()).unwrap();
            }
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        execute_tasks(&tasks, (&src, &dst, &tasks), config, cancel, tx, || {});

        let mut finished_ok = false;
        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::AllFinished {
                succeeded,
                failed,
                cancelled,
                ..
            } = ev
            {
                assert_eq!(succeeded, 2);
                assert_eq!(failed, 0);
                assert!(!cancelled);
                finished_ok = true;
            }
        }
        assert!(finished_ok);
        assert!(dst.join("cold_dir.7z").is_file());
        let check = Command::new(&tool)
            .arg("t")
            .arg(dst.join("cold_dir.7z"))
            .output()
            .unwrap();
        assert!(check.status.success(), "{check:?}");
        let listing = Command::new(tool)
            .arg("l")
            .arg(dst.join("cold_dir.7z"))
            .output()
            .unwrap();
        assert!(listing.status.success());
        let names = String::from_utf8_lossy(&listing.stdout);
        assert!(names.contains("a.txt") && !names.contains("excluded.tmp"));
        assert!(src.join("cold_dir/a.txt").is_file());
        assert!(dst.join("hot_dir/b.txt").is_file());
        assert_eq!(
            fs::read_to_string(dst.join("hot_dir/b.txt")).unwrap(),
            "hello hot file"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn zip64_reserves_space_for_deflate_expansion_only_when_needed() {
        let edge = u32::MAX as u64;
        assert!(!needs_zip64(edge - 1, false));
        assert!(needs_zip64(edge, false));
        assert!(needs_zip64(edge - 1, true));
        assert!(!needs_zip64(3 * 1024 * 1024 * 1024, true));
        assert!(needs_zip64(u64::MAX, true));
    }

    #[test]
    fn seven_zip_extra_args_preserve_the_copy_contract() {
        let mut config = AppConfig {
            extra_args: "-md=32m -mmt=2 -ms=256m".into(),
            ..Default::default()
        };
        assert!(config.validate_7z_args().is_ok());
        for arg in [
            "-sdel",
            "/SDEL",
            "-md=32m -sDeL",
            "-v2g",
            "-u!other",
            "-so",
            "-si",
            "-p",
            "@files",
            "other.7z",
            "--",
        ] {
            config.extra_args = arg.into();
            assert!(config.validate_7z_args().is_err(), "{arg}");
        }
    }

    #[test]
    fn seven_zip_diagnostics_are_bounded_and_fully_drained() {
        let mut data = std::io::Cursor::new(vec![b'x'; 1024 * 1024]);
        let text = read_7z_errors(&mut data);
        assert!(text.len() < 66 * 1024 && text.ends_with("(truncated)"));
        assert_eq!(data.position(), 1024 * 1024);
    }

    #[test]
    #[ignore = "requires 4 GiB of temporary space and a local 7-Zip installation"]
    fn zip64_large_file_cross_check() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("out");
        fs::create_dir(&src).unwrap();
        let size = (1u64 << 32) + 17;
        File::create(src.join("large.bin"))
            .unwrap()
            .set_len(size)
            .unwrap();
        let mut tree = scan_source_root(&src).unwrap();
        tree[0].set_compress_only(true);
        let tasks = build_copy_plan(&tree, &dst, "zip");
        let (tx, rx) = mpsc::channel();
        let config = AppConfig::default();
        let tool = config.seven_zip_path.clone();
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(matches!(
            rx.iter().last(),
            Some(EngineEvent::AllFinished { succeeded: 1, .. })
        ));
        let path = &tasks[0].dest;
        let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
        assert_eq!(zip.by_name("large.bin").unwrap().size(), size);
        let check = Command::new(tool).arg("t").arg(path).output().unwrap();
        assert!(check.status.success(), "{check:?}");
    }

    #[test]
    fn zip_many_small_files_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("out");
        fs::create_dir_all(src.join("data/empty")).unwrap();
        let count = if std::env::var_os("PACKCOPY_LARGE_TEST").is_some() {
            2000
        } else {
            32
        };
        for i in 0..count {
            fs::write(src.join(format!("data/{i:05}.txt")), format!("payload {i}")).unwrap();
        }
        let mut tree = scan_source_root(&src).unwrap();
        tree[0].set_compress_only(true);
        let tasks = build_copy_plan(&tree, &dst, "zip");
        for compression_level in [0, 5] {
            let config = AppConfig {
                compression_level,
                conflict_policy: ConflictPolicy::Overwrite,
                ..Default::default()
            };
            let (tx, rx) = mpsc::channel();
            let start = Instant::now();
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                config,
                Arc::new(AtomicBool::new(false)),
                tx,
                || {},
            );
            println!(
                "ZIP level {compression_level}, {count} files: {:?}",
                start.elapsed()
            );
            if let Some(tool) = crate::config::detect_seven_zip() {
                let check = Command::new(tool)
                    .arg("t")
                    .arg(dst.join("data.zip"))
                    .output()
                    .unwrap();
                assert!(
                    check.status.success(),
                    "{}",
                    String::from_utf8_lossy(&check.stderr)
                );
            }
            assert!(matches!(
                rx.iter().last(),
                Some(EngineEvent::AllFinished {
                    succeeded: 1,
                    failed: 0,
                    ..
                })
            ));
            let mut zip = zip::ZipArchive::new(File::open(dst.join("data.zip")).unwrap()).unwrap();
            assert_eq!(zip.len(), count + 1);
            assert!(zip.by_name("data/empty/").unwrap().is_dir());
            for i in 0..count {
                let mut content = String::new();
                zip.by_name(&format!("data/{i:05}.txt"))
                    .unwrap()
                    .read_to_string(&mut content)
                    .unwrap();
                assert_eq!(content, format!("payload {i}"));
            }
        }
    }

    #[test]
    fn test_zip_fallback_when_7z_unavailable() {
        let base =
            std::env::temp_dir().join(format!("packcopy_zip_fallback_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("cold_dir/nested")).unwrap();
        fs::write(
            src.join("cold_dir/nested/doc.txt"),
            "zip fallback test ".repeat(100),
        )
        .unwrap();

        let mut tree = scan_source_root(&src).unwrap();
        tree[0].set_compress_only(true);

        let tasks = build_copy_plan(&tree, &dst, "zip");
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].dest.ends_with("cold_dir.zip"));

        let config = AppConfig {
            seven_zip_path: "definitely_nonexistent_7z_binary".to_string(),
            ..Default::default()
        };

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        execute_tasks(&tasks, (&src, &dst, &tasks), config, cancel, tx, || {});

        let mut finished_ok = false;
        let mut saw_progress = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                EngineEvent::TaskProgress { .. } => saw_progress = true,
                EngineEvent::AllFinished {
                    succeeded,
                    failed,
                    cancelled,
                    ..
                } => {
                    assert_eq!(succeeded, 1);
                    assert_eq!(failed, 0);
                    assert!(!cancelled);
                    finished_ok = true;
                }
                _ => {}
            }
        }
        assert!(finished_ok);
        assert!(saw_progress);
        let zip_path = dst.join("cold_dir.zip");
        assert!(zip_path.is_file());

        // Verify the produced zip archive is valid and contains the nested file
        let file = File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name("cold_dir/nested/doc.txt").unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        assert_eq!(content, "zip fallback test ".repeat(100));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_exclude_patterns_for_zip_and_copy_dir() {
        let base =
            std::env::temp_dir().join(format!("packcopy_exclude_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");

        fs::create_dir_all(src.join("proj_zip/node_modules/pkg")).unwrap();
        fs::create_dir_all(src.join("proj_zip/src")).unwrap();
        fs::create_dir_all(src.join("proj_zip/cache")).unwrap();
        fs::write(src.join("proj_zip/cache/only.tmp"), "temp").unwrap();
        fs::write(src.join("proj_zip/node_modules/pkg/index.js"), "junk").unwrap();
        fs::write(src.join("proj_zip/src/main.rs"), "fn main() {}").unwrap();
        fs::write(src.join("proj_zip/debug.tmp"), "temp").unwrap();

        fs::create_dir_all(src.join("proj_copy/node_modules/pkg")).unwrap();
        fs::create_dir_all(src.join("proj_copy/src")).unwrap();
        fs::write(src.join("proj_copy/node_modules/pkg/index.js"), "junk").unwrap();
        fs::write(src.join("proj_copy/src/app.rs"), "fn app() {}").unwrap();

        let mut tree = scan_source_root(&src).unwrap();
        for node in &mut tree {
            if node.name == "proj_zip" {
                node.set_compress_only(true);
            }
        }

        let tasks = build_copy_plan(&tree, &dst, "zip");
        let config = AppConfig {
            seven_zip_path: "nonexistent_7z".to_string(),
            exclude_enabled: true,
            exclude_patterns: "node_modules\n*.tmp".to_string(),
            ..Default::default()
        };

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        execute_tasks(&tasks, (&src, &dst, &tasks), config, cancel, tx, || {});

        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::AllFinished { failed, .. } = ev {
                assert_eq!(failed, 0);
            }
        }

        // Verify ZIP excluded node_modules and *.tmp
        let file = File::open(dst.join("proj_zip.zip")).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        assert!(archive.by_name("proj_zip/src/main.rs").is_ok());
        assert!(archive
            .by_name("proj_zip/node_modules/pkg/index.js")
            .is_err());
        assert!(archive.by_name("proj_zip/debug.tmp").is_err());
        assert!(archive.by_name("proj_zip/cache/").unwrap().is_dir());
        assert!(archive.by_name("proj_zip/cache/only.tmp").is_err());

        // Verify OS directory copy excluded node_modules
        assert!(dst.join("proj_copy/src/app.rs").is_file());
        assert!(!dst.join("proj_copy/node_modules").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn skip_preserves_existing_files_with_or_without_expansion() {
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("src");
        fs::create_dir_all(src.join("folder")).unwrap();
        fs::write(src.join("folder/data"), "different source").unwrap();
        fs::write(src.join("folder/new"), "created").unwrap();
        let mut nodes = scan_source_root(&src).unwrap();
        for expanded in [false, true] {
            if expanded {
                nodes[0].ensure_children_loaded(&src);
            }
            let dst = base.path().join(expanded.to_string());
            fs::create_dir_all(dst.join("folder")).unwrap();
            fs::write(dst.join("folder/data"), "old").unwrap();
            fs::write(dst.join("folder/new.packcopy.tmp"), "user").unwrap();
            let tasks = build_copy_plan(&nodes, &dst, "zip");
            let (tx, rx) = mpsc::channel();
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                AppConfig::default(),
                Arc::new(AtomicBool::new(false)),
                tx,
                || {},
            );
            assert!(rx
                .iter()
                .any(|e| matches!(e, EngineEvent::AllFinished { failed: 0, .. })));
            assert_eq!(fs::read_to_string(dst.join("folder/data")).unwrap(), "old");
            assert_eq!(
                fs::read_to_string(dst.join("folder/new")).unwrap(),
                "created"
            );
            assert_eq!(
                fs::read_to_string(dst.join("folder/new.packcopy.tmp")).unwrap(),
                "user"
            );
        }
    }

    #[test]
    fn blake3_verifies_new_files_including_empty_files_but_not_skips() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        fs::create_dir_all(src.join("dir/sub")).unwrap();
        fs::create_dir_all(dst.join("dir")).unwrap();
        let data = vec![42u8; 2 * 1024 * 1024 + 7];
        fs::write(src.join("file"), &data).unwrap();
        fs::write(src.join("dir/sub/data"), &data).unwrap();
        fs::write(src.join("dir/empty"), []).unwrap();
        fs::write(src.join("dir/existing"), "new").unwrap();
        fs::write(dst.join("dir/existing"), "old").unwrap();
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
        let config = AppConfig {
            verify_copies: true,
            conflict_policy: ConflictPolicy::Skip,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        let events: Vec<_> = rx.iter().collect();
        assert!(matches!(
            events.last(),
            Some(EngineEvent::AllFinished {
                succeeded: 2,
                failed: 0,
                ..
            })
        ));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EngineEvent::Log(s) if s.contains("BLAKE3")))
                .count(),
            2
        );
        assert_eq!(fs::read(dst.join("file")).unwrap(), data);
        assert_eq!(fs::read(dst.join("dir/sub/data")).unwrap(), data);
        assert_eq!(fs::metadata(dst.join("dir/empty")).unwrap().len(), 0);
        assert_eq!(fs::read(dst.join("dir/existing")).unwrap(), b"old");
    }

    #[test]
    fn cancelling_at_verification_start_avoids_reopening_the_source() {
        let root = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let result = verify_copy(
            &root.path().join("missing-source"),
            &root.path().join("missing-copy"),
            1,
            &cancel,
            |_| cancel.store(true, Ordering::Relaxed),
        );
        assert_eq!(result.unwrap_err().message, "Cancelled");
    }

    #[test]
    fn blake3_failure_or_cancellation_preserves_old_file_and_removes_staging() {
        for interrupt in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let src = root.path().join("src");
            let dst = root.path().join("dst");
            fs::create_dir(&src).unwrap();
            fs::create_dir(&dst).unwrap();
            fs::write(src.join("file"), "good").unwrap();
            fs::write(dst.join("file"), "previous").unwrap();
            let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
            let cancel = Arc::new(AtomicBool::new(false));
            let guard =
                crate::validation::OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).unwrap();
            let config = AppConfig {
                verify_copies: true,
                conflict_policy: ConflictPolicy::Overwrite,
                ..Default::default()
            };
            let (tx, rx) = mpsc::channel();
            let rx = std::sync::Mutex::new(rx);
            let folder = dst.clone();
            let stop = cancel.clone();
            let repaint = Arc::new(move || {
                if rx.lock().unwrap().try_iter().any(|e| matches!(e, EngineEvent::TaskProgress {detail, ..} if detail.contains("BLAKE3"))) {
                    if interrupt {
                        stop.store(true, Ordering::Relaxed);
                    } else {
                        let staged = fs::read_dir(&folder).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".packcopy-")).unwrap();
                        fs::write(staged.path(), "oops").unwrap();
                    }
                }
            });
            let error =
                execute_copy_file(&tasks[0], &config, &cancel, &tx, &repaint, &guard).unwrap_err();
            assert!(
                error.message.contains(if interrupt {
                    "Cancelled"
                } else {
                    "Checksum mismatch"
                }),
                "{error:?}"
            );
            assert_eq!(fs::read(dst.join("file")).unwrap(), b"previous");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
        }
    }

    #[test]
    fn skip_does_not_accept_directories_as_files_or_archives() {
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("src");
        let dst = base.path().join("dst");
        fs::create_dir_all(src.join("photos")).unwrap();
        fs::write(src.join("notes"), "new").unwrap();
        for name in ["photos.zip", "notes"] {
            fs::create_dir_all(dst.join(name)).unwrap();
            fs::write(dst.join(name).join("keep"), "old").unwrap();
        }
        let mut nodes = scan_source_root(&src).unwrap();
        nodes
            .iter_mut()
            .find(|n| n.is_dir)
            .unwrap()
            .set_compress_only(true);
        let tasks = build_copy_plan(&nodes, &dst, "zip");
        let (tx, rx) = mpsc::channel();
        let config = AppConfig {
            conflict_policy: ConflictPolicy::Skip,
            ..Default::default()
        };
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx.iter().any(|e| matches!(
            e,
            EngineEvent::AllFinished {
                failed: 2,
                skipped: 0,
                ..
            }
        )));
        for name in ["photos.zip", "notes"] {
            assert_eq!(fs::read(dst.join(name).join("keep")).unwrap(), b"old");
        }
    }

    #[test]
    fn zip_rejects_source_size_changes_after_scan_and_preserves_previous_archive() {
        for replacement in ["", "longer"] {
            let base = tempfile::tempdir().unwrap();
            let src = base.path().join("src");
            let dst = base.path().join("dst");
            fs::create_dir_all(src.join("A")).unwrap();
            fs::create_dir(&dst).unwrap();
            let input = src.join("A/data");
            fs::write(&input, "data").unwrap();
            fs::write(dst.join("A.zip"), "previous").unwrap();
            let mut nodes = scan_source_root(&src).unwrap();
            nodes[0].set_compress_only(true);
            let tasks = build_copy_plan(&nodes, &dst, "zip");
            let (tx, _rx) = mpsc::channel();
            let config = AppConfig {
                conflict_policy: ConflictPolicy::Overwrite,
                ..Default::default()
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let guard =
                crate::validation::OutputGuard::prepare(&src, &dst, &tasks, &[], &cancel).unwrap();
            // ZIP emits initial progress after collecting sizes and before reading data.
            let repaint = Arc::new(move || fs::write(&input, replacement).unwrap());
            let err = execute_compress_zip(&tasks[0], &config, &cancel, &tx, &repaint, &guard)
                .unwrap_err();
            assert!(err.message.contains("Source size changed"), "{err:?}");
            assert_eq!(fs::read(dst.join("A.zip")).unwrap(), b"previous");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
        }
    }

    #[test]
    fn zip_errors_are_propagated_and_staging_is_cleaned() {
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("src");
        let dst = base.path().join("dst");
        fs::create_dir_all(src.join("A")).unwrap();
        let mut nodes = scan_source_root(&src).unwrap();
        nodes[0].set_compress_only(true);
        let tasks = build_copy_plan(&nodes, &dst, "zip");
        fs::remove_dir(src.join("A")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(
            collect_zip_entries(&src.join("A"), &[], &cancel, &mut Vec::new(), &|_| {}).is_err()
        );
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            AppConfig::default(),
            cancel,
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
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    }

    #[test]
    fn resume_repairs_missing_children_without_overwriting_existing_ones() {
        use crate::session::{RunOptions, SavedSession};
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("out");
        fs::create_dir_all(src.join("a/deep")).unwrap();
        fs::create_dir_all(dst.join("a")).unwrap();
        fs::write(src.join("a/deep/missing"), "restored").unwrap();
        fs::write(src.join("a/keep"), "source").unwrap();
        fs::write(dst.join("a/keep"), "user edit").unwrap();
        fs::write(src.join("pending"), "new").unwrap();
        fs::write(dst.join("pending"), "old").unwrap();
        let config = AppConfig {
            conflict_policy: ConflictPolicy::Overwrite,
            ..Default::default()
        };
        let tree = scan_source_root(&src).unwrap();
        let tasks = build_copy_plan(&tree, &dst, "zip");
        let mut saved = SavedSession::capture_from_tree(
            "s",
            "d",
            &tree,
            &std::collections::HashSet::from(["a".into()]),
            true,
            tasks,
        );
        saved.run_options = Some(RunOptions::capture(&config));
        assert_eq!(saved.resume_policy(), ConflictPolicy::Overwrite);
        assert!(saved.verified_completed().is_empty());
        saved.mark_repairs();
        // Another interruption before a repair finishes must not lose Skip.
        saved.completed_paths.clear();
        let mut saved: SavedSession =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        saved.mark_repairs();
        let tasks = &saved.saved_tasks;
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            tasks,
            (&src, &dst, tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx.iter().any(|e| matches!(
            e,
            EngineEvent::AllFinished {
                failed: 0,
                succeeded: 2,
                ..
            }
        )));
        assert_eq!(
            fs::read_to_string(dst.join("a/deep/missing")).unwrap(),
            "restored"
        );
        assert_eq!(fs::read_to_string(dst.join("a/keep")).unwrap(), "user edit");
        assert_eq!(fs::read_to_string(dst.join("pending")).unwrap(), "new");
    }

    #[test]
    fn legacy_skip_does_not_report_same_length_partial_file_as_complete() {
        use crate::session::SavedSession;
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("out");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir_all(dst.join("dir")).unwrap();
        fs::write(src.join("dir/big"), vec![1u8; 8 * 1024 * 1024]).unwrap();
        let path = dst.join("dir/big");
        // Legacy direct writes can leave the full length but only a valid prefix.
        let mut old = File::create(&path).unwrap();
        old.set_len(8 * 1024 * 1024).unwrap();
        old.write_all(&[1; 4096]).unwrap();
        drop(old);
        let nodes = scan_source_root(&src).unwrap();
        let mut saved = SavedSession::capture_from_tree(
            "src",
            "dst",
            &nodes,
            &Default::default(),
            true,
            build_copy_plan(&nodes, &dst, "zip"),
        );
        // Old sessions sometimes recorded skipped directories as completed.
        saved.completed_paths.push("dir".into());
        saved.mark_repairs();
        let tasks = &saved.saved_tasks;
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            tasks,
            (&src, &dst, tasks),
            AppConfig::default(),
            Arc::new(AtomicBool::new(false)),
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
        assert_eq!(fs::read(&path).unwrap()[4096], 0);
    }

    #[test]
    fn repeated_mid_file_cancellation_never_publishes_partial_data() {
        use std::sync::Mutex;
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("source");
        let dst = base.path().join("destination");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir_all(dst.join("dir")).unwrap();
        let big = src.join("dir/big");
        let target = dst.join("dir/big");
        let mut file = File::create(&big).unwrap();
        for byte in 1..=32 {
            file.write_all(&vec![byte; 1024 * 1024]).unwrap();
        }
        drop(file);
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
        for policy in [ConflictPolicy::Skip, ConflictPolicy::Overwrite] {
            if policy == ConflictPolicy::Overwrite {
                fs::write(&target, "previous").unwrap();
            }
            for _ in 0..2 {
                let (tx, rx) = mpsc::channel();
                let receiver = Arc::new(Mutex::new(rx));
                let events = receiver.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                let stop = cancel.clone();
                execute_tasks(
                    &tasks,
                    (&src, &dst, &tasks),
                    AppConfig {
                        conflict_policy: policy,
                        ..Default::default()
                    },
                    cancel.clone(),
                    tx,
                    move || {
                        for event in events.lock().unwrap().try_iter() {
                            if let EngineEvent::TaskProgress { item_fraction, .. } = event {
                                if item_fraction > 0. && item_fraction < 1. {
                                    stop.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    },
                );
                assert!(
                    cancel.load(Ordering::Relaxed),
                    "must interrupt an actual partial transfer"
                );
                if policy == ConflictPolicy::Skip {
                    assert!(!target.exists());
                } else {
                    assert_eq!(fs::read(&target).unwrap(), b"previous");
                }
                assert_eq!(
                    fs::read_dir(dst.join("dir")).unwrap().count(),
                    usize::from(policy == ConflictPolicy::Overwrite)
                );
            }
            let (tx, rx) = mpsc::channel();
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                AppConfig {
                    conflict_policy: policy,
                    ..Default::default()
                },
                Arc::new(AtomicBool::new(false)),
                tx,
                || {},
            );
            assert!(rx.iter().any(|e| matches!(
                e,
                EngineEvent::AllFinished {
                    failed: 0,
                    succeeded: 1,
                    ..
                }
            )));
            assert_eq!(fs::read(&target).unwrap(), fs::read(&big).unwrap());
        }
    }

    #[test]
    fn abrupt_exit_keeps_partial_bytes_off_final_path() {
        const CHILD: &str = "PACKCOPY_TEST_EXIT_DURING_COPY";
        if let Some(root) = std::env::var_os(CHILD) {
            let src = PathBuf::from(&root).join("src");
            let dst = PathBuf::from(&root).join("dst");
            let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
            let (tx, rx) = mpsc::channel();
            let receiver = std::sync::Mutex::new(rx);
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                AppConfig::default(),
                Arc::new(AtomicBool::new(false)),
                tx,
                move || {
                    for e in receiver.lock().unwrap().try_iter() {
                        if matches!(e,EngineEvent::TaskProgress{item_fraction,..} if item_fraction>0. && item_fraction<1.)
                        {
                            // No unwinding or TempPath cleanup, like a killed worker.
                            std::process::exit(91);
                        }
                    }
                },
            );
            panic!("copy never reached the interruption point");
        }
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir_all(dst.join("dir")).unwrap();
        fs::write(src.join("dir/existing"), "do not overwrite").unwrap();
        fs::write(dst.join("dir/existing"), "user data").unwrap();
        let mut f = File::create(src.join("dir/file")).unwrap();
        let block = vec![0x47; 1024 * 1024];
        for _ in 0..32 {
            f.write_all(&block).unwrap();
        }
        drop(f);
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine::tests::abrupt_exit_keeps_partial_bytes_off_final_path",
            ])
            .env(CHILD, temp.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(91));
        assert!(!dst.join("dir/file").exists());
        let nodes = scan_source_root(&src).unwrap();
        let tasks = build_copy_plan(&nodes, &dst, "zip");
        let (tx, rx) = mpsc::channel();
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            AppConfig::default(),
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(rx.iter().any(|e| matches!(
            e,
            EngineEvent::AllFinished {
                failed: 0,
                succeeded: 1,
                ..
            }
        )));
        assert_eq!(fs::read(dst.join("dir/existing")).unwrap(), b"user data");
        let mut out = File::open(dst.join("dir/file")).unwrap();
        assert_eq!(out.metadata().unwrap().len(), 32 * 1024 * 1024);
        let mut copied = vec![0; block.len()];
        for _ in 0..32 {
            out.read_exact(&mut copied).unwrap();
            assert!(copied == block);
        }
    }

    #[test]
    fn expanded_small_files_include_empty_and_single_byte_payloads() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        fs::create_dir_all(src.join("folder")).unwrap();
        let sizes = [0, 1, 17, 4097];
        for size in sizes {
            fs::write(src.join(format!("folder/{size}")), vec![42u8; size]).unwrap();
        }
        let mut nodes = scan_source_root(&src).unwrap();
        nodes[0].ensure_children_loaded(&src);
        let tasks = build_copy_plan(&nodes, &dst, "zip");
        assert_eq!(tasks.len(), sizes.len());
        let (tx, rx) = mpsc::channel();
        let config = AppConfig {
            verify_copies: true,
            ..Default::default()
        };
        execute_tasks(
            &tasks,
            (&src, &dst, &tasks),
            config,
            Arc::new(AtomicBool::new(false)),
            tx,
            || {},
        );
        assert!(matches!(
            rx.iter().last(),
            Some(EngineEvent::AllFinished {
                succeeded: 4,
                failed: 0,
                ..
            })
        ));
        for size in sizes {
            assert_eq!(
                fs::read(dst.join(format!("folder/{size}"))).unwrap(),
                vec![42u8; size]
            );
        }
    }

    #[test]
    fn small_file_tree_preserves_every_payload() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        let count = if std::env::var_os("PACKCOPY_LARGE_TEST").is_some() {
            2000
        } else {
            64
        };
        fs::create_dir_all(src.join("folder")).unwrap();
        for i in 0..count {
            fs::write(src.join("folder").join(i.to_string()), i.to_string()).unwrap();
        }
        let tasks = build_copy_plan(&scan_source_root(&src).unwrap(), &dst, "zip");
        for phase in ["new", "skip"] {
            let (tx, rx) = mpsc::channel();
            let start = Instant::now();
            execute_tasks(
                &tasks,
                (&src, &dst, &tasks),
                AppConfig::default(),
                Arc::new(AtomicBool::new(false)),
                tx,
                || {},
            );
            assert!(rx.iter().any(|e| matches!(
                e,
                EngineEvent::AllFinished {
                    failed: 0,
                    succeeded: 1,
                    ..
                }
            )));
            println!("{phase} {count} files in {:?}", start.elapsed());
        }
        for i in 0..count {
            assert_eq!(
                fs::read_to_string(dst.join("folder").join(i.to_string())).unwrap(),
                i.to_string()
            );
        }
    }
}
