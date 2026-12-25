use crate::config::{detect_seven_zip, is_seven_zip_available, AppConfig, ConflictPolicy};
use crate::engine::{execute_prepared, CopyTask, EngineEvent, TaskKind, TaskResultStatus};
use crate::i18n::{tr, Lang, LanguageSetting};
use crate::session::{RunOptions, SavedSession};
use crate::tree::{
    build_copy_plan, count_dest_entries, format_bytes, normalize_rel_path, scan_source_root,
    summarize_selection, FileNode,
};
use crate::validation;
use eframe::egui::{self, Color32, RichText};
use egui_phosphor::regular as icon;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestProbe {
    Unset,
    Missing,
    ExistsDir,
    ExistsFile(u64),
    Link,
    Conflict,
    Denied,
    Unavailable,
}

fn probe_dest_path(path: &Path) -> DestProbe {
    use std::io::ErrorKind;
    match fs::symlink_metadata(path) {
        Ok(meta) if crate::validation::is_link(&meta) => DestProbe::Link,
        Ok(meta) if meta.is_dir() => DestProbe::ExistsDir,
        Ok(meta) if meta.is_file() => DestProbe::ExistsFile(meta.len()),
        Ok(_) => DestProbe::Conflict,
        Err(e) => match e.kind() {
            ErrorKind::NotFound => DestProbe::Missing,
            ErrorKind::NotADirectory => DestProbe::Conflict,
            ErrorKind::PermissionDenied => DestProbe::Denied,
            _ => DestProbe::Unavailable,
        },
    }
}

const WARNING: Color32 = Color32::from_rgb(255, 191, 98);
const MUTED: Color32 = Color32::from_rgb(166, 178, 195);

impl DestProbe {
    fn preview(
        self,
        directory: bool,
        policy: ConflictPolicy,
        lang: Lang,
    ) -> (&'static str, Color32) {
        let t = tr(lang);
        let error = Color32::from_rgb(255, 133, 133);
        let normal = Color32::from_rgb(142, 201, 234);
        match self {
            Self::Unset => (t.choose_dest, MUTED),
            Self::Missing => (t.new_output, normal),
            Self::ExistsDir if directory => (t.merge_dir, normal),
            Self::ExistsFile(_) if !directory => match policy {
                ConflictPolicy::Overwrite => (t.will_overwrite, WARNING),
                ConflictPolicy::Skip => (t.skip_existing, MUTED),
            },
            Self::Link => (t.link_blocked, error),
            Self::Denied => (t.access_denied, error),
            Self::Unavailable => (t.unavailable, error),
            Self::ExistsDir | Self::ExistsFile(_) | Self::Conflict => (t.type_conflict, error),
        }
    }
}

