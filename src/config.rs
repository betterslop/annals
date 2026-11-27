use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::util::expand_tilde;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub search: SearchConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub claude: ProviderConfig,
    #[serde(default)]
    pub codex: ProviderConfig,
    #[serde(default)]
    pub pi: ProviderConfig,
    #[serde(default)]
    pub opencode: ProviderConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchConfig {
    #[serde(default = "default_limit")]
    pub default_limit: usize,
    #[serde(default = "default_true")]
    pub prefer_current_repo: bool,
}

fn default_true() -> bool {
    true
}

fn default_limit() -> usize {
    25
}

impl Default for Config {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
        Self {
            providers: ProvidersConfig {
                claude: ProviderConfig {
                    enabled: true,
                    paths: vec![home.join(".claude/projects").to_string_lossy().to_string()],
                },
                codex: ProviderConfig {
                    enabled: true,
                    paths: vec![codex_home().join("sessions").to_string_lossy().to_string()],
                },
                pi: ProviderConfig {
                    enabled: true,
                    paths: vec![home.join(".pi/agent/sessions").to_string_lossy().to_string()],
                },
                opencode: ProviderConfig {
                    enabled: true,
                    paths: vec![opencode_db().to_string_lossy().to_string()],
                },
            },
            search: SearchConfig {
                default_limit: 25,
                prefer_current_repo: true,
            },
        }
    }
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Config::default().providers
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paths: Vec::new(),
        }
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Config::default().search
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            return Ok(Self::default());
        }

        let raw =
            fs::read_to_string(&path).with_context(|| format!("failed to read config file {}", path.display()))?;
        let mut config: Self = toml::from_str(&raw).with_context(|| "failed to parse config TOML")?;

        let defaults = Self::default();
        if config.providers.claude.paths.is_empty() {
            config.providers.claude.paths = defaults.providers.claude.paths;
        }
        if config.providers.codex.paths.is_empty() {
            config.providers.codex.paths = defaults.providers.codex.paths;
        }
        if config.providers.pi.paths.is_empty() {
            config.providers.pi.paths = defaults.providers.pi.paths;
        }
        if config.providers.opencode.paths.is_empty() {
            config.providers.opencode.paths = defaults.providers.opencode.paths;
        }
        Ok(config)
    }

    pub fn config_path() -> PathBuf {
        bs_tui_common::paths::config_dir("annals")
            .unwrap_or_else(|| PathBuf::from("~/.config/annals"))
            .join("config.toml")
    }

    /// The store: `$XDG_DATA_HOME/annals/store.db`, else `~/.local/share/annals/store.db`
    pub fn store_path() -> PathBuf {
        bs_tui_common::paths::data_dir("annals")
            .unwrap_or_else(|| PathBuf::from("~/.local/share/annals"))
            .join("store.db")
    }

    pub fn claude_paths(&self) -> Vec<PathBuf> {
        self.providers
            .claude
            .paths
            .iter()
            .map(|path| expand_tilde(path))
            .collect()
    }

    pub fn codex_paths(&self) -> Vec<PathBuf> {
        self.providers
            .codex
            .paths
            .iter()
            .map(|path| expand_tilde(path))
            .collect()
    }

    pub fn pi_paths(&self) -> Vec<PathBuf> {
        self.providers.pi.paths.iter().map(|path| expand_tilde(path)).collect()
    }

    /// OpenCode database files; a directory entry means `<dir>/opencode.db`.
    pub fn opencode_paths(&self) -> Vec<PathBuf> {
        self.providers
            .opencode
            .paths
            .iter()
            .map(|path| expand_tilde(path))
            .map(|path| if path.is_dir() { path.join("opencode.db") } else { path })
            .collect()
    }

    pub fn codex_home(&self) -> PathBuf {
        codex_home()
    }
}

/// Codex's data directory: `$CODEX_HOME` if set, else `~/.codex`.
fn codex_home() -> PathBuf {
    match std::env::var("CODEX_HOME") {
        Ok(value) if !value.trim().is_empty() => expand_tilde(value.trim()),
        _ => dirs::home_dir().unwrap_or_else(|| PathBuf::from("~")).join(".codex"),
    }
}

/// OpenCode's database: `$XDG_DATA_HOME/opencode/opencode.db`, else `~/.local/share/opencode/opencode.db`.
fn opencode_db() -> PathBuf {
    let data_home = match std::env::var("XDG_DATA_HOME") {
        Ok(value) if !value.trim().is_empty() => expand_tilde(value.trim()),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("~"))
            .join(".local/share"),
    };
    data_home.join("opencode/opencode.db")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_and_store_follow_xdg() {
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/xdg/config") };
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("XDG_DATA_HOME", "/xdg/data") };
        assert_eq!(Config::config_path(), PathBuf::from("/xdg/config/annals/config.toml"));
        assert_eq!(Config::store_path(), PathBuf::from("/xdg/data/annals/store.db"));
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
        // FIXME: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::remove_var("XDG_DATA_HOME") };
        let home = dirs::home_dir().unwrap();
        assert_eq!(Config::config_path(), home.join(".config/annals/config.toml"));
        assert_eq!(Config::store_path(), home.join(".local/share/annals/store.db"));
    }
}
