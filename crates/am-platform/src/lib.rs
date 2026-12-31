//! Platform integration.
//!
//! Small and explicit: what the rest of the app needs to know about the machine it runs
//! on, plus a media-session hook that a future SMTC/MPRIS backend can implement without
//! the player learning about either.

#[cfg(windows)]
pub mod secret;

use std::sync::Arc;

use thiserror::Error;

/// Operating system family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformInfo {
    pub os: Os,
    pub arch: &'static str,
    /// Whether the current desktop prefers a dark theme.
    pub dark_preferred: bool,
}

impl PlatformInfo {
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            "windows" => Os::Windows,
            "linux" => Os::Linux,
            "macos" => Os::MacOs,
            _ => Os::Other,
        };
        Self {
            os,
            arch: std::env::consts::ARCH,
            dark_preferred: true,
        }
    }

    /// Whether exclusive output is compiled for this target.
    pub fn supports_exclusive(&self) -> bool {
        matches!(self.os, Os::Windows | Os::Linux | Os::MacOs)
    }

    pub fn label(&self) -> String {
        format!("{:?} / {}", self.os, self.arch)
    }
}

/// One media-control message.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaUpdate {
    Track {
        title: String,
        artist: String,
        album: String,
        cover_url: Option<String>,
    },
    Position {
        position_ms: u64,
        duration_ms: Option<u64>,
    },
    Playing(bool),
    Stopped,
}

/// Receiver for media-session updates.
pub trait MediaControls: Send + Sync {
    fn push(&self, update: MediaUpdate);
    fn describe(&self) -> String;
}

/// Does nothing; the app always works without an OS media session.
#[derive(Debug, Default)]
pub struct NullMediaControls;

impl MediaControls for NullMediaControls {
    fn push(&self, _update: MediaUpdate) {
        tracing::trace!("media update (no backend)");
    }

    fn describe(&self) -> String {
        "none".to_string()
    }
}

/// Shared handle used by the player.
pub type MediaSink = Arc<dyn MediaControls>;

/// Opens a url in the system browser/association.
pub fn open_url(url: &str) -> Result<(), PlatformError> {
    let allowed = ["https://", "http://", "ms-settings:"];
    if !allowed.iter().any(|start| url.starts_with(start)) {
        return Err(PlatformError::Unsupported);
    }
    let status = match PlatformInfo::current().os {
        // Asked directly, without a shell that would read the address, and
        // without waiting for the browser to come up.
        Os::Windows => {
            let asked = std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", url])
                .spawn();
            return asked.map(|_| ()).map_err(PlatformError::Io);
        }
        Os::Linux => std::process::Command::new("xdg-open").arg(url).status(),
        Os::MacOs => std::process::Command::new("open").arg(url).status(),
        Os::Other => return Err(PlatformError::Unsupported),
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(PlatformError::Exit(s.code().unwrap_or(-1))),
        Err(e) => Err(PlatformError::Io(e)),
    }
}

/// Selects a local file in Explorer or Finder. On Linux open its directory.
/// The file itself must never be launched through its default application.
pub fn reveal_file(path: &std::path::Path) -> Result<(), PlatformError> {
    let path = std::path::absolute(path)?;
    if !path.metadata()?.is_file() {
        return Err(PlatformError::Unsupported);
    }
    #[cfg(windows)]
    return select_in_explorer(&path);
    #[cfg(not(windows))]
    reveal_path(&path)
}

#[cfg(windows)]
fn select_in_explorer(path: &std::path::Path) -> Result<(), PlatformError> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the terminated path and the item stay alive for both shell
    // calls. Every successful COM initialization and allocation is balanced.
    unsafe {
        let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if hr < 0 {
            return Err(PlatformError::Shell(hr));
        }
        let item = ILCreateFromPathW(wide.as_ptr());
        let result = if item.is_null() {
            Err(PlatformError::Unsupported)
        } else {
            // With zero children the shell selects the item in its parent.
            let hr = SHOpenFolderAndSelectItems(item, 0, null(), 0);
            ILFree(item);
            if hr < 0 {
                Err(PlatformError::Shell(hr))
            } else {
                Ok(())
            }
        };
        CoUninitialize();
        result
    }
}

/// Reveals a path in the file manager.
pub fn reveal_path(path: &std::path::Path) -> Result<(), PlatformError> {
    let status = match PlatformInfo::current().os {
        Os::Windows => {
            // Explorer can reuse a window and return a nonzero exit code.
            std::process::Command::new("explorer").arg(path).status()?;
            return Ok(());
        }
        Os::Linux => {
            let folder = if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            };
            std::process::Command::new("xdg-open")
                .arg(folder)
                .status()?
        }
        Os::MacOs => std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .status()?,
        Os::Other => return Err(PlatformError::Unsupported),
    };
    if status.success() {
        Ok(())
    } else {
        Err(PlatformError::Exit(status.code().unwrap_or(-1)))
    }
}

#[derive(Debug, Error)]
pub enum PlatformError {
    #[cfg(windows)]
    #[error("Explorer failed ({0:#x})")]
    Shell(i32),
    #[error("unsupported on this platform")]
    Unsupported,
    #[error("process exited with {0}")]
    Exit(i32),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Formats a duration as `m:ss`.
pub fn format_duration(ms: Option<u64>) -> String {
    match ms {
        None => "--:--".to_string(),
        Some(ms) => {
            let total = ms / 1000;
            format!("{}:{:02}", total / 60, total % 60)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revealing_a_missing_song_or_a_directory_does_not_open_it() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(reveal_file(root).is_err());
        assert!(reveal_file(&root.join("missing, song.flac")).is_err());
    }

    #[test]
    fn platform_reports_an_os() {
        let info = PlatformInfo::current();
        assert!(matches!(
            info.os,
            Os::Windows | Os::Linux | Os::MacOs | Os::Other
        ));
        assert!(!info.label().is_empty());
    }

    #[test]
    fn duration_formatting_pads() {
        assert_eq!(format_duration(Some(65_000)), "1:05");
        assert_eq!(format_duration(Some(3_600_000)), "60:00");
        assert_eq!(format_duration(None), "--:--");
    }

    #[test]
    fn null_controls_describe_themselves() {
        let sink = NullMediaControls;
        sink.push(MediaUpdate::Stopped);
        assert_eq!(sink.describe(), "none");
    }
}
