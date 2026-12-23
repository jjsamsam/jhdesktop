#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use jhdesk_core::auth::AuthManager;
use jhdesk_core::protocol::{DisplayInfo, InputEvent};
use jhdesk_host::capture::SyntheticCaptureSource;
use jhdesk_host::clipboard_sync::{ClipboardBackend, ClipboardSync};
use jhdesk_host::config::HostConfig;
use jhdesk_host::encoder::{PassthroughTestEncoder, VideoCodec};
use jhdesk_host::input::{GuardedInputDispatcher, InputSink};
use jhdesk_host::network::{
    discover_tailscale_identity, install_default_crypto_provider, load_or_provision_tls,
    TailscaleIdentity,
};
use jhdesk_host::rtc::{NoopPowerHook, RtcHostDeps, RtcSessionConfig, RtcSessionManager};
use jhdesk_host::server::{run_https_server, ServerState, SignalHandler};
use jhdesk_host::HostError;
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Default)]
struct CliOptions {
    headless_test: bool,
    port_override: Option<u16>,
    data_dir_override: Option<PathBuf>,
    browse_root_override: Option<PathBuf>,
    bind_addr: Option<IpAddr>,
}

struct LoggingInputSink;

impl InputSink for LoggingInputSink {
    fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
        tracing::debug!(event = ?event, "noop input sink received event");
        Ok(())
    }
}

struct NoopClipboardBackend;

impl ClipboardBackend for NoopClipboardBackend {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        Ok(None)
    }

    fn set_text(&mut self, _text: &str) -> Result<(), HostError> {
        Ok(())
    }
}

fn main() {
    tracing_subscriber::fmt::init();
    install_default_crypto_provider();

    let opts = match parse_cli_args() {
        Ok(opts) => opts,
        Err(err) => {
            tracing::error!(error = %err, "invalid CLI arguments");
            std::process::exit(2);
        }
    };

    if opts.headless_test {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                tracing::error!(error = %err, "failed to start Tokio runtime");
                std::process::exit(1);
            }
        };
        if let Err(err) = rt.block_on(run_headless_test(opts)) {
            tracing::error!(error = %err, "headless host exited with error");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "macos")]
    {
        if let Err(err) = macos_app::run_tray_app(opts) {
            tracing::error!(error = %err, "macOS host exited with error");
            std::process::exit(1);
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        tracing::error!("tray mode is only supported on macOS; pass --headless-test on other OSes");
        std::process::exit(1);
    }
}

fn parse_cli_args() -> Result<CliOptions, HostError> {
    let mut opts = CliOptions::default();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless-test" => opts.headless_test = true,
            "--port" => {
                let raw = args
                    .next()
                    .ok_or_else(|| HostError::BadRequest("--port requires a value".to_owned()))?;
                let port: u16 = raw
                    .parse()
                    .map_err(|err| HostError::BadRequest(format!("invalid --port value: {err}")))?;
                opts.port_override = Some(port);
            }
            "--data-dir" => {
                let raw = args.next().ok_or_else(|| {
                    HostError::BadRequest("--data-dir requires a value".to_owned())
                })?;
                opts.data_dir_override = Some(PathBuf::from(raw));
            }
            "--browse-root" => {
                let raw = args.next().ok_or_else(|| {
                    HostError::BadRequest("--browse-root requires a value".to_owned())
                })?;
                opts.browse_root_override = Some(PathBuf::from(raw));
            }
            "--bind" => {
                let raw = args
                    .next()
                    .ok_or_else(|| HostError::BadRequest("--bind requires a value".to_owned()))?;
                let ip: IpAddr = raw
                    .parse()
                    .map_err(|err| HostError::BadRequest(format!("invalid --bind IP: {err}")))?;
                opts.bind_addr = Some(ip);
            }
            other => {
                return Err(HostError::BadRequest(format!("unknown argument: {other}")));
            }
        }
    }

    Ok(opts)
}

fn resolve_config(opts: &CliOptions) -> Result<HostConfig, HostError> {
    let data_dir = match &opts.data_dir_override {
        Some(dir) => dir.clone(),
        None => HostConfig::default_data_dir(),
    };
    let mut config = HostConfig::load_or_default(&data_dir)?;
    if let Some(port) = opts.port_override {
        config.listen_port = port;
    }
    Ok(config)
}

