//! Where agent configuration lives, for the real user or for a sandbox.

use std::fs;
use std::path::{Path, PathBuf};

use anvil_core::EnvMode;

use crate::error::{AgentError, Result};

/// User directories relevant to agent configuration.
///
/// In [`EnvMode::Sandbox`] every path is below the sandbox directory and the
/// override variables (`APPDATA`, `LOCALAPPDATA`, `CODEX_HOME`, `COPILOT_HOME`,
/// `XDG_CONFIG_HOME`, `CLAUDE_CONFIG_DIR`, `OPENCODE_CONFIG_DIR`, `KIRO_HOME`)
/// are ignored, so a sandbox can never leak into the real user profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPaths {
    /// `%USERPROFILE%`.
    pub home: PathBuf,
    /// `%APPDATA%` (`%USERPROFILE%\AppData\Roaming`).
    pub appdata: PathBuf,
    /// `%LOCALAPPDATA%` (`%USERPROFILE%\AppData\Local`).
    pub localappdata: PathBuf,
    /// `$CODEX_HOME` override.
    pub codex_home: Option<PathBuf>,
    /// `$COPILOT_HOME` override.
    pub copilot_home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME` override (OpenCode).
    pub xdg_config_home: Option<PathBuf>,
    /// `$CLAUDE_CONFIG_DIR` override (Claude Code: `.claude.json` and `skills/` live there).
    pub claude_config_dir: Option<PathBuf>,
    /// `$OPENCODE_CONFIG_DIR` override (extra OpenCode directory searched for skills).
    pub opencode_config_dir: Option<PathBuf>,
    /// `$KIRO_HOME` override (replaces `~/.kiro`).
    pub kiro_home: Option<PathBuf>,
}

fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

impl AgentPaths {
    pub fn from_mode(mode: &EnvMode) -> Result<Self> {
        match mode {
            EnvMode::Sandbox(root) => Ok(Self::sandbox(root)),
            EnvMode::Real => Self::real(),
        }
    }

    /// Fake home at `<root>/home` (same layout as `anvil-env`'s sandbox).
    pub fn sandbox(root: &Path) -> Self {
        let home = root.join("home");
        Self {
            appdata: home.join("AppData").join("Roaming"),
            localappdata: home.join("AppData").join("Local"),
            codex_home: None,
            copilot_home: None,
            xdg_config_home: None,
            claude_config_dir: None,
            opencode_config_dir: None,
            kiro_home: None,
            home,
        }
    }

    pub fn real() -> Result<Self> {
        let home = env_dir("USERPROFILE")
            .or_else(|| env_dir("HOME"))
            .ok_or_else(|| AgentError::Environment("the user home directory (%USERPROFILE%)".into()))?;
        let appdata = env_dir("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"));
        let localappdata = env_dir("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData").join("Local"));
        Ok(Self {
            appdata,
            localappdata,
            codex_home: env_dir("CODEX_HOME"),
            copilot_home: env_dir("COPILOT_HOME"),
            xdg_config_home: env_dir("XDG_CONFIG_HOME"),
            claude_config_dir: env_dir("CLAUDE_CONFIG_DIR"),
            opencode_config_dir: env_dir("OPENCODE_CONFIG_DIR"),
            kiro_home: env_dir("KIRO_HOME"),
            home,
        })
    }

    /// `~/.claude.json` (`$CLAUDE_CONFIG_DIR\.claude.json` when set).
    pub fn claude_cli_config(&self) -> PathBuf {
        match &self.claude_config_dir {
            Some(dir) => dir.join(".claude.json"),
            None => self.home.join(".claude.json"),
        }
    }

    /// `~/.claude` (`$CLAUDE_CONFIG_DIR` when set).
    pub fn claude_dir(&self) -> PathBuf {
        self.claude_config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".claude"))
    }

    /// Data directory of the Microsoft Store (MSIX) build of Claude Desktop, if present:
    /// `%LOCALAPPDATA%\Packages\Claude_<publisher id>\LocalCache\Roaming\Claude`.
    pub fn claude_desktop_msix_dir(&self) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(self.localappdata.join("Packages"))
            .ok()?
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("claude_")
            })
            .map(|e| e.path().join("LocalCache").join("Roaming").join("Claude"))
            .filter(|dir| dir.is_dir())
            .collect();
        dirs.sort();
        dirs.into_iter().next()
    }

    /// Claude Desktop configuration directory: the MSIX one when it exists,
    /// otherwise `%APPDATA%\Claude`.
    pub fn claude_desktop_dir(&self) -> PathBuf {
        self.claude_desktop_msix_dir()
            .unwrap_or_else(|| self.appdata.join("Claude"))
    }

    pub fn codex_dir(&self) -> PathBuf {
        self.codex_home.clone().unwrap_or_else(|| self.home.join(".codex"))
    }

    /// `~/.agents` (shared skills directory read by Codex).
    pub fn shared_agents_dir(&self) -> PathBuf {
        self.home.join(".agents")
    }

    pub fn antigravity_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity")
    }

    /// `~/.gemini/config` (official Antigravity global customization discovery root).
    pub fn gemini_config_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("config")
    }

    /// `~/.gemini` (Gemini CLI global config/skills root).
    pub fn gemini_cli_dir(&self) -> PathBuf {
        self.home.join(".gemini")
    }

    /// `~/.cursor` (Cursor global MCP and skills root).
    pub fn cursor_dir(&self) -> PathBuf {
        self.home.join(".cursor")
    }

    /// `%APPDATA%\Code\User` (VS Code user configuration directory).
    pub fn vscode_user_dir(&self) -> PathBuf {
        self.appdata.join("Code").join("User")
    }

    /// `~/.copilot` (GitHub Copilot CLI config and global skills root; `$COPILOT_HOME` overrides).
    pub fn copilot_dir(&self) -> PathBuf {
        self.copilot_home.clone().unwrap_or_else(|| self.home.join(".copilot"))
    }

    /// `~/.codeium/windsurf` (Windsurf global MCP and skills root).
    pub fn windsurf_dir(&self) -> PathBuf {
        self.home.join(".codeium").join("windsurf")
    }

    /// `~/.config/opencode` (OpenCode global config and skills root; `$XDG_CONFIG_HOME` overrides).
    pub fn opencode_dir(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
            .join("opencode")
    }

    /// Where OpenCode skills go: `$OPENCODE_CONFIG_DIR\skills` when set, otherwise
    /// `skills\` of [`Self::opencode_dir`]. The MCP entry stays in the global
    /// `opencode.json`, which OpenCode always reads.
    pub fn opencode_skills_dir(&self) -> PathBuf {
        self.opencode_config_dir
            .clone()
            .unwrap_or_else(|| self.opencode_dir())
            .join("skills")
    }

    /// `~/.kiro` (global MCP settings, skills and steering shared by Kiro CLI and the
    /// Kiro IDE; `$KIRO_HOME` overrides).
    pub fn kiro_dir(&self) -> PathBuf {
        self.kiro_home.clone().unwrap_or_else(|| self.home.join(".kiro"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_paths_stay_inside_the_sandbox() {
        let root = Path::new("/sandbox");
        let p = AgentPaths::from_mode(&EnvMode::Sandbox(root.into())).unwrap();
        for path in [
            p.claude_cli_config(),
            p.claude_desktop_dir(),
            p.codex_dir(),
            p.antigravity_dir(),
            p.shared_agents_dir(),
            p.gemini_cli_dir(),
            p.cursor_dir(),
            p.vscode_user_dir(),
            p.copilot_dir(),
            p.windsurf_dir(),
            p.opencode_dir(),
            p.opencode_skills_dir(),
            p.kiro_dir(),
            p.localappdata.clone(),
        ] {
            assert!(path.starts_with(root), "{}", path.display());
        }
        assert_eq!(p.kiro_dir(), root.join("home").join(".kiro"));
        assert_eq!(p.localappdata, root.join("home").join("AppData").join("Local"));
    }

    #[test]
    fn overrides() {
        let mut p = AgentPaths::sandbox(Path::new("/s"));
        p.codex_home = Some("/data/codex".into());
        assert_eq!(p.codex_dir(), PathBuf::from("/data/codex"));

        p.claude_config_dir = Some("/data/claude".into());
        assert_eq!(p.claude_cli_config(), Path::new("/data/claude").join(".claude.json"));
        assert_eq!(p.claude_dir(), PathBuf::from("/data/claude"));

        assert_eq!(p.opencode_skills_dir(), p.opencode_dir().join("skills"));
        p.opencode_config_dir = Some("/data/opencode".into());
        assert_eq!(p.opencode_skills_dir(), Path::new("/data/opencode").join("skills"));
        assert_eq!(p.opencode_dir(), Path::new("/s/home/.config").join("opencode"));

        p.kiro_home = Some("/data/kiro".into());
        assert_eq!(p.kiro_dir(), PathBuf::from("/data/kiro"));
    }

    #[test]
    fn claude_desktop_prefers_the_msix_data_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let p = AgentPaths::sandbox(tmp.path());
        assert_eq!(p.claude_desktop_dir(), p.appdata.join("Claude"));
        // A package without the roaming Claude folder is ignored.
        let other = p.localappdata.join("Packages").join("Claude_aaaa");
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(
            p.localappdata
                .join("Packages")
                .join("NotClaude_x/LocalCache/Roaming/Claude"),
        )
        .unwrap();
        assert_eq!(p.claude_desktop_msix_dir(), None);
        let msix = p
            .localappdata
            .join("Packages")
            .join("Claude_pzs8sxrjxfjjc")
            .join("LocalCache")
            .join("Roaming")
            .join("Claude");
        fs::create_dir_all(&msix).unwrap();
        assert_eq!(p.claude_desktop_dir(), msix);
    }
}
