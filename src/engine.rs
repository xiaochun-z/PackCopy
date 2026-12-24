use crate::config::{
    is_seven_zip_available, matches_exclude_pattern, AppConfig, ConflictPolicy,
};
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
    },
    AllFinished {
        succeeded: usize,
        skipped: usize,
        failed: usize,
        cancelled: bool,
    },
    Log(String),
}

pub fn execute_tasks<F>(
    tasks: Vec<CopyTask>,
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
    let total_bytes: u64 = tasks.iter().map(|t| t.estimated_bytes).sum();

    let _ = tx.send(EngineEvent::Started {
        total_tasks,
        total_bytes,
    });
    repaint();

    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut cancelled = false;

    for task in tasks.iter() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            let _ = tx.send(EngineEvent::Log("任务已由用户取消。".to_string()));
            break;
        }

        let action_label = match (lang, task.kind) {
            (Lang::Zh, TaskKind::CopyFile) => format!("拷贝文件 {}", task.rel_display),
            (Lang::Zh, TaskKind::CopyDir) => format!("系统拷贝目录 {}", task.rel_display),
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

        let excludes = config.active_exclude_patterns();
        if !excludes.is_empty()
            && task
                .source_rel
                .split('/')
                .any(|seg| !seg.is_empty() && matches_exclude_pattern(seg, &excludes))
        {
            skipped += 1;
            let msg = match lang {
                Lang::Zh => format!("按排除规则跳过: {}", task.rel_display),
                Lang::En => format!("Excluded: {}", task.rel_display),
            };
            let _ = tx.send(EngineEvent::TaskFinished {
                status: TaskResultStatus::Skipped,
                source_rel: task.source_rel.clone(),
            });
            let _ = tx.send(EngineEvent::Log(msg));
            repaint();
            continue;
        }

        if task.kind != TaskKind::CreateDir
            && task.kind != TaskKind::CopyDir
            && task.dest.exists()
            && config.conflict_policy == ConflictPolicy::Skip
        {
            skipped += 1;
            let msg = match lang {
                Lang::Zh => format!("跳过已存在: {}", task.rel_display),
                Lang::En => format!("Skipped existing: {}", task.rel_display),
            };
            let _ = tx.send(EngineEvent::TaskFinished {
                status: TaskResultStatus::Skipped,
                source_rel: task.source_rel.clone(),
            });
            let _ = tx.send(EngineEvent::Log(msg));
            repaint();
            continue;
        }

        let result = match task.kind {
            TaskKind::CreateDir => execute_create_dir(task),
            TaskKind::CopyFile => execute_copy_file(task, &config, &cancel, &tx, &repaint),
            TaskKind::CopyDir => execute_copy_dir_os(task, &config, &cancel, &tx, &repaint),
            TaskKind::Compress => execute_compress(task, &config, &cancel, &tx, &repaint),
        };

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
                    status: TaskResultStatus::Succeeded,
                    source_rel: task.source_rel.clone(),
                });
                let _ = tx.send(EngineEvent::Log(msg));
            }
            Err(err) => {
                failed += 1;
                let msg = format!("失败 [{}]: {}", task.rel_display, err);
                let _ = tx.send(EngineEvent::TaskFinished {
                    status: TaskResultStatus::Failed,
                    source_rel: task.source_rel.clone(),
                });
                let _ = tx.send(EngineEvent::Log(msg));
            }
        }
        repaint();
    }

    let _ = tx.send(EngineEvent::AllFinished {
        succeeded,
        skipped,
        failed,
        cancelled,
    });
    repaint();
}

