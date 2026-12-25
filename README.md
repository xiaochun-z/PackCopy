# PackCopy 0.2.0

A lightweight, cross-platform **native desktop GUI** file copy tool written in Rust (`egui`/`eframe`, zero WebView) that lets you **selectively compress chosen folders/files into `.7z` (or built-in `.zip`) while copying other items as-is** in a single sequential pass.

> **Why PackCopy exists**: Built for cold/hot data migration and SMR (Shingled Magnetic Recording) HDD reorganization — copy active folders directly while archiving rarely-accessed cold folders into single compressed archives to save space and eliminate small-file fragmentation, without random concurrent disk thrashing.

---

## Before you start

1. Choose a source folder and scan it. Select the items to copy and mark any files or folders you want to compress.
2. Choose a destination. The preview shows which outputs PackCopy expects to create, merge, skip or overwrite. It flags type conflicts, blocked links, unreadable paths and excluded items. Use **Refresh** if the destination changes.
3. Check the conflict policy, BLAKE3 setting and number of active exclusion rules in the toolbar. The selection counts are calculated before exclusions. Each unopened folder counts as one task.
4. Choose **Start Copy / Pack**. If the button is disabled, follow the hint in the toolbar. PackCopy validates the plan before writing to the destination.

When resuming, check the saved destination and settings in the resume banner. Expand **Execution Log** to inspect individual errors or skipped paths.

## Key Features

- **Beyond Compare-Style Synchronized Dual Panes**:
  - Left pane (source) and right pane (destination preview) share a single synchronized vertical scroll area with 1:1 row alignment and full-row hover highlight.
  - The initial scan reads the top level in the background. Expanding a folder loads its immediate children.
  - Both panes render the visible rows together and only probe preview paths as they come into view. Scrolling does not change the selection or limit the copy plan.
  - Folders marked for compression automatically collapse and lock expansion, mapping 1:1 to a single `.7z` / `.zip` archive on the right.
  - One-click **toggle** button & right-click context menu on any folder to compress all direct subfolders individually (e.g., `backup/2025-11-05.7z`, `backup/2025-11-10.7z`, ...).
- **SMR-Friendly Sequential Execution & Safety**:
  - Executes tasks sequentially (no competing disk IO) with OS sleep inhibition (`SetThreadExecutionState` on Windows, `caffeinate` on macOS, `systemd-inhibit` on Linux).
  - PackCopy walks plain directories once and stages each file beside its destination. Windows uses the native `CopyFileExW` API and Unix uses buffered I/O. No recursive destination scan or whole-directory copy subprocess is needed.
  - Each file or archive is published only after its copy finishes. Cancel leaves existing outputs intact. Resume starts the interrupted file from the beginning. A killed process can leave an orphan `.packcopy-*.tmp` file, which is never mistaken for a completed output.
  - PackCopy saves the initial resume plan before starting writes. If that save fails, check available space and permissions in the configuration directory. A locked file or individual access error fails its task and later tasks can continue. Disk-full, quota, read-only filesystem, device failures and fatal 7z exit code 2 stop the queue for manual resume.
  - During a run, PackCopy checks the source directory and the nearest existing destination ancestor by filesystem identity. After a disconnect, verify both drives and paths before resuming. A new run cannot identify a previously disconnected drive by its path alone.
  - Staged output is synced before publication to surface delayed write errors. Windows native directory copies retain read-only attributes and skip the extra flush when the staged file is read-only. Syncing can slow small-file workloads and cannot guarantee recovery from sudden removal or power loss.
  - Single-file copies and built-in ZIP compression check the number of bytes read against the source size recorded at open or ZIP scan time. A mismatch fails the task and preserves the previous output.
  - **Optional BLAKE3 verification** (Settings → Verify copied files with BLAKE3, off by default) re-reads the source and staged copy sequentially before publishing each newly copied file, including files inside directories. A mismatch, read error or cancellation leaves the previous target intact. Completed files in the same directory stay in place. Resume retains the saved setting.
  - Verification adds two file reads. It covers file contents only and excludes skipped files and archive creation. Reads can come from the OS cache. Keep the source stable during migration, since verification compares the bytes read and cannot prevent later edits.
  - Skip accepts an existing regular file for a file or archive output. A directory at that path fails the task. Built-in ZIP preserves directories left empty after exclusions or skipped links.
  - Plain copies and the built-in ZIP backend skip source links and Windows reparse points, with paths in the log and a count in the summary. Directory copies inspect destination entries only when encountered in the source. Unrelated destination links do not block a merge.
  - Plan validation runs before replacing the previous session. Output aliases, destinations inside the source, and paths escaping the selected destination are rejected. The worker rechecks the affected paths during copying. Do not change links or mount points during a run.
  - This is a content migration tool. It does not guarantee replication of ownership, ACLs, extended attributes or directory metadata.
