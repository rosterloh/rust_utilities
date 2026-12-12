use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigFile {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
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

    /// True if there is no access token, or it is within 60s of expiring (or already expired).
    pub fn needs_refresh(&self, now: u64) -> bool {
        match (&self.access_token, self.access_token_expires_at) {
            (Some(_), Some(expires_at)) => now + 60 >= expires_at,
            (Some(_), None) => false,
            (None, _) => true,
        }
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
        return Ok(config_dir.join("strava-cli").join("config.json"));
    }

    anyhow::bail!("unable to determine a config directory; pass --config explicitly")
}

#[cfg(test)]
mod tests {
    use super::ConfigFile;

    #[test]
    fn round_trips_through_json() {
        let config = ConfigFile {
            client_id: Some("123".into()),
            client_secret: Some("secret".into()),
            access_token: Some("token".into()),
            refresh_token: Some("refresh".into()),
            access_token_expires_at: Some(1_700_000_000),
        };
        let json = serde_json::to_string(&config).expect("should serialize");
        let round_tripped: ConfigFile = serde_json::from_str(&json).expect("should deserialize");
        assert_eq!(config, round_tripped);
    }

    #[test]
    fn needs_refresh_when_no_token() {
        let config = ConfigFile::default();
        assert!(config.needs_refresh(1_700_000_000));
    }

    #[test]
    fn needs_refresh_when_expired() {
        let config = ConfigFile {
            access_token: Some("token".into()),
            access_token_expires_at: Some(1_000),
            ..ConfigFile::default()
        };
        assert!(config.needs_refresh(2_000));
    }

    #[test]
    fn does_not_need_refresh_when_valid() {
        let config = ConfigFile {
            access_token: Some("token".into()),
            access_token_expires_at: Some(2_000),
            ..ConfigFile::default()
        };
        assert!(!config.needs_refresh(1_000));
    }

    #[test]
    fn needs_refresh_within_skew_buffer() {
        let config = ConfigFile {
            access_token: Some("token".into()),
            access_token_expires_at: Some(2_000),
            ..ConfigFile::default()
        };
        // 1_950 + 60 >= 2_000, so this should already report needing a refresh.
        assert!(config.needs_refresh(1_950));
    }

    #[test]
    fn save_then_load_round_trips_through_disk() {
        let path = std::env::temp_dir().join("strava-cli-test-save-load.json");
        let _ = std::fs::remove_file(&path);

        let config = ConfigFile {
            client_id: Some("123".into()),
            client_secret: Some("secret".into()),
            access_token: Some("token".into()),
            refresh_token: Some("refresh".into()),
            access_token_expires_at: Some(1_700_000_000),
        };
        config.save(&path).expect("should save");
        let loaded = ConfigFile::load(&path).expect("should load");
        assert_eq!(config, loaded);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_missing_file_returns_default() {
        let path = std::env::temp_dir().join("strava-cli-test-missing.json");
        let _ = std::fs::remove_file(&path);

        let loaded = ConfigFile::load(&path).expect("should load default");
        assert_eq!(loaded, ConfigFile::default());
    }

    #[test]
    fn save_is_owner_only_even_over_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join("strava-cli-test-perms.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        ConfigFile::default().save(&path).expect("should save");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let _ = std::fs::remove_file(&path);
        assert_eq!(mode & 0o777, 0o600);
    }
}
