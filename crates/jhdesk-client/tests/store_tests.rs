#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use jhdesk_client::store::{
    CredentialStore, HostStore, MemoryCredentialStore, SavedHost, UngrabChord,
};
use jhdesk_client::ClientError;
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{FitMode, KeyCode};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "jhdesk-client-store-{prefix}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn host_store_persists_multiple_hosts_keymap_and_pin_atomically() -> TestResult {
    let dir = make_temp_dir("persist")?;
    let store_path = dir.join("nested").join("hosts.json");

    let mut store = HostStore::load_or_default(store_path.clone())?;
    assert!(store.list().is_empty());
    assert!(store.get("missing").is_none());

    let mut custom_overrides = BTreeMap::new();
    custom_overrides.insert(KeyCode::CapsLock, KeyCode::ControlLeft);

    let host_a = SavedHost {
        host_id: "mac-studio".to_owned(),
        name: "Mac Studio".to_owned(),
        address: "mac-studio.tail1234.ts.net".to_owned(),
        port: 8443,
        tls_fingerprint_sha256: None,
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides,
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: true,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::windows_default(),
        receive_dir: Some(dir.join("downloads-a")),
    };

    let pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    let host_b = SavedHost {
        host_id: "mini-lan".to_owned(),
        name: "Mac mini LAN".to_owned(),
        address: "100.64.1.25".to_owned(),
        port: 9443,
        tls_fingerprint_sha256: Some(pin.clone()),
        keymap: KeyMapConfig {
            preset: KeyMapPreset::PhysicalPosition,
            custom_overrides: BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::DirectHangul,
        },
        natural_scroll: false,
        fit_mode: FitMode::Actual,
        ungrab_chord: UngrabChord::macos_default(),
        receive_dir: None,
    };

    store.upsert(host_a.clone())?;
    store.upsert(host_b.clone())?;
    assert_eq!(store.list().len(), 2);

    // Updating an existing host replaces it in place without duplicating entries.
    let mut updated_b = host_b;
    updated_b.name = "Mac mini Office".to_owned();
    updated_b.fit_mode = FitMode::Fill;
    store.upsert(updated_b.clone())?;
    assert_eq!(store.list().len(), 2);

    // Verify Unix file permissions are restricted to owner read/write (0o600).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&store_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // No stray temporary files should remain next to hosts.json.
    let parent = store_path
        .parent()
        .ok_or("store path missing parent directory")?;
    let files: Vec<String> = fs::read_dir(parent)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec!["hosts.json".to_owned()]);

    // Reload from disk and verify exact fidelity.
    let mut reloaded = HostStore::load_or_default(store_path)?;
    assert_eq!(reloaded.get("mac-studio"), Some(&host_a));
    assert_eq!(reloaded.get("mini-lan"), Some(&updated_b));
    assert_eq!(
        reloaded
            .get("mini-lan")
            .and_then(|host| host.tls_fingerprint_sha256.as_deref()),
        Some(pin.as_str())
    );

    // Remove persists atomically.
    assert!(reloaded.remove("mac-studio")?);
    assert!(!reloaded.remove("mac-studio")?);
    let after_remove = HostStore::load_or_default(dir.join("nested").join("hosts.json"))?;
    assert_eq!(after_remove.list(), &[updated_b]);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn host_store_rejects_empty_host_id_and_corrupt_file() -> TestResult {
    let dir = make_temp_dir("errors")?;
    let store_path = dir.join("hosts.json");

    let mut store = HostStore::load_or_default(store_path.clone())?;
    let bad_host = SavedHost {
        host_id: "   ".to_owned(),
        name: "Invalid".to_owned(),
        address: "100.64.0.1".to_owned(),
        port: 8443,
        tls_fingerprint_sha256: None,
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides: BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: false,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::default_for_current_os(),
        receive_dir: None,
    };
    assert!(matches!(store.upsert(bad_host), Err(ClientError::Config(_))));

    fs::write(&store_path, "{ not valid json")?;
    assert!(matches!(
        HostStore::load_or_default(store_path),
        Err(ClientError::Config(_))
    ));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ungrab_chord_defaults_match_os_conventions() {
    let win = UngrabChord::windows_default();
    assert_eq!(win.modifiers, vec![KeyCode::ControlLeft, KeyCode::AltLeft]);
    assert_eq!(win.key, KeyCode::Pause);

    let mac = UngrabChord::macos_default();
    assert_eq!(mac.modifiers, vec![KeyCode::ControlLeft, KeyCode::AltLeft]);
    assert_eq!(mac.key, KeyCode::Escape);

    let current = UngrabChord::default_for_current_os();
    #[cfg(target_os = "windows")]
    assert_eq!(current, win);
    #[cfg(not(target_os = "windows"))]
    assert_eq!(current, mac);
}

#[test]
fn memory_credential_store_saves_reads_and_deletes_tokens_by_host_id() -> TestResult {
    let store = MemoryCredentialStore::new();

    assert_eq!(store.get_token("host-a")?, None);
    store.set_token("host-a", "token-a-1")?;
    store.set_token("host-b", "token-b-1")?;
    assert_eq!(store.get_token("host-a")?, Some("token-a-1".to_owned()));
    assert_eq!(store.get_token("host-b")?, Some("token-b-1".to_owned()));

    // Overwrite updates only the targeted host.
    store.set_token("host-a", "token-a-2")?;
    assert_eq!(store.get_token("host-a")?, Some("token-a-2".to_owned()));
    assert_eq!(store.get_token("host-b")?, Some("token-b-1".to_owned()));

    // Delete removes only the targeted host and is idempotent.
    store.delete_token("host-a")?;
    store.delete_token("host-a")?;
    assert_eq!(store.get_token("host-a")?, None);
    assert_eq!(store.get_token("host-b")?, Some("token-b-1".to_owned()));

    // Empty host_id fails explicitly.
    assert!(matches!(
        store.get_token(""),
        Err(ClientError::Credential(_))
    ));
    assert!(matches!(
        store.set_token("   ", "tok"),
        Err(ClientError::Credential(_))
    ));
    assert!(matches!(
        store.delete_token(""),
        Err(ClientError::Credential(_))
    ));

    Ok(())
}