pub(crate) fn setup_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(26, 29, 35);
    v.window_fill = Color32::from_rgb(31, 35, 42);
    v.extreme_bg_color = Color32::from_rgb(15, 18, 23);
    v.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(215, 222, 232);
    v.widgets.noninteractive.bg_stroke.color = Color32::from_rgb(58, 65, 76);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(53, 61, 73);
    v.widgets.inactive.fg_stroke.color = Color32::from_rgb(229, 235, 243);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(68, 84, 105);
    ctx.set_visuals(v);
    ctx.style_mut(|style| {
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        style.spacing.interact_size.y = 22.0;
        style.spacing.item_spacing.x = 6.0;
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowRunState {
    Pending,
    InProgress,
    Completed,
    Failed,
}

// Validate and checkpoint the whole plan, but execute only pending indices on resume.
struct TaskQueue {
    snapshot: Arc<Vec<CopyTask>>,
    pending: Option<Vec<usize>>,
}

impl TaskQueue {
    fn new(tasks: Vec<CopyTask>) -> Self {
        Self {
            snapshot: Arc::new(tasks),
            pending: None,
        }
    }

    fn resume(snapshot: Arc<Vec<CopyTask>>, completed: &HashSet<String>) -> Self {
        let pending = (!completed.is_empty()).then(|| {
            snapshot
                .iter()
                .enumerate()
                .filter(|(_, task)| !completed.contains(&task.source_rel))
                .map(|(i, _)| i)
                .collect()
        });
        Self { snapshot, pending }
    }

    fn len(&self) -> usize {
        self.pending.as_ref().map_or(self.snapshot.len(), Vec::len)
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = &CopyTask> + Clone {
        (0..self.len())
            .map(|i| &self.snapshot[self.pending.as_ref().map_or(i, |indices| indices[i])])
    }
}

struct PreviewOptions {
    policy: ConflictPolicy,
    verify: bool,
    excludes: Vec<String>,
}

impl From<&AppConfig> for PreviewOptions {
    fn from(config: &AppConfig) -> Self {
        Self {
            policy: config.conflict_policy,
            verify: config.verify_copies,
            excludes: config.active_exclude_patterns(),
        }
    }
}

struct PendingRun {
    tasks: TaskQueue,
    config: AppConfig,
    resume_completed: Option<HashSet<String>>,
    result: Receiver<Result<validation::OutputGuard, String>>,
}

pub struct PackCopyApp {
    pending_run: Option<PendingRun>,
    skipped_links: usize,
    config: AppConfig,
    source_path: String,
    dest_path: String,

    source_tree: Vec<FileNode>,
    scanned_source_path: String,
    dest_entry_count: usize,
    dest_probe_cache: HashMap<PathBuf, DestProbe>,
    scanning_source: bool,
    scan_rx: Option<Receiver<Result<Vec<FileNode>, String>>>,

    show_settings: bool,
    settings_draft: AppConfig,
    seven_zip_ok: bool,
    draft_seven_zip_ok: bool,

    is_running: bool,
    cancel_flag: Arc<AtomicBool>,
    engine_rx: Option<Receiver<EngineEvent>>,
    worker_handle: Option<thread::JoinHandle<()>>,
    total_tasks: usize,
    completed_tasks: usize,
    current_task_label: String,
    current_task_detail: String,
    current_item_fraction: f32,
    current_source_rel: Option<String>,
    current_sub_rel: Option<String>,
    in_run_done_subdirs: HashSet<String>,
    current_task_kind: Option<TaskKind>,
    run_started_at: Option<Instant>,
    last_elapsed_secs: u64,
    logs: Vec<String>,
    log_open: bool,
    status_banner: Option<(String, bool)>,

    pending_restore_session: Option<Arc<SavedSession>>,
    resumable_session: Option<SavedSession>,
    active_tasks_snapshot: Arc<Vec<CopyTask>>,
    checkpoint: Option<thread::JoinHandle<Result<(), String>>>,
    checkpoint_at: Instant,
    progress_dirty: bool,
    run_options: Option<RunOptions>,
    save_error: Option<String>,
    completed_rel_paths: HashSet<String>,
    failed_rel_paths: HashSet<String>,
    auto_scan_done: bool,
}

impl PackCopyApp {
    pub fn new() -> Self {
        let config = AppConfig::load();
        let seven_zip_ok = is_seven_zip_available(&config.seven_zip_path);
        let saved_session = SavedSession::load();

        let source_path = saved_session
            .as_ref()
            .map(|s| s.source_path.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| config.last_source.clone());
        let dest_path = saved_session
            .as_ref()
            .map(|s| s.dest_path.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| config.last_dest.clone());

        let resumable_session = saved_session
            .as_ref()
            .filter(|s| s.in_progress && !s.saved_tasks.is_empty())
            .cloned();

        let completed_rel_paths: HashSet<String> = saved_session
            .as_ref()
            .map(|s| {
                if s.in_progress {
                    s.verified_completed()
                } else {
                    s.completed_paths.iter().cloned().collect()
                }
            })
            .unwrap_or_default();

        let settings_draft = config.clone();

        let mut app = Self {
            config,
            source_path,
            dest_path,
            source_tree: Vec::new(),
            scanned_source_path: String::new(),
            dest_entry_count: 0,
            dest_probe_cache: HashMap::new(),
            scanning_source: false,
            scan_rx: None,
            show_settings: false,
            settings_draft,
            seven_zip_ok,
            draft_seven_zip_ok: seven_zip_ok,
            is_running: false,
            pending_run: None,
            skipped_links: 0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            engine_rx: None,
            worker_handle: None,
            total_tasks: 0,
            completed_tasks: 0,
            current_task_label: String::new(),
            current_task_detail: String::new(),
            current_item_fraction: 0.0,
            current_source_rel: None,
            current_sub_rel: None,
            in_run_done_subdirs: HashSet::new(),
            current_task_kind: None,
            run_started_at: None,
            last_elapsed_secs: 0,
            logs: Vec::new(),
            log_open: false,
            status_banner: None,
            pending_restore_session: saved_session.map(Arc::new),
            resumable_session,
            active_tasks_snapshot: Arc::default(),
            checkpoint: None,
            checkpoint_at: Instant::now(),
            progress_dirty: false,
            run_options: None,
            save_error: None,
            completed_rel_paths,
            failed_rel_paths: HashSet::new(),
            auto_scan_done: false,
        };

        if !app.dest_path.is_empty() {
            app.dest_entry_count = count_dest_entries(Path::new(&app.dest_path));
        }
        app
    }

    fn lang(&self) -> Lang {
        self.config.effective_lang()
    }

    fn finish_checkpoint(&mut self) {
        if let Some(handle) = self.checkpoint.take() {
            self.save_error = handle
                .join()
                .unwrap_or_else(|_| Err("Session writer stopped".into()))
                .err();
        }
    }

    fn current_session(&self, in_progress: bool) -> SavedSession {
        let tasks = if in_progress {
            self.active_tasks_snapshot.clone()
        } else {
            Arc::default()
        };
        let mut session = SavedSession::capture_from_tree(
            self.source_path.trim(),
            self.dest_path.trim(),
            &self.source_tree,
            &self.completed_rel_paths,
            in_progress,
            tasks,
        );
        if in_progress {
            session.run_options.clone_from(&self.run_options);
        }
        session
    }

    fn save_current_session(&mut self, in_progress: bool) {
        self.finish_checkpoint();
        self.progress_dirty = false;
        if self.source_path.trim().is_empty() || self.scanned_source_path != self.source_path.trim()
        {
            return;
        }
        let session = self.current_session(in_progress);
        self.save_error = session.save().err();
        self.checkpoint_at = Instant::now();
        if in_progress && !self.is_running {
            self.resumable_session = Some(session);
        }
    }

    fn poll_checkpoint(&mut self, ctx: &egui::Context) {
        if self.checkpoint.as_ref().is_some_and(|h| h.is_finished()) {
            self.finish_checkpoint();
        }
        if self.progress_dirty && self.checkpoint.is_none() {
            let wait = Duration::from_secs(2).saturating_sub(self.checkpoint_at.elapsed());
            if !wait.is_zero() {
                ctx.request_repaint_after(wait);
                return;
            }
            let snapshot = self.current_session(true);
            self.progress_dirty = false;
            self.checkpoint_at = Instant::now();
            self.checkpoint = Some(thread::spawn(move || snapshot.save()));
        }
        if self.checkpoint.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn start_scan_source(&mut self, ctx: &egui::Context) {
        let t = tr(self.lang());
        let trimmed = self.source_path.trim().to_string();
        if trimmed.is_empty() {
            self.status_banner = Some((t.err_select_source.to_string(), true));
            return;
        }
        if !self.scanned_source_path.is_empty() && self.scanned_source_path != trimmed {
            self.completed_rel_paths.clear();
            self.failed_rel_paths.clear();
            self.dest_probe_cache.clear();
        }
        if self.scanned_source_path == trimmed {
            self.pending_restore_session = Some(Arc::new(self.current_session(false)));
        }
        // Only a successful scan can authorize execution for this input.
        self.scanned_source_path.clear();
        self.source_tree.clear();
        self.config.last_source = trimmed.clone();
        let _ = self.config.save();

        self.scanning_source = true;
        self.status_banner = Some((
            match self.lang() {
                Lang::Zh => format!("正在扫描源目录: {trimmed} ..."),
                Lang::En => format!("Scanning source folder: {trimmed} ..."),
            },
            false,
        ));

        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);
        let ctx_clone = ctx.clone();
        // Keep a shared copy available for retry if the scan fails or is superseded.
        let restore = self.pending_restore_session.clone();

        thread::spawn(move || {
            let root = Path::new(&trimmed);
            let res = scan_source_root(root).map(|mut nodes| {
                if let Some(session) = restore.filter(|s| s.source_path.trim() == trimmed) {
                    session.apply_to_tree(root, &mut nodes);
                }
                nodes
            });
            let _ = tx.send(res);
            ctx_clone.request_repaint();
        });
    }

    fn clear_destination_state(&mut self) {
        self.completed_rel_paths.clear();
        self.failed_rel_paths.clear();
        self.dest_probe_cache.clear();
        self.dest_entry_count = 0;
    }

    fn refresh_dest(&mut self) {
        self.dest_probe_cache.clear();
        let trimmed = self.dest_path.trim();
        if trimmed.is_empty() {
            self.dest_entry_count = 0;
            return;
        }
        self.config.last_dest = trimmed.to_string();
        let _ = self.config.save();
        self.dest_entry_count = count_dest_entries(&PathBuf::from(trimmed));
    }

    fn active_archive_ext(&self) -> &'static str {
        if self.seven_zip_ok {
            "7z"
        } else {
            "zip"
        }
    }

    fn start_execution(&mut self, ctx: &egui::Context) {
        let t = tr(self.lang());
        let src_trimmed = self.source_path.trim();
        let dest_trimmed = self.dest_path.trim();
        if self.scanning_source || src_trimmed.is_empty() || src_trimmed != self.scanned_source_path
        {
            self.status_banner = Some((t.err_rescan.into(), true));
            return;
        }
        if let Some(err) = self.source_tree.iter().find_map(FileNode::scan_error) {
            self.status_banner = Some((err.to_owned(), true));
            return;
        }
        if dest_trimmed.is_empty() {
            self.status_banner = Some((t.err_select_dest.to_string(), true));
            return;
        }
        if self.source_tree.is_empty() {
            self.status_banner = Some((t.err_empty_source.to_string(), true));
            return;
        }

        self.seven_zip_ok = is_seven_zip_available(&self.config.seven_zip_path);
        let dest_root = PathBuf::from(dest_trimmed);
        let tasks = build_copy_plan(&self.source_tree, &dest_root, self.active_archive_ext());
        if tasks.is_empty() {
            self.status_banner = Some((t.err_nothing_selected.to_string(), true));
            return;
        }

        self.launch_tasks(ctx, TaskQueue::new(tasks), self.config.clone(), None);
    }

    fn resume_saved_session(&mut self, ctx: &egui::Context) {
        let t = tr(self.lang());
        let Some(mut session) = self.resumable_session.clone() else {
            return;
        };
        if self.scanning_source
            || self.scanned_source_path.is_empty()
            || self.scanned_source_path != session.source_path
            || self.source_path.trim() != session.source_path
            || self.dest_path.trim() != session.dest_path
        {
            self.status_banner = Some((
                format!(
                    "{}  {} → {}",
                    t.err_rescan, session.source_path, session.dest_path
                ),
                true,
            ));
            return;
        }
        session.mark_repairs();
        let completed = session.verified_completed();
        let remaining_tasks = TaskQueue::resume(session.saved_tasks, &completed);

        if remaining_tasks.len() == 0 {
            self.completed_rel_paths = completed;
            self.resumable_session = None;
            self.status_banner = Some((t.msg_all_already_done.to_string(), false));
            self.save_current_session(false);
            return;
        }

        let skipped_before = remaining_tasks.snapshot.len() - remaining_tasks.len();
        if skipped_before > 0 {
            self.logs.push(match self.lang() {
                Lang::Zh => format!(
                    "断点续传：已直接跳过之前完成的 {} 项，剩余 {} 项。",
                    skipped_before,
                    remaining_tasks.len()
                ),
                Lang::En => format!(
                    "Resume: skipped {} previously completed items, {} remaining.",
                    skipped_before,
                    remaining_tasks.len()
                ),
            });
        }

        let mut resume_config = self.config.clone();
        if let Some(options) = &session.run_options {
            options.apply(&mut resume_config);
        } else {
            resume_config.conflict_policy = ConflictPolicy::Skip;
        }
        self.launch_tasks(ctx, remaining_tasks, resume_config, Some(completed));
    }

    fn begin_run(
        &mut self,
        config: &AppConfig,
        plan: Arc<Vec<CopyTask>>,
        completed: HashSet<String>,
        save: impl FnOnce(&SavedSession) -> Result<(), String>,
    ) -> Result<(), String> {
        // An unwritable session directory must not silently cost the user the
        // previous resume plan. Publish the snapshot before starting any writes.
        self.finish_checkpoint();
        let mut session = SavedSession::capture_from_tree(
            self.source_path.trim(),
            self.dest_path.trim(),
            &self.source_tree,
            &completed,
            true,
            plan.clone(),
        );
        session.run_options = Some(RunOptions::capture(config));
        save(&session)?;
        self.run_options = session.run_options;
        self.completed_rel_paths = completed;
        self.active_tasks_snapshot = plan;
        self.resumable_session = None;
        self.progress_dirty = false;
        self.save_error = None;
        self.checkpoint_at = Instant::now();
        Ok(())
    }

    fn launch_tasks(
        &mut self,
        ctx: &egui::Context,
        tasks: TaskQueue,
        config: AppConfig,
        resume_completed: Option<HashSet<String>>,
    ) {
        let lang = config.effective_lang();
        let t = tr(lang);
        let needs_compress = tasks.iter().any(|t| t.kind == TaskKind::Compress);
        // New plans already checked availability when choosing the archive extension.
        if resume_completed.is_some() && needs_compress {
            self.seven_zip_ok = is_seven_zip_available(&config.seven_zip_path);
        }
        if needs_compress
            && tasks.iter().any(|task| {
                task.kind == TaskKind::Compress
                    && task
                        .dest
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("7z"))
            })
        {
            if !self.seven_zip_ok {
                self.status_banner = Some((t.err_missing_7z.into(), true));
                return;
            }
            if let Err(err) = config.validate_7z_args() {
                self.status_banner = Some((err, true));
                return;
            }
        } else if needs_compress && !self.seven_zip_ok {
            self.logs.push(t.msg_zip_fallback_log.to_string());
        }

        // Keep the previous queue and its durable snapshot until physical
        // validation succeeds. Cancel/close during preflight is a no-op on disk.
        let src = PathBuf::from(self.source_path.trim());
        let dst = PathBuf::from(self.dest_path.trim());
        let plan = tasks.snapshot.clone();
        let patterns = config.active_exclude_patterns();
        let (tx, result) = mpsc::channel();
        self.cancel_flag.store(false, Ordering::Relaxed);
        let cancel = self.cancel_flag.clone();
        let wake = ctx.clone();
        self.total_tasks = tasks.len();
        self.pending_run = Some(PendingRun {
            tasks,
            config,
            resume_completed,
            result,
        });
        self.is_running = true;
        self.completed_tasks = 0;
        self.current_item_fraction = 0.0;
        self.last_elapsed_secs = 0;
        self.current_task_label = match lang {
            Lang::Zh => "正在检查目标路径",
            Lang::En => "Checking destination paths",
        }
        .into();
        self.current_task_detail.clear();
        self.status_banner = None;
        thread::spawn(move || {
            let check = || {
                if validation::nested(&src, &dst, &plan).map_err(|e| e.to_string())? {
                    return Err(t.err_nested_dest.into());
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".into());
                }
                if let Some(path) = validation::collision(&plan, &patterns) {
                    return Err(format!("{} {}", t.err_conflict, path.display()));
                }
                validation::OutputGuard::prepare(&src, &dst, &plan, &patterns, &cancel)
            };
            let _ = tx.send(check());
            wake.request_repaint();
        });
    }

    fn poll_preflight(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending_run else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Preflight stopped".into()),
        };
        let PendingRun {
            tasks,
            config,
            resume_completed,
            ..
        } = self.pending_run.take().unwrap();
        let lang = config.effective_lang();
        let t = tr(lang);
        let cancelled = self.cancel_flag.load(Ordering::Relaxed);
        let guard = match result {
            Ok(guard) if !cancelled => guard,
            other => {
                self.is_running = false;
                let message = if cancelled {
                    match lang {
                        Lang::Zh => "已取消检查",
                        Lang::En => "Check cancelled",
                    }
                    .to_string()
                } else {
                    other.err().unwrap_or_default()
                };
                self.current_task_label = message.clone();
                self.status_banner = Some((message, !cancelled));
                return;
            }
        };
        let is_resume = resume_completed.is_some();
        if let Err(err) = self.begin_run(
            &config,
            tasks.snapshot.clone(),
            resume_completed.unwrap_or_default(),
            SavedSession::save,
        ) {
            self.is_running = false;
            self.save_error = Some(err);
            self.current_task_label = match lang {
                Lang::Zh => "未能保存任务计划，未开始写入。请检查空间和权限后重试。",
                Lang::En => "Could not save the plan. No copying started. Check space and permissions, then retry.",
            }.into();
            self.status_banner = Some((self.current_task_label.clone(), true));
            return;
        }
        self.skipped_links = 0;
        self.failed_rel_paths.clear();
        self.current_source_rel = None;
        self.current_sub_rel = None;
        self.in_run_done_subdirs.clear();
        self.is_running = true;
        self.run_started_at = Some(Instant::now());
        self.last_elapsed_secs = 0;
        self.cancel_flag.store(false, Ordering::Relaxed);
        self.total_tasks = tasks.len();
        self.completed_tasks = 0;
        self.current_item_fraction = 0.0;
        self.current_task_label = if is_resume {
            t.msg_resuming.to_string()
        } else {
            t.msg_preparing.to_string()
        };
        self.current_task_detail.clear();
        self.status_banner = None;
        self.logs.push(match lang {
            Lang::Zh => format!(
                "=== {}：共 {} 项，目标目录 {} ===",
                if is_resume {
                    "断点续传"
                } else {
                    "开始任务"
                },
                tasks.len(),
                self.dest_path.trim()
            ),
            Lang::En => format!(
                "=== {}: {} items -> {} ===",
                if is_resume { "Resuming" } else { "Started" },
                tasks.len(),
                self.dest_path.trim()
            ),
        });

        let (tx, rx) = mpsc::channel();
        self.engine_rx = Some(rx);
        let cancel = Arc::clone(&self.cancel_flag);
        let ctx_clone = ctx.clone();

        self.worker_handle = Some(thread::spawn(move || {
            execute_prepared(tasks.iter(), guard, config, cancel, tx, move || {
                ctx_clone.request_repaint();
            });
        }));
    }

    fn poll_background(&mut self) {
        let lang = self.lang();
        if let Some(rx) = &self.scan_rx {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(match lang {
                    Lang::Zh => "扫描意外中断，请重新扫描。",
                    Lang::En => "Scan stopped unexpectedly. Scan again to retry.",
                }
                .into())),
            };
            if let Some(result) = result {
                self.scanning_source = false;
                self.scan_rx = None;
                match result {
                    Ok(nodes) => {
                        let count = nodes.len();
                        let restored_msg = self
                            .pending_restore_session
                            .take()
                            .is_some_and(|s| s.source_path.trim() == self.source_path.trim());
                        self.scanned_source_path = self.source_path.trim().to_owned();
                        self.source_tree = nodes;
                        self.status_banner = Some((
                            match (self.lang(), restored_msg) {
                                (Lang::Zh, true) => {
                                    format!("扫描完成（顶层 {count} 项），已自动恢复上次勾选状态。")
                                }
                                (Lang::Zh, false) => {
                                    format!("扫描完成，顶层共 {count} 个项目。")
                                }
                                (Lang::En, true) => {
                                    format!("Scan complete ({count} top-level items); restored previous selection.")
                                }
                                (Lang::En, false) => {
                                    format!("Scan complete ({count} top-level items).")
                                }
                            },
                            false,
                        ));
                    }
                    Err(e) => {
                        self.source_tree.clear();
                        self.status_banner = Some((e, true));
                    }
                }
            }
        }

        let mut finished_info: Option<(bool, usize)> = None;
        let mut need_refresh_dest = false;
        let mut need_save_progress = false;
        if let Some(rx) = &self.engine_rx {
            loop {
                let ev = match rx.try_recv() {
                    Ok(ev) => ev,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        // Drain queued completions first. Without AllFinished the
                        // remaining plan must stay resumable, even on shutdown.
                        let msg = match lang {
                            Lang::Zh => "复制线程意外停止，未完成的任务可续传。",
                            Lang::En => {
                                "Worker stopped unexpectedly. Resume to retry unfinished tasks."
                            }
                        };
                        if let Some(rel) = self.current_source_rel.take() {
                            self.failed_rel_paths.insert(rel);
                        }
                        self.current_task_label = msg.into();
                        self.logs.push(msg.into());
                        self.status_banner = Some((msg.into(), true));
                        self.dest_probe_cache.clear();
                        finished_info = Some((true, 0));
                        break;
                    }
                };
                match ev {
                    EngineEvent::Started {
                        total_tasks,
                        total_bytes,
                    } => {
                        self.total_tasks = total_tasks;
                        self.logs.push(match self.lang() {
                            Lang::Zh => format!(
                                "任务队列已启动：{} 项，预计数据量 {}",
                                total_tasks,
                                format_bytes(total_bytes)
                            ),
                            Lang::En => format!(
                                "Task queue started: {} items ({})",
                                total_tasks,
                                format_bytes(total_bytes)
                            ),
                        });
                    }
                    EngineEvent::TaskStarted {
                        label,
                        source_rel,
                        kind,
                    } => {
                        self.current_task_label = label;
                        self.current_item_fraction = 0.0;
                        self.current_task_detail.clear();
                        self.current_source_rel = if source_rel.is_empty() {
                            None
                        } else {
                            Some(source_rel)
                        };
                        self.current_sub_rel = None;
                        self.in_run_done_subdirs.clear();
                        self.current_task_kind = Some(kind);
                    }
                    EngineEvent::TaskProgress {
                        item_fraction,
                        detail,
                        active_sub_rel,
                    } => {
                        self.current_item_fraction = item_fraction;
                        self.current_task_detail = detail;
                        if let Some(new_sub) = active_sub_rel {
                            // If the directory walker moved to a new sibling subdir under current_source_rel,
                            // mark the previous sibling subdir as completed in-run!
                            if let (Some(parent), Some(prev_sub)) = (
                                self.current_source_rel.as_deref(),
                                self.current_sub_rel.as_deref(),
                            ) {
                                if let (Some(prev_child), Some(new_child)) = (
                                    first_child_under(parent, prev_sub),
                                    first_child_under(parent, &new_sub),
                                ) {
                                    if prev_child != new_child {
                                        self.dest_probe_cache.remove(
                                            &Path::new(self.dest_path.trim()).join(&prev_child),
                                        );
                                        self.in_run_done_subdirs.insert(prev_child);
                                        self.logs.push(match self.lang() {
                                            Lang::Zh => format!("  ↳ 拷贝子目录: {new_child}"),
                                            Lang::En => {
                                                format!("  ↳ Copying subfolder: {new_child}")
                                            }
                                        });
                                    }
                                }
                            } else if let Some(parent) = self.current_source_rel.as_deref() {
                                if let Some(first_child) = first_child_under(parent, &new_sub) {
                                    self.logs.push(match self.lang() {
                                        Lang::Zh => format!("  ↳ 拷贝子目录: {first_child}"),
                                        Lang::En => format!("  ↳ Copying subfolder: {first_child}"),
                                    });
                                }
                            }
                            self.current_sub_rel = Some(new_sub);
                        }
                    }
                    EngineEvent::TaskFinished {
                        status,
                        source_rel,
                        dest,
                    } => {
                        self.completed_tasks += 1;
                        self.current_task_kind = None;
                        self.current_item_fraction = 1.0;
                        if self.current_source_rel.as_deref() == Some(source_rel.as_str()) {
                            self.current_source_rel = None;
                            self.current_sub_rel = None;
                            self.in_run_done_subdirs.clear();
                        }
                        if status == TaskResultStatus::Succeeded {
                            if !source_rel.is_empty() {
                                self.failed_rel_paths.remove(&source_rel);
                                self.completed_rel_paths.insert(source_rel);
                                need_save_progress = true;
                            }
                            // Only the output and newly created parents can change.
                            for path in dest.ancestors() {
                                self.dest_probe_cache.remove(path);
                            }
                        } else if status == TaskResultStatus::Failed && !source_rel.is_empty() {
                            self.failed_rel_paths.insert(source_rel);
                        }
                    }
                    EngineEvent::AllFinished {
                        succeeded,
                        skipped,
                        failed,
                        cancelled,
                        stopped,
                    } => {
                        finished_info = Some((cancelled, failed));
                        self.current_item_fraction = if cancelled || stopped.is_some() {
                            self.current_item_fraction
                        } else {
                            1.0
                        };
                        let mut summary = match (self.lang(), cancelled) {
                            (Lang::Zh, true) => format!(
                                "任务已取消：成功 {succeeded}，跳过 {skipped}，失败 {failed}（下次可点击续传）"
                            ),
                            (Lang::Zh, false) => format!(
                                "全部完成：成功 {succeeded}，跳过 {skipped}，失败 {failed}"
                            ),
                            (Lang::En, true) => format!(
                                "Cancelled: {succeeded} succeeded, {skipped} skipped, {failed} failed (can resume later)"
                            ),
                            (Lang::En, false) => format!(
                                "Finished: {succeeded} succeeded, {skipped} skipped, {failed} failed"
                            ),
                        };
                        if let Some(reason) = stopped {
                            let remaining = self.total_tasks.saturating_sub(self.completed_tasks);
                            summary = match lang {
                                Lang::Zh => format!(
                                    "任务已停止，失败 {failed}，未执行 {remaining}。{}",
                                    reason.hint(lang)
                                ),
                                Lang::En => format!(
                                    "Stopped. {failed} failed, {remaining} pending. {}",
                                    reason.hint(lang)
                                ),
                            };
                        }
                        if self.skipped_links > 0 {
                            summary.push_str(&match lang {
                                Lang::Zh => format!(" · 跳过链接 {}", self.skipped_links),
                                Lang::En => format!(" · Links skipped: {}", self.skipped_links),
                            });
                        }
                        self.current_task_label = summary.clone();
                        self.logs.push(format!("=== {summary} ==="));
                        self.status_banner = Some((summary, failed > 0));
                        need_refresh_dest = stopped.is_none();
                        break;
                    }
                    EngineEvent::LinkSkipped(path) => {
                        self.skipped_links += 1;
                        self.logs.push(match lang {
                            Lang::Zh => format!("跳过链接（不跟随）：{}", path.display()),
                            Lang::En => format!("Link skipped (not followed): {}", path.display()),
                        });
                        if self.logs.len() > 500 {
                            self.logs.remove(0);
                        }
                    }
                    EngineEvent::Log(line) => {
                        self.logs.push(line);
                        if self.logs.len() > 500 {
                            let drain = self.logs.len() - 500;
                            self.logs.drain(0..drain);
                        }
                    }
                }
            }
        }
        if let Some((cancelled, failed)) = finished_info {
            self.is_running = false;
            if let Some(started) = self.run_started_at.take() {
                self.last_elapsed_secs = started.elapsed().as_secs();
            }
            self.current_source_rel = None;
            self.current_sub_rel = None;
            self.in_run_done_subdirs.clear();
            self.current_task_kind = None;
            self.current_task_detail.clear();
            self.engine_rx = None;
            if let Some(handle) = self.worker_handle.take() {
                let _ = handle.join();
            }
            if !cancelled && failed == 0 {
                self.active_tasks_snapshot = Arc::default();
                self.save_current_session(false);
            } else {
                // Keep session marked in_progress so user can resume cleanly
                self.save_current_session(true);
            }
        } else if need_save_progress {
            self.progress_dirty = true;
        }
        if need_refresh_dest {
            self.refresh_dest();
        }
    }

    fn start_hint(&self, has_selection: bool) -> Option<&'static str> {
        let t = tr(self.lang());
        if self.scanning_source {
            Some(t.scanning_label)
        } else if self.source_path.trim().is_empty() {
            Some(t.err_select_source)
        } else if self.source_path.trim() != self.scanned_source_path {
            Some(t.err_rescan)
        } else if self.source_tree.is_empty() {
            Some(t.err_empty_source)
        } else if self.dest_path.trim().is_empty() {
            Some(t.err_select_dest)
        } else if !has_selection {
            Some(t.err_nothing_selected)
        } else {
            None
        }
    }

    fn preview_options(&self) -> PreviewOptions {
        if let Some(run) = &self.pending_run {
            return PreviewOptions::from(&run.config);
        }
        if self.is_running {
            if let Some(options) = &self.run_options {
                let mut config = self.config.clone();
                options.apply(&mut config);
                return PreviewOptions::from(&config);
            }
        }
        PreviewOptions::from(&self.config)
    }

    fn render_top_bar(&mut self, ctx: &egui::Context, preview: &PreviewOptions) {
        let lang = self.lang();
        let t = tr(lang);
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let summary = summarize_selection(&self.source_tree);
                let hint = self.start_hint(summary.copy_items != 0 || summary.compress_items != 0);

                if !self.is_running {
                    let start_btn = egui::Button::new(
                        RichText::new(format!("{} {}", icon::PLAY, t.start_btn))
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(38, 128, 72));
                    if ui
                        .add_enabled(hint.is_none(), start_btn)
                        .on_disabled_hover_text(hint.unwrap_or_default())
                        .clicked()
                    {
                        self.start_execution(ctx);
                    }
                } else {
                    let cancel_btn = egui::Button::new(
                        RichText::new(format!("{} {}", icon::STOP, t.cancel_btn))
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(196, 56, 56));
                    if ui.add(cancel_btn).clicked() {
                        self.cancel_flag.store(true, Ordering::Relaxed);
                        self.status_banner = Some((t.canceling_banner.to_string(), false));
                    }
                }

                if ui
                    .add_enabled(
                        !self.is_running,
                        egui::Button::new(format!("{} {}", icon::GEAR, t.settings_btn)),
                    )
                    .clicked()
                {
                    self.settings_draft = self.config.clone();
                    self.draft_seven_zip_ok =
                        is_seven_zip_available(&self.settings_draft.seven_zip_path);
                    self.show_settings = true;
                }

                ui.separator();
                let config = &self.config;
                let overwrite = preview.policy == ConflictPolicy::Overwrite;
                let policy = if overwrite {
                    match lang {
                        Lang::En => "Overwrite existing",
                        Lang::Zh => "同名覆盖",
                    }
                } else {
                    match lang {
                        Lang::En => "Skip existing",
                        Lang::Zh => "同名跳过",
                    }
                };
                ui.colored_label(
                    if overwrite { WARNING } else { MUTED },
                    RichText::new(policy).strong(),
                )
                .on_hover_text(t.settings_conflict_header);
                let verify = match (lang, preview.verify) {
                    (Lang::Zh, true) => "BLAKE3 开",
                    (Lang::Zh, false) => "BLAKE3 关",
                    (Lang::En, true) => "BLAKE3 on",
                    (Lang::En, false) => "BLAKE3 off",
                };
                ui.label(verify).on_hover_text(t.verify_hint);
                let excludes = &preview.excludes;
                ui.label(format!("{} {}", t.exclude_badge, excludes.len()))
                    .on_hover_text(format!(
                        "{}\n{}",
                        t.exclude_tooltip_header,
                        excludes.join("\n")
                    ));
                ui.separator();
                ui.label(format!(
                    "{} {}  ·  {} {}",
                    t.top_summary_copy,
                    summary.copy_items,
                    t.top_summary_compress,
                    summary.compress_items
                ))
                .on_hover_text(t.selected_hint);
                if self.seven_zip_ok {
                    let solid = if config.solid_archive {
                        t.solid_on
                    } else {
                        t.solid_off
                    };
                    ui.colored_label(
                        MUTED,
                        format!("7z mx={} {}", config.compression_level, solid),
                    );
                } else {
                    ui.colored_label(
                        WARNING,
                        format!("{} {}", t.zip_fallback_badge, config.compression_level),
                    );
                }
                if let Some(reason) = hint.filter(|_| !self.is_running) {
                    ui.colored_label(MUTED, reason);
                }
            });

            if let Some(session) = &self.resumable_session {
                if !self.is_running {
                    let policy = session.resume_policy();
                    let label = match policy {
                        ConflictPolicy::Overwrite => t.settings_conflict_overwrite,
                        ConflictPolicy::Skip => t.skip_label,
                    };
                    let mut detail = match lang {
                        Lang::Zh => {
                            format!("续传目标 {}  ·  冲突策略：{}", session.dest_path, label)
                        }
                        Lang::En => {
                            format!("Resume to {}  ·  On conflict: {}", session.dest_path, label)
                        }
                    };
                    let verify = session
                        .run_options
                        .as_ref()
                        .map_or(self.config.verify_copies, |o| o.verify_copies);
                    detail.push_str(match (lang, verify) {
                        (Lang::Zh, true) => "  ·  BLAKE3 校验开启",
                        (Lang::Zh, false) => "  ·  BLAKE3 校验关闭",
                        (Lang::En, true) => "  ·  BLAKE3 on",
                        (Lang::En, false) => "  ·  BLAKE3 off",
                    });
                    let task_count = session.saved_tasks.len();
                    ui.add_space(4.0);
                    ui.colored_label(
                        if policy == ConflictPolicy::Overwrite {
                            Color32::from_rgb(240, 160, 60)
                        } else {
                            ui.visuals().text_color()
                        },
                        detail,
                    );
                    ui.horizontal_wrapped(|ui| {
                        let resume_text = match lang {
                            Lang::Zh => format!(
                                "{} 续传（共 {task_count} 项，已完成目录仅补缺）",
                                icon::ARROWS_CLOCKWISE
                            ),
                            Lang::En => format!(
                                "{} Resume ({task_count} tasks, fill gaps in completed folders)",
                                icon::ARROWS_CLOCKWISE
                            ),
                        };
                        let resume_btn = egui::Button::new(
                            RichText::new(resume_text).strong().color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(35, 115, 195));
                        if ui.add_enabled(!self.scanning_source, resume_btn).clicked() {
                            self.resume_saved_session(ctx);
                        }
                        if ui.button(t.ignore_btn).clicked() {
                            self.resumable_session = None;
                            self.completed_rel_paths.clear();
                            self.save_current_session(false);
                        }
                    });
                }
            }

            if let Some(err) = &self.save_error {
                ui.colored_label(Color32::RED, format!("{} {err}", t.err_save));
            }
            if let Some((msg, is_err)) = &self.status_banner {
                ui.add_space(2.0);
                let color = if *is_err {
                    Color32::from_rgb(220, 75, 75)
                } else {
                    Color32::from_rgb(65, 165, 105)
                };
                ui.label(RichText::new(msg).color(color));
            }
            ui.add_space(4.0);
        });
    }

    fn total_fraction(&self) -> f32 {
        if self.total_tasks == 0 {
            return 0.0;
        }
        // Directory progress describes one child, not the entire directory.
        let partial = match self.current_task_kind {
            None | Some(TaskKind::CopyDir) => 0.0,
            Some(_) => self.current_item_fraction,
        };
        ((self.completed_tasks as f32 + partial) / self.total_tasks as f32).clamp(0.0, 1.0)
    }

    fn render_bottom_panel(&mut self, ctx: &egui::Context) {
        let t = tr(self.lang());
        let expanded = self.log_open;
        let running = self.is_running;
        let height = if running { 90.0 } else { 32.0 };
        let panel =
            egui::TopBottomPanel::bottom(egui::Id::new(("bottom_panel", running, expanded)));
        let panel = if expanded {
            panel
                .resizable(true)
                .default_height(height + 120.0)
                .min_height(height + 44.0)
        } else {
            panel.exact_height(height)
        };
        panel.show(ctx, |ui| {
            let bar = |frac: f32| {
                let progress = egui::ProgressBar::new(frac);
                if frac <= 0.0 {
                    progress.fill(Color32::TRANSPARENT)
                } else {
                    progress
                }
            };
            let total_frac = self.total_fraction();

            let elapsed_secs = self
                .run_started_at
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(self.last_elapsed_secs);
            let elapsed_suffix = if self.total_tasks > 0 && (self.is_running || elapsed_secs > 0) {
                format!(" — {} {}", t.elapsed_label, format_duration(elapsed_secs))
            } else {
                String::new()
            };

            if running {
                ui.horizontal(|ui| {
                    ui.label(t.total_progress_label);
                    ui.add(bar(total_frac).text(format!(
                        "{} / {} {} ({:.0}%){}",
                        self.completed_tasks,
                        self.total_tasks,
                        t.items_unit,
                        total_frac * 100.0,
                        elapsed_suffix
                    )));
                });

                ui.add_space(3.0);

                let item_text = if self.current_task_label.is_empty() {
                    t.idle_label.to_string()
                } else if self.current_task_detail.is_empty() {
                    self.current_task_label.clone()
                } else {
                    format!("{} — {}", self.current_task_label, self.current_task_detail)
                };

                ui.horizontal(|ui| {
                    ui.label(t.current_item_label);
                    ui.add(
                        bar(self.current_item_fraction)
                            .text(item_text)
                            .animate(self.current_item_fraction > 0.0),
                    );
                });

                ui.add_space(4.0);
                ui.separator();
            }
            ui.horizontal(|ui| {
                let arrow = if expanded {
                    icon::CARET_DOWN
                } else {
                    icon::CARET_RIGHT
                };
                if ui
                    .button(format!("{} {} ({})", arrow, t.log_header, self.logs.len()))
                    .clicked()
                {
                    self.log_open = !expanded;
                }
                if expanded
                    && ui
                        .add_enabled(!self.logs.is_empty(), egui::Button::new(t.clear_log_btn))
                        .clicked()
                {
                    self.logs.clear();
                }
                if !running {
                    ui.colored_label(MUTED, format!("{}{}", t.idle_label, elapsed_suffix));
                }
            });
            if !expanded {
                return;
            }

            egui::ScrollArea::vertical()
                .id_salt("log_scroll")
                .auto_shrink([false, true])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for line in &self.logs {
                        ui.label(RichText::new(line).monospace().size(12.0));
                    }
                });
        });
    }

    fn render_dual_panes(&mut self, ctx: &egui::Context, preview: &PreviewOptions) {
        egui::CentralPanel::default().show(ctx, |ui| {
            let total_w = ui.available_width();
            let divider_w = 12.0_f32;
            let left_w = ((total_w - divider_w) * 0.56).max(360.0);
            let right_w = (total_w - left_w - divider_w).max(260.0);

            // Top path & toolbar headers (side-by-side, aligned with the split below)
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        self.render_source_header(ctx, ui);
                    },
                );

                paint_v_divider(ui, divider_w, 72.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        self.render_dest_header(ui);
                    },
                );
            });

            ui.separator();

            // Unified column header row (Left 56% | Divider | Right 44%)
            let content_w = (ui.available_width() - 16.0).max(600.0);
            let row_left_w = ((content_w - divider_w) * 0.56).max(340.0);
            let row_right_w = (content_w - row_left_w - divider_w).max(240.0);

            let lang = self.lang();
            let t = tr(lang);

            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(row_left_w, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new(t.col_copy).strong())
                            .on_hover_text(t.plain_copy_label);
                        ui.add_space(4.0);
                        ui.label(RichText::new(t.col_pack).strong())
                            .on_hover_text(t.top_summary_compress);
                        ui.add_space(8.0);
                        ui.label(RichText::new(t.col_source).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(4.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(26.0, 20.0),
                                egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                                |ui| {
                                    ui.label(RichText::new(t.col_subpack).strong())
                                        .on_hover_text(t.col_subpack_tip);
                                },
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(108.0, 20.0),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(RichText::new(t.col_mode).strong());
                                },
                            );
                            ui.add_space(8.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(74.0, 20.0),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(RichText::new(t.col_size).strong());
                                },
                            );
                        });
                    },
                );

                paint_v_divider(ui, divider_w, 20.0);

                ui.allocate_ui_with_layout(
                    egui::vec2(row_right_w, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new(t.col_dest).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(4.0);
                            ui.label(RichText::new(t.col_dest_status).strong());
                        });
                    },
                );
            });
            ui.separator();

            if self.source_tree.is_empty() {
                ui.add_space(20.0);
                ui.label(RichText::new(t.empty_tree_hint).weak());
                return;
            }
            let row_height = ui.spacing().interact_size.y.max(24.0);
            egui::ScrollArea::vertical()
                .id_salt("synced_dual_scroll")
                .auto_shrink([false, false])
                .show_rows(
                    ui,
                    row_height,
                    expanded_row_count(&self.source_tree),
                    |ui, visible| {
                        let source_root = PathBuf::from(self.source_path.trim());
                        let dest_root = PathBuf::from(self.dest_path.trim());
                        let row_ctx = RowRenderCtx {
                            policy: preview.policy,
                            excludes: &preview.excludes,
                            visible,
                            row_height,
                            lang,
                            source_root: &source_root,
                            dest_root: &dest_root,
                            has_dest: !self.dest_path.trim().is_empty(),
                            archive_ext: self.active_archive_ext(),
                            locked: self.is_running,
                            left_w: row_left_w,
                            divider_w,
                            right_w: row_right_w,
                            completed_rel_paths: &self.completed_rel_paths,
                            in_run_done_subdirs: &self.in_run_done_subdirs,
                            failed_rel_paths: &self.failed_rel_paths,
                            current_rel: self.current_source_rel.as_deref(),
                            current_sub_rel: self.current_sub_rel.as_deref(),
                            current_task_kind: self.current_task_kind,
                            active_pct: (self.current_item_fraction * 100.0).round() as u32,
                        };
                        let mut row_idx = 0usize;

                        render_synced_rows(
                            ui,
                            &mut self.source_tree,
                            &row_ctx,
                            0,
                            &mut self.dest_probe_cache,
                            &mut row_idx,
                        );
                    },
                );
        });
    }

    fn render_source_header(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let t = tr(self.lang());
        ui.horizontal(|ui| {
            ui.label(RichText::new(t.source_header).strong());
            if self.scanning_source {
                ui.spinner();
                ui.label(t.scanning_label);
            }
        });

        ui.horizontal(|ui| {
            let edit_w = (ui.available_width() - 135.0).max(120.0);
            let resp = ui.add_enabled(
                !self.is_running,
                egui::TextEdit::singleline(&mut self.source_path)
                    .desired_width(edit_w)
                    .hint_text(t.source_hint),
            );
            if resp.changed() {
                self.source_tree.clear();
                self.scanned_source_path.clear();
                self.scan_rx = None;
                self.scanning_source = false;
                self.completed_rel_paths.clear();
                self.failed_rel_paths.clear();
                self.status_banner = Some((t.err_rescan.into(), false));
            }
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.start_scan_source(ctx);
            }
            if ui
                .add_enabled(!self.is_running, egui::Button::new(t.browse_btn))
                .clicked()
            {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.source_path = folder.to_string_lossy().to_string();
                    self.start_scan_source(ctx);
                }
            }
            if ui
                .add_enabled(
                    !self.is_running && !self.scanning_source,
                    egui::Button::new(t.scan_btn),
                )
                .clicked()
            {
                self.start_scan_source(ctx);
            }
        });

        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            let enabled = !self.is_running && !self.source_tree.is_empty();
            if ui
                .add_enabled(enabled, egui::Button::new(t.select_all_btn))
                .clicked()
            {
                for node in &mut self.source_tree {
                    node.set_selected_recursive(true);
                }
            }
            if ui
                .add_enabled(enabled, egui::Button::new(t.deselect_all_btn))
                .clicked()
            {
                for node in &mut self.source_tree {
                    node.set_selected_recursive(false);
                }
            }
            if ui
                .add_enabled(enabled, egui::Button::new(t.compress_top_dirs_btn))
                .clicked()
            {
                for node in &mut self.source_tree {
                    if node.is_dir {
                        node.set_compress_only(true);
                    }
                }
            }
            if ui
                .add_enabled(enabled, egui::Button::new(t.clear_compress_btn))
                .clicked()
            {
                clear_compress_recursive(&mut self.source_tree);
            }
            if ui
                .add_enabled(enabled, egui::Button::new(t.collapse_all_btn))
                .clicked()
            {
                set_expanded_recursive(&mut self.source_tree, false);
            }
        });
    }

    fn render_dest_header(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let t = tr(lang);
        ui.horizontal(|ui| {
            ui.label(RichText::new(t.dest_header).strong());
            if self.dest_entry_count > 0 {
                let text = match lang {
                    Lang::Zh => format!("（当前已有 {} 项）", self.dest_entry_count),
                    Lang::En => format!("({} existing)", self.dest_entry_count),
                };
                ui.label(RichText::new(text).weak().small());
            }
        });

        ui.horizontal(|ui| {
            let edit_w = (ui.available_width() - 135.0).max(120.0);
            let resp = ui.add_enabled(
                !self.is_running,
                egui::TextEdit::singleline(&mut self.dest_path)
                    .desired_width(edit_w)
                    .hint_text(t.dest_hint),
            );
            if resp.changed() {
                self.clear_destination_state();
            }
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.refresh_dest();
            }
            if ui
                .add_enabled(!self.is_running, egui::Button::new(t.browse_btn))
                .clicked()
            {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.clear_destination_state();
                    self.dest_path = folder.to_string_lossy().to_string();
                    self.refresh_dest();
                }
            }
            if ui.button(t.refresh_btn).clicked() {
                self.refresh_dest();
            }
        });

        ui.add_space(2.0);
        ui.add(egui::Label::new(RichText::new(t.dest_sync_hint).color(MUTED).small()).truncate());
    }

    fn render_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }

        let t = tr(self.settings_draft.effective_lang());
        let mut open = self.show_settings;
        egui::Window::new(format!("{} {}", icon::GEAR, t.settings_title))
            .open(&mut open)
            .vscroll(true)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(480.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new(t.settings_lang_label).strong());
                    ui.radio_value(
                        &mut self.settings_draft.language,
                        LanguageSetting::Auto,
                        t.settings_lang_auto,
                    );
                    ui.radio_value(
                        &mut self.settings_draft.language,
                        LanguageSetting::En,
                        "English",
                    );
                    ui.radio_value(
                        &mut self.settings_draft.language,
                        LanguageSetting::Zh,
                        "简体中文",
                    );
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(RichText::new(t.settings_7z_label).strong());
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.settings_draft.seven_zip_path)
                            .desired_width(300.0),
                    );
                    if resp.changed() {
                        self.draft_seven_zip_ok =
                            is_seven_zip_available(&self.settings_draft.seven_zip_path);
                    }
                    if ui.button(t.browse_btn).clicked() {
                        if let Some(file) = rfd::FileDialog::new().pick_file() {
                            self.settings_draft.seven_zip_path = file.to_string_lossy().to_string();
                            self.draft_seven_zip_ok =
                                is_seven_zip_available(&self.settings_draft.seven_zip_path);
                        }
                    }
                    if ui.button(t.settings_detect_btn).clicked() {
                        if let Some(found) = detect_seven_zip() {
                            self.settings_draft.seven_zip_path = found;
                            self.draft_seven_zip_ok = true;
                        } else {
                            self.draft_seven_zip_ok = false;
                        }
                    }
                });

                if self.draft_seven_zip_ok {
                    ui.label(
                        RichText::new(format!("{} {}", icon::CHECK_CIRCLE, t.settings_7z_found))
                            .color(Color32::from_rgb(65, 175, 105)),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "{} {}",
                            icon::WARNING_CIRCLE,
                            t.settings_7z_missing
                        ))
                        .color(Color32::from_rgb(225, 175, 70)),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(RichText::new(t.settings_comp_header).strong());
                ui.horizontal(|ui| {
                    ui.label(t.settings_level_label);
                    ui.add(
                        egui::Slider::new(&mut self.settings_draft.compression_level, 0..=9)
                            .integer(),
                    );
                    let desc = match self.settings_draft.compression_level {
                        0 => t.level_store,
                        1..=3 => t.level_fast,
                        4..=6 => t.level_normal,
                        7..=8 => t.level_max,
                        _ => t.level_ultra,
                    };
                    ui.label(RichText::new(desc).weak());
                });

                ui.checkbox(&mut self.settings_draft.solid_archive, t.settings_solid_cb);
                ui.checkbox(&mut self.settings_draft.multithread, t.settings_mt_cb);

                ui.horizontal(|ui| {
                    ui.label(t.settings_mem_label);
                    ui.add(
                        egui::Slider::new(&mut self.settings_draft.max_memory_percent, 10..=100)
                            .integer(),
                    );
                    let mem_desc = if self.settings_draft.max_memory_percent >= 100 {
                        t.settings_mem_unlimited
                    } else {
                        t.settings_mem_hint
                    };
                    ui.label(RichText::new(mem_desc).weak());
                });

                ui.horizontal(|ui| {
                    ui.label(t.settings_extra_args_label);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings_draft.extra_args)
                            .desired_width(300.0)
                            .hint_text(t.settings_extra_args_hint),
                    );
                });
                if let Err(err) = self.settings_draft.validate_7z_args() {
                    ui.colored_label(Color32::RED, err);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(RichText::new(t.settings_exclude_header).strong());
                ui.checkbox(
                    &mut self.settings_draft.exclude_enabled,
                    t.settings_exclude_cb,
                );
                ui.horizontal_wrapped(|ui| {
                    let presets: &[(&str, &[&str])] = &[
                        (
                            t.preset_frontend,
                            &["node_modules", ".next", ".nuxt", "dist", ".vite", ".turbo"],
                        ),
                        ("+ Rust", &["target"]),
                        (
                            "+ Python",
                            &[
                                ".venv",
                                "venv",
                                "__pycache__",
                                ".pytest_cache",
                                ".mypy_cache",
                            ],
                        ),
                        ("+ Go", &["vendor", "bin", "*.test"]),
                        (
                            "+ C#/.NET",
                            &["bin", "obj", "packages", ".vs", "TestResults"],
                        ),
                        ("+ Java/Kotlin", &[".gradle", "build", "out", "target"]),
                        (
                            "+ C/C++",
                            &["build", "cmake-build-*", "CMakeFiles", "*.o", "*.obj"],
                        ),
                        (
                            t.preset_system,
                            &[
                                "$RECYCLE.BIN",
                                "System Volume Information",
                                "Thumbs.db",
                                ".DS_Store",
                                ".idea",
                            ],
                        ),
                    ];
                    for (label, items) in presets {
                        let tip =
                            format!("{}\n{}", t.settings_exclude_tip_prefix, items.join(", "));
                        if ui.small_button(*label).on_hover_text(tip).clicked() {
                            append_exclude_preset(&mut self.settings_draft, items);
                        }
                    }
                    if ui.small_button(t.settings_exclude_clear).clicked() {
                        self.settings_draft.exclude_patterns.clear();
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("exclude_patterns_scroll")
                    .max_height(100.0)
                    .show(ui, |ui| {
                        ui.add_enabled(
                            self.settings_draft.exclude_enabled,
                            egui::TextEdit::multiline(&mut self.settings_draft.exclude_patterns)
                                .desired_rows(5)
                                .desired_width(440.0)
                                .hint_text(t.settings_exclude_hint),
                        );
                    });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(RichText::new(t.settings_conflict_header).strong());
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.settings_draft.conflict_policy,
                        ConflictPolicy::Skip,
                        t.settings_conflict_skip,
                    );
                    ui.radio_value(
                        &mut self.settings_draft.conflict_policy,
                        ConflictPolicy::Overwrite,
                        t.settings_conflict_overwrite,
                    );
                });

                ui.add_space(6.0);
                ui.checkbox(&mut self.settings_draft.verify_copies, t.verify_copies);
                ui.label(RichText::new(t.verify_hint).small().weak());
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button(t.settings_save_btn).clicked() {
                        self.config = self.settings_draft.clone();
                        self.seven_zip_ok = is_seven_zip_available(&self.config.seven_zip_path);
                        self.dest_probe_cache.clear();
                        let new_t = tr(self.lang());
                        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                            "PackCopy v{} — {}",
                            env!("CARGO_PKG_VERSION"),
                            new_t.window_subtitle
                        )));
                        match self.config.save() {
                            Ok(()) => {
                                self.status_banner =
                                    Some((new_t.settings_saved_banner.to_string(), false));
                            }
                            Err(e) => {
                                self.status_banner = Some((e, true));
                            }
                        }
                        self.show_settings = false;
                    }
                    if ui.button(t.settings_cancel_btn).clicked() {
                        self.show_settings = false;
                    }
                });
            });

        if !open {
            self.show_settings = false;
        }
    }
}

