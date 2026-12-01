//! Asynchronous state machine and command/event orchestration for `square-to-search`.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use sts_core::cache::TranslationCache;
use sts_core::config::{
    AppConfig, ConfigLoadOutcome, ConfigStore, HotkeyConfig, SecretSlot, TranslateConfig,
    VisualSearchConfig,
};
use sts_core::geometry::{LogicalRect, MonitorGeometry, PhysicalRect, logical_to_physical_crop};
use sts_core::types::{
    CaptureFrame, LiveBackdropMode, LiveDisplayMode, LiveOcrMode, OcrLanguagePack, OcrLine,
    OcrModelTier, UiLanguage,
};
use sts_ocr::OcrError;
use sts_ocr::downloader::{DownloadProgress, ModelDownloader};
use sts_ocr::engine::OcrEngine;
use sts_ocr::manifest::{ModelManifest, ModelPackSpec, ModelStore, PackInstallStatus};
use sts_platform::PlatformError;
use sts_platform::capture::{ScreenCapturer, WindowGeometry, crop_frame};
use sts_platform::clipboard::ClipboardService;
use sts_platform::display_env::DisplayServer;
use sts_platform::overlay::{
    is_rect_fullscreen_or_maximized, resolve_effective_live_mode_for_target,
};
use sts_platform::secrets::SecretStore;
use sts_search::{BrowserOpener, SearchError, VisualSearchOutcome, VisualSearchService};
use sts_translate::{
    CachedFallbackTranslator, ProviderSecrets, TranslateError, TranslateRequest, TranslateResponse,
    Translator, VisionAiProvider, VisionAiRequest, VisionAiResponse, build_translator,
    build_vision_ai_provider, vision_provider_display_label,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

use crate::live::{
    LiveLoopConfig, LiveRenderedBlock, LiveSessionHandle, LiveTarget, spawn_live_session,
};

/// Heap-allocated `Send` future for object-safe async traits in `sts-app`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Thread-safe progress callback invoked during model pack downloads.
pub type ProgressCallback = Arc<dyn Fn(DownloadProgress) + Send + Sync>;

/// Optional callback hook synchronizing OS login autostart (`--minimized`) outside headless tests.
pub type AutostartSyncer = Arc<dyn Fn(bool) -> Result<(), PlatformError> + Send + Sync>;

/// Object-safe wrapper around [`VisualSearchService`] allowing deterministic in-memory fakes in
/// integration tests without external network dependencies.
pub trait VisualSearcher: Send + Sync {
    /// Executes visual reverse image search for `frame` using `config`.
    fn search<'a>(
        &'a self,
        frame: &'a CaptureFrame,
        config: &'a VisualSearchConfig,
    ) -> BoxFuture<'a, Result<VisualSearchOutcome, SearchError>>;
}

impl VisualSearcher for VisualSearchService {
    fn search<'a>(
        &'a self,
        frame: &'a CaptureFrame,
        config: &'a VisualSearchConfig,
    ) -> BoxFuture<'a, Result<VisualSearchOutcome, SearchError>> {
        Box::pin(self.search_with_config(frame, config))
    }
}

/// Object-safe wrapper around [`ModelDownloader`] allowing deterministic in-memory pack downloads
/// in integration tests.
pub trait PackDownloader: Send + Sync {
    /// Downloads and verifies all artifacts in `spec`, installing them atomically into `store`.
    fn download_pack<'a>(
        &'a self,
        store: &'a ModelStore,
        spec: &'a ModelPackSpec,
        on_progress: ProgressCallback,
    ) -> BoxFuture<'a, Result<PathBuf, OcrError>>;
}

impl PackDownloader for ModelDownloader {
    fn download_pack<'a>(
        &'a self,
        store: &'a ModelStore,
        spec: &'a ModelPackSpec,
        on_progress: ProgressCallback,
    ) -> BoxFuture<'a, Result<PathBuf, OcrError>> {
        Box::pin(async move {
            ModelDownloader::download_pack(self, store, spec, move |p| on_progress(p)).await
        })
    }
}

/// Target provider tested by [`AppCommand::TestAiProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderTestTarget {
    /// Active Live / Quick Translate text translator.
    LiveTranslator,
    /// Active multimodal Ask AI vision provider.
    AskAi,
}

/// Factory abstraction for constructing [`Translator`] and [`VisionAiProvider`] instances from
/// configuration and OS keyring secrets (enabling hot-reload and deterministic test doubles).
pub trait ProviderBuilder: Send + Sync {
    /// Builds a [`Translator`] for `config` and `secrets` backed by `cache`.
    fn build_translator(
        &self,
        config: &TranslateConfig,
        secrets: &ProviderSecrets,
        cache: Arc<AsyncMutex<TranslationCache>>,
    ) -> Result<Arc<dyn Translator>, TranslateError>;

    /// Builds an optional multimodal [`VisionAiProvider`] for Ask AI from `config` and `secrets`.
    fn build_vision_ai(
        &self,
        config: &TranslateConfig,
        secrets: &ProviderSecrets,
    ) -> Result<Option<Arc<dyn VisionAiProvider>>, TranslateError>;
}

/// Production [`ProviderBuilder`] delegating to [`sts_translate::factory`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultProviderBuilder;

impl ProviderBuilder for DefaultProviderBuilder {
    fn build_translator(
        &self,
        config: &TranslateConfig,
        secrets: &ProviderSecrets,
        cache: Arc<AsyncMutex<TranslationCache>>,
    ) -> Result<Arc<dyn Translator>, TranslateError> {
        build_translator(config, secrets, cache)
    }

    fn build_vision_ai(
        &self,
        config: &TranslateConfig,
        secrets: &ProviderSecrets,
    ) -> Result<Option<Arc<dyn VisionAiProvider>>, TranslateError> {
        build_vision_ai_provider(config, secrets)
    }
}

/// Loads all BYOK provider secrets from `secrets` inside `tokio::task::spawn_blocking` so OS
/// keyring IPC (Linux Secret Service `zbus` or Windows Credential Manager) never blocks or nests
/// a Tokio runtime inside an async worker thread.
pub async fn load_provider_secrets(
    secrets: &Arc<dyn SecretStore>,
) -> Result<ProviderSecrets, PlatformError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || {
        Ok(ProviderSecrets {
            gemini_api_key: store.get_secret(SecretSlot::GeminiApiKey)?,
            openai_api_key: store.get_secret(SecretSlot::OpenAiApiKey)?,
            deepl_api_key: store.get_secret(SecretSlot::DeepLApiKey)?,
        })
    })
    .await
    .map_err(|err| PlatformError::SecretStoreFailed(format!("secret loading task failed: {err}")))?
}

async fn save_provider_secret(
    secrets: &Arc<dyn SecretStore>,
    slot: SecretSlot,
    value: String,
) -> Result<(), PlatformError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.set_secret(slot, &value))
        .await
        .map_err(|err| {
            PlatformError::SecretStoreFailed(format!("secret save task failed: {err}"))
        })?
}

async fn clear_provider_secret(
    secrets: &Arc<dyn SecretStore>,
    slot: SecretSlot,
) -> Result<(), PlatformError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.delete_secret(slot))
        .await
        .map_err(|err| {
            PlatformError::SecretStoreFailed(format!("secret delete task failed: {err}"))
        })?
}

/// Encodes an RGBA8 [`CaptureFrame`] into PNG bytes for multimodal Vision AI requests.
pub fn encode_frame_as_png(frame: &CaptureFrame, lang: UiLanguage) -> Result<Vec<u8>, String> {
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() != frame.expected_byte_len() {
        return Err(bi(
            lang,
            "Khung hình vùng chọn không hợp lệ để mã hóa PNG.",
            "Selected region frame is invalid for PNG encoding.",
        )
        .to_owned());
    }
    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(
            &frame.rgba,
            frame.width,
            frame.height,
            ExtendedColorType::Rgba8,
        )
        .map_err(|err| {
            format!(
                "{}: {err}",
                bi(
                    lang,
                    "Không thể mã hóa ảnh vùng chọn sang PNG",
                    "Failed to encode selected region image as PNG",
                )
            )
        })?;
    Ok(png_bytes)
}

/// Converts a Slint UI pack identifier string (`"cjk-en"`, `"vi-latin"`, `"korean"`) into an
/// [`OcrLanguagePack`].
#[must_use]
pub fn pack_from_id(id: &str) -> Option<OcrLanguagePack> {
    match id.trim().to_ascii_lowercase().as_str() {
        "cjk-en" | "cjk_en" => Some(OcrLanguagePack::CjkEn),
        "vi-latin" | "vietnamese_latin" | "vi_latin" => Some(OcrLanguagePack::VietnameseLatin),
        "korean" => Some(OcrLanguagePack::Korean),
        _ => None,
    }
}

/// Returns the canonical Slint UI pack identifier string for `pack`.
#[must_use]
pub const fn pack_to_id(pack: OcrLanguagePack) -> &'static str {
    match pack {
        OcrLanguagePack::CjkEn => "cjk-en",
        OcrLanguagePack::VietnameseLatin => "vi-latin",
        OcrLanguagePack::Korean => "korean",
    }
}

/// Converts a Slint UI tier identifier string (`"mobile"`, `"server"`) into an [`OcrModelTier`].
#[must_use]
pub fn tier_from_id(id: &str) -> Option<OcrModelTier> {
    match id.trim().to_ascii_lowercase().as_str() {
        "mobile" => Some(OcrModelTier::Mobile),
        "server" => Some(OcrModelTier::Server),
        _ => None,
    }
}

/// Returns the canonical Slint UI tier identifier string for `tier`.
#[must_use]
pub const fn tier_to_id(tier: OcrModelTier) -> &'static str {
    match tier {
        OcrModelTier::Mobile => "mobile",
        OcrModelTier::Server => "server",
    }
}

/// Kind of snip OCR/translation action executed on a selection rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnipActionKind {
    /// Extract text via local OCR and copy to clipboard.
    OcrCopy,
    /// Extract text via local OCR and translate to the configured target language.
    QuickTranslate,
}

/// Cached snip action waiting for the first-run starter OCR model download to finish.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingSnipAction {
    /// Action kind (`OcrCopy` or `QuickTranslate`).
    pub kind: SnipActionKind,
    /// Logical selection rectangle inside the active freeze-frame overlay.
    pub rect: LogicalRect,
    /// Requested OCR language pack.
    pub pack: OcrLanguagePack,
}

/// Commands sent from Slint UI callbacks, system tray, and global hotkeys to [`AppController`].
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq)]
pub enum AppCommand {
    /// Capture the active monitor freeze-frame and show the Square to Search overlay.
    TriggerSquareToSearch,
    /// Cancel and hide the Square to Search overlay, aborting any in-flight OCR/translate/AI task.
    CancelOverlay,
    /// Update the logical drag selection rectangle inside the overlay.
    UpdateSelection(LogicalRect),
    /// Crop the selected region and run visual reverse image search (works without OCR models).
    RunVisualSearch(LogicalRect),
    /// Crop the selected region, run local OCR, copy text to clipboard, and show the inline card.
    RunOcrCopy(LogicalRect),
    /// Crop the selected region, run local OCR + translation, and show the inline card.
    RunQuickTranslate(LogicalRect),
    /// Trigger Ask AI on the selected region (shows settings shortcut when no provider configured).
    RunAskAi(LogicalRect),
    /// Submit a prompt to the active multimodal Vision AI provider for the selected region.
    SubmitAskAiPrompt(String),
    /// Stop an in-flight Ask AI streaming response without closing the overlay card.
    StopAskAi,
    /// Copy arbitrary result text from the inline card to the OS clipboard.
    CopyResultText(String),
    /// Open a Google web search in the default browser for the given text query.
    SearchTextGoogle(String),
    /// Switch the active Square-to-Search OCR language pack (and re-run the active card action).
    SwitchSnipOcrPack(OcrLanguagePack),
    /// Start the 1-click starter OCR model download and auto-resume any pending snip/live action.
    StartStarterDownload,
    /// Dismiss the first-run starter OCR download modal without downloading.
    DismissFirstRun,
    /// Open the unified `MainWindow` focused on the given tab index (`0..=5`).
    OpenSettingsTab(i32),
    /// Show and focus `MainWindow`, optionally switching to `tab` (`0..=5`).
    ShowMainWindow(Option<i32>),
    /// Hide `MainWindow` cleanly to the system tray.
    HideMainWindow,
    /// Complete or skip first-run Greeting onboarding and optionally start Square to Search.
    CompleteOnboarding {
        launch_snip: bool,
        updated_config: AppConfig,
    },
    /// Apply a first-run onboarding profile preset (`"manga"` or `"web"`).
    ApplyOnboardingProfile { profile: String },
    /// Reopen the 3-step Greeting flow inside `MainWindow`.
    ReopenOnboarding,
    /// Hide `MainWindow`, wait for compositor unmap, and trigger Square to Search.
    LaunchSquareToSearch,
    /// Hide `MainWindow`, wait for compositor unmap, and start Live Translate region picker.
    LaunchLiveTranslate,
    /// Update quick Live Translate preferences from Home and sync active sessions.
    UpdateLiveQuickPrefs {
        backdrop_mode: LiveBackdropMode,
        auto_match_font: bool,
        ocr_mode: LiveOcrMode,
    },
    /// Cycle the active Live Translate backdrop mode (`Erase -> Blur -> SolidFill -> Erase`).
    CycleLiveBackdropMode,
    /// Toggle automatic comic font & SFX outline matching in Live Translate.
    ToggleLiveAutoMatchFont,
    /// Persist updated application settings to `config.toml` and hot-reload providers.
    SaveSettings(AppConfig),
    /// Store or overwrite a BYOK API key exclusively in the OS keyring.
    SaveApiKey { slot: SecretSlot, value: String },
    /// Remove a BYOK API key from the OS keyring.
    ClearApiKey(SecretSlot),
    /// Send a lightweight probe request to verify the configured Live or Ask AI provider.
    TestAiProvider(ProviderTestTarget),
    /// Download a specific PP-OCRv5 model pack and tier from the manifest.
    DownloadModelPack {
        pack: OcrLanguagePack,
        tier: OcrModelTier,
    },
    /// Delete an installed PP-OCRv5 model pack and tier from the local store.
    DeleteModelPack {
        pack: OcrLanguagePack,
        tier: OcrModelTier,
    },
    /// Import an offline directory containing `det.onnx`, `rec.onnx`, and `dict.txt`.
    ImportOfflineModel {
        pack: OcrLanguagePack,
        tier: OcrModelTier,
        dir: PathBuf,
    },
    /// Toggle Continuous Live Translate (`Ctrl+Shift+T` or System Tray).
    ToggleLiveTranslate,
    /// Confirm the selected logical screen region to begin Continuous Live Translate.
    ConfirmLiveRegion(LogicalRect),
    /// Target an OS window directly by ID for Continuous Live Translate (Linux X11 anti-self-capture).
    SelectLiveWindow(u32),
    /// Pause or resume Continuous Live Translate capture and OCR/translation.
    ToggleLivePause,
    /// Toggle Live Translate overlay visibility (`Ctrl+Shift+H` or Hide/Show button).
    ToggleLiveVisibility,
    /// Switch active Live Translate display mode between In-place and Floating Panel.
    SwitchLiveDisplayMode,
    /// Stop the current Live Translate session and reopen region selection.
    ReselectLiveRegion,
    /// Stop the active Live Translate session and hide all Live overlay windows.
    StopLiveTranslate,
    /// Copy a translated Live dialogue block to the OS clipboard.
    CopyLiveBlock(String),
    /// Quit the application event loop cleanly.
    Quit,
}

