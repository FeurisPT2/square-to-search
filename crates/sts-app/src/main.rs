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
    AppCommand, AppController, AppServices, DefaultProviderBuilder, PackDownloader,
    ProviderBuilder, VisualSearcher, load_provider_secrets,
};
use sts_app::ui_bridge::{
    HotkeyReloader, apply_keyring_status_to_app_state, setup_ui_bridge_with_hotkey_reloader,
};
use sts_core::cache::TranslationCache;
use sts_core::config::{ConfigStore, HotkeyConfig};
use sts_ocr::downloader::ModelDownloader;
use sts_ocr::engine::{IdleManagedOcrEngine, OarOcrEngine, OcrEngine};
use sts_ocr::manifest::{ModelManifest, ModelStore};
use sts_platform::capture::{ScreenCapturer, XcapCapturer};
use sts_platform::clipboard::{ArboardClipboard, ClipboardService};
use sts_platform::display_env::detect_display_server;
use sts_platform::hotkeys::{GlobalHotkeyService, HotkeyAction, HotkeyBinding};
use sts_platform::instance::SingleInstanceGuard;
use sts_platform::overlay::{NativeOverlayConfigurator, OverlayWindowConfigurator};
use sts_platform::secrets::{KeyringSecretStore, SecretStore};
use sts_platform::tray::{TrayCommand, TrayService};
use sts_search::{BrowserOpener, SystemBrowserOpener, VisualSearchService};
use sts_translate::{CachedFallbackTranslator, ProviderSecrets, Translator};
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
}

struct MainThreadHotkeyGuard;

impl Drop for MainThreadHotkeyGuard {
    fn drop(&mut self) {
        MAIN_THREAD_HOTKEYS.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
    }
}

fn spawn_tray_forwarder(cmd_tx: UnboundedSender<AppCommand>) -> Option<TrayService> {
    let (tray_tx, mut tray_rx) = tokio::sync::mpsc::unbounded_channel::<TrayCommand>();
    match TrayService::new(tray_tx) {
        Ok(tray) => {
            tracing::info!("system tray initialized");
            tokio::spawn(async move {
                while let Some(tray_cmd) = tray_rx.recv().await {
                    tracing::info!(?tray_cmd, "received system tray command");
                    let mapped = match tray_cmd {
                        TrayCommand::OpenMainWindow => AppCommand::OpenSettingsTab(0),
                        TrayCommand::SquareToSearch => AppCommand::TriggerSquareToSearch,
                        TrayCommand::ToggleLiveTranslate => AppCommand::ToggleLiveTranslate,
                        TrayCommand::OpenSettings => AppCommand::OpenSettingsTab(0),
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
            let warning = report.warning_summary_vi();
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

    let config_path = ConfigStore::default_os_path()?;
    let lock_path = config_path.with_file_name("square-to-search.lock");
    let _single_instance_guard = match SingleInstanceGuard::try_acquire_at(&lock_path) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            tracing::info!(
                lock = %lock_path.display(),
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
    };

    let (cmd_tx, ui_rx, _controller_handle) = AppController::spawn(services)?;

    let _tray_service = spawn_tray_forwarder(cmd_tx.clone());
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
        spawn_hotkey_forwarder(cmd_tx.clone(), &hotkey_bindings)
    } else {
        (None, None)
    };
    #[cfg(not(target_os = "linux"))]
    let (hotkey_service, hotkey_warning) = spawn_hotkey_forwarder(cmd_tx.clone(), &hotkey_bindings);

    MAIN_THREAD_HOTKEYS.with(|slot| {
        *slot.borrow_mut() = hotkey_service;
    });
    let _hotkey_guard = MainThreadHotkeyGuard;
    let hotkey_reloader: HotkeyReloader = Arc::new(|hotkeys: &HotkeyConfig| {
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
                    report.warning_summary_vi()
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to reload global hotkeys");
                    Some(format!("Không thể cập nhật phím tắt: {err}"))
                }
            }
        })
    });

    let overlay_configurator: Arc<dyn OverlayWindowConfigurator> =
        Arc::new(NativeOverlayConfigurator::new());
    let windows = setup_ui_bridge_with_hotkey_reloader(
        cmd_tx,
        ui_rx,
        &initial_config,
        &initial_statuses,
        overlay_configurator,
        Some(hotkey_reloader),
    )?;

    if let Some(warning) = hotkey_warning {
        windows
            .settings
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
        &windows.settings.global::<AppState>(),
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

    tracing::info!("square-to-search initialized; entering Slint event loop");
    slint::run_event_loop_until_quit()?;
    Ok(())
}