impl eframe::App for PackCopyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.auto_scan_done {
            self.auto_scan_done = true;
            if !self.source_path.trim().is_empty() && self.source_tree.is_empty() {
                self.start_scan_source(ctx);
            }
        }
        self.poll_preflight(ctx);
        self.poll_background();
        self.poll_checkpoint(ctx);
        if self.scanning_source || self.is_running {
            // A panicking thread can drop its sender before requesting a repaint.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        let preview = self.preview_options();
        self.render_top_bar(ctx, &preview);
        self.render_bottom_panel(ctx);
        self.render_dual_panes(ctx, &preview);
        self.render_settings_window(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.is_running {
            self.cancel_flag.store(true, Ordering::Relaxed);
            if self.pending_run.take().is_some() {
                return;
            }
            if let Some(handle) = self.worker_handle.take() {
                let _ = handle.join();
            }
            // Drain the last completion events before persisting on shutdown.
            self.poll_background();
            if self.is_running {
                self.save_current_session(true);
            }
        } else if self.resumable_session.is_none() {
            self.save_current_session(false);
        }
    }
}

fn paint_table_row_bg(
    ui: &egui::Ui,
    bg_idx: egui::layers::ShapeIdx,
    mut row_rect: egui::Rect,
    row_idx: usize,
    state: RowRunState,
) {
    row_rect.set_left(ui.max_rect().left());
    row_rect.set_right(ui.max_rect().right());
    let row_rect = row_rect.expand2(egui::vec2(0.0, 1.5));

    let hovered = ui.rect_contains_pointer(row_rect);
    let color = match (state, hovered) {
        (RowRunState::InProgress, true) => Color32::from_rgb(77, 62, 35),
        (RowRunState::InProgress, false) => Color32::from_rgb(56, 47, 31),
        (RowRunState::Completed, true) => Color32::from_rgb(34, 66, 56),
        (RowRunState::Completed, false) => Color32::from_rgb(26, 46, 41),
        (RowRunState::Failed, true) => Color32::from_rgb(81, 44, 51),
        (RowRunState::Failed, false) => Color32::from_rgb(59, 34, 41),
        (RowRunState::Pending, true) => Color32::from_rgb(45, 58, 75),
        (RowRunState::Pending, false) if row_idx % 2 == 1 => Color32::from_rgb(33, 37, 44),
        (RowRunState::Pending, false) => Color32::TRANSPARENT,
    };

    if color != Color32::TRANSPARENT {
        ui.painter()
            .set(bg_idx, egui::Shape::rect_filled(row_rect, 3.0, color));
    }
}