/// Delegates whole-directory copy directly to the OS native copy tool
/// (Windows: `robocopy`, Unix: `cp`), avoiding slow upfront recursive tree walks.
fn execute_copy_dir_os<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
) -> Result<String, String>
where
    F: Fn() + Send + Sync + 'static,
{
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut cmd = Command::new("robocopy");
        cmd.arg(&task.source)
            .arg(&task.dest)
            .arg("/E")
            .arg("/FP")
            .arg("/R:1")
            .arg("/W:2")
            .arg("/NJH")
            .arg("/NJS");

        if config.conflict_policy == ConflictPolicy::Overwrite {
            cmd.arg("/IS").arg("/IT");
        }

        let excludes = config.active_exclude_patterns();
        if !excludes.is_empty() {
            cmd.arg("/XD");
            for pat in &excludes {
                cmd.arg(pat);
            }
            cmd.arg("/XF");
            for pat in &excludes {
                cmd.arg(pat);
            }
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x08000000);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动系统 robocopy 失败: {e}"))?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let lang = config.effective_lang();
        let src_prefix_norm = task
            .source
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase();
        let task_source_rel = task.source_rel.clone();
        let tx_prog = tx.clone();
        let repaint_prog = Arc::clone(repaint);
        let stdout_handle = thread::spawn(move || {
            let Some(mut out) = stdout else { return };
            let mut buf = [0u8; 512];
            let mut line_buf: Vec<u8> = Vec::with_capacity(512);
            let mut last_emit = Instant::now();
            let mut last_pct: u32 = 0;
            let mut current_sub: Option<String> = None;

            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        if !line_buf.is_empty() {
                            if let Some(pct) = extract_latest_percent(&line_buf) {
                                last_pct = pct;
                                if last_emit.elapsed() >= Duration::from_millis(80) {
                                    let frac = (pct as f32 / 100.0).clamp(0.0, 1.0);
                                    let detail = match lang {
                                        Lang::Zh => format!("robocopy 当前文件 {}%", pct),
                                        Lang::En => format!("robocopy current file {}%", pct),
                                    };
                                    let _ = tx_prog.send(EngineEvent::TaskProgress {
                                        item_fraction: frac,
                                        detail,
                                        active_sub_rel: current_sub.clone(),
                                    });
                                    repaint_prog();
                                    last_emit = Instant::now();
                                }
                            } else {
                                let decoded = decode_windows_oem(&line_buf);
                                if let Some(sub_rel) = extract_robocopy_sub_rel(
                                    &decoded,
                                    &src_prefix_norm,
                                    &task_source_rel,
                                ) {
                                    if current_sub.as_deref() != Some(sub_rel.as_str()) {
                                        current_sub = Some(sub_rel);
                                        if last_emit.elapsed() >= Duration::from_millis(60) {
                                            let detail = match lang {
                                                Lang::Zh => {
                                                    format!("robocopy 当前文件 {}%", last_pct)
                                                }
                                                Lang::En => {
                                                    format!("robocopy current file {}%", last_pct)
                                                }
                                            };
                                            let _ = tx_prog.send(EngineEvent::TaskProgress {
                                                item_fraction: (last_pct as f32 / 100.0)
                                                    .clamp(0.0, 1.0),
                                                detail,
                                                active_sub_rel: current_sub.clone(),
                                            });
                                            repaint_prog();
                                            last_emit = Instant::now();
                                        }
                                    }
                                }
                            }
                            line_buf.clear();
                        }
                    } else if line_buf.len() < 2048 {
                        line_buf.push(b);
                    }
                }
            }
        });

        let stderr_handle = thread::spawn(move || {
            let mut err_text = String::new();
            if let Some(mut err) = stderr {
                let _ = err.read_to_string(&mut err_text);
            }
            err_text
        });

        let exit_status = loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err("已取消".to_string());
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => thread::sleep(Duration::from_millis(60)),
                Err(e) => {
                    let _ = child.kill();
                    return Err(format!("等待 robocopy 进程出错: {e}"));
                }
            }
        };

        let _ = stdout_handle.join();
        let err_output = stderr_handle.join().unwrap_or_default();

        // Robocopy exit codes 0..=7 indicate success; >= 8 indicate failure
        let code = exit_status.code().unwrap_or(16);
        if code >= 8 {
            let detail = err_output.trim();
            return Err(if detail.is_empty() {
                format!("robocopy 退出码 {code}")
            } else {
                format!("robocopy 错误 (码 {code}): {detail}")
            });
        }

        Ok(format!("已系统拷贝目录: {}", task.rel_display))
    }

    #[cfg(not(windows))]
    {
        fs::create_dir_all(&task.dest).map_err(|e| format!("创建目标目录失败: {e}"))?;

        let has_rsync = Command::new("rsync")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        let excludes = config.active_exclude_patterns();
        if !has_rsync && !excludes.is_empty() {
            let _ = tx.send(EngineEvent::Log(
                "提示：未找到 rsync，使用内置过滤引擎拷贝目录以应用排除规则。".to_string(),
            ));
            copy_dir_filtered(&task.source, &task.dest, &excludes, config, cancel)?;
            return Ok(format!("已过滤拷贝目录: {}", task.rel_display));
        }

        let (tool_name, mut cmd) = if has_rsync {
            let mut c = Command::new("rsync");
            c.arg("-av");
            if config.conflict_policy == ConflictPolicy::Overwrite {
                c.arg("--ignore-times");
            }
            for pat in &excludes {
                c.arg(format!("--exclude={pat}"));
            }
            let src_slash = format!("{}/", task.source.to_string_lossy().trim_end_matches('/'));
            let dst_slash = format!("{}/", task.dest.to_string_lossy().trim_end_matches('/'));
            c.arg(src_slash).arg(dst_slash);
            ("rsync", c)
        } else {
            let _ = tx.send(EngineEvent::Log(
                "提示：未找到 rsync，回退到 cp 拷贝目录。".to_string(),
            ));
            let mut c = Command::new("cp");
            if config.conflict_policy == ConflictPolicy::Skip {
                c.arg("-an");
            } else {
                c.arg("-a");
            }
            let src_contents = format!("{}/.", task.source.to_string_lossy().trim_end_matches('/'));
            c.arg(src_contents).arg(&task.dest);
            ("cp", c)
        };

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动系统 {tool_name} 失败: {e}"))?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let tx_prog = tx.clone();
        let repaint_prog = Arc::clone(repaint);
        let task_source_rel = task.source_rel.clone();
        let tool_label = tool_name.to_string();
        let stdout_handle = thread::spawn(move || {
            let Some(out) = stdout else { return };
            use std::io::BufRead;
            let reader = std::io::BufReader::new(out);
            let mut last_emit = Instant::now();
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim().trim_end_matches('/');
                if trimmed.is_empty()
                    || trimmed.starts_with("sending ")
                    || trimmed.starts_with("building ")
                    || trimmed.starts_with("sent ")
                    || trimmed.starts_with("total size ")
                {
                    continue;
                }
                let sub_rel = if task_source_rel.is_empty() {
                    trimmed.to_string()
                } else {
                    format!("{task_source_rel}/{trimmed}")
                };
                if last_emit.elapsed() >= Duration::from_millis(80) {
                    let _ = tx_prog.send(EngineEvent::TaskProgress {
                        item_fraction: 0.5,
                        detail: format!("{tool_label}: {trimmed}"),
                        active_sub_rel: Some(sub_rel),
                    });
                    repaint_prog();
                    last_emit = Instant::now();
                }
            }
        });
        let stderr_handle = thread::spawn(move || {
            let mut err_text = String::new();
            if let Some(mut err) = stderr {
                let _ = err.read_to_string(&mut err_text);
            }
            err_text
        });

        let _ = tx.send(EngineEvent::TaskProgress {
            item_fraction: 0.5,
            detail: format!("系统 {tool_name} 拷贝中..."),
            active_sub_rel: None,
        });
        repaint();

        let exit_status = loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err("已取消".to_string());
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => thread::sleep(Duration::from_millis(60)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!("等待 {tool_name} 进程出错: {e}"));
                }
            }
        };

        let _ = stdout_handle.join();

        let err_output = stderr_handle.join().unwrap_or_default();
        if !exit_status.success() {
            let detail = err_output.trim();
            return Err(if detail.is_empty() {
                format!("{tool_name} 退出码 {:?}", exit_status.code())
            } else {
                format!("{tool_name} 错误: {detail}")
            });
        }

        Ok(format!("已系统拷贝目录 ({tool_name}): {}", task.rel_display))
    }
}

