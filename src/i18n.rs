use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LanguageSetting {
    #[default]
    Auto,
    En,
    Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

impl LanguageSetting {
    pub fn resolve(self) -> Lang {
        match self {
            Self::Auto => detect_system_lang(),
            Self::En => Lang::En,
            Self::Zh => Lang::Zh,
        }
    }
}

pub fn detect_system_lang() -> Lang {
    #[cfg(windows)]
    {
        extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        // Primary language ID 0x04 == LANG_CHINESE
        if (lang_id & 0x03ff) == 0x04 {
            return Lang::Zh;
        }
        Lang::En
    }

    #[cfg(not(windows))]
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                if !val.trim().is_empty() {
                    return parse_locale_str(&val);
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            if let Ok(out) = std::process::Command::new("defaults")
                .args(["read", "-g", "AppleLanguages"])
                .output()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let trimmed = line
                        .trim()
                        .trim_matches(|c| c == '"' || c == ',' || c == '(' || c == ')');
                    if !trimmed.is_empty() {
                        return parse_locale_str(trimmed);
                    }
                }
            }
        }

        Lang::En
    }
}

#[cfg_attr(windows, allow(dead_code))]
pub fn parse_locale_str(locale: &str) -> Lang {
    let lower = locale.trim().to_lowercase();
    if lower.starts_with("zh") {
        Lang::Zh
    } else {
        Lang::En
    }
}

pub struct Strings {
    pub window_subtitle: &'static str,
    pub start_btn: &'static str,
    pub cancel_btn: &'static str,
    pub settings_btn: &'static str,
    pub canceling_banner: &'static str,
    pub top_summary_copy: &'static str,
    pub top_summary_compress: &'static str,
    pub items_unit: &'static str,
    pub solid_on: &'static str,
    pub solid_off: &'static str,
    pub zip_fallback_badge: &'static str,
    pub exclude_badge: &'static str,
    pub exclude_tooltip_header: &'static str,
    pub ignore_btn: &'static str,

    pub source_header: &'static str,
    pub scanning_label: &'static str,
    pub source_hint: &'static str,
    pub browse_btn: &'static str,
    pub scan_btn: &'static str,
    pub select_all_btn: &'static str,
    pub deselect_all_btn: &'static str,
    pub compress_top_dirs_btn: &'static str,
    pub clear_compress_btn: &'static str,
    pub collapse_all_btn: &'static str,

    pub dest_header: &'static str,
    pub dest_hint: &'static str,
    pub refresh_btn: &'static str,
    pub dest_sync_hint: &'static str,

    pub col_copy: &'static str,
    pub col_pack: &'static str,
    pub col_source: &'static str,
    pub col_size: &'static str,
    pub col_mode: &'static str,
    pub col_subpack: &'static str,
    pub col_subpack_tip: &'static str,
    pub col_dest: &'static str,
    pub col_dest_status: &'static str,

    pub empty_tree_hint: &'static str,
    pub empty_dir_hint: &'static str,
    pub folder_label: &'static str,
    pub skip_label: &'static str,
    pub plain_copy_label: &'static str,
    pub not_copied_label: &'static str,
    pub completed_label: &'static str,
    pub failed_label: &'static str,
    pub in_progress_label: &'static str,
    pub compressing_verb: &'static str,
    pub copying_verb: &'static str,
    pub choose_dest: &'static str,
    pub new_output: &'static str,
    pub merge_dir: &'static str,
    pub skip_existing: &'static str,
    pub will_overwrite: &'static str,
    pub type_conflict: &'static str,
    pub access_denied: &'static str,
    pub unavailable: &'static str,
    pub link_blocked: &'static str,
    pub excluded: &'static str,
    pub selected_hint: &'static str,

    pub subpack_tip_on: &'static str,
    pub subpack_tip_off: &'static str,
    pub menu_compress_subdirs: &'static str,
    pub menu_clear_sub_compress: &'static str,
    pub menu_compress_self: &'static str,
    pub menu_select_dir: &'static str,
    pub menu_deselect_dir: &'static str,
    pub menu_reveal: &'static str,