impl fmt::Debug for AppCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TriggerSquareToSearch => f.write_str("TriggerSquareToSearch"),
            Self::CancelOverlay => f.write_str("CancelOverlay"),
            Self::UpdateSelection(rect) => f.debug_tuple("UpdateSelection").field(rect).finish(),
            Self::RunVisualSearch(rect) => f.debug_tuple("RunVisualSearch").field(rect).finish(),
            Self::RunOcrCopy(rect) => f.debug_tuple("RunOcrCopy").field(rect).finish(),
            Self::RunQuickTranslate(rect) => {
                f.debug_tuple("RunQuickTranslate").field(rect).finish()
            }
            Self::RunAskAi(rect) => f.debug_tuple("RunAskAi").field(rect).finish(),
            Self::SubmitAskAiPrompt(prompt) => {
                f.debug_tuple("SubmitAskAiPrompt").field(prompt).finish()
            }
            Self::StopAskAi => f.write_str("StopAskAi"),
            Self::CopyResultText(text) => f.debug_tuple("CopyResultText").field(text).finish(),
            Self::SearchTextGoogle(query) => {
                f.debug_tuple("SearchTextGoogle").field(query).finish()
            }
            Self::SwitchSnipOcrPack(pack) => {
                f.debug_tuple("SwitchSnipOcrPack").field(pack).finish()
            }
            Self::StartStarterDownload => f.write_str("StartStarterDownload"),
            Self::DismissFirstRun => f.write_str("DismissFirstRun"),
            Self::OpenSettingsTab(tab) => f.debug_tuple("OpenSettingsTab").field(tab).finish(),
            Self::ShowMainWindow(tab) => f.debug_tuple("ShowMainWindow").field(tab).finish(),
            Self::HideMainWindow => f.write_str("HideMainWindow"),
            Self::CompleteOnboarding {
                launch_snip,
                updated_config,
            } => f
                .debug_struct("CompleteOnboarding")
                .field("launch_snip", launch_snip)
                .field("updated_config", updated_config)
                .finish(),
            Self::ApplyOnboardingProfile { profile } => f
                .debug_struct("ApplyOnboardingProfile")
                .field("profile", profile)
                .finish(),
            Self::ReopenOnboarding => f.write_str("ReopenOnboarding"),
            Self::LaunchSquareToSearch => f.write_str("LaunchSquareToSearch"),
            Self::LaunchLiveTranslate => f.write_str("LaunchLiveTranslate"),
            Self::UpdateLiveQuickPrefs {
                backdrop_mode,
                auto_match_font,
                ocr_mode,
            } => f
                .debug_struct("UpdateLiveQuickPrefs")
                .field("backdrop_mode", backdrop_mode)
                .field("auto_match_font", auto_match_font)
                .field("ocr_mode", ocr_mode)
                .finish(),
            Self::CycleLiveBackdropMode => f.write_str("CycleLiveBackdropMode"),
            Self::ToggleLiveAutoMatchFont => f.write_str("ToggleLiveAutoMatchFont"),
            Self::SaveSettings(cfg) => f.debug_tuple("SaveSettings").field(cfg).finish(),
            Self::SaveApiKey { slot, .. } => f
                .debug_struct("SaveApiKey")
                .field("slot", slot)
                .field("value", &"[REDACTED]")
                .finish(),
            Self::ClearApiKey(slot) => f.debug_tuple("ClearApiKey").field(slot).finish(),
            Self::TestAiProvider(target) => f.debug_tuple("TestAiProvider").field(target).finish(),
            Self::DownloadModelPack { pack, tier } => f
                .debug_struct("DownloadModelPack")
                .field("pack", pack)
                .field("tier", tier)
                .finish(),
            Self::DeleteModelPack { pack, tier } => f
                .debug_struct("DeleteModelPack")
                .field("pack", pack)
                .field("tier", tier)
                .finish(),
            Self::ImportOfflineModel { pack, tier, dir } => f
                .debug_struct("ImportOfflineModel")
                .field("pack", pack)
                .field("tier", tier)
                .field("dir", dir)
                .finish(),
            Self::ToggleLiveTranslate => f.write_str("ToggleLiveTranslate"),
            Self::ConfirmLiveRegion(rect) => {
                f.debug_tuple("ConfirmLiveRegion").field(rect).finish()
            }
            Self::SelectLiveWindow(id) => f.debug_tuple("SelectLiveWindow").field(id).finish(),
            Self::ToggleLivePause => f.write_str("ToggleLivePause"),
            Self::ToggleLiveVisibility => f.write_str("ToggleLiveVisibility"),
            Self::SwitchLiveDisplayMode => f.write_str("SwitchLiveDisplayMode"),
            Self::ReselectLiveRegion => f.write_str("ReselectLiveRegion"),
            Self::StopLiveTranslate => f.write_str("StopLiveTranslate"),
            Self::CopyLiveBlock(text) => f.debug_tuple("CopyLiveBlock").field(text).finish(),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

/// UI update events emitted by [`AppController`] to drive Slint windows.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// Display the freeze-frame Square to Search overlay for the captured monitor.
    ShowSnipOverlay {
        monitor: MonitorGeometry,
        frame: CaptureFrame,
    },
    /// Display `SnipOverlayWindow` in Live Translate region-picker mode.
    ShowLiveRegionPicker {
        monitor: MonitorGeometry,
        frame: CaptureFrame,
    },
    /// Hide the Square to Search / Live region-picker overlay and reset its transient card state.
    HideSnipOverlay,
    /// Confirm an updated logical selection rectangle on the overlay.
    SelectionUpdated(LogicalRect),
    /// Switch the inline card into indeterminate loading state during OCR/translation.
    ShowCardLoading,
    /// Display extracted OCR text (and optional translated text) in the inline quick card.
    ShowInlineResult {
        ocr_text: String,
        translated_text: Option<String>,
        pack: OcrLanguagePack,
        status_text: String,
    },
    /// Display an error message inside the inline quick card.
    ShowCardError { message: String },
    /// Display the "Ask AI provider unconfigured" card with a 1-click Settings shortcut.
    ShowAskAiUnconfigured,
    /// Display the interactive Ask AI streaming card ready for prompt input or preset click.
    ShowAskAiReady { provider_label: String },
    /// Notify the overlay card that an Ask AI stream has started.
    AskAiStreamStarted { provider_label: String },
    /// Deliver an incremental Ask AI answer chunk onto the streaming card.
    AskAiStreamDelta { chunk: String },
    /// Notify the overlay card that the Ask AI stream completed (or was stopped cleanly).
    AskAiStreamFinished {
        full_answer: String,
        provider_label: String,
    },
    /// Notify the overlay card that an Ask AI streaming request failed.
    AskAiStreamError { message: String },
    /// Notify that a visual search request completed.
    VisualSearchDone(VisualSearchOutcome),
    /// Open the first-run 1-click starter OCR download modal for `(pack, tier)`.
    ShowFirstRunOcrModal {
        pack: OcrLanguagePack,
        tier: OcrModelTier,
    },
    /// Update progress (`0.0..=1.0`) and status text on the first-run starter download modal.
    StarterDownloadProgress { progress: f32, status_text: String },
    /// Display an error message on the first-run starter download modal.
    StarterDownloadFailed { message: String },
    /// Close the first-run starter download modal.
    HideFirstRunOcrModal,
    /// Open the unified `MainWindow` populated with current configuration, model statuses, and
    /// masked keyring presence flags.
    ShowSettings {
        tab: i32,
        config: Box<AppConfig>,
        model_statuses: Vec<PackInstallStatus>,
        show_wayland_notice: bool,
        has_gemini_key: bool,
        has_openai_key: bool,
        has_deepl_key: bool,
    },
    /// Show and focus `MainWindow` (either in Greeting onboarding mode or on `tab`).
    ShowMainWindow { tab: Option<i32>, onboarding: bool },
    /// Hide `MainWindow` cleanly to the system tray.
    HideMainWindow,
    /// Sync quick Live Translate preferences and onboarding profile across windows.
    LiveQuickPrefsUpdated { config: Box<AppConfig> },
    /// Update system tray menu labels and tooltip for `UiLanguage`.
    UpdateTrayLanguage(UiLanguage),
    /// Confirm that settings were persisted to `config.toml`.
    SettingsSaved {
        config: Box<AppConfig>,
        status_text: String,
    },
    /// Confirm keyring presence updates after saving or clearing a BYOK API key.
    KeyringStatusUpdated {
        has_gemini: bool,
        has_openai: bool,
        has_deepl: bool,
        ai_provider_configured: bool,
        status_text: String,
    },
    /// Report the outcome of [`AppCommand::TestAiProvider`].
    ProviderTestFinished { ok: bool, message: String },
    /// Update per-pack download progress in the Settings OCR & Models tab.
    ModelPackDownloadProgress {
        pack: OcrLanguagePack,
        tier: OcrModelTier,
        progress: f32,
        status_text: String,
    },
    /// Refresh the full list of model pack installation statuses.
    ModelPacksUpdated(Vec<PackInstallStatus>),
    /// Notify UI that a Continuous Live Translate session has started.
    LiveSessionStarted {
        display_mode: LiveDisplayMode,
        can_inplace: bool,
        overlay_monitor: MonitorGeometry,
        overlay_physical_rect: PhysicalRect,
        notice: Option<String>,
    },
    /// Deliver freshly clustered & translated Live speech-bubble blocks to Live windows.
    LiveBlocksUpdated {
        blocks: Vec<LiveRenderedBlock>,
        status_text: String,
    },
    /// Notify UI that the Live Translate pause state changed.
    LivePauseChanged(bool),
    /// Notify UI that Live Translate overlay visibility changed.
    LiveVisibilityChanged(bool),
    /// Notify UI that the active Live Translate display mode changed.
    LiveDisplayModeChanged(LiveDisplayMode),
    /// Notify UI that the translator hit HTTP 429 / rate limit while keeping the session alive.
    LiveRateLimited { message: String },
    /// Notify UI that the active Live Translate session stopped cleanly.
    LiveSessionStopped,
    /// Reload OS global shortcuts after hotkey configuration changes.
    ReloadHotkeys(HotkeyConfig),
    /// Show a non-blocking status toast message.
    ShowToast { message: String },
    /// Terminate the UI event loop.
    Quit,
}

/// Dependency container injected into [`AppController`].
pub struct AppServices {
    pub config_store: ConfigStore,
    pub model_store: ModelStore,
    pub model_manifest: ModelManifest,
    pub downloader: Arc<dyn PackDownloader>,
    pub capturer: Arc<dyn ScreenCapturer>,
    pub clipboard: Arc<dyn ClipboardService>,
    pub ocr: Arc<dyn OcrEngine>,
    pub translator: Arc<dyn Translator>,
    pub visual_search: Arc<dyn VisualSearcher>,
    pub browser: Arc<dyn BrowserOpener>,
    pub display_server: DisplayServer,
    pub secrets: Arc<dyn SecretStore>,
    pub translation_cache: Arc<AsyncMutex<TranslationCache>>,
    pub provider_builder: Arc<dyn ProviderBuilder>,
    pub autostart_syncer: Option<AutostartSyncer>,
}

struct SharedTranslator {
    inner: RwLock<Arc<dyn Translator>>,
}

impl SharedTranslator {
    fn new(initial: Arc<dyn Translator>) -> Self {
        Self {
            inner: RwLock::new(initial),
        }
    }

    fn current(&self) -> Arc<dyn Translator> {
        match self.inner.read() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    fn replace(&self, next: Arc<dyn Translator>) {
        match self.inner.write() {
            Ok(mut guard) => *guard = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }
    }
}

impl Translator for SharedTranslator {
    fn provider_name(&self) -> &'static str {
        self.current().provider_name()
    }

    fn translate<'a>(
        &'a self,
        request: &'a TranslateRequest,
    ) -> BoxFuture<'a, Result<TranslateResponse, TranslateError>> {
        let translator = self.current();
        Box::pin(async move { translator.translate(request).await })
    }
}

#[derive(Debug, Clone)]
struct ActiveCapture {
    monitor: MonitorGeometry,
    frame: CaptureFrame,
}

struct ActiveLiveSession {
    handle: LiveSessionHandle,
    target: LiveTarget,
    overlay_monitor: MonitorGeometry,
    overlay_physical_rect: PhysicalRect,
    target_fullscreen_override: Option<bool>,
    display_mode: LiveDisplayMode,
    can_inplace: bool,
    target_is_fullscreen: bool,
    overlay_visible: bool,
}

struct ActiveAskAiStream {
    active: Arc<AtomicBool>,
    partial: Arc<StdMutex<String>>,
    provider_label: String,
}

/// Core asynchronous state machine orchestrating Square to Search, Continuous Live Translate,
/// OCR model management, translation, visual search, BYOK / OS Keyring secrets, and persistent
/// settings.
pub struct AppController {
    services: AppServices,
    config: AppConfig,
    shared_translator: Arc<SharedTranslator>,
    vision_ai: Option<Arc<dyn VisionAiProvider>>,
    secrets_snapshot: ProviderSecrets,
    secrets_loaded: bool,
    providers_initialized: bool,
    active_snip_pack: OcrLanguagePack,
    active_capture: Option<ActiveCapture>,
    last_selection: Option<LogicalRect>,
    last_action_kind: Option<SnipActionKind>,
    pending_action: Option<PendingSnipAction>,
    live_selecting_region: bool,
    pending_live_start: bool,
    live_session: Option<ActiveLiveSession>,
    cancel_tx: watch::Sender<bool>,
    in_flight_task: Option<JoinHandle<()>>,
    active_ask_ai: Option<ActiveAskAiStream>,
    test_task: Option<JoinHandle<()>>,
    cmd_rx: UnboundedReceiver<AppCommand>,
    ui_tx: UnboundedSender<UiEvent>,
}

