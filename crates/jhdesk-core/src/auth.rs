use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::CoreError;

pub const PAIRING_CODE_TTL_SECS: u64 = 300;
pub const PAIRING_MAX_ATTEMPTS: u8 = 5;

const AUTH_STORE_VERSION: u32 = 1;
const PAIRING_CODE_MODULUS: u32 = 1_000_000;
const DEVICE_ID_BYTES: usize = 16;
const TOKEN_BYTES: usize = 32;
const TEMP_NONCE_BYTES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingChallenge {
    pub code: String,
    pub expires_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub token_hash_hex: String,
    pub paired_at_unix: u64,
}

struct ActiveChallenge {
    code: String,
    expires_at_unix: u64,
    failed_attempts: u8,
}

#[derive(Debug, Serialize, Deserialize)]
struct AuthStoreFile {
    version: u32,
    devices: Vec<PairedDevice>,
}

pub struct AuthManager {
    store_path: PathBuf,
    devices: Vec<PairedDevice>,
    active_challenge: Option<ActiveChallenge>,
}

impl AuthManager {
    pub fn new(store_path: PathBuf) -> Result<Self, CoreError> {
        let devices = load_devices(&store_path)?;
        Ok(Self {
            store_path,
            devices,
            active_challenge: None,
        })
    }

    pub fn create_pairing_challenge(&mut self, now_unix: u64) -> PairingChallenge {
        let numeric_code = OsRng.gen_range(0..PAIRING_CODE_MODULUS);
        let code = format!("{numeric_code:06}");
        let expires_at_unix = now_unix.saturating_add(PAIRING_CODE_TTL_SECS);
        let challenge = PairingChallenge {
            code: code.clone(),
            expires_at_unix,
        };
        self.active_challenge = Some(ActiveChallenge {
            code,
            expires_at_unix,
            failed_attempts: 0,
        });
        challenge
    }

    pub fn format_qr_url(fqdn: &str, port: u16, code: &str) -> String {
        format!("https://{fqdn}:{port}/?pair={code}")
    }

    pub fn complete_pairing(
        &mut self,
        code: &str,
        device_name: &str,
        platform: &str,
        now_unix: u64,
    ) -> Result<(PairedDevice, String), CoreError> {
        let Some(challenge) = self.active_challenge.as_mut() else {
            return Err(CoreError::AuthFailed);
        };

        if now_unix > challenge.expires_at_unix {
            self.active_challenge = None;
            return Err(CoreError::AuthFailed);
        }

        let expected_hash = sha256_bytes(challenge.code.as_bytes());
        let provided_hash = sha256_bytes(code.as_bytes());
        if !bool::from(expected_hash.ct_eq(&provided_hash)) {
            challenge.failed_attempts = challenge.failed_attempts.saturating_add(1);
            if challenge.failed_attempts >= PAIRING_MAX_ATTEMPTS {
                self.active_challenge = None;
            }
            return Err(CoreError::AuthFailed);
        }

        // Single-use pairing challenge is always cleared once matched.
        self.active_challenge = None;

        let device_id = random_hex::<DEVICE_ID_BYTES>();
        let raw_token = random_hex::<TOKEN_BYTES>();
        let token_hash_hex = hex::encode(sha256_bytes(raw_token.as_bytes()));

        let device = PairedDevice {
            device_id,
            name: device_name.to_owned(),
            platform: platform.to_owned(),
            token_hash_hex,
            paired_at_unix: now_unix,
        };

        self.devices.push(device);
        if let Err(err) = self.save_store() {
            self.devices.pop();
            return Err(err);
        }

        let Some(stored) = self.devices.last() else {
            return Err(CoreError::Io("paired device missing after save".to_owned()));
        };
        // Clone is required because AuthManager retains ownership while returning the record.
        Ok((stored.clone(), raw_token))
    }

    pub fn verify_token(&self, raw_token: &str) -> Option<&PairedDevice> {
        let candidate_hash = sha256_bytes(raw_token.as_bytes());
        let mut matched = None;
        for device in &self.devices {
            if let Some(stored_hash) = decode_sha256_hex(&device.token_hash_hex) {
                if bool::from(stored_hash.ct_eq(&candidate_hash)) {
                    matched = Some(device);
                }
            }
        }
        matched
    }

    pub fn list_devices(&self) -> &[PairedDevice] {
        &self.devices
    }

    pub fn revoke_device(&mut self, device_id: &str) -> Result<bool, CoreError> {
        let Some(position) = self
            .devices
            .iter()
            .position(|device| device.device_id == device_id)
        else {
            return Ok(false);
        };

        let removed = self.devices.remove(position);
        if let Err(err) = self.save_store() {
            self.devices.insert(position, removed);
            return Err(err);
        }
        Ok(true)
    }

    fn save_store(&self) -> Result<(), CoreError> {
        let parent = match self.store_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        fs::create_dir_all(parent).map_err(|err| CoreError::Io(err.to_string()))?;

        let file_name = self
            .store_path
            .file_name()
            .ok_or_else(|| CoreError::Io("auth store path has no file name".to_owned()))?;
        let tmp_path = parent.join(format!(
            "{}.tmp.{}",
            file_name.to_string_lossy(),
            random_hex::<TEMP_NONCE_BYTES>()
        ));

        let payload = serde_json::to_vec_pretty(&AuthStoreFileRef {
            version: AUTH_STORE_VERSION,
            devices: &self.devices,
        })
        .map_err(|err| CoreError::Serialization(err.to_string()))?;

        let write_result = write_private_file(&tmp_path, &payload);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err.to_string()));
        }

        if let Err(err) = fs::rename(&tmp_path, &self.store_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err.to_string()));
        }

        Ok(())
    }
}

#[derive(Serialize)]
struct AuthStoreFileRef<'a> {
    version: u32,
    devices: &'a [PairedDevice],
}

fn load_devices(store_path: &Path) -> Result<Vec<PairedDevice>, CoreError> {
    let content = match fs::read_to_string(store_path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(CoreError::Io(err.to_string())),
    };

    let store: AuthStoreFile = serde_json::from_str(&content)
        .map_err(|err| CoreError::Serialization(err.to_string()))?;
    if store.version != AUTH_STORE_VERSION {
        return Err(CoreError::Serialization(format!(
            "unsupported auth store version: {}",
            store.version
        )));
    }
    for device in &store.devices {
        if decode_sha256_hex(&device.token_hash_hex).is_none() {
            return Err(CoreError::Serialization(
                "invalid device token hash in auth store".to_owned(),
            ));
        }
    }
    Ok(store.devices)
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

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    Sha256::digest(input).into()
}

fn decode_sha256_hex(hex_str: &str) -> Option<[u8; 32]> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut bytes).ok()?;
    Some(bytes)
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}