    pub total_progress_label: &'static str,
    pub current_item_label: &'static str,
    pub idle_label: &'static str,
    pub elapsed_label: &'static str,
    pub log_header: &'static str,
    pub clear_log_btn: &'static str,

    pub settings_title: &'static str,
    pub settings_lang_label: &'static str,
    pub settings_lang_auto: &'static str,
    pub settings_7z_label: &'static str,
    pub settings_detect_btn: &'static str,
    pub settings_7z_found: &'static str,
    pub settings_7z_missing: &'static str,
    pub settings_comp_header: &'static str,
    pub settings_level_label: &'static str,
    pub level_store: &'static str,
    pub level_fast: &'static str,
    pub level_normal: &'static str,
    pub level_max: &'static str,
    pub level_ultra: &'static str,
    pub settings_solid_cb: &'static str,
    pub settings_mt_cb: &'static str,
    pub settings_mem_label: &'static str,
    pub settings_mem_unlimited: &'static str,
    pub settings_mem_hint: &'static str,
    pub settings_extra_args_label: &'static str,
    pub settings_extra_args_hint: &'static str,
    pub settings_exclude_header: &'static str,
    pub settings_exclude_cb: &'static str,
    pub settings_exclude_clear: &'static str,
    pub settings_exclude_hint: &'static str,
    pub settings_exclude_tip_prefix: &'static str,
    pub settings_conflict_header: &'static str,
    pub verify_copies: &'static str,
    pub verify_hint: &'static str,
    pub settings_conflict_skip: &'static str,
    pub settings_conflict_overwrite: &'static str,
    pub settings_save_btn: &'static str,
    pub settings_cancel_btn: &'static str,
    pub settings_saved_banner: &'static str,

    pub err_rescan: &'static str,
    pub err_conflict: &'static str,
    pub err_missing_7z: &'static str,
    pub err_save: &'static str,
    pub err_select_source: &'static str,
    pub err_select_dest: &'static str,
    pub err_nested_dest: &'static str,
    pub err_empty_source: &'static str,
    pub err_nothing_selected: &'static str,
    pub msg_all_already_done: &'static str,
    pub msg_preparing: &'static str,
    pub msg_resuming: &'static str,
    pub msg_zip_fallback_log: &'static str,

    pub preset_frontend: &'static str,
    pub preset_system: &'static str,
}