impl AppController {
    /// Creates a new [`AppController`] loading initial configuration from `services.config_store`.
    pub fn new(
        services: AppServices,
        cmd_rx: UnboundedReceiver<AppCommand>,
        ui_tx: UnboundedSender<UiEvent>,
    ) -> anyhow::Result<Self> {
        let outcome = services.config_store.load_or_default()?;
        if let ConfigLoadOutcome::RecoveredFromCorrupt { backup_path, .. } = &outcome {
            tracing::warn!(
                backup = %backup_path.display(),
                "corrupt config.toml was backed up and recovered with default settings"
            );
        }
        let config = outcome.into_config();
        let active_snip_pack = config.ocr.snip_pack;
        let shared_translator = Arc::new(SharedTranslator::new(Arc::clone(&services.translator)));
        let (cancel_tx, _) = watch::channel(false);

        Ok(Self {
            services,
            config,
            shared_translator,
            vision_ai: None,
            secrets_snapshot: ProviderSecrets::default(),
            secrets_loaded: false,
            providers_initialized: false,
            active_snip_pack,
            active_capture: None,
            last_selection: None,
            last_action_kind: None,
            pending_action: None,
            live_selecting_region: false,
            pending_live_start: false,
            live_session: None,
            cancel_tx,
            in_flight_task: None,
            active_ask_ai: None,
            test_task: None,
            cmd_rx,
            ui_tx,
        })
    }