#[cfg(not(windows))]
fn copy_dir_filtered(
    src_dir: &Path,
    dst_dir: &Path,
    excludes: &[String],
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".to_string());
    }
    fs::create_dir_all(dst_dir).map_err(|e| format!("创建目标目录失败: {e}"))?;
    let read_dir = fs::read_dir(src_dir).map_err(|e| format!("读取目录失败: {e}"))?;

    for entry in read_dir.flatten() {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if matches_exclude_pattern(&name, excludes) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        if ft.is_dir() {
            copy_dir_filtered(&src_path, &dst_path, excludes, config, cancel)?;
        } else {
            if dst_path.exists() && config.conflict_policy == ConflictPolicy::Skip {
                continue;
            }
            let tmp = temp_path_for(&dst_path);
            let _ = fs::remove_file(&tmp);
            fs::copy(&src_path, &tmp).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                format!("拷贝文件失败 ({name}): {e}")
            })?;
            atomic_replace(
                &tmp,
                &dst_path,
                config.conflict_policy == ConflictPolicy::Overwrite,
            )?;
        }
    }
    Ok(())
}

fn execute_create_dir(task: &CopyTask) -> Result<String, String> {
    fs::create_dir_all(&task.dest).map_err(|e| format!("创建目录失败: {e}"))?;
    Ok(format!("已创建空目录: {}", task.rel_display))
}