pub const EN: Strings = Strings {
    window_subtitle: "Selective Compression Copy Tool",
    start_btn: "Start Copy / Pack",
    cancel_btn: "Cancel",
    settings_btn: "Settings",
    canceling_banner: "Cancelling current task...",
    top_summary_copy: "Copy",
    top_summary_compress: "Compress",
    items_unit: "items",
    solid_on: "Solid",
    solid_off: "Non-solid",
    zip_fallback_badge: "Built-in ZIP Fallback: Level",
    exclude_badge: "Exclude",
    exclude_tooltip_header: "Active exclude rules:",
    ignore_btn: "Dismiss",

    source_header: "Source (Left -> Right)",
    scanning_label: "Scanning...",
    source_hint: r"e.g. D:\backup or /data/backup",
    browse_btn: "Browse...",
    scan_btn: "Scan",
    select_all_btn: "Select All",
    deselect_all_btn: "Deselect All",
    compress_top_dirs_btn: "Pack Top Folders",
    clear_compress_btn: "Clear Packing",
    collapse_all_btn: "Collapse All",

    dest_header: "Destination (Right)",
    dest_hint: r"e.g. E:\doc\backup or /mnt/backup",
    refresh_btn: "Refresh",
    dest_sync_hint: "Synced with left pane; packed folders collapse to a single archive",

    col_copy: "Cp",
    col_pack: "Pk",
    col_source: "Source (Left)",
    col_size: "Size",
    col_mode: "Action",
    col_subpack: "Sub",
    col_subpack_tip: "Toggle individual archive packing for all direct subfolders",
    col_dest: "Destination Output (Synced)",
    col_dest_status: "Status",

    empty_tree_hint: "Select a source folder and click \"Scan\".\nBoth panes stay 1:1 aligned; check \"Pk\" to pack any item into an archive.",
    empty_dir_hint: "(Empty folder or access denied)",
    folder_label: "Folder",
    skip_label: "Skip",
    plain_copy_label: "Copy",
    not_copied_label: "— (Skipped)",
    completed_label: "Done",
    failed_label: "Failed",
    in_progress_label: "Running",
    compressing_verb: "Packing",
    copying_verb: "Copying",
    choose_dest: "Choose destination",
    new_output: "New",
    merge_dir: "Merge folders",
    skip_existing: "Skip existing",
    will_overwrite: "Will overwrite",
    type_conflict: "Type conflict",
    access_denied: "Access denied",
    unavailable: "Cannot inspect",
    link_blocked: "Link blocked",
    excluded: "Excluded by rule",
    selected_hint: "Selected tasks before exclusions. Unopened folders count as one task.",

    subpack_tip_on: "Click again: clear packing on all direct subfolders",
    subpack_tip_off: "One-click: pack all direct subfolders individually",
    menu_compress_subdirs: "Pack all direct subfolders individually",
    menu_clear_sub_compress: "Clear packing on all children",
    menu_compress_self: "Pack this folder itself",
    menu_select_dir: "Select this folder & children",
    menu_deselect_dir: "Deselect this folder & children",
    menu_reveal: "Open in File Manager",

    total_progress_label: "Total:",
    current_item_label: "Current:",
    idle_label: "Idle",
    elapsed_label: "Elapsed",
    log_header: "Execution Log",
    clear_log_btn: "Clear Log",

    settings_title: "Settings",
    settings_lang_label: "Language:",
    settings_lang_auto: "Auto (System)",
    settings_7z_label: "7-Zip Executable Path",
    settings_detect_btn: "Auto Detect",
    settings_7z_found: "7z detected (archives will use .7z)",
    settings_7z_missing: "7z not found — will fall back to built-in ZIP (.zip)",
    settings_comp_header: "Compression",
    settings_level_label: "Level (mx):",
    level_store: "Store",
    level_fast: "Fast",
    level_normal: "Normal",
    level_max: "Maximum",
    level_ultra: "Ultra",
    settings_solid_cb: "Solid archive (-ms=on, better ratio for many small files)",
    settings_mt_cb: "Multithreading (-mmt=on)",
    settings_mem_label: "7z Memory Limit (%):",
    settings_mem_unlimited: "Unlimited",
    settings_mem_hint: "Prevents exhausting system RAM",
    settings_extra_args_label: "Extra 7z Args:",
    settings_extra_args_hint: "Optional, e.g. -md=32m",
    settings_exclude_header: "Global Exclude Rules (Copy & Compress)",
    settings_exclude_cb: "Enable exclude rules (skip matching folders & files)",
    settings_exclude_clear: "Clear",
    settings_exclude_hint: "One pattern per line, e.g. node_modules or *.tmp",
    settings_exclude_tip_prefix: "Append patterns:",
    settings_conflict_header: "When Destination Exists",
    verify_copies: "Verify copied files with BLAKE3",
    verify_hint: "Reads both files again before publishing the copy. Slower.\nSkipped files and archives are excluded.",
    settings_conflict_skip: "Skip (Recommended, supports resume)",
    settings_conflict_overwrite: "Overwrite",
    settings_save_btn: "Save",
    settings_cancel_btn: "Cancel",
    settings_saved_banner: "Settings saved.",

    err_rescan: "Scan the selected source before starting.",
    err_conflict: "Conflicting output path:",
    err_missing_7z: "7-Zip is required for this saved plan.",
    err_save: "Cannot save resume information.",
    err_select_source: "Please select a source folder first.",
    err_select_dest: "Please select a destination folder first.",
    err_nested_dest: "Destination cannot be the source folder itself or inside it.",
    err_empty_source: "Source folder is empty or not scanned yet.",
    err_nothing_selected: "No items selected to copy or pack.",
    msg_all_already_done: "All tasks from the previous session are already completed.",
    msg_preparing: "Preparing...",
    msg_resuming: "Resuming previous unfinished tasks...",
    msg_zip_fallback_log: "Note: 7z not found; using built-in ZIP fallback for compression.",

    preset_frontend: "+ JS/Frontend",
    preset_system: "+ System/IDE",
};

