//! `config.toml` (in `DataDirs::config`). Every key is optional.
//!
//! ```toml
//! roots = ["A:\\", "K:\\"]          # what to index; default: every fixed local volume
//! exclude = ["C:\\Windows\\WinSxS"] # never indexed
//!
//! [fallback]                        # CLI/UI in-process engine (no service running)
//! max_age_secs = 300                # rescan a cached index older than this
//!
//! [service]
//! rescan_interval_secs = 3600       # volumes without a live feed; 0 = only on request
//! persist_interval_secs = 600       # save changed indexes this often
//! history = true                    # daily directory snapshots + change log
//!
//! [mcp]
//! allow_writes = false              # enables trash_delete / relocate in `ds mcp`
//! ```

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub roots: Vec<String>,
    pub exclude: Vec<String>,
    pub fallback: FallbackSection,
    pub service: ServiceSection,
    pub mcp: McpSection,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct FallbackSection {
    pub max_age_secs: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct ServiceSection {
    pub rescan_interval_secs: u64,
    pub persist_interval_secs: u64,
    pub history: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct McpSection {
    pub allow_writes: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            roots: Vec::new(),
            exclude: Vec::new(),
            fallback: FallbackSection::default(),
            service: ServiceSection::default(),
            mcp: McpSection::default(),
        }
    }
}

impl Default for FallbackSection {
    fn default() -> Self {
        FallbackSection { max_age_secs: 300 }
    }
}

impl Default for ServiceSection {
    fn default() -> Self {
        ServiceSection { rescan_interval_secs: 3600, persist_interval_secs: 600, history: true }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// Load `path`. A missing file is the default config; a bad file gives the default plus a
    /// warning (the service must still start).
    pub fn load(path: &Path) -> (Config, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) => match Config::parse(&text) {
                Ok(c) => (c, None),
                Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), None),
            Err(e) => (Config::default(), Some(format!("{}: {e}", path.display()))),
        }
    }

    pub fn root_paths(&self) -> Vec<PathBuf> {
        self.roots.iter().filter(|s| !s.trim().is_empty()).map(PathBuf::from).collect()
    }

    pub fn exclude_paths(&self) -> Vec<PathBuf> {
        self.exclude.iter().filter(|s| !s.trim().is_empty()).map(PathBuf::from).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.fallback.max_age_secs, 300);
        assert!(!c.mcp.allow_writes);
        let c = Config::parse(
            "roots = ['/a', '/b']\n[fallback]\nmax_age_secs = 5\n[mcp]\nallow_writes = true\n",
        )
        .unwrap();
        assert_eq!(c.root_paths(), vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(c.fallback.max_age_secs, 5);
        assert_eq!(c.service.persist_interval_secs, 600);
        assert!(c.mcp.allow_writes);
        assert!(Config::parse("roots = 5").is_err());
    }
}
