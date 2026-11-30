//! Desktop binary entrypoint for `square-to-search`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use slint::ComponentHandle;
use sts_app::AppState;
use sts_app::state::{
    AppCommand, AppController, AppServices, AutostartSyncer, DefaultProviderBuilder,
    PackDownloader, ProviderBuilder, VisualSearcher, load_provider_secrets,
};
use sts_app::ui_bridge::{
    HotkeyReloader, TrayLanguageUpdater, apply_keyring_status_to_app_state,
    apply_readiness_to_app_state, setup_ui_bridge_with_hooks, show_and_focus_main_window,
};
use sts_core::cache::TranslationCache;
use sts_core::config::{ConfigStore, HotkeyConfig};
use sts_core::types::UiLanguage;
use sts_ocr::downloader::ModelDownloader;
use sts_ocr::engine::{IdleManagedOcrEngine, OarOcrEngine, OcrEngine};
use sts_ocr::manifest::{ModelManifest, ModelStore};
use sts_platform::autostart::sync_autostart;
use sts_platform::capture::{ScreenCapturer, XcapCapturer};
use sts_platform::clipboard::{ArboardClipboard, ClipboardService};
use sts_platform::display_env::detect_display_server;
use sts_platform::hotkeys::{GlobalHotkeyService, HotkeyAction, HotkeyBinding};
use sts_platform::instance::{SingleInstanceGuard, WAKEUP_TOKEN, notify_existing_instance};
use sts_platform::overlay::{NativeOverlayConfigurator, OverlayWindowConfigurator};
use sts_platform::secrets::{KeyringSecretStore, SecretStore};
use sts_platform::tray::{TrayCommand, TrayService};
use sts_search::{BrowserOpener, SystemBrowserOpener, VisualSearchService};
use sts_translate::{CachedFallbackTranslator, ProviderSecrets, Translator};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;

const MAX_LOG_FILE_BYTES: u64 = 1_048_576;

struct TeeMakeWriter {
    file: Option<Arc<StdMutex<File>>>,
}

impl TeeMakeWriter {
    fn open_default_log() -> Option<PathBuf> {
        let models_dir = ModelStore::default_os_dir().ok()?;
        let data_dir = models_dir.parent().unwrap_or(&models_dir);
        Some(data_dir.join("sts-app.log"))
    }

    fn new(path: Option<PathBuf>) -> Self {
        let file = path.and_then(|log_path| {
            if let Some(parent) = log_path.parent() {
                fs::create_dir_all(parent).ok()?;
            }
            let truncate = fs::metadata(&log_path)
                .map(|m| m.len() > MAX_LOG_FILE_BYTES)
                .unwrap_or(false);
            let opened = if truncate {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&log_path)
                    .ok()?
            } else {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                    .ok()?
            };
            Some(Arc::new(StdMutex::new(opened)))
        });
        Self { file }
    }
}

struct TeeWriter {
    file: Option<Arc<StdMutex<File>>>,
    stderr: io::Stderr,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.stderr.write_all(buf);
        if let Some(file_lock) = &self.file {
            let mut guard = match file_lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = guard.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = self.stderr.flush();
        if let Some(file_lock) = &self.file {
            let mut guard = match file_lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = guard.flush();
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.clone(),
            stderr: io::stderr(),
        }
    }
}

fn init_tracing() {
    let make_writer = TeeMakeWriter::new(TeeMakeWriter::open_default_log());
    let _ = tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false)
        .with_writer(make_writer)
        .try_init();
}

fn select_slint_winit_backend() {
    if let Err(err) = slint::BackendSelector::new()
        .backend_name("winit".into())
        .select()
    {
        tracing::warn!(
            error = %err,
            "failed to explicitly select Slint winit backend; continuing with default backend"
        );
    }
}

fn hotkey_bindings_from_config(hotkeys: &HotkeyConfig) -> [HotkeyBinding; 3] {
    [
        HotkeyBinding::new(
            HotkeyAction::SquareToSearch,
            hotkeys.square_to_search.clone(),
        ),
        HotkeyBinding::new(
            HotkeyAction::ToggleLiveTranslate,
            hotkeys.toggle_live_translate.clone(),
        ),
        HotkeyBinding::new(
            HotkeyAction::ToggleLiveVisibility,
            hotkeys.toggle_live_visibility.clone(),
        ),
    ]
}