fn first_child_under(parent: &str, path: &str) -> Option<String> {
    let prefix = format!("{parent}/");
    let rest = path.strip_prefix(&prefix)?;
    let first = rest.split('/').next()?;
    if first.is_empty() {
        None
    } else {
        Some(format!("{parent}/{first}"))
    }
}

fn has_ancestor_in(key: &str, set: &HashSet<String>) -> bool {
    let mut cur = key;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if set.contains(parent) {
            return true;
        }
        cur = parent;
    }
    false
}

fn is_path_prefix_of(prefix: &str, full: &str) -> bool {
    full == prefix
        || full
            .strip_prefix(prefix)
            .map(|rest| rest.starts_with('/'))
            .unwrap_or(false)
}

fn compute_row_state(
    node: &FileNode,
    completed_rel_paths: &HashSet<String>,
    in_run_done_subdirs: &HashSet<String>,
    failed_rel_paths: &HashSet<String>,
    current_rel: Option<&str>,
    current_sub_rel: Option<&str>,
) -> RowRunState {
    if !node.selected
        || (completed_rel_paths.is_empty()
            && in_run_done_subdirs.is_empty()
            && failed_rel_paths.is_empty()
            && current_rel.is_none()
            && current_sub_rel.is_none())
    {
        return RowRunState::Pending;
    }
    let key = normalize_rel_path(&node.rel_path);
    if current_rel == Some(key.as_str()) {
        return RowRunState::InProgress;
    }
    if let Some(sub) = current_sub_rel {
        if is_path_prefix_of(&key, sub) {
            return RowRunState::InProgress;
        }
    }
    if failed_rel_paths.contains(&key) {
        return RowRunState::Failed;
    }
    if completed_rel_paths.contains(&key)
        || in_run_done_subdirs.contains(&key)
        || has_ancestor_in(&key, completed_rel_paths)
        || has_ancestor_in(&key, in_run_done_subdirs)
    {
        return RowRunState::Completed;
    }
    if node.is_dir && !node.compress && node.children_loaded {
        let mut has_selected_child = false;
        let mut all_done = true;
        let mut any_in_progress = false;
        let mut any_failed = false;
        for child in &node.children {
            if child.selected {
                has_selected_child = true;
                match compute_row_state(
                    child,
                    completed_rel_paths,
                    in_run_done_subdirs,
                    failed_rel_paths,
                    current_rel,
                    current_sub_rel,
                ) {
                    RowRunState::InProgress => {
                        any_in_progress = true;
                        all_done = false;
                    }
                    RowRunState::Failed => {
                        any_failed = true;
                        all_done = false;
                    }
                    RowRunState::Pending => {
                        all_done = false;
                    }
                    RowRunState::Completed => {}
                }
            }
        }
        if any_in_progress {
            return RowRunState::InProgress;
        }
        if any_failed {
            return RowRunState::Failed;
        }
        if has_selected_child && all_done {
            return RowRunState::Completed;
        }
    }
    RowRunState::Pending
}

