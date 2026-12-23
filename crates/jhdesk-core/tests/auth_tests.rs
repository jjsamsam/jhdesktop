use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use jhdesk_core::auth::{AuthManager, PAIRING_CODE_TTL_SECS, PAIRING_MAX_ATTEMPTS};
use jhdesk_core::CoreError;
use sha2::{Digest, Sha256};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("jhdesk-auth-test-{prefix}-{pid}-{id}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}

#[test]
fn pairing_succeeds_issues_verifiable_token_and_persists_across_reload(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("persist")?;
    let store_path = dir.path().join("nested").join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path.clone())?;
    assert!(auth.list_devices().is_empty());

    let challenge = auth.create_pairing_challenge(now_unix);
    assert_eq!(challenge.code.len(), 6);
    assert!(challenge.code.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(challenge.expires_at_unix, now_unix + PAIRING_CODE_TTL_SECS);

    let (device, raw_token) =
        auth.complete_pairing(&challenge.code, "iPhone 15 Pro", "ios-pwa", now_unix + 10)?;

    assert_eq!(device.name, "iPhone 15 Pro");
    assert_eq!(device.platform, "ios-pwa");
    assert_eq!(device.paired_at_unix, now_unix + 10);
    assert!(!device.device_id.is_empty());
    assert_eq!(raw_token.len(), 64);
    assert!(raw_token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(device.token_hash_hex, raw_token);
    assert_eq!(device.token_hash_hex, sha256_hex(&raw_token));

    // In-memory verification and single-use challenge check.
    assert_eq!(auth.verify_token(&raw_token), Some(&device));
    assert_eq!(auth.verify_token("wrong-token"), None);
    assert_eq!(auth.list_devices().len(), 1);
    let reuse = auth.complete_pairing(&challenge.code, "Replay", "ios-pwa", now_unix + 11);
    assert_eq!(reuse, Err(CoreError::AuthFailed));

    // Store on disk must not contain the raw token or any leftover temp files.
    let persisted_json = fs::read_to_string(&store_path)?;
    assert!(!persisted_json.contains(&raw_token));
    assert!(persisted_json.contains(&device.token_hash_hex));
    let parent = store_path.parent().ok_or("missing parent directory")?;
    let entries: Vec<_> = fs::read_dir(parent)?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(entries.len(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&store_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Reload from disk and confirm token remains verifiable.
    let reloaded = AuthManager::new(store_path)?;
    assert_eq!(reloaded.list_devices(), std::slice::from_ref(&device));
    assert_eq!(reloaded.verify_token(&raw_token), Some(&device));
    assert_eq!(reloaded.verify_token("wrong-token"), None);
    Ok(())
}

#[test]
fn pairing_code_expires_after_300_seconds() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("expiry")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path)?;
    let challenge = auth.create_pairing_challenge(now_unix);

    let expired = auth.complete_pairing(&challenge.code, "Phone", "ios-pwa", now_unix + 301);
    assert_eq!(expired, Err(CoreError::AuthFailed));

    // Once expired, the challenge stays cleared even if called with an earlier timestamp.
    let retry = auth.complete_pairing(&challenge.code, "Phone", "ios-pwa", now_unix + 10);
    assert_eq!(retry, Err(CoreError::AuthFailed));
    Ok(())
}

#[test]
fn pairing_at_exact_ttl_boundary_still_succeeds() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("ttl-boundary")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path)?;
    let challenge = auth.create_pairing_challenge(now_unix);

    let (device, token) = auth.complete_pairing(
        &challenge.code,
        "Pixel",
        "android-pwa",
        now_unix + PAIRING_CODE_TTL_SECS,
    )?;
    assert_eq!(auth.verify_token(&token), Some(&device));
    Ok(())
}

#[test]
fn pairing_locks_out_after_five_failed_attempts() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("lockout")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path)?;
    let challenge = auth.create_pairing_challenge(now_unix);
    let wrong_code = if challenge.code == "000000" {
        "999999"
    } else {
        "000000"
    };

    for attempt in 0..PAIRING_MAX_ATTEMPTS {
        let result = auth.complete_pairing(
            wrong_code,
            "Attacker",
            "unknown",
            now_unix + u64::from(attempt),
        );
        assert_eq!(result, Err(CoreError::AuthFailed));
    }

    let sixth = auth.complete_pairing(
        &challenge.code,
        "Legit Phone",
        "ios-pwa",
        now_unix + u64::from(PAIRING_MAX_ATTEMPTS),
    );
    assert_eq!(sixth, Err(CoreError::AuthFailed));
    assert!(auth.list_devices().is_empty());
    Ok(())
}

