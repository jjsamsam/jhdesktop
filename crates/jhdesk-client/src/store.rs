#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use jhdesk_core::keymap::KeyMapConfig;
use jhdesk_core::protocol::{FitMode, KeyCode};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::ClientError;

pub const KEYRING_SERVICE_NAME: &str = "jhdesk-client";

const HOST_STORE_VERSION: u32 = 1;
const TEMP_NONCE_BYTES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UngrabChord {
    pub modifiers: Vec<KeyCode>,
    pub key: KeyCode,
}

impl UngrabChord {
    pub fn windows_default() -> Self {
        Self {
            modifiers: vec![KeyCode::ControlLeft, KeyCode::AltLeft],
            key: KeyCode::Pause,
        }
    }

    pub fn macos_default() -> Self {
        Self {
            modifiers: vec![KeyCode::ControlLeft, KeyCode::AltLeft],
            key: KeyCode::Escape,
        }
    }

    pub fn default_for_current_os() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::windows_default()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self::macos_default()
        }
    }
}

impl Default for UngrabChord {
    fn default() -> Self {
        Self::default_for_current_os()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    pub host_id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub tls_fingerprint_sha256: Option<String>,
    pub keymap: KeyMapConfig,
    pub natural_scroll: bool,
    pub fit_mode: FitMode,
    pub ungrab_chord: UngrabChord,
    pub receive_dir: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HostStoreFile {
    version: u32,
    hosts: Vec<SavedHost>,
}

#[derive(Serialize)]
struct HostStoreFileRef<'a> {
    version: u32,
    hosts: &'a [SavedHost],
}

pub struct HostStore {
    path: PathBuf,
    hosts: Vec<SavedHost>,
}

impl HostStore {
    pub fn load_or_default(path: PathBuf) -> Result<Self, ClientError> {
        let hosts = load_hosts(&path)?;
        Ok(Self { path, hosts })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn list(&self) -> &[SavedHost] {
        &self.hosts
    }

    pub fn get(&self, host_id: &str) -> Option<&SavedHost> {
        self.hosts.iter().find(|host| host.host_id == host_id)
    }

    pub fn upsert(&mut self, host: SavedHost) -> Result<(), ClientError> {
        if host.host_id.trim().is_empty() {
            return Err(ClientError::Config("host_id must not be empty".to_owned()));
        }

        if let Some(position) = self
            .hosts
            .iter()
            .position(|existing| existing.host_id == host.host_id)
        {
            let previous = match self.hosts.get_mut(position) {
                Some(slot) => std::mem::replace(slot, host),
                None => return Err(ClientError::Config("host index out of bounds".to_owned())),
            };
            if let Err(err) = self.save() {
                if let Some(slot) = self.hosts.get_mut(position) {
                    *slot = previous;
                }
                return Err(err);
            }
            return Ok(());
        }

        self.hosts.push(host);
        if let Err(err) = self.save() {
            self.hosts.pop();
            return Err(err);
        }
        Ok(())
    }

    pub fn remove(&mut self, host_id: &str) -> Result<bool, ClientError> {
        let Some(position) = self.hosts.iter().position(|host| host.host_id == host_id) else {
            return Ok(false);
        };

        let removed = self.hosts.remove(position);
        if let Err(err) = self.save() {
            self.hosts.insert(position, removed);
            return Err(err);
        }
        Ok(true)
    }

    fn save(&self) -> Result<(), ClientError> {
        let parent = match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        fs::create_dir_all(parent).map_err(|err| ClientError::Io(err.to_string()))?;

        let file_name = self
            .path
            .file_name()
            .ok_or_else(|| ClientError::Config("host store path has no file name".to_owned()))?;
        let tmp_path = parent.join(format!(
            "{}.tmp.{}",
            file_name.to_string_lossy(),
            random_hex::<TEMP_NONCE_BYTES>()
        ));

        let payload = serde_json::to_vec_pretty(&HostStoreFileRef {
            version: HOST_STORE_VERSION,
            hosts: &self.hosts,
        })
        .map_err(|err| ClientError::Config(err.to_string()))?;

        if let Err(err) = write_private_file(&tmp_path, &payload) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ClientError::Io(err.to_string()));
        }

        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ClientError::Io(err.to_string()));
        }

        Ok(())
    }
}

