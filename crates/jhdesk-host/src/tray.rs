#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use jhdesk_core::auth::{AuthManager, PairedDevice};
use qrcode::render::svg;
use qrcode::render::unicode::Dense1x2;
use qrcode::QrCode;
use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::config::HostConfig;
use crate::HostError;

pub const SCREEN_RECORDING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

pub const PAIRING_CODE_MENU_LABEL: &str = "페어링 코드 생성 (6자리 + QR)";
pub const PREVENT_SLEEP_MENU_LABEL: &str = "전원 연결 시 시스템 절전 방지";
pub const LOGIN_ITEM_MENU_LABEL: &str = "로그인 시 자동 시작";
pub const QUIT_MENU_LABEL: &str = "종료";

const MENU_ID_GENERATE_PAIRING: &str = "generate_pairing";
const MENU_ID_PERM_SCREEN: &str = "perm_screen_recording";
const MENU_ID_PERM_ACCESSIBILITY: &str = "perm_accessibility";
const MENU_ID_TOGGLE_PREVENT_SLEEP: &str = "toggle_prevent_sleep";
const MENU_ID_TOGGLE_LOGIN_ITEM: &str = "toggle_login_item";
const MENU_ID_QUIT: &str = "quit";
const MENU_ID_REVOKE_PREFIX: &str = "revoke:";