fn paint_v_divider(ui: &mut egui::Ui, width: f32, height: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let x = rect.center().x;
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter().vline(x, rect.y_range(), stroke);
}

struct RowRenderCtx<'a> {
    policy: ConflictPolicy,
    excludes: &'a [String],
    visible: std::ops::Range<usize>,
    row_height: f32,
    lang: Lang,
    source_root: &'a Path,
    dest_root: &'a Path,
    has_dest: bool,
    archive_ext: &'a str,
    locked: bool,
    left_w: f32,
    divider_w: f32,
    right_w: f32,
    completed_rel_paths: &'a HashSet<String>,
    in_run_done_subdirs: &'a HashSet<String>,
    failed_rel_paths: &'a HashSet<String>,
    current_rel: Option<&'a str>,
    current_sub_rel: Option<&'a str>,
    current_task_kind: Option<TaskKind>,
    active_pct: u32,
}

// Children of an expanded directory occupy at least one row (empty/error hint).
// Scanning sorts directories first, so large runs of files cost no extra traversal.
fn expanded_row_count(nodes: &[FileNode]) -> usize {
    nodes.len()
        + nodes
            .iter()
            .take_while(|n| n.is_dir)
            .filter(|n| n.expanded && !n.compress)
            .map(|n| expanded_row_count(&n.children).max(1))
            .sum::<usize>()
}