fn temp_path_for(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".packcopy.tmp");
    PathBuf::from(os)
}

fn atomic_replace(tmp: &Path, dest: &Path, overwrite: bool) -> Result<(), String> {
    if dest.exists() {
        if overwrite {
            // Clear read-only attribute if present (prevents PermissionDenied on Windows)
            if let Ok(meta) = fs::metadata(dest) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(dest, perms);
                }
            }
            fs::remove_file(dest).map_err(|e| format!("删除旧文件失败: {e}"))?;
        } else {
            let _ = fs::remove_file(tmp);
            return Err("目标文件已存在".to_string());
        }
    }
    fs::rename(tmp, dest).map_err(|e| format!("重命名临时文件失败: {e}"))
}

fn execute_copy_file<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
) -> Result<String, String>
where
    F: Fn() + Send + Sync + 'static,
{
    if let Some(parent) = task.dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let tmp_path = temp_path_for(&task.dest);
    let _ = fs::remove_file(&tmp_path);

    let mut src_file = File::open(&task.source).map_err(|e| format!("打开源文件失败: {e}"))?;
    let total_size = src_file
        .metadata()
        .map(|m| m.len())
        .unwrap_or(task.estimated_bytes);
    let mut dst_file =
        File::create(&tmp_path).map_err(|e| format!("创建目标临时文件失败: {e}"))?;

    // 4 MiB sequential buffer — friendly for SMR / HDD throughput
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut copied: u64 = 0;
    let start = Instant::now();
    let mut last_emit = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(dst_file);
            let _ = fs::remove_file(&tmp_path);
            return Err("已取消".to_string());
        }

        let n = src_file
            .read(&mut buf)
            .map_err(|e| format!("读取源文件失败: {e}"))?;
        if n == 0 {
            break;
        }
        dst_file.write_all(&buf[..n]).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("写入目标文件失败: {e}")
        })?;
        copied += n as u64;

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
                item_fraction: frac,
                detail,
                active_sub_rel: None,
            });
            repaint();
            last_emit = Instant::now();
        }
    }

    dst_file.flush().map_err(|e| format!("刷新写入失败: {e}"))?;
    drop(dst_file);

    atomic_replace(
        &tmp_path,
        &task.dest,
        config.conflict_policy == ConflictPolicy::Overwrite,
    )?;

    Ok(format!(
        "已拷贝: {} ({})",
        task.rel_display,
        format_bytes(total_size)
    ))
}