    /// Spawns an [`AppController`] task on the current Tokio runtime and returns its command
    /// sender, UI event receiver, and task join handle.
    pub fn spawn(
        services: AppServices,
    ) -> anyhow::Result<(
        UnboundedSender<AppCommand>,
        UnboundedReceiver<UiEvent>,
        JoinHandle<()>,
    )> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = Self::new(services, cmd_rx, ui_tx)?;
        let handle = tokio::spawn(controller.run());
        Ok((cmd_tx, ui_rx, handle))
    }

    /// Runs the controller command loop until the command channel closes or [`AppCommand::Quit`]
    /// is received.
    pub async fn run(mut self) {
        self.ensure_providers_initialized().await;
        while let Some(cmd) = self.cmd_rx.recv().await {
            if !self.handle_command(cmd).await {
                break;
            }
        }
        self.stop_live_session_silent();
        self.abort_in_flight_task().await;
        self.abort_test_task().await;
    }

    /// Processes a single [`AppCommand`]. Returns `false` when [`AppCommand::Quit`] is processed.
    pub async fn handle_command(&mut self, cmd: AppCommand) -> bool {
        match cmd {
            AppCommand::TriggerSquareToSearch => {
                tracing::info!("handling TriggerSquareToSearch command");
                self.trigger_square_to_search().await;
            }

            AppCommand::LaunchSquareToSearch => {
                tracing::info!("handling LaunchSquareToSearch command");
                let _ = self.ui_tx.send(UiEvent::HideMainWindow);
                tokio::time::sleep(Duration::from_millis(160)).await;
                self.trigger_square_to_search().await;
            }

            AppCommand::LaunchLiveTranslate => {
                tracing::info!("handling LaunchLiveTranslate command");
                if self.live_session.is_some() {
                    self.stop_live_session();
                } else if self.live_selecting_region {
                    self.live_selecting_region = false;
                    self.active_capture = None;
                    let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
                } else {
                    let _ = self.ui_tx.send(UiEvent::HideMainWindow);
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    self.begin_live_region_picker().await;
                }
            }

            AppCommand::CancelOverlay => {
                self.active_ask_ai = None;
                self.abort_in_flight_task().await;
                self.active_capture = None;
                self.last_selection = None;
                self.last_action_kind = None;
                self.pending_action = None;
                self.live_selecting_region = false;
                let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
            }

            AppCommand::UpdateSelection(rect) => {
                self.last_selection = Some(rect);
                let _ = self.ui_tx.send(UiEvent::SelectionUpdated(rect));
            }

            AppCommand::RunVisualSearch(rect) => {
                self.active_ask_ai = None;
                self.abort_in_flight_task().await;
                self.last_selection = Some(rect);

                let cropped = match self.crop_active_selection(rect) {
                    Ok(frame) => frame,
                    Err(message) => {
                        let _ = self.ui_tx.send(UiEvent::ShowCardError { message });
                        return true;
                    }
                };

                let mut cancel_rx = self.reset_cancellation().await;
                let visual_search = Arc::clone(&self.services.visual_search);
                let search_cfg = self.config.search.clone();
                let ui_tx = self.ui_tx.clone();

                let lang = self.config.ui_language;
                let handle = tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => return,
                        res = visual_search.search(&cropped, &search_cfg) => res,
                    };
                    if *cancel_rx.borrow() {
                        return;
                    }
                    match result {
                        Ok(outcome) => {
                            if let VisualSearchOutcome::FallbackClipboard { .. } = &outcome {
                                let _ = ui_tx.send(UiEvent::ShowToast {
                                    message: bi(
                                        lang,
                                        "Upload trực tiếp lỗi; đã copy ảnh vào Clipboard — nhấn Ctrl+V trên trang tìm ảnh.",
                                        "Direct upload failed; copied image to Clipboard — press Ctrl+V on the search page.",
                                    )
                                    .to_owned(),
                                });
                            }
                            let _ = ui_tx.send(UiEvent::VisualSearchDone(outcome));
                            let _ = ui_tx.send(UiEvent::HideSnipOverlay);
                        }
                        Err(err) => {
                            let _ = ui_tx.send(UiEvent::ShowCardError {
                                message: err.to_string(),
                            });
                        }
                    }
                });
                self.in_flight_task = Some(handle);
            }

            AppCommand::RunOcrCopy(rect) => {
                self.start_snip_ocr_action(SnipActionKind::OcrCopy, rect, self.active_snip_pack)
                    .await;
            }

            AppCommand::RunQuickTranslate(rect) => {
                self.ensure_providers_initialized().await;
                self.start_snip_ocr_action(
                    SnipActionKind::QuickTranslate,
                    rect,
                    self.active_snip_pack,
                )
                .await;
            }

            AppCommand::RunAskAi(rect) => {
                self.ensure_providers_initialized().await;
                self.last_selection = Some(rect);
                if let Err(message) = self.crop_active_selection(rect) {
                    let _ = self.ui_tx.send(UiEvent::ShowCardError { message });
                    return true;
                }
                if let Some(provider) = &self.vision_ai {
                    let provider_label = vision_provider_display_label(&self.config.translate)
                        .unwrap_or_else(|| provider.provider_name().to_owned());
                    let _ = self.ui_tx.send(UiEvent::ShowAskAiReady { provider_label });
                } else {
                    let _ = self.ui_tx.send(UiEvent::ShowAskAiUnconfigured);
                }
            }

            AppCommand::SubmitAskAiPrompt(prompt) => {
                self.ensure_providers_initialized().await;
                let lang = self.config.ui_language;
                let trimmed_prompt = prompt.trim().to_owned();
                if trimmed_prompt.is_empty() {
                    let _ = self.ui_tx.send(UiEvent::AskAiStreamError {
                        message: bi(
                            lang,
                            "Vui lòng nhập câu hỏi trước khi gửi tới AI.",
                            "Please enter a question before sending to AI.",
                        )
                        .to_owned(),
                    });
                    return true;
                }

                let Some(provider) = self.vision_ai.as_ref().map(Arc::clone) else {
                    let _ = self.ui_tx.send(UiEvent::ShowAskAiUnconfigured);
                    return true;
                };

                let Some(rect) = self.last_selection else {
                    let _ = self.ui_tx.send(UiEvent::AskAiStreamError {
                        message: bi(
                            lang,
                            "Chưa có vùng chọn nào để gửi tới AI.",
                            "No selection region available to send to AI.",
                        )
                        .to_owned(),
                    });
                    return true;
                };

                let cropped = match self.crop_active_selection(rect) {
                    Ok(frame) => frame,
                    Err(message) => {
                        let _ = self.ui_tx.send(UiEvent::AskAiStreamError { message });
                        return true;
                    }
                };

                let png_bytes = match encode_frame_as_png(&cropped, lang) {
                    Ok(bytes) => bytes,
                    Err(message) => {
                        let _ = self.ui_tx.send(UiEvent::AskAiStreamError { message });
                        return true;
                    }
                };

                let provider_label = vision_provider_display_label(&self.config.translate)
                    .unwrap_or_else(|| provider.provider_name().to_owned());

                self.active_ask_ai = None;
                let mut cancel_rx = self.reset_cancellation().await;

                let active_flag = Arc::new(AtomicBool::new(true));
                let partial_buf = Arc::new(StdMutex::new(String::new()));
                self.active_ask_ai = Some(ActiveAskAiStream {
                    active: Arc::clone(&active_flag),
                    partial: Arc::clone(&partial_buf),
                    provider_label: provider_label.clone(),
                });

                let _ = self.ui_tx.send(UiEvent::AskAiStreamStarted {
                    provider_label: provider_label.clone(),
                });

                let pack = self.active_snip_pack;
                let tier = self.config.ocr.tier;
                let ocr_installed = self.services.model_store.is_installed(pack, tier);
                let ocr = Arc::clone(&self.services.ocr);
                let ui_tx = self.ui_tx.clone();

                let handle = tokio::spawn(async move {
                    let ocr_text = if ocr_installed {
                        let ocr_res = tokio::select! {
                            biased;
                            _ = cancel_rx.changed() => {
                                active_flag.store(false, Ordering::SeqCst);
                                return;
                            }
                            res = ocr.recognize(&cropped, pack, tier) => res,
                        };
                        if *cancel_rx.borrow() {
                            active_flag.store(false, Ordering::SeqCst);
                            return;
                        }
                        ocr_res
                            .ok()
                            .map(|lines| join_ocr_lines(&lines))
                            .filter(|text| !text.is_empty())
                    } else {
                        None
                    };

                    let request = VisionAiRequest {
                        image_png: Some(png_bytes),
                        ocr_text,
                        prompt: trimmed_prompt,
                    };

                    let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                    let ask_fut = provider.ask_stream(&request, delta_tx);
                    tokio::pin!(ask_fut);
                    let mut ask_result: Option<Result<VisionAiResponse, TranslateError>> = None;

                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel_rx.changed() => {
                                active_flag.store(false, Ordering::SeqCst);
                                return;
                            }
                            maybe_chunk = delta_rx.recv() => {
                                if *cancel_rx.borrow() {
                                    active_flag.store(false, Ordering::SeqCst);
                                    return;
                                }
                                match maybe_chunk {
                                    Some(chunk) => {
                                        if !chunk.is_empty() {
                                            if let Ok(mut guard) = partial_buf.lock() {
                                                guard.push_str(&chunk);
                                            }
                                            let _ = ui_tx.send(UiEvent::AskAiStreamDelta { chunk });
                                        }
                                    }
                                    None => {
                                        if ask_result.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            res = &mut ask_fut, if ask_result.is_none() => {
                                ask_result = Some(res);
                            }
                        }
                    }

                    if *cancel_rx.borrow() {
                        active_flag.store(false, Ordering::SeqCst);
                        return;
                    }

                    if active_flag.swap(false, Ordering::SeqCst) {
                        match ask_result {
                            Some(Ok(resp)) => {
                                let full_answer = if resp.answer.is_empty() {
                                    partial_buf.lock().map(|g| g.clone()).unwrap_or_default()
                                } else {
                                    resp.answer
                                };
                                let _ = ui_tx.send(UiEvent::AskAiStreamFinished {
                                    full_answer,
                                    provider_label,
                                });
                            }
                            Some(Err(err)) => {
                                let _ = ui_tx.send(UiEvent::AskAiStreamError {
                                    message: err.to_string(),
                                });
                            }
                            None => {
                                let full_answer =
                                    partial_buf.lock().map(|g| g.clone()).unwrap_or_default();
                                let _ = ui_tx.send(UiEvent::AskAiStreamFinished {
                                    full_answer,
                                    provider_label,
                                });
                            }
                        }
                    }
                });

                self.in_flight_task = Some(handle);
            }

            AppCommand::StopAskAi => {
                self.abort_in_flight_task().await;
                if let Some(stream) = self.active_ask_ai.take()
                    && stream.active.swap(false, Ordering::SeqCst)
                {
                    let partial = stream.partial.lock().map(|g| g.clone()).unwrap_or_default();
                    let _ = self.ui_tx.send(UiEvent::AskAiStreamFinished {
                        full_answer: partial,
                        provider_label: stream.provider_label,
                    });
                }
            }

            AppCommand::CopyResultText(text) => match self.services.clipboard.set_text(&text) {
                Ok(()) => {
                    let lang = self.config.ui_language;
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: bi(
                            lang,
                            "Đã sao chép văn bản vào Clipboard.",
                            "Copied text to Clipboard.",
                        )
                        .to_owned(),
                    });
                }
                Err(err) => {
                    let _ = self.ui_tx.send(UiEvent::ShowCardError {
                        message: err.to_string(),
                    });
                }
            },

            AppCommand::SearchTextGoogle(query) => {
                let lang = self.config.ui_language;
                let trimmed = query.trim();
                match Url::parse_with_params("https://www.google.com/search", &[("q", trimmed)]) {
                    Ok(search_url) => match self.services.browser.open_url(search_url.as_str()) {
                        Ok(()) => {
                            let _ = self.ui_tx.send(UiEvent::ShowToast {
                                message: bi(
                                    lang,
                                    "Đã mở tìm kiếm Google trên trình duyệt.",
                                    "Opened Google search in browser.",
                                )
                                .to_owned(),
                            });
                        }
                        Err(err) => {
                            let _ = self.ui_tx.send(UiEvent::ShowCardError {
                                message: err.to_string(),
                            });
                        }
                    },
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowCardError {
                            message: format!(
                                "{}: {err}",
                                bi(
                                    lang,
                                    "Không thể tạo URL tìm kiếm Google",
                                    "Failed to build Google search URL",
                                )
                            ),
                        });
                    }
                }
            }

            AppCommand::SwitchSnipOcrPack(pack) => {
                self.active_snip_pack = pack;
                if let (Some(kind), Some(rect)) = (self.last_action_kind, self.last_selection)
                    && self.active_capture.is_some()
                {
                    self.start_snip_ocr_action(kind, rect, pack).await;
                }
            }

            AppCommand::StartStarterDownload => {
                let (pack, tier) = if let Some(pending) = self.pending_action {
                    (pending.pack, self.config.ocr.tier)
                } else if self.pending_live_start {
                    (self.config.ocr.live_pack, self.config.ocr.tier)
                } else {
                    (OcrLanguagePack::CjkEn, OcrModelTier::Mobile)
                };

                let lang = self.config.ui_language;
                let Some(spec) = self.services.model_manifest.find(pack, tier).cloned() else {
                    let _ = self.ui_tx.send(UiEvent::StarterDownloadFailed {
                        message: missing_model_pack_message(lang, pack, tier),
                    });
                    return true;
                };

                let _ = self.ui_tx.send(UiEvent::StarterDownloadProgress {
                    progress: 0.0,
                    status_text: format!(
                        "{} {}...",
                        bi(lang, "Đang tải", "Downloading"),
                        spec.display_name
                    ),
                });

                let ui_tx = self.ui_tx.clone();
                let progress_cb: ProgressCallback = Arc::new(move |p: DownloadProgress| {
                    let progress = if p.total_bytes > 0 {
                        (p.bytes_downloaded as f32 / p.total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let _ = ui_tx.send(UiEvent::StarterDownloadProgress {
                        progress,
                        status_text: format!(
                            "{} {} ({}/{})",
                            bi(lang, "Đang tải", "Downloading"),
                            p.artifact,
                            p.artifact_index + 1,
                            p.artifact_count
                        ),
                    });
                });

                let download_res = self
                    .services
                    .downloader
                    .download_pack(&self.services.model_store, &spec, progress_cb)
                    .await;

                match download_res {
                    Ok(_) => {
                        let statuses = self
                            .services
                            .model_store
                            .list_statuses(&self.services.model_manifest);
                        let _ = self.ui_tx.send(UiEvent::ModelPacksUpdated(statuses));
                        let _ = self.ui_tx.send(UiEvent::HideFirstRunOcrModal);

                        if let Some(pending) = self.pending_action.take() {
                            self.start_snip_ocr_action(pending.kind, pending.rect, pending.pack)
                                .await;
                        } else if self.pending_live_start {
                            self.pending_live_start = false;
                            self.begin_live_region_picker().await;
                        }
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::StarterDownloadFailed {
                            message: err.to_string(),
                        });
                    }
                }
            }

            AppCommand::DismissFirstRun => {
                self.pending_action = None;
                self.pending_live_start = false;
                let _ = self.ui_tx.send(UiEvent::HideFirstRunOcrModal);
            }

            AppCommand::OpenSettingsTab(tab) => {
                tracing::info!(tab, "handling OpenSettingsTab command");
                if let Ok(secrets) = load_provider_secrets(&self.services.secrets).await {
                    self.secrets_snapshot = secrets;
                    self.secrets_loaded = true;
                }
                let (has_gemini_key, has_openai_key, has_deepl_key) =
                    secret_presence_flags(&self.secrets_snapshot);
                let model_statuses = self
                    .services
                    .model_store
                    .list_statuses(&self.services.model_manifest);
                let show_wayland_notice = self.services.display_server.is_wayland();
                let _ = self.ui_tx.send(UiEvent::ShowSettings {
                    tab: tab.clamp(0, 5),
                    config: Box::new(self.config.clone()),
                    model_statuses,
                    show_wayland_notice,
                    has_gemini_key,
                    has_openai_key,
                    has_deepl_key,
                });
            }

            AppCommand::ShowMainWindow(tab) => {
                tracing::info!(?tab, "handling ShowMainWindow command");
                let _ = self.ui_tx.send(UiEvent::ShowMainWindow {
                    tab: tab.map(|t| t.clamp(0, 5)),
                    onboarding: !self.config.onboarding_completed,
                });
            }

            AppCommand::HideMainWindow => {
                let _ = self.ui_tx.send(UiEvent::HideMainWindow);
            }

            AppCommand::ApplyOnboardingProfile { profile } => {
                let is_web = profile.trim().eq_ignore_ascii_case("web");
                if is_web {
                    self.config.live.backdrop_mode = LiveBackdropMode::Blur;
                    self.config.live.auto_match_font = true;
                    self.config.ocr.snip_pack = OcrLanguagePack::VietnameseLatin;
                    self.config.ocr.live_pack = OcrLanguagePack::VietnameseLatin;
                } else {
                    self.config.live.backdrop_mode = LiveBackdropMode::Erase;
                    self.config.live.auto_match_font = true;
                    self.config.ocr.snip_pack = OcrLanguagePack::CjkEn;
                    self.config.ocr.live_pack = OcrLanguagePack::CjkEn;
                }
                self.active_snip_pack = self.config.ocr.snip_pack;
                let _ = self.ui_tx.send(UiEvent::LiveQuickPrefsUpdated {
                    config: Box::new(self.config.clone()),
                });
            }

            AppCommand::ReopenOnboarding => {
                let _ = self.ui_tx.send(UiEvent::ShowMainWindow {
                    tab: Some(0),
                    onboarding: true,
                });
            }

            AppCommand::CompleteOnboarding {
                launch_snip,
                mut updated_config,
            } => {
                updated_config.onboarding_completed = true;
                if self.persist_updated_config(updated_config, false).await {
                    if launch_snip {
                        let _ = self.ui_tx.send(UiEvent::HideMainWindow);
                        tokio::time::sleep(Duration::from_millis(160)).await;
                        self.trigger_square_to_search().await;
                    } else {
                        let _ = self.ui_tx.send(UiEvent::ShowMainWindow {
                            tab: Some(0),
                            onboarding: false,
                        });
                    }
                }
            }

            AppCommand::UpdateLiveQuickPrefs {
                backdrop_mode,
                auto_match_font,
                ocr_mode,
            } => {
                let ocr_mode_changed = self.config.live.ocr_mode != ocr_mode;
                self.config.live.backdrop_mode = backdrop_mode;
                self.config.live.auto_match_font = auto_match_font;
                self.config.live.ocr_mode = ocr_mode;

                if let Err(err) = self.services.config_store.save(&self.config) {
                    let lang = self.config.ui_language;
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: format!(
                            "{}: {err}",
                            bi(lang, "Lỗi lưu cài đặt", "Failed to save settings")
                        ),
                    });
                }

                let _ = self.ui_tx.send(UiEvent::LiveQuickPrefsUpdated {
                    config: Box::new(self.config.clone()),
                });

                if self.live_session.is_some() {
                    if ocr_mode_changed {
                        self.ensure_providers_initialized().await;
                        self.restart_active_live_session();
                    } else if let Some(session) = &self.live_session {
                        session
                            .handle
                            .update_render_prefs(backdrop_mode, auto_match_font);
                    }
                }
            }

            AppCommand::CycleLiveBackdropMode => {
                let next_mode = match self.config.live.backdrop_mode {
                    LiveBackdropMode::Erase => LiveBackdropMode::Blur,
                    LiveBackdropMode::Blur => LiveBackdropMode::SolidFill,
                    LiveBackdropMode::SolidFill => LiveBackdropMode::Erase,
                };
                self.apply_live_render_pref_change(next_mode, self.config.live.auto_match_font);
            }

            AppCommand::ToggleLiveAutoMatchFont => {
                let next_auto = !self.config.live.auto_match_font;
                self.apply_live_render_pref_change(self.config.live.backdrop_mode, next_auto);
            }

            AppCommand::SaveSettings(updated) => {
                let _ = self.persist_updated_config(updated, true).await;
            }

            AppCommand::SaveApiKey { slot, value } => {
                let lang = self.config.ui_language;
                match save_provider_secret(&self.services.secrets, slot, value).await {
                    Ok(()) => {
                        self.finalize_keyring_mutation(match lang {
                            UiLanguage::Vietnamese => {
                                format!("Đã lưu {} API Key vào OS Keyring.", slot.display_name())
                            }
                            UiLanguage::English => {
                                format!("Saved {} API Key to OS Keyring.", slot.display_name())
                            }
                        })
                        .await;
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{} {} API Key: {err}",
                                bi(lang, "Lỗi lưu", "Failed to save"),
                                slot.display_name()
                            ),
                        });
                    }
                }
            }

            AppCommand::ClearApiKey(slot) => {
                let lang = self.config.ui_language;
                match clear_provider_secret(&self.services.secrets, slot).await {
                    Ok(()) => {
                        self.finalize_keyring_mutation(match lang {
                            UiLanguage::Vietnamese => {
                                format!("Đã xóa {} API Key khỏi OS Keyring.", slot.display_name())
                            }
                            UiLanguage::English => {
                                format!("Removed {} API Key from OS Keyring.", slot.display_name())
                            }
                        })
                        .await;
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{} {} API Key: {err}",
                                bi(lang, "Lỗi xóa", "Failed to clear"),
                                slot.display_name()
                            ),
                        });
                    }
                }
            }

            AppCommand::TestAiProvider(target) => {
                self.ensure_providers_initialized().await;
                self.abort_test_task().await;

                let ui_tx = self.ui_tx.clone();
                let translate_cfg = self.config.translate.clone();
                let lang = self.config.ui_language;
                let secrets = self.secrets_snapshot.clone();
                let provider_builder = Arc::clone(&self.services.provider_builder);
                let active_translator = self.shared_translator.current();

                let handle = tokio::spawn(async move {
                    let event = match target {
                        ProviderTestTarget::LiveTranslator => {
                            let probe_translator = if is_free_web_provider(&translate_cfg.provider)
                            {
                                Ok(active_translator)
                            } else {
                                let probe_cache =
                                    Arc::new(AsyncMutex::new(TranslationCache::new(4)));
                                provider_builder.build_translator(
                                    &translate_cfg,
                                    &secrets,
                                    probe_cache,
                                )
                            };

                            match probe_translator {
                                Ok(translator) => {
                                    let target_lang = if translate_cfg.target_lang.trim().is_empty()
                                    {
                                        "vi".to_owned()
                                    } else {
                                        translate_cfg.target_lang.clone()
                                    };
                                    let req = TranslateRequest::new(
                                        "en",
                                        target_lang,
                                        vec!["Hello".to_owned()],
                                    );
                                    match translator.translate(&req).await {
                                        Ok(resp) => {
                                            let preview = resp
                                                .translations
                                                .first()
                                                .map(String::as_str)
                                                .unwrap_or("");
                                            UiEvent::ProviderTestFinished {
                                                ok: true,
                                                message: match lang {
                                                    UiLanguage::Vietnamese => format!(
                                                        "Kết nối Dịch Live thành công ({}) -> \"{}\"",
                                                        resp.provider_name, preview
                                                    ),
                                                    UiLanguage::English => format!(
                                                        "Live Translate connection succeeded ({}) -> \"{}\"",
                                                        resp.provider_name, preview
                                                    ),
                                                },
                                            }
                                        }
                                        Err(err) => UiEvent::ProviderTestFinished {
                                            ok: false,
                                            message: format!(
                                                "{}: {err}",
                                                bi(
                                                    lang,
                                                    "Kiểm tra Dịch Live thất bại",
                                                    "Live Translate test failed",
                                                )
                                            ),
                                        },
                                    }
                                }
                                Err(err) => UiEvent::ProviderTestFinished {
                                    ok: false,
                                    message: format!(
                                        "{}: {err}",
                                        bi(
                                            lang,
                                            "Dịch Live chưa sẵn sàng",
                                            "Live Translate not ready",
                                        )
                                    ),
                                },
                            }
                        }
                        ProviderTestTarget::AskAi => {
                            match provider_builder.build_vision_ai(&translate_cfg, &secrets) {
                                Ok(Some(provider)) => {
                                    let req = VisionAiRequest {
                                        image_png: None,
                                        ocr_text: None,
                                        prompt: "Reply OK".to_owned(),
                                    };
                                    match provider.ask(&req).await {
                                        Ok(resp) => UiEvent::ProviderTestFinished {
                                            ok: true,
                                            message: match lang {
                                                UiLanguage::Vietnamese => format!(
                                                    "Kết nối Hỏi AI thành công ({}) -> \"{}\"",
                                                    resp.provider_name,
                                                    resp.answer.trim()
                                                ),
                                                UiLanguage::English => format!(
                                                    "Ask AI connection succeeded ({}) -> \"{}\"",
                                                    resp.provider_name,
                                                    resp.answer.trim()
                                                ),
                                            },
                                        },
                                        Err(err) => UiEvent::ProviderTestFinished {
                                            ok: false,
                                            message: format!(
                                                "{}: {err}",
                                                bi(
                                                    lang,
                                                    "Kiểm tra Hỏi AI thất bại",
                                                    "Ask AI test failed",
                                                )
                                            ),
                                        },
                                    }
                                }
                                Ok(None) => UiEvent::ProviderTestFinished {
                                    ok: false,
                                    message: bi(
                                        lang,
                                        "Chưa chọn nhà cung cấp Hỏi AI.",
                                        "No Ask AI provider selected.",
                                    )
                                    .to_owned(),
                                },
                                Err(err) => UiEvent::ProviderTestFinished {
                                    ok: false,
                                    message: format!(
                                        "{}: {err}",
                                        bi(lang, "Hỏi AI chưa sẵn sàng", "Ask AI not ready")
                                    ),
                                },
                            }
                        }
                    };
                    let _ = ui_tx.send(event);
                });
                self.test_task = Some(handle);
            }

            AppCommand::DownloadModelPack { pack, tier } => {
                let lang = self.config.ui_language;
                let Some(spec) = self.services.model_manifest.find(pack, tier).cloned() else {
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: missing_model_pack_message(lang, pack, tier),
                    });
                    return true;
                };

                let ui_tx = self.ui_tx.clone();
                let progress_cb: ProgressCallback = Arc::new(move |p: DownloadProgress| {
                    let progress = if p.total_bytes > 0 {
                        (p.bytes_downloaded as f32 / p.total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let _ = ui_tx.send(UiEvent::ModelPackDownloadProgress {
                        pack,
                        tier,
                        progress,
                        status_text: format!(
                            "{} {} ({}/{})",
                            bi(lang, "Đang tải", "Downloading"),
                            p.artifact,
                            p.artifact_index + 1,
                            p.artifact_count
                        ),
                    });
                });

                let res = self
                    .services
                    .downloader
                    .download_pack(&self.services.model_store, &spec, progress_cb)
                    .await;

                match res {
                    Ok(_) => {
                        let statuses = self
                            .services
                            .model_store
                            .list_statuses(&self.services.model_manifest);
                        let _ = self.ui_tx.send(UiEvent::ModelPacksUpdated(statuses));
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ModelPackDownloadProgress {
                            pack,
                            tier,
                            progress: 0.0,
                            status_text: format!(
                                "{}: {err}",
                                bi(lang, "Lỗi tải gói", "Download failed")
                            ),
                        });
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{}: {err}",
                                bi(lang, "Lỗi tải gói model", "Model pack download error")
                            ),
                        });
                    }
                }
            }

            AppCommand::DeleteModelPack { pack, tier } => {
                let lang = self.config.ui_language;
                match self.services.model_store.delete_pack(pack, tier) {
                    Ok(()) => {
                        let statuses = self
                            .services
                            .model_store
                            .list_statuses(&self.services.model_manifest);
                        let _ = self.ui_tx.send(UiEvent::ModelPacksUpdated(statuses));
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{}: {err}",
                                bi(lang, "Lỗi xóa gói model", "Failed to remove model pack")
                            ),
                        });
                    }
                }
            }

            AppCommand::ImportOfflineModel { pack, tier, dir } => {
                let lang = self.config.ui_language;
                match self
                    .services
                    .model_store
                    .import_offline_dir(pack, tier, &dir)
                {
                    Ok(()) => {
                        let statuses = self
                            .services
                            .model_store
                            .list_statuses(&self.services.model_manifest);
                        let _ = self.ui_tx.send(UiEvent::ModelPacksUpdated(statuses));
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{}: {err}",
                                bi(
                                    lang,
                                    "Lỗi nhập model offline",
                                    "Failed to import offline model",
                                )
                            ),
                        });
                    }
                }
            }

            AppCommand::ToggleLiveTranslate => {
                tracing::info!(
                    live_active = self.live_session.is_some(),
                    selecting_region = self.live_selecting_region,
                    "handling ToggleLiveTranslate command"
                );
                if self.live_session.is_some() {
                    self.stop_live_session();
                } else if self.live_selecting_region {
                    self.live_selecting_region = false;
                    self.active_capture = None;
                    let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
                } else {
                    self.begin_live_region_picker().await;
                }
            }

            AppCommand::ConfirmLiveRegion(rect) => {
                tracing::info!(?rect, "handling ConfirmLiveRegion command");
                self.stop_live_session_silent();
                self.live_selecting_region = false;
                let lang = self.config.ui_language;

                let Some(active) = self.active_capture.take() else {
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: bi(
                            lang,
                            "Chưa có khung hình chọn vùng Live Translate.",
                            "No Live Translate region capture frame available.",
                        )
                        .to_owned(),
                    });
                    return true;
                };

                let crop_physical = logical_to_physical_crop(rect, &active.monitor);
                if crop_physical.is_empty() {
                    let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: bi(
                            lang,
                            "Vùng chọn Live Translate quá nhỏ hoặc không hợp lệ.",
                            "Selected Live Translate region is too small or invalid.",
                        )
                        .to_owned(),
                    });
                    return true;
                }

                let pack = self.config.ocr.live_pack;
                let tier = self.config.ocr.tier;
                self.ensure_providers_initialized().await;
                if !self.live_ocr_ready(pack, tier) {
                    self.pending_live_start = true;
                    let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
                    let _ = self
                        .ui_tx
                        .send(UiEvent::ShowFirstRunOcrModal { pack, tier });
                    return true;
                }

                let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);

                let target = LiveTarget::ScreenRegion {
                    monitor: active.monitor.clone(),
                    crop_physical,
                    crop_logical: rect,
                };
                self.start_live_session_for_target(target, active.monitor, crop_physical, None);
            }

            AppCommand::SelectLiveWindow(window_id) => {
                self.stop_live_session_silent();
                self.live_selecting_region = false;

                let pack = self.config.ocr.live_pack;
                let tier = self.config.ocr.tier;
                self.ensure_providers_initialized().await;
                if !self.live_ocr_ready(pack, tier) {
                    self.pending_live_start = true;
                    let _ = self
                        .ui_tx
                        .send(UiEvent::ShowFirstRunOcrModal { pack, tier });
                    return true;
                }

                match self.services.capturer.capture_window(window_id) {
                    Ok((geom, _frame)) => {
                        let target_fullscreen_override =
                            if self.services.display_server.is_wayland() {
                                let monitors =
                                    self.services.capturer.list_monitors().unwrap_or_default();
                                Some(find_enclosing_monitor(&monitors, &geom).is_some_and(|mon| {
                                    is_rect_fullscreen_or_maximized(
                                        PhysicalRect {
                                            x: 0,
                                            y: 0,
                                            width: geom.width,
                                            height: geom.height,
                                        },
                                        &mon,
                                    )
                                }))
                            } else {
                                None
                            };
                        let overlay_monitor = MonitorGeometry {
                            id: geom.id,
                            name: geom.title,
                            x: geom.x,
                            y: geom.y,
                            width: geom.width,
                            height: geom.height,
                            scale_factor: geom.scale_factor,
                            is_primary: false,
                        };
                        let overlay_physical_rect = PhysicalRect {
                            x: 0,
                            y: 0,
                            width: geom.width,
                            height: geom.height,
                        };
                        self.start_live_session_for_target(
                            LiveTarget::Window { window_id },
                            overlay_monitor,
                            overlay_physical_rect,
                            target_fullscreen_override,
                        );
                    }
                    Err(err) => {
                        let lang = self.config.ui_language;
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{}: {err}",
                                bi(
                                    lang,
                                    "Không thể chụp cửa sổ đích cho Live Translate",
                                    "Failed to capture target window for Live Translate",
                                )
                            ),
                        });
                    }
                }
            }

            AppCommand::ToggleLivePause => {
                if let Some(session) = &mut self.live_session {
                    let next_paused = !session.handle.is_paused();
                    session.handle.set_paused(next_paused);
                    let _ = self.ui_tx.send(UiEvent::LivePauseChanged(next_paused));
                }
            }

            AppCommand::ToggleLiveVisibility => {
                let lang = self.config.ui_language;
                if let Some(session) = &mut self.live_session {
                    session.overlay_visible = !session.overlay_visible;
                    let _ = self
                        .ui_tx
                        .send(UiEvent::LiveVisibilityChanged(session.overlay_visible));
                } else {
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: bi(
                            lang,
                            "Chưa có phiên Live Translate đang hoạt động.",
                            "No active Live Translate session.",
                        )
                        .to_owned(),
                    });
                }
            }

            AppCommand::SwitchLiveDisplayMode => {
                let lang = self.config.ui_language;
                if let Some(session) = &mut self.live_session {
                    let requested = match session.display_mode {
                        LiveDisplayMode::InPlace => LiveDisplayMode::FloatingPanel,
                        LiveDisplayMode::FloatingPanel => LiveDisplayMode::InPlace,
                    };
                    if requested == LiveDisplayMode::InPlace && !session.can_inplace {
                        let eff = resolve_effective_live_mode_for_target(
                            LiveDisplayMode::InPlace,
                            self.services.display_server,
                            session.target_is_fullscreen,
                        );
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: eff.notice.unwrap_or_else(|| {
                                bi(
                                    lang,
                                    "Môi trường hiển thị hiện tại không hỗ trợ Phủ đè trực tiếp.",
                                    "Current display environment does not support In-place overlay.",
                                )
                                .to_owned()
                            }),
                        });
                    } else {
                        session.display_mode = requested;
                        let _ = self.ui_tx.send(UiEvent::LiveDisplayModeChanged(requested));
                    }
                }
            }

            AppCommand::ReselectLiveRegion => {
                self.stop_live_session();
                self.begin_live_region_picker().await;
            }

            AppCommand::StopLiveTranslate => {
                if self.live_session.is_some() {
                    self.stop_live_session();
                } else if self.live_selecting_region {
                    self.live_selecting_region = false;
                    self.active_capture = None;
                    let _ = self.ui_tx.send(UiEvent::HideSnipOverlay);
                }
            }

            AppCommand::CopyLiveBlock(text) => {
                let lang = self.config.ui_language;
                match self.services.clipboard.set_text(&text) {
                    Ok(()) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: bi(
                                lang,
                                "Đã sao chép câu thoại vào Clipboard.",
                                "Copied dialogue to Clipboard.",
                            )
                            .to_owned(),
                        });
                    }
                    Err(err) => {
                        let _ = self.ui_tx.send(UiEvent::ShowToast {
                            message: format!(
                                "{}: {err}",
                                bi(
                                    lang,
                                    "Không thể sao chép câu thoại",
                                    "Failed to copy dialogue",
                                )
                            ),
                        });
                    }
                }
            }

            AppCommand::Quit => {
                self.active_ask_ai = None;
                self.stop_live_session_silent();
                self.abort_in_flight_task().await;
                self.abort_test_task().await;
                let _ = self.ui_tx.send(UiEvent::Quit);
                return false;
            }
        }

        true
    }

    async fn ensure_providers_initialized(&mut self) {
        if self.providers_initialized {
            return;
        }
        let rebuild_translator = !is_free_web_provider(&self.config.translate.provider);
        let fallback_notice = self.reload_providers(rebuild_translator).await;
        self.providers_initialized = true;
        if let Some(message) = fallback_notice {
            let _ = self.ui_tx.send(UiEvent::ShowToast { message });
        }
    }

    async fn finalize_keyring_mutation(&mut self, status_text: String) {
        if !translate_config_needs_keyring(&self.config.translate)
            && let Ok(secrets) = load_provider_secrets(&self.services.secrets).await
        {
            self.secrets_snapshot = secrets;
            self.secrets_loaded = true;
        }
        let affects_translator = !is_free_web_provider(&self.config.translate.provider);
        if affects_translator {
            self.services.translation_cache.lock().await.clear();
        }
        let fallback_notice = self.reload_providers(affects_translator).await;
        let (has_gemini, has_openai, has_deepl) = secret_presence_flags(&self.secrets_snapshot);
        let _ = self.ui_tx.send(UiEvent::KeyringStatusUpdated {
            has_gemini,
            has_openai,
            has_deepl,
            ai_provider_configured: self.vision_ai.is_some(),
            status_text,
        });
        if let Some(message) = fallback_notice {
            let _ = self.ui_tx.send(UiEvent::ShowToast { message });
        }
    }

    async fn reload_providers(&mut self, rebuild_translator: bool) -> Option<String> {
        let lang = self.config.ui_language;
        let mut warning_notice = None;
        if translate_config_needs_keyring(&self.config.translate) {
            match load_provider_secrets(&self.services.secrets).await {
                Ok(secrets) => {
                    self.secrets_snapshot = secrets;
                    self.secrets_loaded = true;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to load secrets from OS keyring");
                    warning_notice = Some(match lang {
                        UiLanguage::Vietnamese => format!(
                            "Không thể đọc API key từ OS Keyring ({err}); tạm thời dùng cấu hình hiện có."
                        ),
                        UiLanguage::English => format!(
                            "Unable to read API key from OS Keyring ({err}); temporarily using existing configuration."
                        ),
                    });
                }
            }
        }

        self.vision_ai = match self
            .services
            .provider_builder
            .build_vision_ai(&self.config.translate, &self.secrets_snapshot)
        {
            Ok(provider) => provider,
            Err(err) => {
                tracing::debug!(error = %err, "Ask AI provider not ready after reload");
                None
            }
        };

        if rebuild_translator {
            match self.services.provider_builder.build_translator(
                &self.config.translate,
                &self.secrets_snapshot,
                Arc::clone(&self.services.translation_cache),
            ) {
                Ok(translator) => {
                    self.shared_translator.replace(translator);
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        provider = %self.config.translate.provider,
                        "selected translator unavailable; falling back to Free Web"
                    );
                    let mut fallback_cfg = self.config.translate.clone();
                    fallback_cfg.provider = "free_web".to_owned();
                    let fallback = self
                        .services
                        .provider_builder
                        .build_translator(
                            &fallback_cfg,
                            &self.secrets_snapshot,
                            Arc::clone(&self.services.translation_cache),
                        )
                        .unwrap_or_else(|_| {
                            Arc::new(CachedFallbackTranslator::with_default_free_providers(
                                Arc::clone(&self.services.translation_cache),
                            ))
                        });
                    self.shared_translator.replace(fallback);
                    warning_notice = Some(match lang {
                        UiLanguage::Vietnamese => format!(
                            "Nhà cung cấp dịch `{}` chưa sẵn sàng ({err}); tạm thời chuyển về Free Web.",
                            self.config.translate.provider
                        ),
                        UiLanguage::English => format!(
                            "Translation provider `{}` is not ready ({err}); temporarily falling back to Free Web.",
                            self.config.translate.provider
                        ),
                    });
                }
            }
        }

        self.providers_initialized = true;
        warning_notice
    }

    async fn trigger_square_to_search(&mut self) {
        self.active_ask_ai = None;
        self.abort_in_flight_task().await;
        self.pending_action = None;
        self.pending_live_start = false;
        self.live_selecting_region = false;
        self.last_selection = None;
        self.last_action_kind = None;
        self.active_snip_pack = self.config.ocr.snip_pack;

        match self.services.capturer.capture_active_monitor() {
            Ok((monitor, frame)) => {
                tracing::info!(
                    monitor_id = monitor.id,
                    width = frame.width,
                    height = frame.height,
                    scale = frame.scale_factor,
                    "captured active monitor for Square to Search"
                );
                self.active_capture = Some(ActiveCapture {
                    monitor: monitor.clone(),
                    frame: frame.clone(),
                });
                let _ = self.ui_tx.send(UiEvent::ShowSnipOverlay { monitor, frame });
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to capture active monitor");
                let lang = self.config.ui_language;
                let _ = self.ui_tx.send(UiEvent::ShowToast {
                    message: format!(
                        "{}: {err}",
                        bi(lang, "Không thể chụp màn hình", "Failed to capture screen")
                    ),
                });
            }
        }
    }

    fn reconcile_autostart_before_save(
        &self,
        updated: &mut AppConfig,
        previous_autostart: bool,
    ) -> Option<String> {
        if previous_autostart == updated.autostart {
            return None;
        }
        if let Some(syncer) = &self.services.autostart_syncer
            && let Err(err) = syncer(updated.autostart)
        {
            let lang = updated.ui_language;
            tracing::warn!(
                requested = updated.autostart,
                previous = previous_autostart,
                error = %err,
                "failed to sync OS login autostart; rolling back autostart flag"
            );
            updated.autostart = previous_autostart;
            return Some(format!(
                "{}: {err}",
                bi(
                    lang,
                    "Không thể cập nhật tự khởi động cùng hệ thống",
                    "Failed to update login autostart",
                )
            ));
        }
        None
    }

    async fn persist_updated_config(
        &mut self,
        mut updated: AppConfig,
        reload_hotkeys_and_live: bool,
    ) -> bool {
        let previous_autostart = self.config.autostart;
        let autostart_warning =
            self.reconcile_autostart_before_save(&mut updated, previous_autostart);

        if let Err(err) = self.services.config_store.save(&updated) {
            if autostart_warning.is_none()
                && previous_autostart != updated.autostart
                && let Some(syncer) = &self.services.autostart_syncer
            {
                let _ = syncer(previous_autostart);
            }
            let lang = self.config.ui_language;
            tracing::warn!(error = %err, "failed to save settings");
            let _ = self.ui_tx.send(UiEvent::ShowToast {
                message: format!(
                    "{}: {err}",
                    bi(lang, "Lỗi lưu cài đặt", "Failed to save settings")
                ),
            });
            return false;
        }

        let lang_changed = self.config.ui_language != updated.ui_language;
        let translate_changed = self.config.translate != updated.translate;
        let hotkeys_changed = reload_hotkeys_and_live && self.config.hotkeys != updated.hotkeys;
        let device_changed = self.config.ocr.device != updated.ocr.device;
        let render_prefs_changed = reload_hotkeys_and_live
            && (self.config.live.backdrop_mode != updated.live.backdrop_mode
                || self.config.live.auto_match_font != updated.live.auto_match_font);
        let live_restart_needed = reload_hotkeys_and_live
            && self.live_session.is_some()
            && (translate_changed
                || device_changed
                || lang_changed
                || self.config.live.ocr_mode != updated.live.ocr_mode
                || self.config.live.max_ocr_dim != updated.live.max_ocr_dim
                || self.config.live.source_lang != updated.live.source_lang
                || self.config.live.target_lang != updated.live.target_lang
                || self.config.live.reading_direction != updated.live.reading_direction
                || self.config.live.debounce_ms != updated.live.debounce_ms
                || (self.config.live.overlay_font_size - updated.live.overlay_font_size).abs()
                    > f32::EPSILON
                || self.config.live.display_mode != updated.live.display_mode
                || self.config.ocr.live_pack != updated.ocr.live_pack
                || self.config.ocr.tier != updated.ocr.tier);

        self.config = updated.clone();
        self.active_snip_pack = self.config.ocr.snip_pack;
        if translate_changed {
            self.services.translation_cache.lock().await.clear();
        }
        if device_changed {
            self.services
                .ocr
                .reconfigure_device(updated.ocr.device)
                .await;
        }
        let fallback_notice = self.reload_providers(true).await;

        tracing::info!(
            device = ?updated.ocr.device,
            hotkeys_changed,
            device_changed,
            "saved settings to config.toml"
        );
        let lang = self.config.ui_language;
        let status_text = autostart_warning.clone().unwrap_or_else(|| {
            bi(
                lang,
                "Đã lưu cài đặt vào config.toml.",
                "Saved settings to config.toml.",
            )
            .to_owned()
        });
        let _ = self.ui_tx.send(UiEvent::SettingsSaved {
            config: Box::new(updated.clone()),
            status_text,
        });
        let statuses = self
            .services
            .model_store
            .list_statuses(&self.services.model_manifest);
        let _ = self.ui_tx.send(UiEvent::ModelPacksUpdated(statuses));
        if lang_changed {
            let _ = self.ui_tx.send(UiEvent::UpdateTrayLanguage(lang));
        }
        if hotkeys_changed {
            let _ = self.ui_tx.send(UiEvent::ReloadHotkeys(updated.hotkeys));
        }
        if live_restart_needed {
            self.restart_active_live_session();
        } else if render_prefs_changed && let Some(session) = &self.live_session {
            session.handle.update_render_prefs(
                self.config.live.backdrop_mode,
                self.config.live.auto_match_font,
            );
        }
        let notices: Vec<String> = [autostart_warning, fallback_notice]
            .into_iter()
            .flatten()
            .collect();
        if !notices.is_empty() {
            let _ = self.ui_tx.send(UiEvent::ShowToast {
                message: notices.join(" | "),
            });
        }
        true
    }

    fn apply_live_render_pref_change(
        &mut self,
        backdrop_mode: LiveBackdropMode,
        auto_match_font: bool,
    ) {
        self.config.live.backdrop_mode = backdrop_mode;
        self.config.live.auto_match_font = auto_match_font;
        if let Err(err) = self.services.config_store.save(&self.config) {
            let lang = self.config.ui_language;
            let _ = self.ui_tx.send(UiEvent::ShowToast {
                message: format!(
                    "{}: {err}",
                    bi(lang, "Lỗi lưu cài đặt", "Failed to save settings")
                ),
            });
        }
        if let Some(session) = &self.live_session {
            session
                .handle
                .update_render_prefs(backdrop_mode, auto_match_font);
        }
        let _ = self.ui_tx.send(UiEvent::LiveQuickPrefsUpdated {
            config: Box::new(self.config.clone()),
        });
    }

    fn live_ocr_ready(&self, pack: OcrLanguagePack, tier: OcrModelTier) -> bool {
        (self.config.live.ocr_mode == LiveOcrMode::VisionAi && self.vision_ai.is_some())
            || self.services.model_store.is_installed(pack, tier)
    }

    fn restart_active_live_session(&mut self) {
        let Some(mut old) = self.live_session.take() else {
            return;
        };
        old.handle.stop();
        let target = old.target.clone();
        let monitor = old.overlay_monitor.clone();
        let rect = old.overlay_physical_rect;
        let fullscreen_override = old.target_fullscreen_override;
        self.start_live_session_for_target(target, monitor, rect, fullscreen_override);
    }

    async fn begin_live_region_picker(&mut self) {
        let pack = self.config.ocr.live_pack;
        let tier = self.config.ocr.tier;
        self.ensure_providers_initialized().await;
        if !self.live_ocr_ready(pack, tier) {
            self.pending_live_start = true;
            self.pending_action = None;
            let _ = self
                .ui_tx
                .send(UiEvent::ShowFirstRunOcrModal { pack, tier });
            return;
        }

        self.pending_live_start = false;
        self.active_ask_ai = None;
        self.abort_in_flight_task().await;
        self.last_selection = None;
        self.last_action_kind = None;

        match self.services.capturer.capture_active_monitor() {
            Ok((monitor, frame)) => {
                self.active_capture = Some(ActiveCapture {
                    monitor: monitor.clone(),
                    frame: frame.clone(),
                });
                self.live_selecting_region = true;
                let _ = self
                    .ui_tx
                    .send(UiEvent::ShowLiveRegionPicker { monitor, frame });
            }
            Err(err) => {
                let lang = self.config.ui_language;
                tracing::warn!(error = %err, "failed to capture active monitor for Live Translate");
                let _ = self.ui_tx.send(UiEvent::ShowToast {
                    message: format!(
                        "{}: {err}",
                        bi(
                            lang,
                            "Không thể chụp màn hình cho Live Translate",
                            "Failed to capture screen for Live Translate",
                        )
                    ),
                });
            }
        }
    }

    fn start_live_session_for_target(
        &mut self,
        target: LiveTarget,
        overlay_monitor: MonitorGeometry,
        overlay_physical_rect: PhysicalRect,
        target_fullscreen_override: Option<bool>,
    ) {
        let target_is_fullscreen = target_fullscreen_override.unwrap_or_else(|| {
            is_rect_fullscreen_or_maximized(overlay_physical_rect, &overlay_monitor)
        });
        let effective = resolve_effective_live_mode_for_target(
            self.config.live.display_mode,
            self.services.display_server,
            target_is_fullscreen,
        );
        let can_inplace = resolve_effective_live_mode_for_target(
            LiveDisplayMode::InPlace,
            self.services.display_server,
            target_is_fullscreen,
        )
        .mode
            == LiveDisplayMode::InPlace;

        let loop_config = LiveLoopConfig::from_app_config(&self.config);
        let handle = spawn_live_session(
            target.clone(),
            loop_config,
            Arc::clone(&self.services.capturer),
            Arc::clone(&self.services.ocr),
            Arc::clone(&self.shared_translator) as Arc<dyn Translator>,
            self.vision_ai.clone(),
            self.ui_tx.clone(),
        );

        self.live_session = Some(ActiveLiveSession {
            handle,
            target,
            overlay_monitor: overlay_monitor.clone(),
            overlay_physical_rect,
            target_fullscreen_override,
            display_mode: effective.mode,
            can_inplace,
            target_is_fullscreen,
            overlay_visible: true,
        });

        let _ = self.ui_tx.send(UiEvent::LiveSessionStarted {
            display_mode: effective.mode,
            can_inplace,
            overlay_monitor,
            overlay_physical_rect,
            notice: effective.notice,
        });
    }

    fn stop_live_session(&mut self) {
        if let Some(mut session) = self.live_session.take() {
            session.handle.stop();
            let _ = self.ui_tx.send(UiEvent::LiveSessionStopped);
        }
    }

    fn stop_live_session_silent(&mut self) {
        if let Some(mut session) = self.live_session.take() {
            session.handle.stop();
        }
    }

    async fn abort_in_flight_task(&mut self) {
        let _ = self.cancel_tx.send(true);
        if let Some(handle) = self.in_flight_task.take() {
            handle.abort();
            let _ = handle.await;
        }
    }

    async fn abort_test_task(&mut self) {
        if let Some(handle) = self.test_task.take() {
            handle.abort();
            let _ = handle.await;
        }
    }

    async fn reset_cancellation(&mut self) -> watch::Receiver<bool> {
        self.abort_in_flight_task().await;
        let (tx, rx) = watch::channel(false);
        self.cancel_tx = tx;
        rx
    }

    fn crop_active_selection(&self, rect: LogicalRect) -> Result<CaptureFrame, String> {
        let Some(active) = &self.active_capture else {
            return Err(bi(
                self.config.ui_language,
                "Chưa có khung hình chụp màn hình đang hoạt động.",
                "No active screen capture frame available.",
            )
            .to_owned());
        };
        let physical = logical_to_physical_crop(rect, &active.monitor);
        crop_frame(&active.frame, physical).map_err(|err| err.to_string())
    }

    async fn start_snip_ocr_action(
        &mut self,
        kind: SnipActionKind,
        rect: LogicalRect,
        pack: OcrLanguagePack,
    ) {
        self.active_ask_ai = None;
        self.abort_in_flight_task().await;
        self.last_selection = Some(rect);
        self.last_action_kind = Some(kind);
        self.active_snip_pack = pack;

        if self.active_capture.is_none() {
            let _ = self.ui_tx.send(UiEvent::ShowCardError {
                message: bi(
                    self.config.ui_language,
                    "Chưa có khung hình chụp màn hình đang hoạt động.",
                    "No active screen capture frame available.",
                )
                .to_owned(),
            });
            return;
        }

        let tier = self.config.ocr.tier;
        if !self.services.model_store.is_installed(pack, tier) {
            self.pending_action = Some(PendingSnipAction { kind, rect, pack });
            self.pending_live_start = false;
            let _ = self
                .ui_tx
                .send(UiEvent::ShowFirstRunOcrModal { pack, tier });
            return;
        }

        self.pending_action = None;
        let cropped = match self.crop_active_selection(rect) {
            Ok(frame) => frame,
            Err(message) => {
                let _ = self.ui_tx.send(UiEvent::ShowCardError { message });
                return;
            }
        };

        let _ = self.ui_tx.send(UiEvent::ShowCardLoading);

        let mut cancel_rx = self.reset_cancellation().await;
        let ocr = Arc::clone(&self.services.ocr);
        let translator = self.shared_translator.current();
        let clipboard = Arc::clone(&self.services.clipboard);
        let source_lang = self.config.translate.source_lang.clone();
        let target_lang = self.config.translate.target_lang.clone();
        let lang = self.config.ui_language;
        let ui_tx = self.ui_tx.clone();

        let handle = tokio::spawn(async move {
            let ocr_res = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return,
                res = ocr.recognize(&cropped, pack, tier) => res,
            };
            if *cancel_rx.borrow() {
                return;
            }

            let lines = match ocr_res {
                Ok(lines) => {
                    tracing::info!(?kind, ?pack, line_count = lines.len(), "snip OCR completed");
                    lines
                }
                Err(err) => {
                    tracing::warn!(?kind, ?pack, error = %err, "snip OCR failed");
                    let _ = ui_tx.send(UiEvent::ShowCardError {
                        message: err.to_string(),
                    });
                    return;
                }
            };

            let ocr_text = join_ocr_lines(&lines);

            match kind {
                SnipActionKind::OcrCopy => {
                    if !ocr_text.is_empty()
                        && let Err(err) = clipboard.set_text(&ocr_text)
                    {
                        tracing::warn!(error = %err, "failed to copy OCR text to clipboard");
                    }
                    if *cancel_rx.borrow() {
                        return;
                    }
                    let status_text = format!(
                        "PP-OCRv5 ({}) · {}",
                        pack_to_id(pack),
                        bi(lang, "Đã trích xuất chữ", "Text extracted")
                    );
                    let _ = ui_tx.send(UiEvent::ShowInlineResult {
                        ocr_text,
                        translated_text: None,
                        pack,
                        status_text,
                    });
                }
                SnipActionKind::QuickTranslate => {
                    if ocr_text.is_empty() {
                        let _ = ui_tx.send(UiEvent::ShowInlineResult {
                            ocr_text: String::new(),
                            translated_text: Some(String::new()),
                            pack,
                            status_text: format!(
                                "PP-OCRv5 ({}) · {}",
                                pack_to_id(pack),
                                bi(lang, "Không phát hiện chữ", "No text detected")
                            ),
                        });
                        return;
                    }

                    let req =
                        TranslateRequest::new(source_lang, target_lang, vec![ocr_text.clone()]);
                    let trans_res = tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => return,
                        res = translator.translate(&req) => res,
                    };
                    if *cancel_rx.borrow() {
                        return;
                    }

                    match trans_res {
                        Ok(resp) => {
                            let translated =
                                resp.translations.into_iter().next().unwrap_or_default();
                            let status_text =
                                format!("{} · PP-OCRv5 ({})", resp.provider_name, pack_to_id(pack));
                            let _ = ui_tx.send(UiEvent::ShowInlineResult {
                                ocr_text,
                                translated_text: Some(translated),
                                pack,
                                status_text,
                            });
                        }
                        Err(err) => {
                            let _ = ui_tx.send(UiEvent::ShowCardError {
                                message: err.to_string(),
                            });
                        }
                    }
                }
            }
        });

        self.in_flight_task = Some(handle);
    }
}

