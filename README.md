# PackCopy

A lightweight, cross-platform **native desktop GUI** file copy tool written in Rust (`egui`/`eframe`, zero WebView) that lets you **selectively compress chosen folders/files into `.7z` (or built-in `.zip`) while copying other items as-is** in a single sequential pass.

> **Why PackCopy exists**: Built for cold/hot data migration and SMR (Shingled Magnetic Recording) HDD reorganization — copy active folders directly while archiving rarely-accessed cold folders into single compressed archives to save space and eliminate small-file fragmentation, without random concurrent disk thrashing.

---

## Key Features

- **Beyond Compare-Style Synchronized Dual Panes**:
  - Left pane (source) and right pane (destination preview) share a single synchronized vertical scroll area with 1:1 row alignment and full-row hover highlight.
  - Lazy on-demand directory loading (instant even when opening an entire drive root like `D:\`).
  - Folders marked for compression automatically collapse and lock expansion, mapping 1:1 to a single `.7z` / `.zip` archive on the right.
  - One-click **toggle** button & right-click context menu on any folder to compress all direct subfolders individually (e.g., `backup/2025-11-05.7z`, `backup/2025-11-10.7z`, ...).
- **SMR-Friendly Sequential Execution & Safety**:
  - Executes tasks sequentially (no competing disk IO) with OS sleep inhibition (`SetThreadExecutionState` on Windows, `caffeinate` on macOS, `systemd-inhibit` on Linux).
  - Whole-directory plain copies delegate directly to OS native tools (`robocopy` on Windows, `rsync -a` with filtered Rust fallback on Linux/macOS) — no slow upfront recursive pre-scan.
  - Single-file copies and archives write directly into the destination directory as `<target>.packcopy.tmp` and atomically rename on completion (< 1 ms, zero cross-drive temp copy). Cancelling kills child processes and removes `.packcopy.tmp` cleanly.
  - Prevents accidental self/nested copy (`dest` inside `source`).
- **7-Zip Primary + Pure-Rust ZIP Fallback**:
  - Uses local `7z` when available (configurable path with auto-detection, compression level `0`–`9` default `5`, solid archive `-ms=on`, multithreading `-mmt=on`, memory cap `-mmemuse=p50`, UTF-8 stderr error capture `-bse2 -sccUTF-8`).
  - Automatically falls back to pure-Rust ZIP (`deflate` + automatic ZIP64 for > 4 GB files) when `7z` is unavailable — zero external dependencies on Windows, Linux, and macOS.
- **Global Exclude Rules (All Backends)**:
  - Wildcard & name-based exclusions (e.g., `node_modules`, `target`, `.venv`, `*.tmp`, `$RECYCLE.BIN`) with one-click presets, uniformly applied across `7z`, built-in `ZIP`, `robocopy`, `rsync`, and single-file copy.
- **Session Persistence & Visual Progress**:
  - Persists source/dest paths, expanded folders, selection/compression flags, task queue, and completed items to `last_session.json`.
  - Live row states: **In Progress** (amber highlight + live %), **Completed** (green, persisted across restarts), **Failed** (red), **Pending**.
  - One-click **Resume** banner on startup if a previous run was interrupted.

---

## Architecture & Module Map (For Developers & AI Agents)

```text
packcopy/
├── src/
│   ├── main.rs        # Entry point, eframe window setup, embedded icon, cross-platform CJK + Phosphor font loading
│   ├── app.rs         # PackCopyApp (eframe::App): synchronized dual-pane UI, row states, settings modal, resume banner
│   ├── tree.rs        # FileNode tree model, 1-level lazy scanning, selection/compression toggles, CopyTask plan builder
│   ├── engine.rs      # Background worker: sequential task runner, 7z (-bsp1/-bse2), pure-Rust ZIP64, robocopy/rsync, cancellation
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
2. **Plan**: Clicking Start calls `tree::build_copy_plan` to emit `Vec<CopyTask>` (`Compress`, `CopyDir`, `CopyFile`, `CreateDir`) and persists a `SavedSession`.
3. **Execute**: `engine::execute_tasks` runs on a worker thread with `SleepInhibitor`, streaming `EngineEvent` updates back to the `egui` UI via `std::sync::mpsc` + `ctx.request_repaint()`.
4. **Config & Session Storage**: Stored via `directories::ProjectDirs::from("com", "packcopy", "packcopy")` (`config.json` and `last_session.json`).

---

## Build, Test & Lint

```bash
# Run all unit & end-to-end tests (includes headless egui layout, 7z, robocopy, ZIP fallback, exclude rules)
cargo test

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
Push a semantic version tag (`0.1.0` or `v0.1.0`) to automatically build and publish binaries for Linux (`.deb`, `.rpm`, `.pkg.tar.zst`, `.AppImage`, `.tar.gz`), macOS (`.app` `.tar.gz`), and Windows (`.zip`) with `SHA256SUMS.txt`:

```bash
git tag 0.1.0
git push origin main --tags
```

## License

MIT