pub trait CredentialStore: Send + Sync {
    fn get_token(&self, host_id: &str) -> Result<Option<String>, ClientError>;
    fn set_token(&self, host_id: &str, token: &str) -> Result<(), ClientError>;
    fn delete_token(&self, host_id: &str) -> Result<(), ClientError>;
}

#[derive(Debug, Clone)]
pub struct KeyringCredentialStore {
    service: String,
}

impl KeyringCredentialStore {
    pub fn new() -> Self {
        Self {
            service: KEYRING_SERVICE_NAME.to_owned(),
        }
    }

    pub fn with_service(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, host_id: &str) -> Result<keyring::Entry, ClientError> {
        validate_host_id(host_id)?;
        keyring::Entry::new(&self.service, host_id)
            .map_err(|err| ClientError::Credential(err.to_string()))
    }
}

impl Default for KeyringCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn get_token(&self, host_id: &str) -> Result<Option<String>, ClientError> {
        let entry = self.entry(host_id)?;
        match entry.get_password() {
            Ok(token) => Ok(Some(token)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(ClientError::Credential(err.to_string())),
        }
    }

    fn set_token(&self, host_id: &str, token: &str) -> Result<(), ClientError> {
        let entry = self.entry(host_id)?;
        entry
            .set_password(token)
            .map_err(|err| ClientError::Credential(err.to_string()))
    }

    fn delete_token(&self, host_id: &str) -> Result<(), ClientError> {
        let entry = self.entry(host_id)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(ClientError::Credential(err.to_string())),
        }
    }
}

#[derive(Debug, Default)]
pub struct MemoryCredentialStore {
    tokens: Mutex<BTreeMap<String, String>>,
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_tokens(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, String>>, ClientError> {
        self.tokens
            .lock()
            .map_err(|_| ClientError::Credential("credential store lock poisoned".to_owned()))
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn get_token(&self, host_id: &str) -> Result<Option<String>, ClientError> {
        validate_host_id(host_id)?;
        let tokens = self.lock_tokens()?;
        // Clone is required to return an owned secret after releasing the mutex guard.
        Ok(tokens.get(host_id).cloned())
    }

    fn set_token(&self, host_id: &str, token: &str) -> Result<(), ClientError> {
        validate_host_id(host_id)?;
        let mut tokens = self.lock_tokens()?;
        tokens.insert(host_id.to_owned(), token.to_owned());
        Ok(())
    }

    fn delete_token(&self, host_id: &str) -> Result<(), ClientError> {
        validate_host_id(host_id)?;
        let mut tokens = self.lock_tokens()?;
        let _ = tokens.remove(host_id);
        Ok(())
    }
}

fn validate_host_id(host_id: &str) -> Result<(), ClientError> {
    if host_id.trim().is_empty() {
        return Err(ClientError::Credential(
            "host_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

fn load_hosts(path: &Path) -> Result<Vec<SavedHost>, ClientError> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(ClientError::Io(err.to_string())),
    };

    let store: HostStoreFile =
        serde_json::from_str(&content).map_err(|err| ClientError::Config(err.to_string()))?;
    if store.version != HOST_STORE_VERSION {
        return Err(ClientError::Config(format!(
            "unsupported host store version: {}",
            store.version
        )));
    }

    let mut seen_ids = BTreeSet::new();
    for host in &store.hosts {
        if host.host_id.trim().is_empty() {
            return Err(ClientError::Config(
                "host store contains empty host_id".to_owned(),
            ));
        }
        if !seen_ids.insert(host.host_id.as_str()) {
            return Err(ClientError::Config(format!(
                "host store contains duplicate host_id: {}",
                host.host_id
            )));
        }
    }

    Ok(store.hosts)
}

fn write_private_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    Ok(())
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}