- **7-Zip Primary + Pure-Rust ZIP Fallback**:
  - Uses local `7z` when available (configurable path with auto-detection, compression level `0`–`9` default `5`, solid archive `-ms=on`, multithreading `-mmt=on`, memory cap `-mmemuse=p50`, UTF-8 stderr error capture `-bse2 -sccUTF-8`).
  - Automatically falls back to pure-Rust ZIP (`deflate` + automatic ZIP64 for > 4 GB files) when `7z` is unavailable — zero external dependencies on Windows, Linux, and macOS.
  - ZIP keeps one source path per pending entry, buffers writes and reserves ZIP64 space when Deflate could push a large entry past the 32-bit size limit. Names that cannot be represented unambiguously in UTF-8 ZIP paths (including literal backslashes on Unix) fail the task before publication.
  - Extra 7z arguments are for compression settings such as `-md=32m`. PackCopy blocks source deletion (`-sdel`), volume splitting, extra input paths and output overrides. It keeps up to 64 KiB of diagnostics per invocation while draining the error stream.
- **Global Exclude Rules (All Backends)**:
  - Wildcard & name-based exclusions (e.g., `node_modules`, `target`, `.venv`, `*.tmp`, `$RECYCLE.BIN`) with one-click presets, uniformly applied across `7z`, built-in `ZIP`, directory copies and single-file copies.
- **Session Persistence & Visual Progress**:
  - Persists source/dest paths, expanded folders, selection/compression flags, task queue, and completed items to `last_session.json`.
  - Live row states: **In Progress** (amber highlight + live %), **Completed** (green, persisted across restarts), **Failed** (red), **Pending**.
  - **Resume** shows the saved destination and conflict policy. Pending tasks retain the saved conflict and exclusion settings. Previously completed directories are revisited in Skip mode to restore missing files while preserving later edits. New Skip runs leave existing files unchanged. When resuming an unfinished directory from an older direct-write session, Skip compares existing files byte for byte. A mismatch fails the task and preserves both copies. Check the reported file and move the questionable destination aside before retrying.
  - Progress updates share the task plan and batch JSON writes on a background thread at most once every two seconds. Startup, completion, cancellation and normal shutdown save immediately. An abrupt exit can leave the latest tasks unrecorded.
  - The scan worker restores expanded directories and saved choices. Resume uses indices into the original plan to keep task order and validate all outputs, including completed ones. If an output itself has become a link or Windows reparse point, preflight stops before replacing the session.
  - Legacy sessions without saved run settings may have recorded skipped directories as complete. Resume compares their existing files byte for byte and preserves both copies if they differ.
  - Selection and compression choices survive a failed directory load and are reapplied on retry. Unix directory copies retain regular file mode bits and modification times. Individual file and ZIP outputs respect the process umask. Session and configuration files remain private.
  - Plans created before run settings were recorded are retried with Skip and the current exclusion settings. New plans can fall back to ZIP. Resuming a pending 7z archive requires 7-Zip to preserve the planned filename.

---

## Architecture & Module Map (For Developers & AI Agents)