pub const ZH: Strings = Strings {
    window_subtitle: "选择性压缩拷贝工具",
    start_btn: "开始拷贝 / 压缩",
    cancel_btn: "取消任务",
    settings_btn: "设置",
    canceling_banner: "正在取消当前任务...",
    top_summary_copy: "待原样拷贝",
    top_summary_compress: "待压缩",
    items_unit: "项",
    solid_on: "固实",
    solid_off: "非固实",
    zip_fallback_badge: "内置 ZIP 回退: 等级",
    exclude_badge: "排除",
    exclude_tooltip_header: "已启用排除规则：",
    ignore_btn: "忽略",

    source_header: "源目录 (左 -> 右)",
    scanning_label: "扫描中...",
    source_hint: r"例如: D:\backup",
    browse_btn: "浏览...",
    scan_btn: "扫描",
    select_all_btn: "全选",
    deselect_all_btn: "全不选",
    compress_top_dirs_btn: "顶层文件夹全压缩",
    clear_compress_btn: "取消全部压缩",
    collapse_all_btn: "全部折叠",

    dest_header: "目标目录 (右)",
    dest_hint: r"例如: E:\doc\backup",
    refresh_btn: "刷新",
    dest_sync_hint: "左侧展开/滚动时右侧自动同步；勾选压缩的文件夹折叠为单个压缩包",

    col_copy: "拷",
    col_pack: "压",
    col_source: "源目录 (左)",
    col_size: "大小",
    col_mode: "处理方式",
    col_subpack: "子压",
    col_subpack_tip: "一键将该目录下所有直接子文件夹分别设为压缩",
    col_dest: "目标结果 (右，与左侧同步对齐)",
    col_dest_status: "目标状态",

    empty_tree_hint: "请选择源目录并点击「扫描」。\n左右两栏会自动 1:1 对齐并同步滚动；勾选「压」即可将该项打包压缩。",
    empty_dir_hint: "（空目录或无权限访问）",
    folder_label: "文件夹",
    skip_label: "跳过",
    plain_copy_label: "原样拷贝",
    not_copied_label: "— （不拷贝）",
    completed_label: "已完成",
    failed_label: "失败",
    in_progress_label: "进行中",
    compressing_verb: "压缩中",
    copying_verb: "拷贝中",
    choose_dest: "请选择目标目录",
    new_output: "新建",
    merge_dir: "合并目录",
    skip_existing: "将跳过已有文件",
    will_overwrite: "将覆盖已有文件",
    type_conflict: "类型冲突",
    access_denied: "无读取权限",
    unavailable: "无法读取",
    link_blocked: "链接已阻止",
    excluded: "规则已排除",
    selected_hint: "已选任务数，尚未扣除排除项。未展开的目录按一个任务计算。",

    subpack_tip_on: "再次点击：取消该目录下所有直接子文件夹的压缩",
    subpack_tip_off: "一键将该目录下的所有直接子文件夹分别设为压缩",
    menu_compress_subdirs: "分别压缩所有直接子文件夹",
    menu_clear_sub_compress: "取消所有子项压缩",
    menu_compress_self: "压缩此文件夹本身",
    menu_select_dir: "全选此目录及子项",
    menu_deselect_dir: "取消选择此目录及子项",
    menu_reveal: "在文件管理器中打开",

    total_progress_label: "总进度:",
    current_item_label: "当前项:",
    idle_label: "空闲",
    elapsed_label: "已用时",
    log_header: "执行日志",
    clear_log_btn: "清空日志",

    settings_title: "设置",
    settings_lang_label: "界面语言:",
    settings_lang_auto: "自动（跟随系统）",
    settings_7z_label: "7-Zip 可执行文件路径",
    settings_detect_btn: "自动检测",
    settings_7z_found: "已检测到可用的 7z 程序（将打包为 .7z）",
    settings_7z_missing: "未找到 7z 程序，压缩时将自动回退为内置 ZIP (.zip)",
    settings_comp_header: "压缩参数",
    settings_level_label: "压缩率 (mx):",
    level_store: "仅存储",
    level_fast: "快速",
    level_normal: "标准",
    level_max: "高压缩",
    level_ultra: "极限压缩",
    settings_solid_cb: "开启固实压缩 (-ms=on，大量小文件压缩率更高)",
    settings_mt_cb: "开启多线程压缩 (-mmt=on)",
    settings_mem_label: "7z 内存上限 (%):",
    settings_mem_unlimited: "不限制",
    settings_mem_hint: "防止吃满系统内存",
    settings_extra_args_label: "额外 7z 参数:",
    settings_extra_args_hint: "可选，例如: -md=32m",
    settings_exclude_header: "全局排除规则（拷贝与压缩通用）",
    settings_exclude_cb: "启用排除规则（跳过匹配的目录与文件）",
    settings_exclude_clear: "清空",
    settings_exclude_hint: "每行一条规则，例如: node_modules 或 *.tmp",
    settings_exclude_tip_prefix: "追加排除：",
    settings_conflict_header: "目标文件已存在时",
    verify_copies: "复制后使用 BLAKE3 校验文件完整性",
    verify_hint: "写入后重新读取源文件与副本，校验通过才替换目标。\n会增加读取时间，不校验跳过的文件和压缩包。",
    settings_conflict_skip: "跳过（推荐，支持断点续传）",
    settings_conflict_overwrite: "覆盖",
    settings_save_btn: "保存设置",
    settings_cancel_btn: "取消",
    settings_saved_banner: "设置已保存。",

    err_rescan: "请先扫描当前源目录。",
    err_conflict: "多个任务的目标路径冲突",
    err_missing_7z: "此计划需要 7-Zip，请检查设置后重试。",
    err_save: "无法保存续传信息。",
    err_select_source: "请先选择源目录",
    err_select_dest: "请先选择目标目录",
    err_nested_dest: "目标目录不能是源目录本身或其子目录（会导致无限递归拷贝）。",
    err_empty_source: "源目录为空或尚未扫描",
    err_nothing_selected: "没有勾选任何需要拷贝或压缩的项目",
    msg_all_already_done: "上次会话中的所有任务均已完成。",
    msg_preparing: "准备开始...",
    msg_resuming: "正在续传上次未完成的任务...",
    msg_zip_fallback_log: "提示：未检测到 7z，本次压缩任务将自动使用内置 ZIP 格式打包。",

    preset_frontend: "+ 前端/JS",
    preset_system: "+ 系统/IDE",
};

pub fn tr(lang: Lang) -> &'static Strings {
    match lang {
        Lang::En => &EN,
        Lang::Zh => &ZH,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_locale_parsing_with_english_fallback() {
        assert_eq!(parse_locale_str("zh_CN.UTF-8"), Lang::Zh);
        assert_eq!(parse_locale_str("zh-Hans-CN"), Lang::Zh);
        assert_eq!(parse_locale_str("ZH_TW"), Lang::Zh);
        assert_eq!(parse_locale_str("en_US.UTF-8"), Lang::En);
        assert_eq!(parse_locale_str("ja_JP.UTF-8"), Lang::En);
        assert_eq!(parse_locale_str("fr_FR"), Lang::En);
        assert_eq!(parse_locale_str(""), Lang::En);
    }
}
