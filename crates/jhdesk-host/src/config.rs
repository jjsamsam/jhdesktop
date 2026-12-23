#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::HostError;

pub const DEFAULT_LISTEN_PORT: u16 = 8443;

const CONFIG_FILE_NAME: &str = "config.json";
const AUTH_STORE_FILE_NAME: &str = "devices.json";
const CERT_DIR_NAME: &str = "certs";
const TEMP_NONCE_BYTES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub listen_port: u16,
    pub receive_dir: PathBuf,
    pub prevent_idle_sleep_on_ac: bool,
    pub data_dir: PathBuf,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self::default_for_data_dir(Self::default_data_dir())
    }
}

impl HostConfig {
    pub fn default_data_dir() -> PathBuf {
        let Some(home) = std::env::var_os("HOME") else {
            return PathBuf::from(".jhdesk");
        };
        let home_path = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            home_path.join("Library").join("Application Support").join("jhdesk")
        } else {
            home_path.join(".local").join("share").join("jhdesk")
        }
    }

    pub fn default_receive_dir() -> PathBuf {
        let Some(home) = std::env::var_os("HOME") else {
            return PathBuf::from("downloads");
        };
        PathBuf::from(home).join("Downloads").join("jhdesk")
    }

    pub fn default_for_data_dir(data_dir: PathBuf) -> Self {
        Self {
            listen_port: DEFAULT_LISTEN_PORT,
            receive_dir: Self::default_receive_dir(),
            prevent_idle_sleep_on_ac: true,
            data_dir,
        }
    }

    pub fn config_path(data_dir: &Path) -> PathBuf {
        data_dir.join(CONFIG_FILE_NAME)
    }

    pub fn auth_store_path(&self) -> PathBuf {
        self.data_dir.join(AUTH_STORE_FILE_NAME)
    }

    pub fn cert_dir(&self) -> PathBuf {
        self.data_dir.join(CERT_DIR_NAME)
    }

    pub fn load_or_default(data_dir: &Path) -> Result<Self, HostError> {
        let path = Self::config_path(data_dir);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default_for_data_dir(data_dir.to_path_buf()));
            }
            Err(err) => return Err(HostError::Io(err.to_string())),
        };
        serde_json::from_str(&content)
            .map_err(|err| HostError::Config(format!("failed to parse {}: {err}", path.display())))
    }

    pub fn save(&self) -> Result<(), HostError> {
        let path = Self::config_path(&self.data_dir);
        let payload = serde_json::to_vec_pretty(self)
            .map_err(|err| HostError::Config(format!("failed to serialize config: {err}")))?;
        atomic_write_file(&path, &payload, 0o600)
    }
}

pub(crate) fn atomic_write_file(path: &Path, data: &[u8], mode: u32) -> Result<(), HostError> {
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| HostError::Io(err.to_string()))?;

    let file_name = path
        .file_name()
        .ok_or_else(|| HostError::Io("target path has no file name".to_owned()))?;
    let tmp_path = parent.join(format!(
        "{}.tmp.{}",
        file_name.to_string_lossy(),
        random_hex_nonce()
    ));

    let write_res = write_new_file(&tmp_path, data, mode);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(HostError::Io(err.to_string()));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(HostError::Io(err.to_string()));
    }

    Ok(())
}

pub(crate) fn random_hex_nonce() -> String {
    let mut bytes = [0u8; TEMP_NONCE_BYTES];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn write_new_file(path: &Path, data: &[u8], _mode: u32) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(_mode);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    Ok(())
}