fn resolve_browse_root(opts: &CliOptions) -> PathBuf {
    if let Some(root) = &opts.browse_root_override {
        return root.clone();
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_identity() -> TailscaleIdentity {
    match discover_tailscale_identity() {
        Ok(id) => id,
        Err(err) => {
            tracing::warn!(error = %err, "Tailscale discovery failed; falling back to localhost identity");
            TailscaleIdentity {
                fqdn: None,
                ipv4: Some("127.0.0.1".to_owned()),
            }
        }
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resolve_host_name(identity: &TailscaleIdentity) -> String {
    identity
        .fqdn
        .clone()
        .unwrap_or_else(|| "jhdesk-host".to_owned())
}

async fn run_headless_test(opts: CliOptions) -> Result<(), HostError> {
    let config = resolve_config(&opts)?;
    std::fs::create_dir_all(&config.receive_dir).map_err(|err| HostError::Io(err.to_string()))?;

    let identity = resolve_identity();
    let host_name = resolve_host_name(&identity);
    let tls = load_or_provision_tls(&identity, &config.cert_dir())?;
    let auth_manager = AuthManager::new(config.auth_store_path())?;
    let auth = Arc::new(RwLock::new(auth_manager));
    let challenge = auth.write().await.create_pairing_challenge(current_unix_secs());

    let display = DisplayInfo {
        id: 1,
        name: "Headless Synthetic Display".to_owned(),
        width: 1280,
        height: 720,
        origin_x: 0,
        origin_y: 0,
        scale_factor: 1.0,
        is_primary: true,
    };
    let capture = SyntheticCaptureSource::new(vec![display], 1)?;
    let deps = RtcHostDeps {
        capture: Arc::new(Mutex::new(capture)),
        encoder: Arc::new(Mutex::new(PassthroughTestEncoder::new())),
        input: Arc::new(Mutex::new(GuardedInputDispatcher::new(LoggingInputSink))),
        clipboard: Arc::new(Mutex::new(ClipboardSync::new(NoopClipboardBackend))),
        power: Arc::new(Mutex::new(NoopPowerHook)),
    };
    let rtc_config = RtcSessionConfig {
        host_name: host_name.clone(),
        receive_dir: config.receive_dir.clone(),
        browse_root: resolve_browse_root(&opts),
        preferred_codec: VideoCodec::H264,
        include_loopback: true,
        ice_servers: Vec::new(),
    };
    let rtc = Arc::new(RtcSessionManager::new(rtc_config, deps));
    let signal: Arc<dyn SignalHandler> = Arc::clone(&rtc) as Arc<dyn SignalHandler>;

    let state = Arc::new(ServerState {
        auth,
        signal,
        host_name: host_name.clone(),
        is_tailscale_trusted: tls.is_tailscale_trusted,
    });

    let ip = opts.bind_addr.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let addr = SocketAddr::new(ip, config.listen_port);
    let url_fqdn = identity.fqdn.as_deref().unwrap_or("localhost");
    let qr_url = AuthManager::format_qr_url(url_fqdn, config.listen_port, &challenge.code);

    tracing::info!(
        addr = %addr,
        host_name = %host_name,
        tls_trusted = tls.is_tailscale_trusted,
        cert_sha256 = %tls.sha256_fingerprint,
        pairing_code = %challenge.code,
        pairing_url = %qr_url,
        "jhdesk-host running in --headless-test mode"
    );

    tokio::select! {
        res = run_https_server(addr, &tls, state) => res,
        sig = tokio::signal::ctrl_c() => {
            if let Err(err) = sig {
                tracing::warn!(error = %err, "ctrl_c listener failed");
            }
            tracing::info!("shutting down headless host");
            rtc.close_active_session().await;
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_app {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::process::Command;
    use std::sync::Arc;

    use jhdesk_core::auth::AuthManager;
    use jhdesk_core::protocol::{DisplayInfo, InputEvent};
    use jhdesk_host::capture::{CaptureSource, MacOsCaptureSource};
    use jhdesk_host::clipboard_sync::{ArboardClipboardBackend, ClipboardBackend, ClipboardSync};
    use jhdesk_host::config::HostConfig;
    use jhdesk_host::encoder::{VideoCodec, VideoToolboxEncoder};
    use jhdesk_host::input::{GuardedInputDispatcher, InputSink, MacOsInputInjector};
    use jhdesk_host::macos::display_observer::{flags_require_restart, DisplayObserver};
    use jhdesk_host::macos::login_item::{is_login_item_enabled, set_login_item_enabled};
    use jhdesk_host::macos::power::{check_macos_permissions, PowerManager};
    use jhdesk_host::network::load_or_provision_tls;
    use jhdesk_host::rtc::{MacOsPowerHook, RtcHostDeps, RtcSessionConfig, RtcSessionManager};
    use jhdesk_host::server::{
        bind_tcp_listener, run_https_server_with_listener, ServerState, SignalHandler,
    };
    use jhdesk_host::tray::{TrayController, TrayDeviceItem, TrayEffect, TraySnapshot};
    use jhdesk_host::HostError;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::{MainThreadMarker, NSDate, NSRunLoop};
    use tokio::sync::{Mutex, RwLock};
    use tray_icon::menu::MenuEvent;

    use super::{
        current_unix_secs, resolve_browse_root, resolve_config, resolve_host_name,
        resolve_identity, CliOptions, NoopClipboardBackend,
    };

    enum HostInputSink {
        MacOs(MacOsInputInjector),
        Noop,
    }

    impl InputSink for HostInputSink {
        fn apply(&mut self, event: &InputEvent) -> Result<(), HostError> {
            match self {
                Self::MacOs(injector) => injector.apply(event),
                Self::Noop => {
                    tracing::debug!(event = ?event, "input sink unavailable; dropping event");
                    Ok(())
                }
            }
        }

        fn set_active_display(&mut self, display: DisplayInfo) {
            if let Self::MacOs(injector) = self {
                injector.set_active_display(display);
            }
        }
    }

    enum HostClipboardBackend {
        Arboard(ArboardClipboardBackend),
        Noop(NoopClipboardBackend),
    }

    impl ClipboardBackend for HostClipboardBackend {
        fn get_text(&mut self) -> Result<Option<String>, HostError> {
            match self {
                Self::Arboard(b) => b.get_text(),
                Self::Noop(b) => b.get_text(),
            }
        }

        fn set_text(&mut self, text: &str) -> Result<(), HostError> {
            match self {
                Self::Arboard(b) => b.set_text(text),
                Self::Noop(b) => b.set_text(text),
            }
        }
    }

    pub fn run_tray_app(opts: CliOptions) -> Result<(), HostError> {
        let mtm = MainThreadMarker::new().ok_or_else(|| {
            HostError::Tray("macOS tray mode must run on the main thread".to_owned())
        })?;
        let ns_app = NSApplication::sharedApplication(mtm);
        let _ = ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let mut config = resolve_config(&opts)?;
        std::fs::create_dir_all(&config.receive_dir)
            .map_err(|err| HostError::Io(err.to_string()))?;

        let identity = resolve_identity();
        let host_name = resolve_host_name(&identity);
        let fqdn = identity.fqdn.clone().unwrap_or_else(|| "localhost".to_owned());
        let tls = load_or_provision_tls(&identity, &config.cert_dir())?;
        let auth_manager = AuthManager::new(config.auth_store_path())?;
        let paired_devices: Vec<TrayDeviceItem> = auth_manager
            .list_devices()
            .iter()
            .map(TrayDeviceItem::from)
            .collect();
        let auth = Arc::new(RwLock::new(auth_manager));

        let perms = check_macos_permissions();
        let login_item_enabled = match is_login_item_enabled() {
            Ok(enabled) => enabled,
            Err(err) => {
                tracing::warn!(error = %err, "failed to read login item status");
                false
            }
        };

        let mut idle_power = PowerManager::new();
        if let Err(err) = idle_power.set_idle_sleep_prevention(config.prevent_idle_sleep_on_ac) {
            tracing::warn!(error = %err, "failed to apply initial idle-sleep prevention");
        }

        let capture = MacOsCaptureSource::new();
        if !perms.screen_recording {
            tracing::warn!("Screen Recording permission not granted yet");
        }

        let initial_display = capture
            .list_displays()
            .ok()
            .and_then(|list| {
                list.iter()
                    .find(|d| d.is_primary)
                    .cloned()
                    .or_else(|| list.into_iter().next())
            })
            .unwrap_or(DisplayInfo {
                id: 0,
                name: "Primary".to_owned(),
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 0,
                scale_factor: 1.0,
                is_primary: true,
            });

        let input_sink = if perms.accessibility {
            match MacOsInputInjector::new(initial_display, true) {
                Ok(injector) => HostInputSink::MacOs(injector),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to initialize CGEvent injector");
                    HostInputSink::Noop
                }
            }
        } else {
            tracing::warn!("Accessibility permission not granted yet");
            HostInputSink::Noop
        };

        let clipboard_backend = match ArboardClipboardBackend::new() {
            Ok(b) => HostClipboardBackend::Arboard(b),
            Err(err) => {
                tracing::warn!(error = %err, "failed to initialize OS clipboard backend");
                HostClipboardBackend::Noop(NoopClipboardBackend)
            }
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|err| HostError::Server(format!("failed to create Tokio runtime: {err}")))?;

        let deps = RtcHostDeps {
            capture: Arc::new(Mutex::new(capture)),
            encoder: Arc::new(Mutex::new(VideoToolboxEncoder::new())),
            input: Arc::new(Mutex::new(GuardedInputDispatcher::new(input_sink))),
            clipboard: Arc::new(Mutex::new(ClipboardSync::new(clipboard_backend))),
            power: Arc::new(Mutex::new(MacOsPowerHook::new())),
        };
        let rtc_config = RtcSessionConfig {
            host_name: host_name.clone(),
            receive_dir: config.receive_dir.clone(),
            browse_root: resolve_browse_root(&opts),
            preferred_codec: VideoCodec::H264,
            include_loopback: false,
            ice_servers: Vec::new(),
        };
        let rtc = Arc::new(RtcSessionManager::new(rtc_config, deps));
        let signal: Arc<dyn SignalHandler> = Arc::clone(&rtc) as Arc<dyn SignalHandler>;

        let state = Arc::new(ServerState {
            auth: Arc::clone(&auth),
            signal,
            host_name,
            is_tailscale_trusted: tls.is_tailscale_trusted,
        });

        let ip = opts.bind_addr.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let addr = SocketAddr::new(ip, config.listen_port);
        let listener = bind_tcp_listener(addr)?;
        let bound_addr = listener.local_addr().unwrap_or(addr);
        let tailscale_url = Some(format!("https://{fqdn}:{}", bound_addr.port()));

        let _display_observer = match DisplayObserver::register() {
            Ok((observer, mut rx)) => {
                let rtc_for_display = Arc::clone(&rtc);
                rt.spawn(async move {
                    while let Some(ev) = rx.recv().await {
                        if flags_require_restart(ev.flags) {
                            rtc_for_display.notify_display_reconfiguration().await;
                        }
                    }
                });
                Some(observer)
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to register display reconfiguration observer");
                None
            }
        };

        let (server_err_tx, mut server_err_rx) = tokio::sync::mpsc::unbounded_channel::<HostError>();
        let _server_task = rt.spawn(async move {
            if let Err(err) = run_https_server_with_listener(listener, &tls, state).await {
                tracing::error!(error = %err, "HTTPS signaling server stopped unexpectedly");
                let _ = server_err_tx.send(err);
            }
        });

        let snapshot = TraySnapshot {
            status_text: format!("실행 중 ({bound_addr})"),
            tailscale_url,
            screen_recording_granted: perms.screen_recording,
            accessibility_granted: perms.accessibility,
            paired_devices,
            prevent_idle_sleep_on_ac: config.prevent_idle_sleep_on_ac,
            login_item_enabled,
            active_pairing: None,
        };
        let mut tray = TrayController::new(snapshot)?;
        ns_app.finishLaunching();

        let menu_rx = MenuEvent::receiver();
        let mut should_quit = false;

        while !should_quit {
            while let Ok(err) = server_err_rx.try_recv() {
                tracing::error!(error = %err, "surfacing HTTPS server error in tray");
                let mut next_snapshot = tray.state().snapshot().clone();
                next_snapshot.status_text = format!("오류 ({err})");
                tray.state_mut().update_snapshot(next_snapshot);
                if let Err(sync_err) = tray.sync_menu() {
                    tracing::error!(error = %sync_err, "failed to sync tray menu after server error");
                }
            }

            while let Ok(event) = menu_rx.try_recv() {
                let menu_id = event.id.0.as_str();
                let effect_opt = {
                    let mut auth_guard = rt.block_on(auth.write());
                    tray.handle_menu_event(
                        menu_id,
                        &mut auth_guard,
                        &mut config,
                        &fqdn,
                        current_unix_secs(),
                    )
                };

                let effect = match effect_opt {
                    Ok(Some(effect)) => effect,
                    Ok(None) => continue,
                    Err(err) => {
                        tracing::error!(error = %err, menu_id = %menu_id, "tray action failed");
                        continue;
                    }
                };

                match effect {
                    TrayEffect::ShowPairing(pairing) => {
                        tracing::info!(
                            code = %pairing.code,
                            url = %pairing.url,
                            expires_at_unix = pairing.expires_at_unix,
                            "generated pairing code\n{}",
                            pairing.qr_utf8
                        );
                    }
                    TrayEffect::OpenSystemSettings(url) => {
                        if let Err(err) = Command::new("open").arg(url).spawn() {
                            tracing::error!(error = %err, url = %url, "failed to open System Settings");
                        }
                    }
                    TrayEffect::DeviceRevoked { device_id, removed } => {
                        let session_closed = if removed {
                            rt.block_on(rtc.close_session_for_device(&device_id))
                        } else {
                            false
                        };
                        tracing::info!(
                            device_id = %device_id,
                            removed,
                            session_closed,
                            "device revocation processed"
                        );
                    }
                    TrayEffect::PreventIdleSleepChanged(enabled) => {
                        if let Err(err) = idle_power.set_idle_sleep_prevention(enabled) {
                            tracing::error!(error = %err, enabled, "failed to update idle-sleep prevention; rolling back");
                            rollback_prevent_idle_sleep(&mut tray, &mut config, !enabled);
                        }
                    }
                    TrayEffect::LoginItemChanged(enabled) => {
                        if let Err(err) = set_login_item_enabled(enabled) {
                            tracing::error!(error = %err, enabled, "failed to update login item; rolling back");
                            rollback_login_item(&mut tray, !enabled);
                        }
                    }
                    TrayEffect::QuitRequested => {
                        should_quit = true;
                        break;
                    }
                }
            }

            if !should_quit {
                pump_run_loop();
            }
        }

        rt.block_on(rtc.close_active_session());
        Ok(())
    }

    fn pump_run_loop() {
        let limit = NSDate::dateWithTimeIntervalSinceNow(0.05);
        let run_loop = NSRunLoop::currentRunLoop();
        run_loop.runUntilDate(&limit);
    }

    fn rollback_prevent_idle_sleep(
        tray: &mut TrayController,
        config: &mut HostConfig,
        previous: bool,
    ) {
        config.prevent_idle_sleep_on_ac = previous;
        if let Err(err) = config.save() {
            tracing::error!(error = %err, "failed to save rolled-back idle-sleep setting");
        }
        let mut next_snapshot = tray.state().snapshot().clone();
        next_snapshot.prevent_idle_sleep_on_ac = previous;
        tray.state_mut().update_snapshot(next_snapshot);
        if let Err(err) = tray.sync_menu() {
            tracing::error!(error = %err, "failed to sync tray menu after idle-sleep rollback");
        }
    }

    fn rollback_login_item(tray: &mut TrayController, previous: bool) {
        let mut next_snapshot = tray.state().snapshot().clone();
        next_snapshot.login_item_enabled = previous;
        tray.state_mut().update_snapshot(next_snapshot);
        if let Err(err) = tray.sync_menu() {
            tracing::error!(error = %err, "failed to sync tray menu after login-item rollback");
        }
    }
}