fn render_synced_rows(
    ui: &mut egui::Ui,
    nodes: &mut [FileNode],
    ctx: &RowRenderCtx<'_>,
    depth: usize,
    cache: &mut HashMap<PathBuf, DestProbe>,
    next: &mut usize,
) {
    let mut remaining = nodes;
    while let Some((node, rest)) = remaining.split_first_mut() {
        if *next >= ctx.visible.end {
            break;
        }
        if *next < ctx.visible.start && !node.is_dir {
            // All remaining siblings are files. Skip them without probing the disk.
            let skip = (ctx.visible.start - *next).min(1 + rest.len());
            *next += skip;
            remaining = &mut rest[skip - 1..];
            continue;
        }
        remaining = rest;
        let row = *next;
        *next += 1;
        if ctx.visible.contains(&row) {
            ui.push_id(egui::Id::new(&node.rel_path), |ui| {
                ui.set_min_height(ctx.row_height);
                render_synced_row(ui, node, ctx, depth, cache, row);
            });
        }
        if !node.is_dir || !node.expanded || node.compress {
            continue;
        }
        if node.load_error.is_some() || node.children.is_empty() {
            if ctx.visible.contains(next) {
                ui.horizontal(|ui| {
                    ui.set_min_height(ctx.row_height);
                    ui.add_space((depth + 1) as f32 * 16.0 + 62.0);
                    if let Some(err) = &node.load_error {
                        ui.add(egui::Label::new(RichText::new(err).color(Color32::RED)).truncate())
                            .on_hover_text(err);
                    } else {
                        ui.label(RichText::new(tr(ctx.lang).empty_dir_hint).weak().small());
                    }
                });
            }
            *next += 1;
        } else {
            render_synced_rows(ui, &mut node.children, ctx, depth + 1, cache, next);
            node.sync_selection();
        }
    }
}

fn render_synced_row(
    ui: &mut egui::Ui,
    node: &mut FileNode,
    ctx: &RowRenderCtx<'_>,
    depth: usize,
    dest_probe_cache: &mut HashMap<PathBuf, DestProbe>,
    current_row: usize,
) {
    // Compressed folders cannot be expanded (they map 1:1 to a single archive on the right)
    if node.compress && node.expanded {
        node.expanded = false;
    }

    let t = tr(ctx.lang);
    let node_key = normalize_rel_path(&node.rel_path);
    let excluded = !ctx.excludes.is_empty()
        && node_key
            .split('/')
            .any(|part| crate::config::matches_exclude_pattern(part, ctx.excludes));
    let indent = (depth as f32 * 16.0)
        .min((ctx.left_w - 400.0).max(0.0))
        .min((ctx.right_w - 240.0).max(0.0));
    let is_direct_active = ctx.current_rel == Some(node_key.as_str());
    let row_state = compute_row_state(
        node,
        ctx.completed_rel_paths,
        ctx.in_run_done_subdirs,
        ctx.failed_rel_paths,
        ctx.current_rel,
        ctx.current_sub_rel,
    );
    let done_green = Color32::from_rgb(76, 210, 120);
    let active_amber = Color32::from_rgb(245, 195, 75);
    let fail_red = Color32::from_rgb(235, 95, 95);
    let muted_skip = Color32::from_rgb(148, 156, 168);
    let state_color = match row_state {
        RowRunState::InProgress => Some(active_amber),
        RowRunState::Completed => Some(done_green),
        RowRunState::Failed => Some(fail_red),
        RowRunState::Pending => None,
    };

    let bg_idx = ui.painter().add(egui::Shape::Noop);

    let row_resp = ui.horizontal(|ui| {
        // === LEFT HALF (Source) ===
        let name_label = ui
            .allocate_ui_with_layout(
                egui::vec2(ctx.left_w, 22.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let mut sel = node.selected;
                    let sel_resp = ui.add_enabled(
                        !ctx.locked,
                        egui::Checkbox::without_text(&mut sel)
                            .indeterminate(node.partially_selected()),
                    );
                    if sel_resp.changed() {
                        node.set_selected_recursive(sel);
                    }

                    let mut comp = node.compress;
                    let comp_resp = ui.add_enabled(
                        !ctx.locked && !node.is_link,
                        egui::Checkbox::without_text(&mut comp),
                    );
                    if comp_resp.changed() {
                        node.set_compress_only(comp);
                    }

                    ui.add_space(indent);

                    // Only non-compressed directories can expand
                    if node.is_dir && !node.compress {
                        let caret = if node.expanded {
                            icon::CARET_DOWN
                        } else {
                            icon::CARET_RIGHT
                        };
                        let btn = egui::Button::new(
                            RichText::new(caret)
                                .size(13.0)
                                .color(Color32::from_rgb(165, 172, 184)),
                        )
                        .frame(false)
                        .min_size(egui::vec2(18.0, 18.0));
                        if ui.add(btn).clicked() {
                            if !node.expanded {
                                node.ensure_children_loaded(ctx.source_root);
                            }
                            node.expanded = !node.expanded;
                        }
                    } else {
                        ui.add_space(18.0);
                    }

                    let (glyph, glyph_color) = if node.is_dir {
                        let g = if node.expanded {
                            icon::FOLDER_OPEN
                        } else {
                            icon::FOLDER
                        };
                        let c = if !node.selected {
                            Color32::from_rgb(120, 125, 132)
                        } else if let Some(sc) = state_color {
                            sc
                        } else if node.compress {
                            Color32::from_rgb(77, 163, 245)
                        } else {
                            Color32::from_rgb(232, 184, 75)
                        };
                        (g, c)
                    } else if node.compress
                        || node.name.to_lowercase().ends_with(".7z")
                        || node.name.to_lowercase().ends_with(".zip")
                    {
                        (
                            icon::FILE_ZIP,
                            state_color.unwrap_or(Color32::from_rgb(77, 163, 245)),
                        )
                    } else {
                        (
                            icon::FILE,
                            state_color.unwrap_or(Color32::from_rgb(175, 182, 192)),
                        )
                    };

                    ui.label(RichText::new(glyph).size(15.0).color(glyph_color));

                    let normal_text = Color32::from_rgb(216, 222, 232);
                    let name_rich = if node.is_link {
                        let tag = match ctx.lang {
                            Lang::Zh => "链接 · 跳过",
                            Lang::En => "Link · skipped",
                        };
                        RichText::new(format!("{}  [{tag}]", node.name)).color(muted_skip)
                    } else if !node.selected {
                        RichText::new(&node.name).color(muted_skip)
                    } else if let Some(sc) = state_color {
                        if row_state == RowRunState::InProgress {
                            RichText::new(&node.name).color(sc).strong()
                        } else {
                            RichText::new(&node.name).color(sc)
                        }
                    } else if node.compress {
                        RichText::new(&node.name).color(Color32::from_rgb(77, 163, 245))
                    } else {
                        RichText::new(&node.name).color(normal_text)
                    };
                    let name_width = (ui.available_width() - 244.0).max(24.0);
                    let name_label = ui
                        .allocate_ui_with_layout(
                            egui::vec2(name_width, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(name_rich)
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                )
                            },
                        )
                        .inner;
                    if name_label.double_clicked() && node.is_dir && !node.compress {
                        if !node.expanded {
                            node.ensure_children_loaded(ctx.source_root);
                        }
                        node.expanded = !node.expanded;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(4.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(26.0, 20.0),
                            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                            |ui| {
                                if node.is_dir {
                                    let all_sub_comp = node.all_direct_subdirs_compressed();
                                    let icon_color = if all_sub_comp {
                                        Color32::from_rgb(240, 175, 60)
                                    } else {
                                        Color32::from_rgb(120, 185, 245)
                                    };
                                    let tip = if all_sub_comp {
                                        t.subpack_tip_on
                                    } else {
                                        t.subpack_tip_off
                                    };
                                    let pack_children_btn = egui::Button::new(
                                        RichText::new(icon::ARCHIVE).size(14.0).color(icon_color),
                                    )
                                    .frame(false)
                                    .min_size(egui::vec2(22.0, 18.0));
                                    if ui
                                        .add_enabled(!ctx.locked, pack_children_btn)
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        node.toggle_compress_direct_subdirs(ctx.source_root);
                                    }
                                } else {
                                    ui.allocate_space(egui::vec2(26.0, 18.0));
                                }
                            },
                        );

                        let (mode_label, mode_color) = if !node.selected || node.is_link || excluded
                        {
                            (t.skip_label.to_string(), muted_skip)
                        } else {
                            match row_state {
                                RowRunState::InProgress => {
                                    let show_row_pct = is_direct_active
                                        && ctx.current_task_kind != Some(TaskKind::CopyDir);
                                    let text = if show_row_pct {
                                        format!(
                                            "{} {} {}%",
                                            icon::ARROWS_CLOCKWISE,
                                            t.in_progress_label,
                                            ctx.active_pct
                                        )
                                    } else {
                                        format!(
                                            "{} {}...",
                                            icon::ARROWS_CLOCKWISE,
                                            t.in_progress_label
                                        )
                                    };
                                    (text, active_amber)
                                }
                                RowRunState::Completed => (
                                    format!("{} {}", icon::CHECK_CIRCLE, t.completed_label),
                                    done_green,
                                ),
                                RowRunState::Failed => {
                                    (format!("{} {}", icon::X_CIRCLE, t.failed_label), fail_red)
                                }
                                RowRunState::Pending => {
                                    if node.compress {
                                        (
                                            match (ctx.lang, ctx.archive_ext) {
                                                (Lang::Zh, "7z") => "7z 压缩".to_string(),
                                                (Lang::Zh, _) => "ZIP 压缩".to_string(),
                                                (Lang::En, "7z") => "7z Pack".to_string(),
                                                (Lang::En, _) => "ZIP Pack".to_string(),
                                            },
                                            Color32::from_rgb(77, 163, 245),
                                        )
                                    } else {
                                        (
                                            t.plain_copy_label.to_string(),
                                            Color32::from_rgb(80, 185, 115),
                                        )
                                    }
                                }
                            }
                        };
                        ui.allocate_ui_with_layout(
                            egui::vec2(108.0, 20.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(RichText::new(mode_label).color(mode_color));
                            },
                        );
                        ui.add_space(8.0);

                        let size_label = if node.is_dir {
                            if node.children_loaded && !node.compress {
                                format!("{} {}", node.children.len(), t.items_unit)
                            } else {
                                t.folder_label.to_string()
                            }
                        } else {
                            format_bytes(node.size.unwrap_or(0))
                        };
                        let size_color = match row_state {
                            RowRunState::InProgress => Color32::from_rgb(235, 222, 185),
                            RowRunState::Completed => Color32::from_rgb(185, 220, 195),
                            RowRunState::Failed => Color32::from_rgb(235, 185, 185),
                            RowRunState::Pending => Color32::from_rgb(150, 158, 170),
                        };
                        ui.allocate_ui_with_layout(
                            egui::vec2(74.0, 20.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(RichText::new(size_label).color(size_color));
                            },
                        );
                    });

                    name_label
                },
            )
            .inner;

        paint_v_divider(ui, ctx.divider_w, 22.0);

        // === RIGHT HALF (Synchronized Destination Mirror) ===
        ui.allocate_ui_with_layout(
            egui::vec2(ctx.right_w, 22.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add_space(indent + 4.0);

                if !node.selected || node.is_link || excluded {
                    let reason = if node.is_link {
                        t.link_blocked
                    } else if excluded {
                        t.excluded
                    } else {
                        t.not_copied_label
                    };
                    ui.label(RichText::new(reason).color(muted_skip));
                } else {
                    let target_name = if node.compress {
                        format!("{}.{}", node.name, ctx.archive_ext)
                    } else {
                        node.name.clone()
                    };

                    let target_path = if node.compress {
                        let parent_rel = node.rel_path.parent().unwrap_or_else(|| Path::new(""));
                        ctx.dest_root.join(parent_rel).join(&target_name)
                    } else {
                        ctx.dest_root.join(&node.rel_path)
                    };

                    let probe = if ctx.has_dest {
                        *dest_probe_cache
                            .entry(target_path.clone())
                            .or_insert_with(|| probe_dest_path(&target_path))
                    } else {
                        DestProbe::Unset
                    };

                    let (r_glyph, r_color) = if node.compress {
                        (
                            icon::FILE_ZIP,
                            state_color.unwrap_or(Color32::from_rgb(77, 163, 245)),
                        )
                    } else if node.is_dir {
                        let g = if node.expanded {
                            icon::FOLDER_OPEN
                        } else {
                            icon::FOLDER
                        };
                        (g, state_color.unwrap_or(Color32::from_rgb(232, 184, 75)))
                    } else {
                        (
                            icon::FILE,
                            state_color.unwrap_or(Color32::from_rgb(130, 195, 145)),
                        )
                    };

                    ui.label(RichText::new(r_glyph).size(15.0).color(r_color));
                    let name_rich = if let Some(sc) = state_color {
                        if row_state == RowRunState::InProgress {
                            RichText::new(&target_name).color(sc).strong()
                        } else {
                            RichText::new(&target_name).color(sc)
                        }
                    } else if node.compress {
                        RichText::new(&target_name).color(Color32::from_rgb(77, 163, 245))
                    } else {
                        RichText::new(&target_name).color(Color32::from_rgb(216, 222, 232))
                    };
                    let name_width = (ui.available_width() - 158.0).max(24.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(name_width, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| ui.add(egui::Label::new(name_rich).truncate()),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(6.0);
                        match row_state {
                            RowRunState::InProgress => {
                                let label = if is_direct_active {
                                    if ctx.current_task_kind == Some(TaskKind::CopyDir) {
                                        format!("{} {}...", icon::ARROWS_CLOCKWISE, t.copying_verb)
                                    } else {
                                        let verb =
                                            if ctx.current_task_kind == Some(TaskKind::Compress) {
                                                t.compressing_verb
                                            } else {
                                                t.copying_verb
                                            };
                                        format!(
                                            "{} {} {}%",
                                            icon::ARROWS_CLOCKWISE,
                                            verb,
                                            ctx.active_pct
                                        )
                                    }
                                } else {
                                    format!("{} {}...", icon::ARROWS_CLOCKWISE, t.in_progress_label)
                                };
                                ui.label(RichText::new(label).color(active_amber).strong());
                            }
                            RowRunState::Completed if ctx.locked => {
                                let done_text = match probe {
                                    DestProbe::ExistsFile(sz) => {
                                        format!(
                                            "{} {} ({})",
                                            icon::CHECK_CIRCLE,
                                            t.completed_label,
                                            format_bytes(sz)
                                        )
                                    }
                                    _ => format!("{} {}", icon::CHECK_CIRCLE, t.completed_label),
                                };
                                ui.label(RichText::new(done_text).color(done_green));
                            }
                            RowRunState::Failed => {
                                ui.label(
                                    RichText::new(format!("{} {}", icon::X_CIRCLE, t.failed_label))
                                        .color(fail_red),
                                );
                            }
                            RowRunState::Pending | RowRunState::Completed => {
                                let (label, color) = probe.preview(
                                    node.is_dir && !node.compress,
                                    ctx.policy,
                                    ctx.lang,
                                );
                                let response = ui.colored_label(color, label);
                                if let DestProbe::ExistsFile(size) = probe {
                                    response.on_hover_text(format_bytes(size));
                                }
                            }
                        }
                    });
                }
            },
        );

        name_label
    });

    paint_table_row_bg(ui, bg_idx, row_resp.response.rect, current_row, row_state);

    // Right-click context menu on rows
    row_resp.inner.context_menu(|ui| {
        if node.is_dir && !ctx.locked {
            if ui
                .button(format!("{} {}", icon::ARCHIVE, t.menu_compress_subdirs))
                .clicked()
            {
                node.compress_direct_subdirs(ctx.source_root);
                ui.close_menu();
            }
            if ui
                .button(format!("{} {}", icon::X_CIRCLE, t.menu_clear_sub_compress))
                .clicked()
            {
                node.clear_children_compress();
                ui.close_menu();
            }
            if ui
                .button(format!(
                    "{} {} ({}.{})",
                    icon::FILE_ZIP,
                    t.menu_compress_self,
                    node.name,
                    ctx.archive_ext
                ))
                .clicked()
            {
                node.set_compress_only(true);
                ui.close_menu();
            }
            ui.separator();
            if ui.button(t.menu_select_dir).clicked() {
                node.set_selected_recursive(true);
                ui.close_menu();
            }
            if ui.button(t.menu_deselect_dir).clicked() {
                node.set_selected_recursive(false);
                ui.close_menu();
            }
            ui.separator();
        }
        if ui
            .button(format!("{} {}", icon::FOLDER_OPEN, t.menu_reveal))
            .clicked()
        {
            reveal_in_file_manager(&node.path);
            ui.close_menu();
        }
    });
}

fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

fn reveal_in_file_manager(path: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let _ = Command::new("xdg-open").arg(target).spawn();
    }
}

fn append_exclude_preset(config: &mut AppConfig, items: &[&str]) {
    config.exclude_enabled = true;
    let existing: HashSet<String> = config
        .exclude_patterns
        .lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    for item in items {
        if !existing.contains(&item.to_lowercase()) {
            if !config.exclude_patterns.is_empty() && !config.exclude_patterns.ends_with('\n') {
                config.exclude_patterns.push('\n');
            }
            config.exclude_patterns.push_str(item);
        }
    }
}

fn clear_compress_recursive(nodes: &mut [FileNode]) {
    for node in nodes {
        node.compress = false;
        node.clear_children_compress();
    }
}

fn set_expanded_recursive(nodes: &mut [FileNode], expanded: bool) {
    for node in nodes {
        if node.is_dir {
            node.expanded = expanded;
            set_expanded_recursive(&mut node.children, expanded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_preview_uses_saved_options_only_during_execution() {
        let mut app = PackCopyApp::new();
        app.config.verify_copies = false;
        app.config.conflict_policy = ConflictPolicy::Skip;
        app.config.exclude_enabled = false;
        let mut saved = app.config.clone();
        saved.verify_copies = true;
        saved.conflict_policy = ConflictPolicy::Overwrite;
        saved.exclude_enabled = true;
        saved.exclude_patterns = "*.tmp".into();
        app.run_options = Some(RunOptions::capture(&saved));
        app.is_running = true;
        let preview = app.preview_options();
        assert!(preview.verify);
        assert_eq!(preview.policy, ConflictPolicy::Overwrite);
        assert_eq!(preview.excludes, ["*.tmp"]);
        app.is_running = false;
        let preview = app.preview_options();
        assert!(!preview.verify);
        assert_eq!(preview.policy, ConflictPolicy::Skip);
        assert!(preview.excludes.is_empty());
    }

    #[test]
    fn preview_distinguishes_target_types_and_errors() {
        use ConflictPolicy::{Overwrite, Skip};
        let t = tr(Lang::En);
        for (probe, dir, policy, expected) in [
            (DestProbe::Unset, false, Overwrite, t.choose_dest),
            (DestProbe::Missing, true, Skip, t.new_output),
            (DestProbe::ExistsDir, true, Overwrite, t.merge_dir),
            (DestProbe::ExistsDir, false, Skip, t.type_conflict),
            (DestProbe::ExistsFile(0), true, Overwrite, t.type_conflict),
            (DestProbe::ExistsFile(0), false, Skip, t.skip_existing),
            (DestProbe::ExistsFile(1), false, Overwrite, t.will_overwrite),
            (DestProbe::Link, false, Overwrite, t.link_blocked),
            (DestProbe::Denied, false, Skip, t.access_denied),
            (DestProbe::Unavailable, true, Overwrite, t.unavailable),
        ] {
            assert_eq!(probe.preview(dir, policy, Lang::En).0, expected);
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        assert_eq!(probe_dest_path(&path), DestProbe::Missing);
        fs::write(&path, b"x").unwrap();
        assert_eq!(probe_dest_path(&path), DestProbe::ExistsFile(1));
        assert_eq!(probe_dest_path(root.path()), DestProbe::ExistsDir);
    }

    #[test]
    fn start_tracks_scan_destination_and_nested_selection() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::write(root.path().join("dir/file"), "x").unwrap();
        let mut app = PackCopyApp::new();
        let t = tr(app.lang());
        app.source_path = root.path().display().to_string();
        app.dest_path.clear();
        app.source_tree = scan_source_root(root.path()).unwrap();
        assert_eq!(app.start_hint(true), Some(t.err_rescan));
        app.scanned_source_path.clone_from(&app.source_path);
        assert_eq!(app.start_hint(true), Some(t.err_select_dest));
        app.dest_path = root.path().join("out").display().to_string();
        app.source_tree[0].ensure_children_loaded(root.path());
        app.source_tree[0].selected = false;
        app.source_tree[0].children[0].selected = true;
        assert_eq!(summarize_selection(&app.source_tree).copy_items, 1);
        assert_eq!(app.start_hint(true), None);
        assert_eq!(app.start_hint(false), Some(t.err_nothing_selected));
        app.scanning_source = true;
        assert_eq!(app.start_hint(true), Some(t.scanning_label));
    }

    #[test]
    fn compact_preview_keeps_actions_visible_in_both_languages() {
        let root = tempfile::tempdir().unwrap();
        let name = format!("{}.txt", "long".repeat(24));
        fs::write(root.path().join(&name), "x").unwrap();
        fs::write(root.path().join("skip.tmp"), "x").unwrap();
        let mut app = PackCopyApp::new();
        app.source_path = root.path().display().to_string();
        app.scanned_source_path.clone_from(&app.source_path);
        app.dest_path = root.path().join("out").display().to_string();
        app.source_tree = scan_source_root(root.path()).unwrap();
        app.resumable_session = None;
        app.config.exclude_enabled = true;
        app.config.exclude_patterns = "*.tmp".into();
        for language in [LanguageSetting::En, LanguageSetting::Zh] {
            app.config.language = language;
            let t = tr(app.lang());
            let ctx = egui::Context::default();
            setup_style(&ctx);
            for (running, open) in [(false, false), (true, false), (false, true)] {
                app.is_running = running;
                app.log_open = open;
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(840., 520.),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        app.render_top_bar(ctx, &app.preview_options());
                        app.render_bottom_panel(ctx);
                        if !running && !open {
                            assert!(ctx.available_rect().bottom() > 475.);
                        }
                        app.render_dual_panes(ctx, &app.preview_options());
                    },
                );
                let labels: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(text) => {
                            Some((text.galley.text(), text.pos.x + text.galley.rect.right()))
                        }
                        _ => None,
                    })
                    .collect();
                for expected in [t.new_output, t.excluded, t.col_dest_status] {
                    assert!(
                        labels
                            .iter()
                            .any(|(label, right)| *label == expected && *right <= 840.),
                        "{expected} {labels:?}"
                    );
                }
                assert_eq!(
                    labels
                        .iter()
                        .any(|(label, _)| *label == t.total_progress_label),
                    running
                );
                assert_eq!(app.dest_probe_cache.len(), 1);
            }
        }
    }

    #[test]
    fn large_preview_only_probes_visible_destinations() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("seed"), "x").unwrap();
        let seed = scan_source_root(root.path()).unwrap().pop().unwrap();
        let mut app = PackCopyApp::new();
        app.source_path = root.path().display().to_string();
        app.dest_path = root.path().join("out").display().to_string();
        app.source_tree = (0..5000)
            .map(|i| {
                let mut node = seed.clone();
                node.name = format!("file-{i:05}.txt");
                node.rel_path = node.name.clone().into();
                node.path = root.path().join(&node.name);
                node
            })
            .collect();
        let ctx = egui::Context::default();
        for frame in 0..4 {
            let input = egui::RawInput {
                events: vec![egui::Event::PointerMoved(egui::pos2(500., 350.))],
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1180., 740.),
                )),
                ..Default::default()
            };
            let start = Instant::now();
            let _ = ctx.run(input, |ctx| {
                if frame == 2 {
                    ctx.input_mut(|input| input.smooth_scroll_delta.y = -200_000.);
                }
                app.render_dual_panes(ctx, &app.preview_options());
            });
            println!(
                "frame {frame}: {:?}, {} cached paths",
                start.elapsed(),
                app.dest_probe_cache.len()
            );
        }
        let dest = Path::new(&app.dest_path);
        assert!(app
            .dest_probe_cache
            .contains_key(&dest.join("file-00000.txt")));
        assert!(app
            .dest_probe_cache
            .contains_key(&dest.join("file-04999.txt")));
        assert!(!app
            .dest_probe_cache
            .contains_key(&dest.join("file-02500.txt")));
        assert!(app.dest_probe_cache.len() < 100);
        assert_eq!(
            build_copy_plan(&app.source_tree, Path::new("out"), "zip").len(),
            5000
        );
    }

    #[test]
    fn expanded_rows_include_hints_and_exclude_collapsed_descendants() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("dir");
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::create_dir(dir.join("unreadable")).unwrap();
        fs::write(dir.join("child"), "data").unwrap();
        fs::write(root.path().join("last"), "data").unwrap();
        let mut nodes = scan_source_root(root.path()).unwrap();
        assert_eq!(expanded_row_count(&nodes), 2);
        let parent = &mut nodes[0];
        parent.ensure_children_loaded(root.path());
        parent.expanded = true;
        fs::remove_dir(dir.join("unreadable")).unwrap();
        for child in &mut parent.children[..2] {
            child.ensure_children_loaded(root.path());
            child.expanded = true;
        }
        assert!(parent.children[1].load_error.is_some());
        assert_eq!(expanded_row_count(&nodes), 7);
        nodes[0].children[0].expanded = false;
        assert_eq!(expanded_row_count(&nodes), 6);
        nodes[0].set_compress_only(true);
        assert_eq!(expanded_row_count(&nodes), 2);
    }

    #[test]
    fn test_dual_pane_layout_has_visible_scroll_area_and_rows() {
        let base = std::env::temp_dir().join(format!("packcopy_ui_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("folder_a")).unwrap();
        fs::write(base.join("file_b.txt"), "hello").unwrap();

        let mut app = PackCopyApp::new();
        app.source_path = base.to_string_lossy().to_string();
        app.dest_path = base.join("out").to_string_lossy().to_string();
        app.source_tree = scan_source_root(&base).unwrap();
        app.auto_scan_done = true;

        let ctx = egui::Context::default();
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1180.0, 740.0),
            )),
            ..Default::default()
        };

        let mut scroll_rect_height = 0.0_f32;
        let _ = ctx.run(raw_input, |ctx| {
            app.render_top_bar(ctx, &app.preview_options());
            app.render_bottom_panel(ctx);
            egui::CentralPanel::default().show(ctx, |ui| {
                let total_w = ui.available_width();
                let divider_w = 12.0_f32;
                let left_w = ((total_w - divider_w) * 0.56).max(360.0);
                let right_w = (total_w - left_w - divider_w).max(260.0);

                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| app.render_source_header(ctx, ui),
                    );
                    paint_v_divider(ui, divider_w, 72.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| app.render_dest_header(ui),
                    );
                });
                ui.separator();
                scroll_rect_height = ui.available_height();
            });
        });

        // Regression test: horizontal separators must NOT eat vertical height!
        assert!(
            scroll_rect_height > 300.0,
            "ScrollArea remaining height was too small: {scroll_rect_height}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn test_nested_destination_guard() {
        let is_same_or_nested_dest =
            |src: &str, dst: &str| validation::nested(Path::new(src), Path::new(dst), &[]).unwrap();
        assert!(is_same_or_nested_dest(r"D:\", r"D:\"));
        assert!(is_same_or_nested_dest(r"D:\", r"D:\backup"));
        assert!(is_same_or_nested_dest(r"D:\backup", r"D:\backup\sub"));
        assert!(!is_same_or_nested_dest(r"D:\backup", r"D:\backup2"));
        assert!(!is_same_or_nested_dest(r"D:\", r"E:\doc\backup"));
    }

    #[test]
    fn interrupted_scan_releases_controls_without_authorizing_a_copy() {
        let mut app = PackCopyApp::new();
        app.scanning_source = true;
        let (tx, rx) = mpsc::channel();
        app.scan_rx = Some(rx);
        drop(tx);
        app.poll_background();
        assert!(!app.scanning_source && app.scan_rx.is_none());
        assert!(app.scanned_source_path.is_empty());
        assert!(matches!(app.status_banner, Some((_, true))));
    }

    #[test]
    fn completion_updates_only_affected_previews_and_counts_once() {
        let mut app = PackCopyApp::new();
        let (tx, rx) = mpsc::channel();
        app.engine_rx = Some(rx);
        app.is_running = true;
        app.total_tasks = 2;
        app.current_task_kind = Some(TaskKind::Compress);
        app.current_source_rel = Some("dir/a".into());
        for path in ["out/dir", "out/dir/a.zip", "out/dir/b"] {
            app.dest_probe_cache.insert(path.into(), DestProbe::Missing);
        }
        tx.send(EngineEvent::TaskFinished {
            status: TaskResultStatus::Succeeded,
            source_rel: "dir/a".into(),
            dest: "out/dir/a.zip".into(),
        })
        .unwrap();
        app.poll_background();
        assert!(app.is_running);
        assert_eq!(app.total_fraction(), 0.5);
        assert_eq!(app.dest_probe_cache.len(), 1);
        assert!(app.dest_probe_cache.contains_key(Path::new("out/dir/b")));
    }

    #[test]
    fn lost_worker_drains_completed_events_and_keeps_the_plan() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("first"), "a").unwrap();
        fs::write(root.path().join("second"), "b").unwrap();
        let mut app = PackCopyApp::new();
        // Leave the scan path unset so this test never writes the user's session.
        app.source_path = root.path().display().to_string();
        app.source_tree = scan_source_root(root.path()).unwrap();
        app.active_tasks_snapshot =
            Arc::new(build_copy_plan(&app.source_tree, Path::new("out"), "zip"));
        app.completed_rel_paths.clear();
        app.is_running = true;
        app.total_tasks = 2;
        let (tx, rx) = mpsc::channel();
        app.engine_rx = Some(rx);
        tx.send(EngineEvent::TaskFinished {
            status: TaskResultStatus::Succeeded,
            source_rel: "first".into(),
            dest: "out/first".into(),
        })
        .unwrap();
        tx.send(EngineEvent::TaskStarted {
            label: "second".into(),
            source_rel: "second".into(),
            kind: TaskKind::CopyFile,
        })
        .unwrap();
        drop(tx);
        app.poll_background();
        assert!(!app.is_running && app.engine_rx.is_none());
        assert!(app.failed_rel_paths.contains("second"));
        assert!(matches!(app.status_banner, Some((_, true))));
        let snapshot = app.current_session(true);
        assert_eq!(snapshot.saved_tasks.len(), 2);
        assert_eq!(snapshot.completed_paths, ["first"]);
        assert_eq!(app.total_fraction(), 0.5);
    }

    #[test]
    fn resume_shares_the_full_plan_but_executes_only_pending_indices_in_order() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        for name in ["a", "b", "c", "d"] {
            fs::write(src.join(name), name).unwrap();
        }
        fs::write(dst.join("b"), "edited").unwrap();
        let nodes = scan_source_root(&src).unwrap();
        let queue = TaskQueue::new(build_copy_plan(&nodes, &dst, "zip"));
        let config = AppConfig {
            conflict_policy: ConflictPolicy::Overwrite,
            ..Default::default()
        };
        let mut saved = SavedSession {
            saved_tasks: queue.snapshot.clone(),
            completed_paths: vec!["b".into(), "c".into()],
            run_options: Some(RunOptions::capture(&config)),
            ..Default::default()
        };
        saved.mark_repairs();
        let completed = saved.verified_completed();
        let pending = TaskQueue::resume(saved.saved_tasks, &completed);
        assert!(Arc::ptr_eq(&queue.snapshot, &pending.snapshot));
        assert_eq!(queue.len(), 4);
        assert_eq!(pending.len(), 3);
        let cancel = Arc::new(AtomicBool::new(false));
        let guard =
            validation::OutputGuard::prepare(&src, &dst, &pending.snapshot, &[], &cancel).unwrap();
        let (tx, rx) = mpsc::channel();
        execute_prepared(pending.iter(), guard, config, cancel, tx, || {});
        let mut started = Vec::new();
        for ev in rx {
            match ev {
                EngineEvent::Started {
                    total_tasks,
                    total_bytes,
                } => assert_eq!((total_tasks, total_bytes), (3, 3)),
                EngineEvent::TaskStarted { source_rel, .. } => started.push(source_rel),
                _ => {}
            }
        }
        assert_eq!(started, ["a", "c", "d"]);
        assert_eq!(fs::read(dst.join("b")).unwrap(), b"edited");
        assert_eq!(fs::read(dst.join("c")).unwrap(), b"c");
    }

    #[test]
    fn new_run_never_inherits_completed_paths() {
        let mut app = PackCopyApp::new();
        let config = app.config.clone();
        app.completed_rel_paths.insert("a".into());
        app.begin_run(&config, Arc::default(), HashSet::from(["a".into()]), |_| {
            Ok(())
        })
        .unwrap();
        assert!(app.completed_rel_paths.contains("a"));
        app.begin_run(&config, Arc::default(), HashSet::new(), |_| Ok(()))
            .unwrap();
        assert!(app.completed_rel_paths.is_empty());
    }

    #[test]
    fn failed_initial_save_keeps_previous_run() {
        let mut app = PackCopyApp::new();
        let config = app.config.clone();
        app.resumable_session = Some(SavedSession {
            source_path: "old".into(),
            ..Default::default()
        });
        app.completed_rel_paths.insert("old-file".into());
        let old = app.active_tasks_snapshot.clone();
        let result = app.begin_run(&config, Arc::default(), HashSet::new(), |_| {
            Err("disk full".into())
        });
        assert!(result.is_err());
        assert!(Arc::ptr_eq(&old, &app.active_tasks_snapshot));
        assert_eq!(app.resumable_session.unwrap().source_path, "old");
        assert!(app.completed_rel_paths.contains("old-file"));
    }

    #[test]
    fn edited_source_cannot_execute_old_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a"), "data").unwrap();
        let mut app = PackCopyApp::new();
        app.source_tree = scan_source_root(root).unwrap();
        app.scanned_source_path = root.display().to_string();
        app.source_path = root.join("other").display().to_string();
        app.dest_path = root.join("out").display().to_string();
        app.start_execution(&egui::Context::default());
        assert!(!app.is_running);
        assert_eq!(
            app.status_banner.unwrap().0,
            tr(app.config.effective_lang()).err_rescan
        );
    }

    #[test]
    fn checkpoint_coalesces_changes_and_shares_immutable_plan() {
        let mut app = PackCopyApp::new();
        app.checkpoint_at = Instant::now();
        app.progress_dirty = true;
        app.poll_checkpoint(&egui::Context::default());
        assert!(app.progress_dirty && app.checkpoint.is_none());
        let snapshot = app.current_session(true);
        assert!(Arc::ptr_eq(
            &snapshot.saved_tasks,
            &app.active_tasks_snapshot
        ));
        app.checkpoint = Some(thread::spawn(|| Err("disk full".into())));
        app.finish_checkpoint();
        assert_eq!(app.save_error.as_deref(), Some("disk full"));
        assert!(app.checkpoint.is_none());
    }

    #[test]
    fn rejected_preflight_keeps_old_queue_and_completion_state() {
        let mut app = PackCopyApp::new();
        app.resumable_session = Some(SavedSession {
            source_path: "original".into(),
            in_progress: true,
            ..Default::default()
        });
        app.completed_rel_paths.insert("finished".into());
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dest");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("item"), "data").unwrap();
        app.source_path = src.display().to_string();
        app.scanned_source_path = app.source_path.clone();
        app.dest_path = dst.display().to_string();
        let tree = scan_source_root(&src).unwrap();
        // A malformed output outside the root passes the lexical checks but
        // must fail physical preflight before the session writer runs.
        let mut tasks = build_copy_plan(&tree, &dst, "zip");
        tasks[0].dest = temp.path().join("elsewhere");
        let ctx = egui::Context::default();
        app.launch_tasks(
            &ctx,
            TaskQueue::new(tasks),
            AppConfig::default(),
            Some(HashSet::new()),
        );
        assert!(app.pending_run.is_some());
        let limit = Instant::now() + Duration::from_secs(5);
        while app.pending_run.is_some() {
            app.poll_preflight(&ctx);
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!app.is_running && app.worker_handle.is_none());
        assert_eq!(app.resumable_session.unwrap().source_path, "original");
        assert!(app.completed_rel_paths.contains("finished"));
        assert!(!dst.exists());
    }
}