fn execute_compress<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
) -> Result<String, String>
where
    F: Fn() + Send + Sync + 'static,
{
    let target_is_zip = task
        .dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false);

    if target_is_zip || !is_seven_zip_available(&config.seven_zip_path) {
        return execute_compress_zip(task, config, cancel, tx, repaint);
    }

    if let Some(parent) = task.dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let tmp_archive = temp_path_for(&task.dest);
    let _ = fs::remove_file(&tmp_archive);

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

    cmd.arg(&tmp_archive)
        .arg(&task.source)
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

    let stderr_handle = thread::spawn(move || {
        let mut err_text = String::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_string(&mut err_text);
        }
        err_text
    });

    let exit_status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            let _ = fs::remove_file(&tmp_archive);
            return Err("已取消".to_string());
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(60)),
            Err(e) => {
                let _ = child.kill();
                let _ = fs::remove_file(&tmp_archive);
                return Err(format!("等待 7z 进程出错: {e}"));
            }
        }
    };

    let _ = stdout_handle.join();
    let err_output = stderr_handle.join().unwrap_or_default();

    if !exit_status.success() {
        let _ = fs::remove_file(&tmp_archive);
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
        return Err(if detail.is_empty() {
            format!("7z 退出码 {:?} ({code_desc})", exit_status.code())
        } else {
            format!(
                "7z 退出码 {:?} ({code_desc}): {detail}",
                exit_status.code()
            )
        });
    }

    let compressed_size = fs::metadata(&tmp_archive).map(|m| m.len()).unwrap_or(0);
    atomic_replace(
        &tmp_archive,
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

fn execute_compress_zip<F>(
    task: &CopyTask,
    config: &AppConfig,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<EngineEvent>,
    repaint: &Arc<F>,
) -> Result<String, String>
where
    F: Fn() + Send + Sync + 'static,
{
    // If dest was named `.7z` (e.g. from a resumed session when 7z became unavailable), switch to `.zip`
    let dest_path = if task
        .dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false)
    {
        task.dest.clone()
    } else {
        task.dest.with_extension("zip")
    };

    if dest_path.exists() && config.conflict_policy == ConflictPolicy::Skip {
        return Ok(format!("跳过已存在: {}", dest_path.display()));
    }

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let tmp_archive = temp_path_for(&dest_path);
    let _ = fs::remove_file(&tmp_archive);

    let out_file =
        File::create(&tmp_archive).map_err(|e| format!("创建 ZIP 临时文件失败: {e}"))?;
    let mut zip = ZipWriter::new(out_file);

    let level = config.compression_level.min(9);
    let options = if level == 0 {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(level as i64))
    };

    let excludes = config.active_exclude_patterns();
    let mut files_to_pack: Vec<(PathBuf, String, u64)> = Vec::new();
    if task.source.is_dir() {
        let base_name = task
            .source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "archive".to_string());
        collect_zip_entries(&task.source, &base_name, &excludes, cancel, &mut files_to_pack);
    } else {
        let name = task
            .source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let size = fs::metadata(&task.source).map(|m| m.len()).unwrap_or(0);
        files_to_pack.push((task.source.clone(), name, size));
    }

    if cancel.load(Ordering::Relaxed) {
        drop(zip);
        let _ = fs::remove_file(&tmp_archive);
        return Err("已取消".to_string());
    }

    let total_bytes: u64 = files_to_pack.iter().map(|(_, _, sz)| *sz).sum();
    let mut processed_bytes: u64 = 0;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut last_emit = Instant::now();
    let _ = tx.send(EngineEvent::TaskProgress {
        item_fraction: 0.0,
        detail: format!("ZIP 压缩中 0% (0 B / {})", format_bytes(total_bytes)),
        active_sub_rel: None,
    });
    repaint();

    for (abs_path, rel_zip_name, file_size) in &files_to_pack {
        if cancel.load(Ordering::Relaxed) {
            drop(zip);
            let _ = fs::remove_file(&tmp_archive);
            return Err("已取消".to_string());
        }

        // Only set large_file(true) when an individual file itself >= 4 GiB.
        // ZipWriter automatically handles >4 GiB total archive offsets & ZIP64 EOCD
        // without emitting conflicting Zip64 extra fields on small files/directories.
        if abs_path.is_dir() {
            let dir_entry = if rel_zip_name.ends_with('/') {
                rel_zip_name.clone()
            } else {
                format!("{rel_zip_name}/")
            };
            zip.add_directory(dir_entry, options)
                .map_err(|e| format!("写入 ZIP 目录项失败: {e}"))?;
            continue;
        }

        let entry_options = options.large_file(*file_size >= 0xFFFF_FFFF);
        zip.start_file(rel_zip_name, entry_options)
            .map_err(|e| format!("创建 ZIP 文件项失败 ({rel_zip_name}): {e}"))?;

        let mut src =
            File::open(abs_path).map_err(|e| format!("读取源文件失败 ({rel_zip_name}): {e}"))?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(src);
                drop(zip);
                let _ = fs::remove_file(&tmp_archive);
                return Err("已取消".to_string());
            }
            let n = src
                .read(&mut buf)
                .map_err(|e| format!("读取源文件失败 ({rel_zip_name}): {e}"))?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| format!("写入 ZIP 数据失败: {e}"))?;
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

    let mut out_file = zip
        .finish()
        .map_err(|e| format!("完成 ZIP 归档失败: {e}"))?;
    out_file
        .flush()
        .map_err(|e| format!("刷新 ZIP 写入失败: {e}"))?;
    drop(out_file);

    let compressed_size = fs::metadata(&tmp_archive).map(|m| m.len()).unwrap_or(0);
    atomic_replace(
        &tmp_archive,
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

    Ok(format!("已 ZIP 压缩: {} [{}]", task.rel_display, ratio_note))
}