const fn bi(lang: UiLanguage, vi: &'static str, en: &'static str) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => vi,
        UiLanguage::English => en,
    }
}

fn missing_model_pack_message(
    lang: UiLanguage,
    pack: OcrLanguagePack,
    tier: OcrModelTier,
) -> String {
    match lang {
        UiLanguage::Vietnamese => {
            format!("Không tìm thấy gói model {pack:?} ({tier:?}) trong manifest.")
        }
        UiLanguage::English => {
            format!("Model pack {pack:?} ({tier:?}) was not found in the manifest.")
        }
    }
}

fn join_ocr_lines(lines: &[OcrLine]) -> String {
    let mut out = String::new();
    for line in lines {
        let trimmed = line.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    out
}

fn secret_presence_flags(secrets: &ProviderSecrets) -> (bool, bool, bool) {
    let has = |opt: &Option<String>| opt.as_deref().is_some_and(|s| !s.trim().is_empty());
    (
        has(&secrets.gemini_api_key),
        has(&secrets.openai_api_key),
        has(&secrets.deepl_api_key),
    )
}

fn is_free_web_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "" | "free_web" | "free-web" | "google_web" | "google-web"
    )
}

fn provider_needs_keyring(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "gemini" | "openai" | "openai-compatible" | "openai_compatible" | "deepl"
    )
}