const TRAY_ICON_SIZE: u32 = 22;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingDisplay {
    pub code: String,
    pub url: String,
    pub expires_at_unix: u64,
    pub qr_utf8: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayDeviceItem {
    pub device_id: String,
    pub name: String,
    pub platform: String,
}

impl From<&PairedDevice> for TrayDeviceItem {
    fn from(device: &PairedDevice) -> Self {
        Self {
            device_id: device.device_id.clone(),
            name: device.name.clone(),
            platform: device.platform.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraySnapshot {
    pub status_text: String,
    pub tailscale_url: Option<String>,
    pub screen_recording_granted: bool,
    pub accessibility_granted: bool,
    pub paired_devices: Vec<TrayDeviceItem>,
    pub prevent_idle_sleep_on_ac: bool,
    pub login_item_enabled: bool,
    pub active_pairing: Option<PairingDisplay>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    GeneratePairingCode,
    OpenScreenRecordingSettings,
    OpenAccessibilitySettings,
    RevokeDevice(String),
    TogglePreventIdleSleep,
    ToggleLoginItem,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEffect {
    ShowPairing(PairingDisplay),
    OpenSystemSettings(&'static str),
    DeviceRevoked { device_id: String, removed: bool },
    PreventIdleSleepChanged(bool),
    LoginItemChanged(bool),
    QuitRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuKind {
    Item,
    Check { checked: bool },
    Separator,
    SubmenuHeader,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuEntry {
    pub id: Option<String>,
    pub label: String,
    pub enabled: bool,
    pub kind: TrayMenuKind,
    pub action: Option<TrayAction>,
    pub children: Vec<TrayMenuEntry>,
}

pub fn render_pairing_qr(url: &str) -> Result<(String, String), HostError> {
    let qr = QrCode::new(url.as_bytes())
        .map_err(|err| HostError::Tray(format!("failed to encode pairing QR code: {err}")))?;
    let utf8 = qr
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    let svg_markup = qr
        .render::<svg::Color<'_>>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Ok((utf8, svg_markup))
}

pub struct TrayState {
    snapshot: TraySnapshot,
    action_map: BTreeMap<String, TrayAction>,
}

impl TrayState {
    pub fn new(snapshot: TraySnapshot) -> Self {
        let mut state = Self {
            snapshot,
            action_map: BTreeMap::new(),
        };
        let _ = state.build_menu_model();
        state
    }

    pub fn snapshot(&self) -> &TraySnapshot {
        &self.snapshot
    }

    pub fn update_snapshot(&mut self, snapshot: TraySnapshot) {
        self.snapshot = snapshot;
        let _ = self.build_menu_model();
    }

    pub fn resolve_menu_id(&self, menu_id: &str) -> Option<&TrayAction> {
        self.action_map.get(menu_id)
    }

    pub fn build_menu_model(&mut self) -> Vec<TrayMenuEntry> {
        let mut entries = Vec::new();
        self.action_map.clear();

        entries.push(TrayMenuEntry {
            id: None,
            label: format!("상태: {}", self.snapshot.status_text),
            enabled: false,
            kind: TrayMenuKind::Item,
            action: None,
            children: Vec::new(),
        });

        let url_label = self
            .snapshot
            .tailscale_url
            .as_deref()
            .unwrap_or("미연결 (Tailscale 확인 필요)");
        entries.push(TrayMenuEntry {
            id: None,
            label: format!("접속 주소: {url_label}"),
            enabled: false,
            kind: TrayMenuKind::Item,
            action: None,
            children: Vec::new(),
        });

        if let Some(pairing) = &self.snapshot.active_pairing {
            entries.push(TrayMenuEntry {
                id: None,
                label: format!("활성 페어링 코드: {}", pairing.code),
                enabled: false,
                kind: TrayMenuKind::Item,
                action: None,
                children: Vec::new(),
            });
        }

        entries.push(separator_entry());

        entries.push(action_item(
            &mut self.action_map,
            MENU_ID_GENERATE_PAIRING.to_owned(),
            PAIRING_CODE_MENU_LABEL.to_owned(),
            TrayAction::GeneratePairingCode,
        ));

        if !self.snapshot.screen_recording_granted || !self.snapshot.accessibility_granted {
            entries.push(separator_entry());
            if !self.snapshot.screen_recording_granted {
                entries.push(action_item(
                    &mut self.action_map,
                    MENU_ID_PERM_SCREEN.to_owned(),
                    "권한 필요: 화면 녹화 설정 열기".to_owned(),
                    TrayAction::OpenScreenRecordingSettings,
                ));
            }
            if !self.snapshot.accessibility_granted {
                entries.push(action_item(
                    &mut self.action_map,
                    MENU_ID_PERM_ACCESSIBILITY.to_owned(),
                    "권한 필요: 손쉬운 사용 설정 열기".to_owned(),
                    TrayAction::OpenAccessibilitySettings,
                ));
            }
        }

        entries.push(separator_entry());

        let mut device_children = Vec::new();
        if self.snapshot.paired_devices.is_empty() {
            device_children.push(TrayMenuEntry {
                id: None,
                label: "페어링된 기기 없음".to_owned(),
                enabled: false,
                kind: TrayMenuKind::Item,
                action: None,
                children: Vec::new(),
            });
        } else {
            for device in &self.snapshot.paired_devices {
                let menu_id = format!("{MENU_ID_REVOKE_PREFIX}{}", device.device_id);
                let action = TrayAction::RevokeDevice(device.device_id.clone());
                let label = format!("해제: {} ({})", device.name, device.platform);
                device_children.push(action_item(&mut self.action_map, menu_id, label, action));
            }
        }
        entries.push(TrayMenuEntry {
            id: None,
            label: format!("페어링된 기기 ({})", self.snapshot.paired_devices.len()),
            enabled: true,
            kind: TrayMenuKind::SubmenuHeader,
            action: None,
            children: device_children,
        });

        entries.push(separator_entry());

        self.action_map.insert(
            MENU_ID_TOGGLE_PREVENT_SLEEP.to_owned(),
            TrayAction::TogglePreventIdleSleep,
        );
        entries.push(TrayMenuEntry {
            id: Some(MENU_ID_TOGGLE_PREVENT_SLEEP.to_owned()),
            label: PREVENT_SLEEP_MENU_LABEL.to_owned(),
            enabled: true,
            kind: TrayMenuKind::Check {
                checked: self.snapshot.prevent_idle_sleep_on_ac,
            },
            action: Some(TrayAction::TogglePreventIdleSleep),
            children: Vec::new(),
        });

        self.action_map
            .insert(MENU_ID_TOGGLE_LOGIN_ITEM.to_owned(), TrayAction::ToggleLoginItem);
        entries.push(TrayMenuEntry {
            id: Some(MENU_ID_TOGGLE_LOGIN_ITEM.to_owned()),
            label: LOGIN_ITEM_MENU_LABEL.to_owned(),
            enabled: true,
            kind: TrayMenuKind::Check {
                checked: self.snapshot.login_item_enabled,
            },
            action: Some(TrayAction::ToggleLoginItem),
            children: Vec::new(),
        });

        entries.push(separator_entry());

        entries.push(action_item(
            &mut self.action_map,
            MENU_ID_QUIT.to_owned(),
            QUIT_MENU_LABEL.to_owned(),
            TrayAction::Quit,
        ));

        entries
    }

    pub fn apply_action_with_auth(
        &mut self,
        action: &TrayAction,
        auth: &mut AuthManager,
        config: &mut HostConfig,
        fqdn: &str,
        now_unix: u64,
    ) -> Result<TrayEffect, HostError> {
        let effect = match action {
            TrayAction::GeneratePairingCode => {
                let challenge = auth.create_pairing_challenge(now_unix);
                let url = AuthManager::format_qr_url(fqdn, config.listen_port, &challenge.code);
                let (qr_utf8, qr_svg) = render_pairing_qr(&url)?;
                let pairing = PairingDisplay {
                    code: challenge.code,
                    url,
                    expires_at_unix: challenge.expires_at_unix,
                    qr_utf8,
                    qr_svg,
                };
                self.snapshot.active_pairing = Some(pairing.clone());
                TrayEffect::ShowPairing(pairing)
            }
            TrayAction::OpenScreenRecordingSettings => {
                TrayEffect::OpenSystemSettings(SCREEN_RECORDING_SETTINGS_URL)
            }
            TrayAction::OpenAccessibilitySettings => {
                TrayEffect::OpenSystemSettings(ACCESSIBILITY_SETTINGS_URL)
            }
            TrayAction::RevokeDevice(device_id) => {
                let removed = auth.revoke_device(device_id)?;
                self.snapshot.paired_devices = auth
                    .list_devices()
                    .iter()
                    .map(TrayDeviceItem::from)
                    .collect();
                TrayEffect::DeviceRevoked {
                    device_id: device_id.clone(),
                    removed,
                }
            }
            TrayAction::TogglePreventIdleSleep => {
                let previous = config.prevent_idle_sleep_on_ac;
                let next = !previous;
                config.prevent_idle_sleep_on_ac = next;
                if let Err(err) = config.save() {
                    config.prevent_idle_sleep_on_ac = previous;
                    return Err(err);
                }
                self.snapshot.prevent_idle_sleep_on_ac = next;
                TrayEffect::PreventIdleSleepChanged(next)
            }
            TrayAction::ToggleLoginItem => {
                let next = !self.snapshot.login_item_enabled;
                self.snapshot.login_item_enabled = next;
                TrayEffect::LoginItemChanged(next)
            }
            TrayAction::Quit => TrayEffect::QuitRequested,
        };

        let _ = self.build_menu_model();
        Ok(effect)
    }
}

fn separator_entry() -> TrayMenuEntry {
    TrayMenuEntry {
        id: None,
        label: String::new(),
        enabled: false,
        kind: TrayMenuKind::Separator,
        action: None,
        children: Vec::new(),
    }
}

fn action_item(
    action_map: &mut BTreeMap<String, TrayAction>,
    id: String,
    label: String,
    action: TrayAction,
) -> TrayMenuEntry {
    // Store id -> action mapping alongside the menu descriptor so event callbacks resolve O(log n).
    action_map.insert(id.clone(), action.clone());
    TrayMenuEntry {
        id: Some(id),
        label,
        enabled: true,
        kind: TrayMenuKind::Item,
        action: Some(action),
        children: Vec::new(),
    }
}

pub struct TrayController {
    state: TrayState,
    tray_icon: TrayIcon,
}

impl TrayController {
    pub fn new(snapshot: TraySnapshot) -> Result<Self, HostError> {
        let mut state = TrayState::new(snapshot);
        let menu = build_muda_menu(&mut state)?;
        let icon = build_default_icon()?;
        let tooltip = format!("jhdesk — {}", state.snapshot().status_text);

        let tray_icon = TrayIconBuilder::new()
            .with_icon(icon)
            .with_icon_as_template(true)
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu))
            .build()
            .map_err(|err| HostError::Tray(format!("failed to create tray icon: {err}")))?;

        Ok(Self { state, tray_icon })
    }

    pub fn state(&self) -> &TrayState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut TrayState {
        &mut self.state
    }

    pub fn sync_menu(&mut self) -> Result<(), HostError> {
        let menu = build_muda_menu(&mut self.state)?;
        self.tray_icon.set_menu(Some(Box::new(menu)));
        let tooltip = format!("jhdesk — {}", self.state.snapshot().status_text);
        self.tray_icon
            .set_tooltip(Some(tooltip))
            .map_err(|err| HostError::Tray(format!("failed to update tray tooltip: {err}")))?;
        Ok(())
    }

    pub fn handle_menu_event(
        &mut self,
        menu_id: &str,
        auth: &mut AuthManager,
        config: &mut HostConfig,
        fqdn: &str,
        now_unix: u64,
    ) -> Result<Option<TrayEffect>, HostError> {
        let Some(action) = self.state.resolve_menu_id(menu_id).cloned() else {
            return Ok(None);
        };
        let effect = self
            .state
            .apply_action_with_auth(&action, auth, config, fqdn, now_unix)?;
        self.sync_menu()?;
        Ok(Some(effect))
    }
}

fn build_muda_menu(state: &mut TrayState) -> Result<Menu, HostError> {
    let menu = Menu::new();
    for entry in state.build_menu_model() {
        append_entry_to_menu(&menu, &entry)?;
    }
    Ok(menu)
}

fn append_entry_to_menu(menu: &Menu, entry: &TrayMenuEntry) -> Result<(), HostError> {
    match entry.kind {
        TrayMenuKind::Separator => {
            menu.append(&PredefinedMenuItem::separator())
                .map_err(|err| HostError::Tray(format!("failed to append separator: {err}")))?;
        }
        TrayMenuKind::SubmenuHeader => {
            let submenu = Submenu::new(&entry.label, entry.enabled);
            for child in &entry.children {
                let item = match &child.id {
                    Some(id) => MenuItem::with_id(id.as_str(), &child.label, child.enabled, None),
                    None => MenuItem::new(&child.label, child.enabled, None),
                };
                submenu
                    .append(&item)
                    .map_err(|err| HostError::Tray(format!("failed to append submenu item: {err}")))?;
            }
            menu.append(&submenu)
                .map_err(|err| HostError::Tray(format!("failed to append submenu: {err}")))?;
        }
        TrayMenuKind::Check { checked } => {
            let item = match &entry.id {
                Some(id) => {
                    CheckMenuItem::with_id(id.as_str(), &entry.label, entry.enabled, checked, None)
                }
                None => CheckMenuItem::new(&entry.label, entry.enabled, checked, None),
            };
            menu.append(&item)
                .map_err(|err| HostError::Tray(format!("failed to append check menu item: {err}")))?;
        }
        TrayMenuKind::Item => {
            let item = match &entry.id {
                Some(id) => MenuItem::with_id(id.as_str(), &entry.label, entry.enabled, None),
                None => MenuItem::new(&entry.label, entry.enabled, None),
            };
            menu.append(&item)
                .map_err(|err| HostError::Tray(format!("failed to append menu item: {err}")))?;
        }
    }
    Ok(())
}

fn build_default_icon() -> Result<Icon, HostError> {
    let size = usize::try_from(TRAY_ICON_SIZE)
        .map_err(|_| HostError::Tray("tray icon size overflow".to_owned()))?;
    let mut rgba = vec![0u8; size * size * 4];

    for y in 0..size {
        for x in 0..size {
            // Draw a compact monochrome monitor outline + stand for macOS template mode.
            let in_top_bottom = (y == 4 || y == 14) && (3..=18).contains(&x);
            let in_sides = (x == 3 || x == 18) && (4..=14).contains(&y);
            let in_neck = (10..=11).contains(&x) && (15..=16).contains(&y);
            let in_base = y == 17 && (7..=14).contains(&x);
            if in_top_bottom || in_sides || in_neck || in_base {
                let offset = (y * size + x) * 4;
                if let Some(pixel) = rgba.get_mut(offset..offset + 4) {
                    pixel.copy_from_slice(&[0, 0, 0, 255]);
                }
            }
        }
    }

    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|err| HostError::Tray(format!("failed to build tray icon RGBA: {err}")))
}
