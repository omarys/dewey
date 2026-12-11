//! Opening a series folder (or downloaded chapter location) in the user's
//! system file manager or a TUI file manager (`yazi`, `spf`, `ranger`, etc.).

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tracing::warn;

#[cfg(target_os = "macos")]
pub const DEFAULT_FILE_MANAGER: &str = "open";

#[cfg(not(target_os = "macos"))]
pub const DEFAULT_FILE_MANAGER: &str = "xdg-open";

/// Known terminal-based file managers that need the TUI suspended and inherited
/// stdio while they run.
const TUI_FILE_MANAGERS: &[&str] = &[
    "yazi",
    "spf",
    "superfile",
    "ranger",
    "lf",
    "nnn",
    "vifm",
    "mc",
    "broot",
    "joshuto",
    "felix",
    "xplr",
    "fff",
    "clifm",
];

/// TUI file managers that accept a file path directly to open its parent
/// directory with that file focused.
const FILE_HIGHLIGHT_MANAGERS: &[&str] = &["yazi", "ranger", "lf", "vifm", "joshuto"];

pub struct FileManagerRunner {
    command: String,
}

impl FileManagerRunner {
    pub fn new(configured: Option<&str>) -> Self {
        let command = configured
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| DEFAULT_FILE_MANAGER.to_string());
        Self { command }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    fn parts(&self) -> Vec<String> {
        self.command
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    fn program_basename(&self) -> &str {
        let program = self
            .command
            .split_whitespace()
            .next()
            .unwrap_or(&self.command);
        Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(program)
    }

    /// True when the configured file manager runs in the terminal and requires
    /// suspending Dewey's TUI.
    pub fn is_tui(&self) -> bool {
        let base = self.program_basename();
        TUI_FILE_MANAGERS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(base))
    }

    /// Chooses whether to pass a specific file path (for TUI managers that
    /// highlight the file inside its folder) or the directory path.
    pub fn target_for(&self, series_dir: &Path, selected_file: Option<&Path>) -> PathBuf {
        let base = self.program_basename();
        let can_highlight = FILE_HIGHLIGHT_MANAGERS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(base));
        if can_highlight {
            if let Some(file) = selected_file.filter(|p| p.exists()) {
                return file.to_path_buf();
            }
        }
        series_dir.to_path_buf()
    }

    /// Runs a TUI file manager synchronously with inherited stdio.
    pub fn open_tui_and_wait(&self, target: &Path) -> Result<()> {
        if !target.exists() {
            return Err(anyhow!("Path does not exist: {:?}", target));
        }
        let mut parts = self.parts();
        if parts.is_empty() {
            return Err(anyhow!("No file manager configured"));
        }
        let program = parts.remove(0);

        let status = Command::new(&program)
            .args(&parts)
            .arg(target)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| anyhow!("Failed to launch `{}`: {}", program, e))?;

        if !status.success() {
            warn!(
                command = %self.command,
                target = ?target,
                status = %status,
                "File manager exited with a non-zero status"
            );
        }
        Ok(())
    }

    /// Spawns a GUI/system file manager detached with null stdio so it never
    /// blocks or corrupts Dewey's TUI.
    pub fn open_detached(&self, target: &Path) -> Result<()> {
        if !target.exists() {
            return Err(anyhow!("Path does not exist: {:?}", target));
        }
        let mut parts = self.parts();
        if parts.is_empty() {
            return Err(anyhow!("No file manager configured"));
        }
        let program = parts.remove(0);

        Command::new(&program)
            .args(&parts)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("Failed to launch `{}`: {}", program, e))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_system_file_manager_and_is_not_tui() {
        let runner = FileManagerRunner::new(None);
        assert_eq!(runner.command(), DEFAULT_FILE_MANAGER);
        assert!(!runner.is_tui());

        let blank = FileManagerRunner::new(Some("   "));
        assert_eq!(blank.command(), DEFAULT_FILE_MANAGER);
    }

    #[test]
    fn detects_tui_file_managers_with_paths_and_flags() {
        for cmd in [
            "yazi",
            "/usr/bin/yazi",
            "spf",
            "superfile",
            "ranger --cmd=chain",
            "lf",
        ] {
            let runner = FileManagerRunner::new(Some(cmd));
            assert!(runner.is_tui(), "expected TUI for {cmd}");
        }

        for cmd in ["xdg-open", "nautilus", "dolphin", "thunar"] {
            let runner = FileManagerRunner::new(Some(cmd));
            assert!(!runner.is_tui(), "expected GUI for {cmd}");
        }
    }

    #[test]
    fn highlights_file_for_yazi_and_ranger_but_opens_folder_for_xdg_open_and_spf() {
        let dir = std::env::temp_dir();
        let file = dir.join("dewey_fm_target_test.md");
        let _ = std::fs::write(&file, "test");

        let yazi = FileManagerRunner::new(Some("yazi"));
        assert_eq!(yazi.target_for(&dir, Some(&file)), file);

        let ranger = FileManagerRunner::new(Some("ranger"));
        assert_eq!(ranger.target_for(&dir, Some(&file)), file);

        let spf = FileManagerRunner::new(Some("spf"));
        assert_eq!(spf.target_for(&dir, Some(&file)), dir);

        let xdg = FileManagerRunner::new(Some("xdg-open"));
        assert_eq!(xdg.target_for(&dir, Some(&file)), dir);

        let _ = std::fs::remove_file(&file);
    }
}
