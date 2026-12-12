use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigFile {
    pub server: Option<String>,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    /// Bearer access token from the native session-exchange login flow.
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix timestamp (seconds) at which `access_token` expires.
    #[serde(default)]
    pub access_token_expires_at: Option<u64>,
}

impl ConfigFile {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        let contents = fs::read_to_string(path)
            .with_context(|| format!("failed to read config from {}", path.display()))?;
        let config = serde_json::from_str(&contents)
            .with_context(|| format!("failed to parse config from {}", path.display()))?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }

        let json = serde_json::to_string_pretty(self)?;
        write_private(path, json.as_bytes())
            .with_context(|| format!("failed to write config to {}", path.display()))
    }
}

/// Writes `contents` readable by the owner only: the config holds tokens.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // mode() only applies on create; tighten an existing 0644 file before writing secrets.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)
}

pub fn default_config_path() -> Result<PathBuf> {
    if let Some(config_dir) = dirs::config_dir() {
        return Ok(config_dir.join("affine-cli").join("config.json"));
    }

    anyhow::bail!("unable to determine a config directory; pass --config explicitly")
}

#[cfg(test)]
mod tests {
    use super::ConfigFile;

    #[test]
    fn serializes_missing_server_as_null() {
        let config = ConfigFile::default();
        let json = serde_json::to_string(&config).expect("config should serialize");

        assert!(json.contains("\"server\":null"));
        assert!(json.contains("\"cookies\":{}"));
    }

    #[test]
    fn save_is_owner_only_even_over_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join("affine-cli-test-perms.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        ConfigFile::default().save(&path).expect("should save");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let _ = std::fs::remove_file(&path);
        assert_eq!(mode & 0o777, 0o600);
    }
}