fn translate_config_needs_keyring(cfg: &TranslateConfig) -> bool {
    provider_needs_keyring(&cfg.provider)
        || cfg
            .ai_provider
            .as_deref()
            .is_some_and(provider_needs_keyring)
}

fn find_enclosing_monitor(
    monitors: &[MonitorGeometry],
    window: &WindowGeometry,
) -> Option<MonitorGeometry> {
    let center_x = i64::from(window.x) + i64::from(window.width / 2);
    let center_y = i64::from(window.y) + i64::from(window.height / 2);
    monitors
        .iter()
        .find(|mon| {
            let x0 = i64::from(mon.x);
            let y0 = i64::from(mon.y);
            let x1 = x0 + i64::from(mon.width);
            let y1 = y0 + i64::from(mon.height);
            center_x >= x0 && center_x < x1 && center_y >= y0 && center_y < y1
        })
        .cloned()
        .or_else(|| monitors.first().cloned())
}

#[cfg(test)]
mod tests {
    use sts_platform::secrets::MemorySecretStore;

    use super::*;

    #[tokio::test]
    async fn load_provider_secrets_reads_all_slots_via_spawn_blocking() -> Result<(), PlatformError>
    {
        let store = Arc::new(MemorySecretStore::new());
        store.set_secret(SecretSlot::GeminiApiKey, "gem-secret-1")?;
        store.set_secret(SecretSlot::OpenAiApiKey, "oa-secret-2")?;
        store.set_secret(SecretSlot::DeepLApiKey, "dl-secret-3")?;

        let dyn_store: Arc<dyn SecretStore> = store;
        let loaded = load_provider_secrets(&dyn_store).await?;
        assert_eq!(loaded.gemini_api_key.as_deref(), Some("gem-secret-1"));
        assert_eq!(loaded.openai_api_key.as_deref(), Some("oa-secret-2"));
        assert_eq!(loaded.deepl_api_key.as_deref(), Some("dl-secret-3"));
        Ok(())
    }