fn collect_zip_entries(
    dir: &Path,
    prefix: &str,
    excludes: &[String],
    cancel: &Arc<AtomicBool>,
    out: &mut Vec<(PathBuf, String, u64)>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    if entries.is_empty() {
        out.push((dir.to_path_buf(), format!("{prefix}/"), 0));
        return;
    }

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !excludes.is_empty() && matches_exclude_pattern(&name, excludes) {
            continue;
        }
        let rel = format!("{prefix}/{name}");
        if ft.is_dir() {
            collect_zip_entries(&path, &rel, excludes, cancel, out);
        } else {
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path, rel, len));
        }
    }
}

#[cfg(windows)]
fn decode_windows_oem(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    const CP_OEMCP: u32 = 1;
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            mb_str: *const u8,
            mb_len: i32,
            wc_str: *mut u16,
            wc_len: i32,
        ) -> i32;
    }
    unsafe {
        let needed = MultiByteToWideChar(
            CP_OEMCP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(
            CP_OEMCP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            wide.as_mut_ptr(),
            needed,
        );
        if written <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        String::from_utf16_lossy(&wide[..written as usize])
    }
}

#[cfg(windows)]
fn extract_robocopy_sub_rel(
    line: &str,
    src_prefix_lower: &str,
    task_source_rel: &str,
) -> Option<String> {
    let norm = line.replace('\\', "/");
    let lower = norm.to_lowercase();
    let idx = lower.find(src_prefix_lower)?;
    let after = &norm[idx + src_prefix_lower.len()..];
    let rel = after.trim().trim_matches('/');
    if rel.is_empty() {
        return None;
    }
    if task_source_rel.is_empty() {
        Some(rel.to_string())
    } else {
        Some(format!("{task_source_rel}/{rel}"))
    }
}

fn extract_latest_percent(bytes: &[u8]) -> Option<u32> {
    for i in (0..bytes.len()).rev() {
        if bytes[i] == b'%' {
            // Support both integer ("42%") and decimal ("42.5%") percentages (e.g. robocopy)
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
    fn test_extract_percent() {
        assert_eq!(extract_latest_percent(b"  5% 12% 48%"), Some(48));
        assert_eq!(extract_latest_percent(b"100%"), Some(100));
        assert_eq!(extract_latest_percent(b"  45.8%"), Some(45));
        assert_eq!(extract_latest_percent(b"no percent here"), None);

        // Regression test: Chinese / non-UTF8 bytes mixed with progress never panic
        let mut mixed = Vec::new();
        mixed.extend_from_slice("  0% + backup\\中文技术资料目录\\长文件名测试".repeat(20).as_bytes());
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
        fs::write(src.join("cold_dir/a.txt"), "hello cold archive ".repeat(200)).unwrap();
        fs::write(src.join("hot_dir/b.txt"), "hello hot file").unwrap();

        let mut tree = scan_source_root(&src).unwrap();
        for node in &mut tree {
            if node.name == "cold_dir" {
                node.set_compress_only(true);
            }
        }

        let tasks = build_copy_plan(&tree, &dst, "7z");
        assert_eq!(tasks.len(), 2);

        let config = AppConfig::default();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        execute_tasks(tasks, config, cancel, tx, || {});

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
        assert!(dst.join("hot_dir/b.txt").is_file());
        assert_eq!(
            fs::read_to_string(dst.join("hot_dir/b.txt")).unwrap(),
            "hello hot file"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_zip_fallback_when_7z_unavailable() {
        let base =
            std::env::temp_dir().join(format!("packcopy_zip_fallback_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(src.join("cold_dir/nested")).unwrap();
        fs::write(src.join("cold_dir/nested/doc.txt"), "zip fallback test ".repeat(100)).unwrap();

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
        execute_tasks(tasks, config, cancel, tx, || {});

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
        execute_tasks(tasks, config, cancel, tx, || {});

        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::AllFinished { failed, .. } = ev {
                assert_eq!(failed, 0);
            }
        }

        // Verify ZIP excluded node_modules and *.tmp
        let file = File::open(dst.join("proj_zip.zip")).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        assert!(archive.by_name("proj_zip/src/main.rs").is_ok());
        assert!(archive.by_name("proj_zip/node_modules/pkg/index.js").is_err());
        assert!(archive.by_name("proj_zip/debug.tmp").is_err());

        // Verify OS directory copy excluded node_modules
        assert!(dst.join("proj_copy/src/app.rs").is_file());
        assert!(!dst.join("proj_copy/node_modules").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