thread_local! {
    static MAIN_THREAD_HOTKEYS: RefCell<Option<GlobalHotkeyService>> = const { RefCell::new(None) };
    static MAIN_THREAD_TRAY: RefCell<Option<TrayService>> = const { RefCell::new(None) };
}

struct MainThreadHotkeyGuard;

impl Drop for MainThreadHotkeyGuard {
    fn drop(&mut self) {
        MAIN_THREAD_HOTKEYS.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
        MAIN_THREAD_TRAY.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
    }
}

fn has_minimized_flag<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
    args.into_iter().any(|arg| arg == "--minimized")
}

const fn should_show_main_on_startup(
    onboarding_completed: bool,
    args_minimized: bool,
    start_minimized_to_tray: bool,
) -> bool {
    !onboarding_completed || !(args_minimized || start_minimized_to_tray)
}

fn is_valid_wakeup_payload(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| text.trim() == WAKEUP_TOKEN)
}

fn spawn_wakeup_listener(
    std_listener: Option<std::net::TcpListener>,
    cmd_tx: UnboundedSender<AppCommand>,
) {
    let Some(std_listener) = std_listener else {
        return;
    };
    if let Err(err) = std_listener.set_nonblocking(true) {
        tracing::warn!(error = %err, "failed to set wakeup listener non-blocking");
        return;
    }
    let listener = match tokio::net::TcpListener::from_std(std_listener) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(error = %err, "failed to register wakeup listener with tokio");
            return;
        }
    };
    tokio::spawn(async move {
        loop {
            if cmd_tx.is_closed() {
                break;
            }
            match listener.accept().await {
                Ok((mut stream, _peer)) => {
                    let cmd_tx = cmd_tx.clone();
                    tokio::spawn(async move {
                        let mut collected = [0_u8; 64];
                        let mut filled = 0_usize;
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                        while filled < collected.len() {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            match tokio::time::timeout(
                                remaining,
                                stream.read(&mut collected[filled..]),
                            )
                            .await
                            {
                                Ok(Ok(0)) => break,
                                Ok(Ok(n)) => {
                                    filled += n;
                                    if collected[..filled].contains(&b'\n') {
                                        break;
                                    }
                                }
                                Ok(Err(_)) | Err(_) => break,
                            }
                        }
                        if is_valid_wakeup_payload(&collected[..filled]) {
                            tracing::info!("received wakeup IPC token; raising MainWindow");
                            let _ = cmd_tx.send(AppCommand::ShowMainWindow(Some(0)));
                        }
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "wakeup IPC listener accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
}

fn spawn_tray_forwarder(
    cmd_tx: UnboundedSender<AppCommand>,
    lang: UiLanguage,
) -> Option<TrayService> {
    let (tray_tx, mut tray_rx) = tokio::sync::mpsc::unbounded_channel::<TrayCommand>();
    match TrayService::new_with_language(tray_tx, lang) {
        Ok(tray) => {
            tracing::info!("system tray initialized");
            tokio::spawn(async move {
                while let Some(tray_cmd) = tray_rx.recv().await {
                    tracing::info!(?tray_cmd, "received system tray command");
                    let mapped = match tray_cmd {
                        TrayCommand::OpenMainWindow => AppCommand::ShowMainWindow(Some(0)),
                        TrayCommand::SquareToSearch => AppCommand::TriggerSquareToSearch,
                        TrayCommand::ToggleLiveTranslate => AppCommand::ToggleLiveTranslate,
                        TrayCommand::OpenSettings => AppCommand::OpenSettingsTab(1),
                        TrayCommand::Quit => AppCommand::Quit,
                    };
                    if cmd_tx.send(mapped).is_err() {
                        break;
                    }
                }
            });
            Some(tray)
        }
        Err(err) => {
            tracing::warn!(error = %err, "system tray unavailable in current environment");
            None
        }
    }
}

fn spawn_hotkey_forwarder(
    cmd_tx: UnboundedSender<AppCommand>,
    bindings: &[HotkeyBinding],
    lang: UiLanguage,
) -> (Option<GlobalHotkeyService>, Option<String>) {
    let (hk_tx, mut hk_rx) = tokio::sync::mpsc::unbounded_channel::<HotkeyAction>();
    match GlobalHotkeyService::with_bindings_best_effort(hk_tx, bindings) {
        Ok((service, report)) => {
            for failure in &report.failed {
                tracing::warn!(
                    action = ?failure.action,
                    spec = %failure.spec,
                    reason = %failure.reason,
                    "failed to register global hotkey; other hotkeys remain active"
                );
            }
            tracing::info!(
                registered = report.registered_count(),
                total = bindings.len(),
                "global hotkeys initialized"
            );
            let warning = report.warning_summary(lang);
            tokio::spawn(async move {
                while let Some(action) = hk_rx.recv().await {
                    tracing::info!(?action, "received global hotkey action");
                    let mapped = match action {
                        HotkeyAction::SquareToSearch => AppCommand::TriggerSquareToSearch,
                        HotkeyAction::ToggleLiveTranslate => AppCommand::ToggleLiveTranslate,
                        HotkeyAction::ToggleLiveVisibility => AppCommand::ToggleLiveVisibility,
                    };
                    if cmd_tx.send(mapped).is_err() {
                        break;
                    }
                }
            });
            (Some(service), warning)
        }
        Err(err) => {
            tracing::warn!(error = %err, "global hotkeys unavailable in current environment");
            (None, None)
        }
    }
}

fn main() -> anyhow::Result<()> {
    init_tracing();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let args_minimized = has_minimized_flag(args.iter().map(String::as_str));

    let config_path = ConfigStore::default_os_path()?;
    let lock_path = config_path.with_file_name("square-to-search.lock");
    let _single_instance_guard = match SingleInstanceGuard::try_acquire_at(&lock_path) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            let woken = notify_existing_instance(&lock_path);
            tracing::info!(
                lock = %lock_path.display(),
                woken,
                "another square-to-search instance is already running; exiting"
            );
            return Ok(());
        }
        Err(err) => {
            tracing::warn!(
                lock = %lock_path.display(),
                error = %err,
                "failed to acquire single-instance lock; continuing startup"
            );
            None
        }
    };
    let wakeup_std_listener =
        _single_instance_guard
            .as_ref()
            .and_then(|guard| match guard.bind_wakeup_listener() {
                Ok(listener) => listener,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to bind wakeup IPC listener; secondary launch wakeup disabled"
                    );
                    None
                }
            });

    select_slint_winit_backend();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let _rt_guard = runtime.enter();

    let config_store = ConfigStore::new(config_path);
    let initial_config = config_store.load_or_default()?.into_config();

    let models_dir = ModelStore::default_os_dir()?;
    let model_store = ModelStore::new(models_dir);
    let model_manifest = ModelManifest::builtin();
    let initial_statuses = model_store.list_statuses(&model_manifest);

    let downloader: Arc<dyn PackDownloader> = Arc::new(ModelDownloader::new()?);
    let capturer: Arc<dyn ScreenCapturer> = Arc::new(XcapCapturer::new());
    let clipboard: Arc<dyn ClipboardService> = Arc::new(ArboardClipboard::new());
    let display_server = detect_display_server();

    let idle_timeout = Duration::from_secs(initial_config.ocr.idle_unload_secs.max(60));
    let oar_backend = OarOcrEngine::new(model_store.clone(), initial_config.ocr.device);
    let managed_ocr = Arc::new(IdleManagedOcrEngine::with_idle_timeout(
        oar_backend,
        idle_timeout,
    ));
    let _reaper_handle = managed_ocr.spawn_idle_reaper(Duration::from_secs(30));
    let ocr: Arc<dyn OcrEngine> = managed_ocr;

    let secrets: Arc<dyn SecretStore> = Arc::new(KeyringSecretStore::new());
    let provider_builder: Arc<dyn ProviderBuilder> = Arc::new(DefaultProviderBuilder);
    let translation_cache = Arc::new(Mutex::new(TranslationCache::new(
        initial_config.translate.cache_capacity,
    )));
    let initial_secrets = match runtime.block_on(load_provider_secrets(&secrets)) {
        Ok(loaded) => loaded,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to read BYOK secrets from OS keyring on startup; continuing without keys"
            );
            ProviderSecrets::default()
        }
    };
    let translator: Arc<dyn Translator> = match provider_builder.build_translator(
        &initial_config.translate,
        &initial_secrets,
        Arc::clone(&translation_cache),
    ) {
        Ok(built) => built,
        Err(err) => {
            tracing::warn!(
                error = %err,
                provider = %initial_config.translate.provider,
                "configured translator unavailable on startup; falling back to Free Web"
            );
            Arc::new(CachedFallbackTranslator::with_default_free_providers(
                Arc::clone(&translation_cache),
            ))
        }
    };

    let browser: Arc<dyn BrowserOpener> = Arc::new(SystemBrowserOpener::new());
    let visual_search: Arc<dyn VisualSearcher> = Arc::new(VisualSearchService::new(
        Arc::clone(&browser),
        Arc::clone(&clipboard),
    )?);

    let current_exe_path = std::env::current_exe().ok();
    if initial_config.autostart {
        if let Some(exe_path) = current_exe_path.as_deref() {
            if let Err(err) = sync_autostart(true, exe_path) {
                tracing::warn!(error = %err, "failed to reconcile startup autostart entry");
            }
        } else {
            tracing::warn!(
                "unable to resolve current executable path for autostart reconciliation"
            );
        }
    }
    let autostart_syncer: Option<AutostartSyncer> = current_exe_path.map(|exe_path| {
        Arc::new(move |enabled: bool| sync_autostart(enabled, &exe_path)) as AutostartSyncer
    });

    let services = AppServices {
        config_store,
        model_store,
        model_manifest,
        downloader,
        capturer,
        clipboard,
        ocr,
        translator,
        visual_search,
        browser,
        display_server,
        secrets,
        translation_cache,
        provider_builder: Arc::clone(&provider_builder),
        autostart_syncer,
    };

    let (cmd_tx, ui_rx, _controller_handle) = AppController::spawn(services)?;
    spawn_wakeup_listener(wakeup_std_listener, cmd_tx.clone());

    let tray_service = spawn_tray_forwarder(cmd_tx.clone(), initial_config.ui_language);
    let hotkey_bindings = hotkey_bindings_from_config(&initial_config.hotkeys);

    #[cfg(target_os = "linux")]
    let _wayland_shortcuts_portal = if display_server.is_wayland() {
        match runtime.block_on(
            sts_platform::WaylandGlobalShortcutsPortal::register_from_config(
                &initial_config.hotkeys,
            ),
        ) {
            Ok(portal) => {
                tracing::info!("registered global shortcuts via Wayland GlobalShortcuts portal");
                Some(portal)
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Wayland GlobalShortcuts portal unavailable; falling back to global-hotkey"
                );
                None
            }
        }
    } else {
        None
    };

    #[cfg(target_os = "linux")]
    let (hotkey_service, hotkey_warning) = if _wayland_shortcuts_portal.is_none() {
        spawn_hotkey_forwarder(cmd_tx.clone(), &hotkey_bindings, initial_config.ui_language)
    } else {
        (None, None)
    };
    #[cfg(not(target_os = "linux"))]
    let (hotkey_service, hotkey_warning) =
        spawn_hotkey_forwarder(cmd_tx.clone(), &hotkey_bindings, initial_config.ui_language);

    MAIN_THREAD_HOTKEYS.with(|slot| {
        *slot.borrow_mut() = hotkey_service;
    });
    MAIN_THREAD_TRAY.with(|slot| {
        *slot.borrow_mut() = tray_service;
    });
    let _hotkey_guard = MainThreadHotkeyGuard;
    let tray_language_updater: TrayLanguageUpdater = Arc::new(|lang: UiLanguage| {
        MAIN_THREAD_TRAY.with(|slot| {
            if let Some(tray) = slot.borrow().as_ref() {
                tray.set_language(lang);
            }
        });
    });
    let hotkey_reloader: HotkeyReloader = Arc::new(|hotkeys: &HotkeyConfig, lang: UiLanguage| {
        let bindings = hotkey_bindings_from_config(hotkeys);
        MAIN_THREAD_HOTKEYS.with(|slot| {
            let mut guard = slot.borrow_mut();
            let service = guard.as_mut()?;
            match service.register_bindings_best_effort(&bindings) {
                Ok(report) => {
                    for failure in &report.failed {
                        tracing::warn!(
                            action = ?failure.action,
                            spec = %failure.spec,
                            reason = %failure.reason,
                            "failed to reload global hotkey; other hotkeys remain active"
                        );
                    }
                    tracing::info!(
                        registered = report.registered_count(),
                        total = bindings.len(),
                        "reloaded global hotkeys"
                    );
                    report.warning_summary(lang)
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to reload global hotkeys");
                    let msg = match lang {
                        UiLanguage::Vietnamese => format!("Không thể cập nhật phím tắt: {err}"),
                        UiLanguage::English => format!("Failed to update hotkeys: {err}"),
                    };
                    Some(msg)
                }
            }
        })
    });

    let overlay_configurator: Arc<dyn OverlayWindowConfigurator> =
        Arc::new(NativeOverlayConfigurator::new());
    let windows = setup_ui_bridge_with_hooks(
        cmd_tx,
        ui_rx,
        &initial_config,
        &initial_statuses,
        overlay_configurator,
        Some(hotkey_reloader),
        Some(tray_language_updater),
    )?;

    if let Some(warning) = hotkey_warning.as_deref() {
        windows
            .main_window
            .global::<AppState>()
            .set_settings_save_status(warning.into());
    }

    let has_gemini = initial_secrets
        .gemini_api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let has_openai = initial_secrets
        .openai_api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let has_deepl = initial_secrets
        .deepl_api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let ai_configured = provider_builder
        .build_vision_ai(&initial_config.translate, &initial_secrets)
        .ok()
        .flatten()
        .is_some();
    apply_keyring_status_to_app_state(
        &windows.main_window.global::<AppState>(),
        has_gemini,
        has_openai,
        has_deepl,
        ai_configured,
    );
    apply_keyring_status_to_app_state(
        &windows.snip_overlay.global::<AppState>(),
        has_gemini,
        has_openai,
        has_deepl,
        ai_configured,
    );
    apply_readiness_to_app_state(
        &windows.main_window.global::<AppState>(),
        &initial_config,
        &initial_statuses,
        has_gemini,
        has_openai,
        hotkey_warning.as_deref(),
    );

    if should_show_main_on_startup(
        initial_config.onboarding_completed,
        args_minimized,
        initial_config.start_minimized_to_tray,
    ) {
        show_and_focus_main_window(&windows.main_window.as_weak());
    }

    tracing::info!("square-to-search initialized; entering Slint event loop");
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimized_flag_matches_exact_cli_argument() {
        assert!(!has_minimized_flag(["--verbose", "--tray"]));
        assert!(has_minimized_flag(["--verbose", "--minimized"]));
        assert!(!has_minimized_flag(["--minimized=false"]));
    }

    #[test]
    fn startup_window_shows_until_onboarding_completed_and_respects_minimized_flags() {
        assert!(should_show_main_on_startup(false, false, false));
        assert!(should_show_main_on_startup(false, true, true));
        assert!(should_show_main_on_startup(true, false, false));
        assert!(!should_show_main_on_startup(true, true, false));
        assert!(!should_show_main_on_startup(true, false, true));
        assert!(!should_show_main_on_startup(true, true, true));
    }

    #[test]
    fn wakeup_payload_accepts_only_valid_token() {
        assert!(is_valid_wakeup_payload(b"STS_WAKE_V1\n"));
        assert!(is_valid_wakeup_payload(b"STS_WAKE_V1\r\n"));
        assert!(is_valid_wakeup_payload(b"STS_WAKE_V1"));
        assert!(!is_valid_wakeup_payload(b"OTHER_TOKEN\n"));
        assert!(!is_valid_wakeup_payload(&[0xff, 0xfe]));
    }
}