    #[test]
    fn encode_frame_as_png_produces_valid_png_and_rejects_invalid_buffers() {
        let frame = CaptureFrame {
            width: 4,
            height: 3,
            scale_factor: 1.0,
            rgba: vec![200; 4 * 3 * 4],
        };
        let encoded = encode_frame_as_png(&frame, UiLanguage::Vietnamese);
        assert!(encoded.is_ok(), "expected valid PNG encoding: {encoded:?}");
        let png = encoded.unwrap_or_default();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let bad_frame = CaptureFrame {
            width: 4,
            height: 3,
            scale_factor: 1.0,
            rgba: vec![0; 4],
        };
        let err_vi = encode_frame_as_png(&bad_frame, UiLanguage::Vietnamese);
        assert!(err_vi.is_err());
        let err_en = encode_frame_as_png(&bad_frame, UiLanguage::English);
        assert!(matches!(err_en, Err(ref msg) if msg.is_ascii() && msg.contains("invalid")));

        let zero_frame = CaptureFrame {
            width: 0,
            height: 3,
            scale_factor: 1.0,
            rgba: Vec::new(),
        };
        assert!(encode_frame_as_png(&zero_frame, UiLanguage::English).is_err());
    }

    #[test]
    fn app_command_debug_redacts_save_api_key_secret() {
        let cmd = AppCommand::SaveApiKey {
            slot: SecretSlot::OpenAiApiKey,
            value: "sk-super-secret-value".to_owned(),
        };
        let dbg = format!("{cmd:?}");
        assert!(!dbg.contains("sk-super-secret-value"));
        assert!(dbg.contains("[REDACTED]"));
    }

    struct TestCaptureSpy {
        monitor: MonitorGeometry,
        frame: CaptureFrame,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl TestCaptureSpy {
        fn new(width: u32, height: u32) -> Self {
            Self {
                monitor: MonitorGeometry {
                    id: 1,
                    name: "SpyMon".to_owned(),
                    x: 0,
                    y: 0,
                    width,
                    height,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                frame: CaptureFrame {
                    width,
                    height,
                    scale_factor: 1.0,
                    rgba: vec![240; (width as usize) * (height as usize) * 4],
                },
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ScreenCapturer for TestCaptureSpy {
        fn list_monitors(&self) -> Result<Vec<MonitorGeometry>, PlatformError> {
            Ok(vec![self.monitor.clone()])
        }

        fn capture_monitor(&self, monitor_id: u32) -> Result<CaptureFrame, PlatformError> {
            if monitor_id != self.monitor.id {
                return Err(PlatformError::MonitorNotFound(monitor_id));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.frame.clone())
        }

        fn capture_active_monitor(&self) -> Result<(MonitorGeometry, CaptureFrame), PlatformError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok((self.monitor.clone(), self.frame.clone()))
        }
    }

    struct TestNoopClipboard;

    impl ClipboardService for TestNoopClipboard {
        fn set_text(&self, _text: &str) -> Result<(), PlatformError> {
            Ok(())
        }

        fn set_image_rgba(&self, _w: usize, _h: usize, _rgba: &[u8]) -> Result<(), PlatformError> {
            Ok(())
        }
    }

    struct TestNoopBrowser;

    impl BrowserOpener for TestNoopBrowser {
        fn open_url(&self, _url: &str) -> Result<(), SearchError> {
            Ok(())
        }
    }

    struct TestVisualSearcher;

    impl VisualSearcher for TestVisualSearcher {
        fn search<'a>(
            &'a self,
            _frame: &'a CaptureFrame,
            config: &'a VisualSearchConfig,
        ) -> BoxFuture<'a, Result<VisualSearchOutcome, SearchError>> {
            Box::pin(async move {
                Ok(VisualSearchOutcome::OpenedResultUrl {
                    engine: config.engine,
                    url: "https://example.invalid/visual".to_owned(),
                })
            })
        }
    }

    struct TestNoopDownloader;

    impl PackDownloader for TestNoopDownloader {
        fn download_pack<'a>(
            &'a self,
            _store: &'a ModelStore,
            _spec: &'a ModelPackSpec,
            _on_progress: ProgressCallback,
        ) -> BoxFuture<'a, Result<PathBuf, OcrError>> {
            Box::pin(async { Err(OcrError::InferenceFailed("unused".to_owned())) })
        }
    }

    struct TestStubOcr {
        lines: Vec<OcrLine>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl TestStubOcr {
        fn with_lines(lines: Vec<OcrLine>) -> Self {
            Self {
                lines,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl OcrEngine for TestStubOcr {
        fn recognize<'a>(
            &'a self,
            _frame: &'a CaptureFrame,
            _pack: OcrLanguagePack,
            _tier: OcrModelTier,
        ) -> sts_ocr::engine::BoxFuture<'a, Result<Vec<OcrLine>, OcrError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.lines.clone())
            })
        }
    }

    struct TestCountingTranslator {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl TestCountingTranslator {
        fn new() -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Translator for TestCountingTranslator {
        fn provider_name(&self) -> &'static str {
            "test-translator"
        }