#[test]
fn revoked_device_token_is_immediately_rejected_and_persisted(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("revoke")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path.clone())?;
    let first_challenge = auth.create_pairing_challenge(now_unix);
    let (first_device, first_token) =
        auth.complete_pairing(&first_challenge.code, "iPhone", "ios-pwa", now_unix + 1)?;

    let second_challenge = auth.create_pairing_challenge(now_unix + 2);
    let (second_device, second_token) = auth.complete_pairing(
        &second_challenge.code,
        "Galaxy",
        "android-pwa",
        now_unix + 3,
    )?;

    assert!(auth.revoke_device(&first_device.device_id)?);
    assert!(!auth.revoke_device(&first_device.device_id)?);

    assert_eq!(auth.verify_token(&first_token), None);
    assert_eq!(auth.verify_token(&second_token), Some(&second_device));
    assert_eq!(auth.list_devices(), std::slice::from_ref(&second_device));

    let reloaded = AuthManager::new(store_path)?;
    assert_eq!(reloaded.verify_token(&first_token), None);
    assert_eq!(reloaded.verify_token(&second_token), Some(&second_device));
    assert_eq!(
        reloaded.list_devices(),
        std::slice::from_ref(&second_device)
    );
    Ok(())
}

#[test]
fn format_qr_url_uses_https_fqdn_port_and_pair_query() {
    let url = AuthManager::format_qr_url("mac-mini.tail1234.ts.net", 8443, "012345");
    assert_eq!(url, "https://mac-mini.tail1234.ts.net:8443/?pair=012345");
}

#[test]
fn pairing_without_challenge_or_with_wrong_length_fails() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = TestDir::new("missing-challenge")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path)?;
    assert_eq!(
        auth.complete_pairing("123456", "Phone", "ios-pwa", now_unix),
        Err(CoreError::AuthFailed)
    );

    let challenge = auth.create_pairing_challenge(now_unix);
    assert_eq!(
        auth.complete_pairing("12345", "Phone", "ios-pwa", now_unix),
        Err(CoreError::AuthFailed)
    );
    assert_eq!(
        auth.complete_pairing("1234567", "Phone", "ios-pwa", now_unix),
        Err(CoreError::AuthFailed)
    );

    // Three attempts remain before lockout, so the valid code still succeeds on attempt 3.
    let (device, token) = auth.complete_pairing(&challenge.code, "Phone", "ios-pwa", now_unix)?;
    assert_eq!(auth.verify_token(&token), Some(&device));
    Ok(())
}

#[test]
fn new_challenge_resets_failed_attempts() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("reset-attempts")?;
    let store_path = dir.path().join("devices.json");
    let now_unix = 1_700_000_000;

    let mut auth = AuthManager::new(store_path)?;
    let first = auth.create_pairing_challenge(now_unix);
    let wrong = if first.code == "000000" {
        "999999"
    } else {
        "000000"
    };
    for _ in 0..(PAIRING_MAX_ATTEMPTS - 1) {
        assert_eq!(
            auth.complete_pairing(wrong, "Phone", "ios-pwa", now_unix),
            Err(CoreError::AuthFailed)
        );
    }

    let second = auth.create_pairing_challenge(now_unix + 10);
    let second_wrong = if second.code == "000000" {
        "999999"
    } else {
        "000000"
    };
    for _ in 0..(PAIRING_MAX_ATTEMPTS - 1) {
        assert_eq!(
            auth.complete_pairing(second_wrong, "Phone", "ios-pwa", now_unix + 10),
            Err(CoreError::AuthFailed)
        );
    }

    let (device, token) =
        auth.complete_pairing(&second.code, "Phone", "ios-pwa", now_unix + 10)?;
    assert_eq!(auth.verify_token(&token), Some(&device));
    Ok(())
}

#[test]
fn auth_manager_fails_closed_on_corrupted_store() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TestDir::new("corrupt")?;
    let invalid_json_path = dir.path().join("invalid.json");
    fs::write(&invalid_json_path, "{ not valid json")?;
    assert!(matches!(
        AuthManager::new(invalid_json_path),
        Err(CoreError::Serialization(_))
    ));

    let bad_hash_path = dir.path().join("bad_hash.json");
    fs::write(
        &bad_hash_path,
        r#"{"version":1,"devices":[{"device_id":"d1","name":"Phone","platform":"ios-pwa","token_hash_hex":"not-hex","paired_at_unix":1}]}"#,
    )?;
    assert!(matches!(
        AuthManager::new(bad_hash_path),
        Err(CoreError::Serialization(_))
    ));

    let bad_version_path = dir.path().join("bad_version.json");
    fs::write(&bad_version_path, r#"{"version":99,"devices":[]}"#)?;
    assert!(matches!(
        AuthManager::new(bad_version_path),
        Err(CoreError::Serialization(_))
    ));
    Ok(())
}
