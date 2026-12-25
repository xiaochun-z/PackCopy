use crate::i18n::Lang;
use std::{io, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Full,
    Offline,
    ReadOnly,
    Archive,
}

impl StopReason {
    pub fn hint(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Archive, Lang::Zh) => "7z 遇到致命错误，请检查日志和磁盘空间后续传。",
            (Self::Archive, Lang::En) => {
                "Fatal 7z error. Check the log and disk space before resuming."
            }
            (Self::Full, Lang::Zh) => "磁盘空间或配额不足，请释放空间后续传。",
            (Self::Full, Lang::En) => "Disk or quota full. Free space and resume.",
            (Self::Offline, Lang::Zh) => "设备读写异常或目录已变更，请检查源盘和目标盘后续传。",
            (Self::Offline, Lang::En) => {
                "Device I/O failed or a root changed. Check both drives before resuming."
            }
            (Self::ReadOnly, Lang::Zh) => "文件系统只读，请恢复写入权限后续传。",
            (Self::ReadOnly, Lang::En) => "Read-only filesystem. Restore write access and resume.",
        }
    }
}

#[derive(Debug)]
pub struct TaskError {
    pub message: String,
    pub stop: Option<StopReason>,
}

impl TaskError {
    pub fn io(path: &Path, error: io::Error) -> Self {
        use io::ErrorKind::*;
        let stop = match error.kind() {
            StorageFull | QuotaExceeded => Some(StopReason::Full),
            ReadOnlyFilesystem => Some(StopReason::ReadOnly),
            NotConnected | NetworkDown | NetworkUnreachable => Some(StopReason::Offline),
            _ => match error.raw_os_error() {
                // Drive not ready, removed media, network path lost, device I/O error.
                #[cfg(windows)]
                Some(15 | 21 | 23 | 29 | 30 | 53 | 64 | 1117 | 1167) => Some(StopReason::Offline),
                #[cfg(windows)]
                Some(39 | 112 | 1295) => Some(StopReason::Full),
                #[cfg(windows)]
                Some(19) => Some(StopReason::ReadOnly),
                #[cfg(unix)]
                Some(libc::EIO | libc::ENXIO | libc::ENODEV | libc::ESTALE) => {
                    Some(StopReason::Offline)
                }
                _ => None,
            },
        };
        let hint = match error.raw_os_error() {
            #[cfg(windows)]
            Some(32 | 33) => "文件被占用，请关闭相关程序后续传 / File locked. Close the other application and resume. ",
            _ if error.kind() == PermissionDenied => "权限不足，请检查读写权限 / Check access permissions. ",
            _ => "",
        };
        Self {
            message: format!("{hint}{}: {error}", path.display()),
            stop,
        }
    }

    pub fn zip(path: &Path, error: zip::result::ZipError) -> Self {
        match error {
            zip::result::ZipError::Io(e) => Self::io(path, e),
            other => format!("ZIP {}: {other}", path.display()).into(),
        }
    }
}

impl From<String> for TaskError {
    fn from(message: String) -> Self {
        Self {
            message,
            stop: None,
        }
    }
}

impl From<&str> for TaskError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
