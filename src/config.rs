use crate::i18n::{Lang, LanguageSetting};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConflictPolicy {
    #[default]
    Skip,
    Overwrite,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub language: LanguageSetting,
    pub seven_zip_path: String,
    pub compression_level: u8,
    pub solid_archive: bool,
    pub multithread: bool,
    pub max_memory_percent: u8,
    pub extra_args: String,
    pub exclude_enabled: bool,
    pub exclude_patterns: String,
    pub conflict_policy: ConflictPolicy,
    pub verify_copies: bool,
    pub last_source: String,
    pub last_dest: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: LanguageSetting::Auto,
            seven_zip_path: detect_seven_zip()
                .unwrap_or_else(|| default_seven_zip_name().to_string()),
            compression_level: 5,
            solid_archive: true,
            multithread: true,
            max_memory_percent: 50,
            extra_args: String::new(),
            exclude_enabled: false,
            exclude_patterns:
                "node_modules\n.venv\n__pycache__\n$RECYCLE.BIN\nSystem Volume Information"
                    .to_string(),
            conflict_policy: ConflictPolicy::Skip,
            verify_copies: false,
            last_source: String::new(),
            last_dest: String::new(),
        }
    }
}

fn default_seven_zip_name() -> &'static str {
    #[cfg(windows)]
    {
        "7z.exe"
    }
    #[cfg(not(windows))]
    {
        "7z"
    }
}

pub fn detect_seven_zip() -> Option<String> {
    #[cfg(windows)]
    let candidates = [
        r"C:\Program Files\7-Zip\7z.exe",
        r"C:\Program Files (x86)\7-Zip\7z.exe",
        "7z.exe",
        "7z",
    ];

    #[cfg(target_os = "macos")]
    let candidates = [
        "/opt/homebrew/bin/7z",
        "/usr/local/bin/7z",
        "/opt/homebrew/bin/7zz",
        "/usr/local/bin/7zz",
        "7z",
        "7zz",
    ];

    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates = [
        "/usr/bin/7z",
        "/usr/local/bin/7z",
        "/usr/bin/7zz",
        "/usr/local/bin/7zz",
        "7z",
        "7zz",
    ];

    for candidate in candidates {
        if is_seven_zip_available(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

pub fn is_seven_zip_available(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    if Path::new(trimmed).is_file() {
        return true;
    }
    let mut cmd = Command::new(trimmed);
    cmd.arg("i");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

pub fn config_file_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "packcopy", "packcopy")
        .map(|dirs| dirs.config_dir().join("config.json"))
}

impl AppConfig {
    // PackCopy owns the input and the single staged output. Never pass through
    // switches that can delete originals or send output outside staging.
    pub fn validate_7z_args(&self) -> Result<(), String> {
        for arg in self.extra_args.split_whitespace() {
            let switch = arg
                .strip_prefix(['-', '/'])
                .unwrap_or("")
                .to_ascii_lowercase();
            if switch.is_empty()
                || switch == "-"
                || switch == "p"
                || switch.starts_with(['u', 'v', 'i', 't'])
                || ["sdel", "si", "so", "an", "spf"]
                    .iter()
                    .any(|s| switch.starts_with(s))
            {
                // Do not echo arguments: they may include a password.
                return Err(match self.effective_lang() {
                    Lang::Zh => "请检查 7z 额外参数。禁止删除源文件、分卷、重定向或更改输入和输出。请使用 -md=32m 等压缩参数。",
                    Lang::En => "Check extra 7z arguments. Source deletion, volumes, redirection and input/output overrides are blocked. Use compression options such as -md=32m.",
                }.into());
            }
        }
        Ok(())
    }

    pub fn effective_lang(&self) -> Lang {
        self.language.resolve()
    }

    pub fn active_exclude_patterns(&self) -> Vec<String> {
        if !self.exclude_enabled {
            return Vec::new();
        }
        let mut out = Vec::new();
        for raw in self.exclude_patterns.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    pub fn load() -> Self {
        let Some(path) = config_file_path() else {
            return Self::default();
        };
        let Ok(content) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(path) = config_file_path() else {
            return Err("无法确定配置文件目录".to_string());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化配置失败: {e}"))?;
        crate::output::save_json(&path, &json)
    }
}

/// Case-insensitive wildcard matcher supporting `*` and `?` against a file/folder name.
pub fn matches_exclude_pattern(name: &str, patterns: &[String]) -> bool {
    let name_lower = name.to_lowercase();
    for pat in patterns {
        let pat_lower = pat.to_lowercase();
        if wildcard_match(&pat_lower, &name_lower) {
            return true;
        }
    }
    false
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