```text
packcopy/
├── src/
│   ├── main.rs        # Entry point, eframe window setup, embedded icon, cross-platform CJK + Phosphor font loading
│   ├── app.rs         # PackCopyApp (eframe::App): synchronized dual-pane UI, row states, settings modal, resume banner
│   ├── tree.rs        # FileNode tree model, 1-level lazy scanning, selection/compression toggles, CopyTask plan builder
│   ├── engine.rs      # Sequential task execution, BLAKE3 verification, 7z, built-in ZIP/ZIP64 and cancellation
│   ├── directory.rs   # Incremental directory traversal, staged Windows and Unix copies, legacy resume verification
│   ├── i18n.rs        # English and Chinese interface strings and language selection
│   ├── failure.rs     # Classify per-item errors and storage failures that stop the queue
│   ├── output.rs      # Unique staging files and safe publication of outputs and JSON snapshots
│   ├── validation.rs  # Destination path and task collision checks
│   ├── config.rs      # AppConfig persistence (atomic JSON), 7z auto-detection, wildcard exclude pattern matcher
│   ├── session.rs     # SavedSession persistence (last_session.json) for restoring tree state, completed items, and resume
│   └── power.rs       # Cross-platform RAII SleepInhibitor (Windows/macOS/Linux)
├── assets/
│   ├── icon.png       # 256x256 app icon (embedded at compile time for runtime window/dock icon)
│   └── icon.ico       # Multi-resolution Windows PE icon (embedded via build.rs + winresource)
├── build.rs           # Embeds assets/icon.ico into Windows .exe resource
├── packaging/linux/   # .desktop entry and nFPM config (.deb, .rpm, .pkg.tar.zst)
└── .github/workflows/
    └── release.yml    # Tag-triggered CI/CD building Linux (x86_64/arm64), macOS (arm64/x86_64), Windows (x86_64/arm64)
```

### Runtime Data Flow
1. **Scan**: User selects a source directory -> `tree::scan_source_root` reads only the top level on a background thread; expanding any folder calls `FileNode::ensure_children_loaded` (1 level at a time).
2. **Plan** — `tree::build_copy_plan` creates tasks (`Compress`, `CopyDir`, `CopyFile`, `CreateDir`). PackCopy validates the plan in the background and saves the session before starting the worker.
3. **Execute**: `engine::execute_tasks` runs on a worker thread with `SleepInhibitor`, streaming `EngineEvent` updates back to the `egui` UI via `std::sync::mpsc` + `ctx.request_repaint()`.
4. **Config & Session Storage**: Stored via `directories::ProjectDirs::from("com", "packcopy", "packcopy")` (`config.json` and `last_session.json`).

---

## Build, Test & Lint

For the optional ZIP64 interoperability test, allow 4 GiB of temporary disk space and install 7-Zip, then run `cargo test zip64_large_file_cross_check -- --ignored`.

```bash
# Run all unit & end-to-end tests (includes cancellation, process exit, resume, links, 7z, ZIP fallback and headless egui layout)
cargo test

# Optional small-file benchmark (PowerShell)
$env:PACKCOPY_LARGE_TEST = "1"
cargo test small_file_tree -- --nocapture

# Strict lint check
cargo clippy --all-targets -- -W clippy::all -D warnings

# Build optimized native binary
cargo build --release
```

### Linux Build Dependencies (Ubuntu/Debian)
```bash
sudo apt-get install -y libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev pkg-config
```

### Releasing via GitHub Actions
Check that the package version in `Cargo.toml` and `Cargo.lock` matches the release tag. The app displays the Cargo package version. The release workflow accepts tags such as `0.2.0` or `v0.2.0` and publishes Linux packages (`.deb`, `.rpm`, `.pkg.tar.zst`, `.AppImage`, `.tar.gz`), macOS app bundles (`.tar.gz`), Windows binaries (`.zip`) and `SHA256SUMS.txt`.

```bash
git tag 0.2.0
git push origin main refs/tags/0.2.0
```

## License

MIT