        fn translate<'a>(
            &'a self,
            request: &'a TranslateRequest,
        ) -> sts_translate::BoxFuture<'a, Result<TranslateResponse, TranslateError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(TranslateResponse {
                    translations: request.texts.iter().map(|t| format!("VI:{t}")).collect(),
                    provider_name: "test-translator".to_owned(),
                })
            })
        }
    }

    fn build_test_services(
        dir: &std::path::Path,
        capturer: Arc<dyn ScreenCapturer>,
        ocr: Arc<dyn OcrEngine>,
        translator: Arc<dyn Translator>,
        autostart_syncer: Option<AutostartSyncer>,
    ) -> AppServices {
        AppServices {
            config_store: ConfigStore::new(dir.join("config.toml")),
            model_store: ModelStore::new(dir.join("models")),
            model_manifest: ModelManifest::builtin(),
            downloader: Arc::new(TestNoopDownloader),
            capturer,
            clipboard: Arc::new(TestNoopClipboard),
            ocr,
            translator,
            visual_search: Arc::new(TestVisualSearcher),
            browser: Arc::new(TestNoopBrowser),
            display_server: DisplayServer::Windows,
            secrets: Arc::new(MemorySecretStore::new()),
            translation_cache: Arc::new(AsyncMutex::new(TranslationCache::new(32))),
            provider_builder: Arc::new(DefaultProviderBuilder),
            autostart_syncer,
        }
    }

    #[tokio::test]
    async fn completing_or_skipping_onboarding_persists_flag_and_never_reopens_on_next_boot()
    -> Result<(), Box<dyn std::error::Error>> {
        use sts_core::types::{LiveBackdropMode, UiLanguage};

        let dir = tempfile::TempDir::new()?;
        let autostart_calls = Arc::new(StdMutex::new(Vec::<bool>::new()));
        let autostart_spy_ref = Arc::clone(&autostart_calls);
        let autostart_syncer: AutostartSyncer = Arc::new(move |enabled| {
            if let Ok(mut guard) = autostart_spy_ref.lock() {
                guard.push(enabled);
            }
            Ok(())
        });

        let capturer = Arc::new(TestCaptureSpy::new(200, 120));
        let ocr = Arc::new(TestStubOcr::with_lines(Vec::new()));
        let translator = Arc::new(TestCountingTranslator::new());

        let services1 = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            Some(Arc::clone(&autostart_syncer)),
        );
        assert!(
            !services1
                .config_store
                .load_or_default()?
                .config()
                .onboarding_completed
        );

        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services1)?;

        let mut updated_config = AppConfig {
            ui_language: UiLanguage::English,
            autostart: true,
            start_minimized_to_tray: true,
            ..AppConfig::default()
        };
        updated_config.live.backdrop_mode = LiveBackdropMode::Blur;

        cmd_tx.send(AppCommand::CompleteOnboarding {
            launch_snip: false,
            updated_config,
        })?;

        let mut saw_show_main = false;
        let mut saw_tray_lang = false;
        for _ in 0..8 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx.recv())
                .await?
                .ok_or("channel closed")?;
            match ev {
                UiEvent::ShowMainWindow { tab, onboarding } => {
                    assert_eq!(tab, Some(0));
                    assert!(!onboarding);
                    saw_show_main = true;
                    break;
                }
                UiEvent::UpdateTrayLanguage(lang) => {
                    assert_eq!(lang, UiLanguage::English);
                    saw_tray_lang = true;
                }
                _ => {}
            }
        }
        assert!(saw_show_main, "expected ShowMainWindow(onboarding: false)");
        assert!(saw_tray_lang, "expected UpdateTrayLanguage(English)");
        assert_eq!(
            autostart_calls
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            vec![true]
        );

        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;

        // Verify persisted config.toml on disk.
        let persisted = ConfigStore::new(dir.path().join("config.toml"))
            .load_or_default()?
            .into_config();
        assert!(persisted.onboarding_completed);
        assert_eq!(persisted.ui_language, UiLanguage::English);
        assert!(persisted.autostart);
        assert!(persisted.start_minimized_to_tray);
        assert_eq!(persisted.live.backdrop_mode, LiveBackdropMode::Blur);

        // Next boot: must NOT reopen onboarding, and OCR missing still triggers FirstRunOcrModal while VisualSearch works.
        let services2 = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            Some(autostart_syncer),
        );
        let (cmd_tx2, mut ui_rx2, handle2) = AppController::spawn(services2)?;

        cmd_tx2.send(AppCommand::ShowMainWindow(Some(0)))?;
        let boot_main = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx2.recv())
            .await?
            .ok_or("channel closed")?;
        assert_eq!(
            boot_main,
            UiEvent::ShowMainWindow {
                tab: Some(0),
                onboarding: false,
            }
        );

        cmd_tx2.send(AppCommand::TriggerSquareToSearch)?;
        let snip_ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx2.recv())
            .await?
            .ok_or("channel closed")?;
        assert!(matches!(snip_ev, UiEvent::ShowSnipOverlay { .. }));

        let rect = LogicalRect {
            x: 10.0,
            y: 10.0,
            width: 80.0,
            height: 40.0,
        };
        cmd_tx2.send(AppCommand::RunOcrCopy(rect))?;
        let modal_ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx2.recv())
            .await?
            .ok_or("channel closed")?;
        assert!(matches!(modal_ev, UiEvent::ShowFirstRunOcrModal { .. }));

        cmd_tx2.send(AppCommand::RunVisualSearch(rect))?;
        let search_ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx2.recv())
            .await?
            .ok_or("channel closed")?;
        assert!(matches!(search_ev, UiEvent::VisualSearchDone(_)));

        cmd_tx2.send(AppCommand::Quit)?;
        let _ = handle2.await;
        Ok(())
    }

    #[tokio::test]
    async fn home_launch_hides_main_window_before_capturing_screen()
    -> Result<(), Box<dyn std::error::Error>> {
        tokio::time::pause();

        let dir = tempfile::TempDir::new()?;
        let capturer = Arc::new(TestCaptureSpy::new(320, 240));
        let ocr = Arc::new(TestStubOcr::with_lines(Vec::new()));
        let translator = Arc::new(TestCountingTranslator::new());

        let services = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            ocr,
            translator,
            None,
        );
        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services)?;

        cmd_tx.send(AppCommand::LaunchSquareToSearch)?;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        let first = ui_rx
            .try_recv()
            .map_err(|err| format!("expected HideMainWindow before screen capture: {err}"))?;
        assert_eq!(first, UiEvent::HideMainWindow);
        assert_eq!(
            capturer.call_count(),
            0,
            "capturer must NOT run before the 160ms compositor hide delay completes"
        );

        tokio::time::advance(std::time::Duration::from_millis(165)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        assert_eq!(capturer.call_count(), 1);
        let second = ui_rx
            .try_recv()
            .map_err(|err| format!("expected ShowSnipOverlay after 160ms delay: {err}"))?;
        assert!(matches!(second, UiEvent::ShowSnipOverlay { .. }));

        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn live_cycle_backdrop_and_toggle_autofont_update_config_and_active_live_overlay()
    -> Result<(), Box<dyn std::error::Error>> {
        use sts_core::types::LiveBackdropMode;

        tokio::time::pause();

        let dir = tempfile::TempDir::new()?;
        let capturer = Arc::new(TestCaptureSpy::new(200, 120));
        let ocr = Arc::new(TestStubOcr::with_lines(vec![OcrLine {
            bbox: PhysicalRect {
                x: 20,
                y: 20,
                width: 80,
                height: 30,
            },
            text: "HELLO!".to_owned(),
            confidence: 0.99,
            is_vertical: false,
        }]));
        let translator = Arc::new(TestCountingTranslator::new());

        let services = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
        );
        let pack_dir = services
            .model_store
            .pack_dir(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::create_dir_all(&pack_dir)?;
        let paths = services
            .model_store
            .pack_paths(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::write(&paths.det, b"det")?;
        std::fs::write(&paths.rec, b"rec")?;
        std::fs::write(&paths.dict, b"dict")?;

        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services)?;

        cmd_tx.send(AppCommand::ToggleLiveTranslate)?;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let _ = ui_rx.try_recv()?;

        cmd_tx.send(AppCommand::ConfirmLiveRegion(LogicalRect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 120.0,
        }))?;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // Advance past debounce for initial settled LiveBlocksUpdated.
        let mut initial_blocks = None;
        for _ in 0..24 {
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                if let UiEvent::LiveBlocksUpdated { blocks, .. } = ev {
                    initial_blocks = Some(blocks);
                }
            }
            if initial_blocks.is_some() {
                break;
            }
        }
        let initial = initial_blocks.ok_or("expected initial LiveBlocksUpdated")?;
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].backdrop_mode, LiveBackdropMode::Erase);
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.call_count(), 1);

        // Cycle Erase -> Blur
        cmd_tx.send(AppCommand::CycleLiveBackdropMode)?;
        let mut saw_pref_blur = false;
        let mut blur_blocks = None;
        for _ in 0..10 {
            tokio::time::advance(std::time::Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                match ev {
                    UiEvent::LiveQuickPrefsUpdated { config } => {
                        assert_eq!(config.live.backdrop_mode, LiveBackdropMode::Blur);
                        saw_pref_blur = true;
                    }
                    UiEvent::LiveBlocksUpdated { blocks, .. } => {
                        blur_blocks = Some(blocks);
                    }
                    _ => {}
                }
            }
            if saw_pref_blur && blur_blocks.is_some() {
                break;
            }
        }
        assert!(saw_pref_blur, "expected LiveQuickPrefsUpdated(Blur)");
        let blur_blocks = blur_blocks.ok_or("expected active overlay rerender in Blur mode")?;
        assert_eq!(blur_blocks[0].backdrop_mode, LiveBackdropMode::Blur);
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.call_count(), 1);

        // Cycle Blur -> SolidFill -> Erase
        cmd_tx.send(AppCommand::CycleLiveBackdropMode)?;
        for _ in 0..6 {
            tokio::task::yield_now().await;
        }
        while let Ok(ev) = ui_rx.try_recv() {
            if let UiEvent::LiveQuickPrefsUpdated { config } = ev {
                assert_eq!(config.live.backdrop_mode, LiveBackdropMode::SolidFill);
            }
        }

        cmd_tx.send(AppCommand::CycleLiveBackdropMode)?;
        let mut saw_pref_erase = false;
        for _ in 0..10 {
            tokio::time::advance(std::time::Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                if let UiEvent::LiveQuickPrefsUpdated { config } = ev {
                    assert_eq!(config.live.backdrop_mode, LiveBackdropMode::Erase);
                    saw_pref_erase = true;
                }
            }
            if saw_pref_erase {
                break;
            }
        }
        assert!(saw_pref_erase, "expected LiveQuickPrefsUpdated(Erase)");
        let persisted = ConfigStore::new(dir.path().join("config.toml"))
            .load_or_default()?
            .into_config();
        assert_eq!(persisted.live.backdrop_mode, LiveBackdropMode::Erase);
        while ui_rx.try_recv().is_ok() {}

        // Toggle Auto Match Font -> false
        cmd_tx.send(AppCommand::ToggleLiveAutoMatchFont)?;
        let mut saw_autofont_off = false;
        let mut rerendered_plain = None;
        for _ in 0..10 {
            tokio::time::advance(std::time::Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                match ev {
                    UiEvent::LiveQuickPrefsUpdated { config } => {
                        assert!(!config.live.auto_match_font);
                        saw_autofont_off = true;
                    }
                    UiEvent::LiveBlocksUpdated { blocks, .. } => {
                        rerendered_plain = Some(blocks);
                    }
                    _ => {}
                }
            }
            if saw_autofont_off && rerendered_plain.is_some() {
                break;
            }
        }
        assert!(
            saw_autofont_off,
            "expected LiveQuickPrefsUpdated(auto_match_font=false)"
        );
        let rerendered_plain =
            rerendered_plain.ok_or("expected LiveBlocksUpdated after autofont toggle")?;
        assert_eq!(rerendered_plain[0].translated_text, "VI:HELLO!");
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.call_count(), 1);

        let persisted2 = ConfigStore::new(dir.path().join("config.toml"))
            .load_or_default()?
            .into_config();
        assert!(!persisted2.live.auto_match_font);

        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn autostart_sync_failure_rolls_back_config_and_surfaces_warning_after_settings_saved()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let failing_syncer: AutostartSyncer = Arc::new(|_enabled| {
            Err(sts_platform::PlatformError::AutostartFailed(
                "registry denied".to_owned(),
            ))
        });

        let capturer = Arc::new(TestCaptureSpy::new(200, 120));
        let ocr = Arc::new(TestStubOcr::with_lines(Vec::new()));
        let translator = Arc::new(TestCountingTranslator::new());
        let services =
            build_test_services(dir.path(), capturer, ocr, translator, Some(failing_syncer));

        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services)?;

        let onboarding_cfg = AppConfig {
            ui_language: UiLanguage::English,
            autostart: true,
            ..AppConfig::default()
        };
        cmd_tx.send(AppCommand::CompleteOnboarding {
            launch_snip: false,
            updated_config: onboarding_cfg,
        })?;

        let mut onboarding_events = Vec::new();
        for _ in 0..8 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx.recv())
                .await?
                .ok_or("channel closed")?;
            let done = matches!(ev, UiEvent::ShowToast { .. });
            onboarding_events.push(ev);
            if done {
                break;
            }
        }
        let saved_idx = onboarding_events
            .iter()
            .position(|e| matches!(e, UiEvent::SettingsSaved { .. }))
            .ok_or("expected SettingsSaved during CompleteOnboarding")?;
        let toast_idx = onboarding_events
            .iter()
            .position(|e| matches!(e, UiEvent::ShowToast { .. }))
            .ok_or("expected ShowToast after SettingsSaved during CompleteOnboarding")?;
        assert!(
            toast_idx > saved_idx,
            "autostart warning toast must arrive after SettingsSaved so status is not overwritten"
        );
        if let UiEvent::SettingsSaved { config, .. } = &onboarding_events[saved_idx] {
            assert!(!config.autostart, "failed autostart sync must roll back");
        }
        if let UiEvent::ShowToast { message } = &onboarding_events[toast_idx] {
            assert!(
                message.contains("registry denied"),
                "expected autostart error detail in toast, got {message}"
            );
        }

        let persisted_after_onboarding = ConfigStore::new(dir.path().join("config.toml"))
            .load_or_default()?
            .into_config();
        assert!(persisted_after_onboarding.onboarding_completed);
        assert!(!persisted_after_onboarding.autostart);

        while ui_rx.try_recv().is_ok() {}

        let updated = AppConfig {
            onboarding_completed: true,
            ui_language: UiLanguage::English,
            autostart: true,
            ..AppConfig::default()
        };
        cmd_tx.send(AppCommand::SaveSettings(updated))?;

        let mut save_events = Vec::new();
        for _ in 0..8 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ui_rx.recv())
                .await?
                .ok_or("channel closed")?;
            let done = matches!(ev, UiEvent::ShowToast { .. });
            save_events.push(ev);
            if done {
                break;
            }
        }
        let save_idx = save_events
            .iter()
            .position(|e| matches!(e, UiEvent::SettingsSaved { .. }))
            .ok_or("expected SettingsSaved during SaveSettings")?;
        let save_toast_idx = save_events
            .iter()
            .position(|e| matches!(e, UiEvent::ShowToast { .. }))
            .ok_or("expected ShowToast after SettingsSaved during SaveSettings")?;
        assert!(save_toast_idx > save_idx);
        if let UiEvent::SettingsSaved { config, .. } = &save_events[save_idx] {
            assert!(!config.autostart, "SaveSettings must roll back autostart");
        }

        let persisted_after_save = ConfigStore::new(dir.path().join("config.toml"))
            .load_or_default()?
            .into_config();
        assert!(!persisted_after_save.autostart);

        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn save_settings_restarts_active_live_session_on_live_config_change()
    -> Result<(), Box<dyn std::error::Error>> {
        use sts_core::types::LiveDisplayMode;

        struct TestStubProviderBuilder {
            translator: Arc<dyn Translator>,
        }

        impl ProviderBuilder for TestStubProviderBuilder {
            fn build_translator(
                &self,
                _config: &sts_core::config::TranslateConfig,
                _secrets: &sts_translate::ProviderSecrets,
                _cache: Arc<AsyncMutex<TranslationCache>>,
            ) -> Result<Arc<dyn Translator>, sts_translate::TranslateError> {
                Ok(Arc::clone(&self.translator))
            }

            fn build_vision_ai(
                &self,
                _config: &sts_core::config::TranslateConfig,
                _secrets: &sts_translate::ProviderSecrets,
            ) -> Result<
                Option<Arc<dyn sts_translate::VisionAiProvider>>,
                sts_translate::TranslateError,
            > {
                Ok(None)
            }
        }

        tokio::time::pause();

        let dir = tempfile::TempDir::new()?;
        let capturer = Arc::new(TestCaptureSpy::new(200, 120));
        let ocr = Arc::new(TestStubOcr::with_lines(vec![OcrLine {
            bbox: PhysicalRect {
                x: 20,
                y: 20,
                width: 80,
                height: 30,
            },
            text: "HELLO!".to_owned(),
            confidence: 0.99,
            is_vertical: false,
        }]));
        let translator = Arc::new(TestCountingTranslator::new());

        let mut services = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
        );
        services.provider_builder = Arc::new(TestStubProviderBuilder {
            translator: Arc::clone(&translator) as Arc<dyn Translator>,
        });
        let pack_dir = services
            .model_store
            .pack_dir(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::create_dir_all(&pack_dir)?;
        let paths = services
            .model_store
            .pack_paths(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::write(&paths.det, b"det")?;
        std::fs::write(&paths.rec, b"rec")?;
        std::fs::write(&paths.dict, b"dict")?;

        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services)?;

        cmd_tx.send(AppCommand::ToggleLiveTranslate)?;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let _ = ui_rx.try_recv()?;

        cmd_tx.send(AppCommand::ConfirmLiveRegion(LogicalRect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 120.0,
        }))?;
        let mut initial_blocks = false;
        for _ in 0..24 {
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                if matches!(ev, UiEvent::LiveBlocksUpdated { .. }) {
                    initial_blocks = true;
                }
            }
            if initial_blocks {
                break;
            }
        }
        assert!(initial_blocks);
        assert_eq!(translator.call_count(), 1);
        while ui_rx.try_recv().is_ok() {}

        let mut updated = AppConfig::default();
        updated.live.display_mode = LiveDisplayMode::FloatingPanel;
        updated.live.target_lang = "en".to_owned();
        cmd_tx.send(AppCommand::SaveSettings(updated))?;

        let mut restarted_mode = None;
        let mut saw_new_blocks = false;
        for _ in 0..24 {
            tokio::time::advance(std::time::Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                match ev {
                    UiEvent::LiveSessionStarted { display_mode, .. } => {
                        restarted_mode = Some(display_mode);
                    }
                    UiEvent::LiveBlocksUpdated { blocks, .. } if !blocks.is_empty() => {
                        saw_new_blocks = true;
                    }
                    _ => {}
                }
            }
            if restarted_mode.is_some() && saw_new_blocks {
                break;
            }
        }

        assert_eq!(restarted_mode, Some(LiveDisplayMode::FloatingPanel));
        assert!(
            saw_new_blocks,
            "restarted Live session should emit new blocks"
        );
        assert!(
            translator.call_count() >= 2,
            "restarted Live session should re-run pipeline with updated config"
        );

        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn english_ui_language_localizes_controller_error_and_warning_messages()
    -> Result<(), Box<dyn std::error::Error>> {
        use sts_core::types::UiLanguage;

        struct FailingSecretStore;
        impl SecretStore for FailingSecretStore {
            fn get_secret(&self, _slot: SecretSlot) -> Result<Option<String>, PlatformError> {
                Err(PlatformError::SecretStoreFailed(
                    "keyring locked".to_owned(),
                ))
            }

            fn set_secret(&self, _slot: SecretSlot, _value: &str) -> Result<(), PlatformError> {
                Ok(())
            }

            fn delete_secret(&self, _slot: SecretSlot) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let dir = tempfile::TempDir::new()?;
        let capturer = Arc::new(TestCaptureSpy::new(200, 120));
        let ocr = Arc::new(TestStubOcr::with_lines(Vec::new()));
        let translator = Arc::new(TestCountingTranslator::new());

        let mut services = build_test_services(
            dir.path(),
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
        );
        services.secrets = Arc::new(FailingSecretStore);
        let pack_dir = services
            .model_store
            .pack_dir(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::create_dir_all(&pack_dir)?;
        let paths = services
            .model_store
            .pack_paths(OcrLanguagePack::CjkEn, OcrModelTier::Mobile);
        std::fs::write(&paths.det, b"det")?;
        std::fs::write(&paths.rec, b"rec")?;
        std::fs::write(&paths.dict, b"dict")?;
        let mut initial_cfg = AppConfig {
            ui_language: UiLanguage::English,
            onboarding_completed: true,
            ..AppConfig::default()
        };
        initial_cfg.translate.provider = "gemini".to_owned();
        services.config_store.save(&initial_cfg)?;

        let (cmd_tx, mut ui_rx, handle) = AppController::spawn(services)?;

        // 1. ConfirmLiveRegion without active capture -> English toast.
        cmd_tx.send(AppCommand::ConfirmLiveRegion(LogicalRect {
            x: 10.0,
            y: 10.0,
            width: 100.0,
            height: 80.0,
        }))?;
        // 2. ToggleLiveTranslate + empty ConfirmLiveRegion -> English invalid-region toast.
        cmd_tx.send(AppCommand::ToggleLiveTranslate)?;
        cmd_tx.send(AppCommand::ConfirmLiveRegion(LogicalRect {
            x: 10.0,
            y: 10.0,
            width: 0.0,
            height: 0.0,
        }))?;
        // 3. SelectLiveWindow (stub ScreenCapturer fails capture_window) -> English toast.
        cmd_tx.send(AppCommand::SelectLiveWindow(42))?;
        // 4. RunQuickTranslate without active capture -> English ShowCardError.
        cmd_tx.send(AppCommand::RunQuickTranslate(LogicalRect {
            x: 0.0,
            y: 0.0,
            width: 40.0,
            height: 40.0,
        }))?;
        // 5. SaveSettings with keyring-backed provider on failing secret store -> English warnings.
        cmd_tx.send(AppCommand::SaveSettings(initial_cfg))?;

        for _ in 0..16 {
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        cmd_tx.send(AppCommand::Quit)?;
        let _ = handle.await;

        let mut messages = Vec::new();
        while let Ok(ev) = ui_rx.try_recv() {
            match ev {
                UiEvent::ShowToast { message } | UiEvent::ShowCardError { message } => {
                    messages.push(message);
                }
                _ => {}
            }
        }

        assert!(
            messages.len() >= 5,
            "expected at least 5 error/warning messages, got {messages:?}"
        );
        for msg in &messages {
            assert!(
                msg.is_ascii(),
                "expected English-only ASCII message when ui_language == English, got: {msg}"
            );
        }
        let missing_en = missing_model_pack_message(
            UiLanguage::English,
            OcrLanguagePack::CjkEn,
            OcrModelTier::Mobile,
        );
        assert!(missing_en.is_ascii() && missing_en.contains("not found"));
        Ok(())
    }
}
