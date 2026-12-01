//! Continuous Live Translate background capture, frame-diff/debounce, OCR, speech-bubble
//! clustering, incremental bubble caching, CPU backdrop inpaint/blur, adaptive typography,
//! and optional single-pass Vision AI OCR pipeline.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sts_core::backdrop::{
    BackdropPatch, extract_text_masks, render_blur_patch, render_erase_patch,
};
use sts_core::bubbles::{
    cluster_ocr_lines, compute_fitted_font_size, contrasting_text_color, sample_bubble_background,
};
use sts_core::config::{AppConfig, sanitize_max_ocr_dim};
use sts_core::geometry::{LogicalRect, MonitorGeometry, PhysicalRect};
use sts_core::i18n;
use sts_core::live::{
    DEFAULT_MOTION_THRESHOLD, DEFAULT_SAMPLE_INTERVAL_MS, DebounceDecision, FrameSignature,
    LiveDebounceTracker,
};
use sts_core::types::{
    CaptureFrame, FontStyleClass, LiveBackdropMode, LiveOcrMode, OcrLanguagePack, OcrModelTier,
    ReadingDirection, TextBlock, UiLanguage,
};
use sts_core::typography::{analyze_typography, is_all_caps_text};
use sts_ocr::OcrError;
use sts_ocr::engine::OcrEngine;
use sts_platform::PlatformError;
use sts_platform::capture::{ScreenCapturer, crop_frame};
use sts_translate::vision_ocr::{build_vision_ocr_prompt, parse_vision_ocr_response};
use sts_translate::{
    TranslateError, TranslateRequest, Translator, VisionAiProvider, VisionAiRequest,
};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::state::{UiEvent, encode_frame_as_png};

/// Default minimum logical font size (px) when shrinking long Vietnamese translations to fit
/// narrow vertical manga speech bubbles.
pub const DEFAULT_MIN_FONT_SIZE: f32 = 9.0;

/// Minimum allowed sampling interval to prevent zero-duration `tokio::time::interval` panics.
const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(16);

/// Maximum number of per-bubble cached renders retained per Live session.
const MAX_BUBBLE_CACHE_ENTRIES: usize = 128;

/// FNV-1a 64-bit offset basis used for deterministic crop/key hashing.
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64-bit prime multiplier.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Target screen region or application window continuously monitored by a Live Translate session.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveTarget {
    /// Fixed sub-region on a specific monitor (Windows `WDA_EXCLUDEFROMCAPTURE` or Linux X11).
    ScreenRegion {
        monitor: MonitorGeometry,
        crop_physical: PhysicalRect,
        crop_logical: LogicalRect,
    },
    /// Specific application window captured directly by window ID (Linux X11 anti-self-capture).
    Window { window_id: u32 },
}

/// Clustered, translated, and styled speech-bubble block ready for Slint rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveRenderedBlock {
    /// 1-based reading-order index (`#1`, `#2`, ...).
    pub index: usize,
    /// Bounding box in logical UI coordinates relative to the Live target origin.
    pub logical_rect: LogicalRect,
    /// Clustered original OCR text before translation.
    pub original_text: String,
    /// Translated target-language text (Vietnamese by default).
    pub translated_text: String,
    /// Adaptive backdrop RGBA sampled around the bubble perimeter.
    pub bg_rgba: [u8; 4],
    /// WCAG-contrasting text RGBA selected against `bg_rgba`.
    pub text_rgba: [u8; 4],
    /// Fitted logical font size in pixels.
    pub font_size: f32,
    /// Optional inpainted (`Erase`) or frosted (`Blur`) backdrop patch in physical pixels.
    pub backdrop_patch: Option<BackdropPatch>,
    /// Backdrop rendering mode active when this block was rendered.
    pub backdrop_mode: LiveBackdropMode,
    /// Matched visual font style bucket for this block.
    pub style_class: FontStyleClass,
    /// OpenType/CSS font weight (`400..=800`).
    pub weight: u16,
    /// Whether this block uses italic styling.
    pub italic: bool,
    /// Whether a distinct text outline stroke should be drawn behind the main glyphs.
    pub has_stroke: bool,
    /// Outline stroke color in RGBA8 (`[0, 0, 0, 0]` when `has_stroke == false`).
    pub stroke_rgba: [u8; 4],
    /// Outline stroke offset/width in logical pixels (`0.0` when `has_stroke == false`).
    pub stroke_width: f32,
}

/// Runtime parameters governing a continuous Live Translate background loop.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveLoopConfig {
    /// Sampling cadence for lightweight screen capture + downscaled luma diff (~5 Hz default).
    pub sample_interval: Duration,
    /// Required screen stability duration before triggering OCR + translation.
    pub debounce: Duration,
    /// Normalized mean absolute luma diff threshold (`0.0..=1.0`) separating motion from stillness.
    pub motion_threshold: f32,
    /// OCR language pack used for Live Translate.
    pub ocr_pack: OcrLanguagePack,
    /// OCR accuracy tier (`Mobile` or `Server`).
    pub ocr_tier: OcrModelTier,
    /// Reading order for speech-bubble clustering (`Auto`, `RightToLeft`, or `LeftToRight`).
    pub reading_direction: ReadingDirection,
    /// Source language hint passed to the translator (e.g. `"auto"`, `"ja"`, `"ko"`).
    pub source_lang: String,
    /// Target language code passed to the translator (e.g. `"vi"`, `"en"`).
    pub target_lang: String,
    /// Preferred logical font size (px) before shrinking to fit narrow bubbles.
    pub base_font_size: f32,
    /// Floor logical font size (px) for very long translations in narrow bubbles.
    pub min_font_size: f32,
    /// Backdrop replacement strategy (`Erase`, `Blur`, or `SolidFill`).
    pub backdrop_mode: LiveBackdropMode,
    /// Whether to run automatic font style + fill/stroke matching per bubble.
    pub auto_match_font: bool,
    /// OCR acquisition mode (`LocalOcr` or `VisionAi`).
    pub ocr_mode: LiveOcrMode,
    /// Maximum longest-edge pixel dimension for OCR / Vision AI downscaling (`640..=2560`).
    pub max_ocr_dim: u32,
    /// Active UI language (`Vietnamese` or `English`) for emitted status and error strings.
    pub ui_language: UiLanguage,
}

impl LiveLoopConfig {
    /// Constructs a [`LiveLoopConfig`] from the user's persisted [`AppConfig`].
    #[must_use]
    pub fn from_app_config(config: &AppConfig) -> Self {
        let base_font = if config.live.overlay_font_size.is_finite() {
            config.live.overlay_font_size.clamp(10.0, 28.0)
        } else {
            16.0
        };
        let source_lang = if config.live.source_lang.trim().is_empty() {
            config.translate.source_lang.clone()
        } else {
            config.live.source_lang.clone()
        };
        let target_lang = if config.live.target_lang.trim().is_empty() {
            config.translate.target_lang.clone()
        } else {
            config.live.target_lang.clone()
        };

        Self {
            sample_interval: Duration::from_millis(DEFAULT_SAMPLE_INTERVAL_MS),
            debounce: Duration::from_millis(config.live.debounce_ms),
            motion_threshold: DEFAULT_MOTION_THRESHOLD,
            ocr_pack: config.ocr.live_pack,
            ocr_tier: config.ocr.tier,
            reading_direction: config.live.reading_direction,
            source_lang,
            target_lang,
            base_font_size: base_font,
            min_font_size: DEFAULT_MIN_FONT_SIZE.min(base_font),
            backdrop_mode: config.live.backdrop_mode,
            auto_match_font: config.live.auto_match_font,
            ocr_mode: config.live.ocr_mode,
            max_ocr_dim: sanitize_max_ocr_dim(config.live.max_ocr_dim),
            ui_language: config.ui_language,
        }
    }
}

/// Control handle for an active background Live Translate session.
///
/// Dropping or calling [`Self::stop`] immediately invalidates the active generation counter,
/// aborts any in-flight OCR/translation pipeline task, and terminates the background capture loop.
#[derive(Debug)]
pub struct LiveSessionHandle {
    paused_tx: watch::Sender<bool>,
    stop_tx: watch::Sender<bool>,
    render_prefs_tx: watch::Sender<(LiveBackdropMode, bool)>,
    generation: Arc<AtomicU64>,
    in_flight: Arc<Mutex<Option<JoinHandle<()>>>>,
    loop_handle: Option<JoinHandle<()>>,
}

impl LiveSessionHandle {
    /// Pauses or resumes continuous capture and translation for this session.
    pub fn set_paused(&self, paused: bool) {
        let _ = self.paused_tx.send(paused);
    }

    /// Returns `true` when the session is currently paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        *self.paused_tx.borrow()
    }

    /// Updates backdrop mode and automatic font matching immediately, re-rendering the latest
    /// settled frame without waiting for another capture diff or re-running OCR/translation.
    pub fn update_render_prefs(&self, backdrop_mode: LiveBackdropMode, auto_match_font: bool) {
        let _ = self.render_prefs_tx.send((backdrop_mode, auto_match_font));
    }

    /// Stops the background capture loop and aborts any in-flight OCR/translation task.
    pub fn stop(&mut self) {
        abort_in_flight(&self.in_flight, &self.generation);
        let _ = self.stop_tx.send(true);
        if let Some(handle) = self.loop_handle.take() {
            handle.abort();
        }
    }

    /// Returns `true` if the background capture loop task has terminated.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.loop_handle
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for LiveSessionHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone)]
struct CachedBubbleRender {
    normalized_text: String,
    translated_text: String,
    provider_name: String,
    rendered: LiveRenderedBlock,
    last_used: u64,
}

#[derive(Debug, Default)]
struct BubbleRenderCache {
    entries: HashMap<u64, CachedBubbleRender>,
    tick: u64,
}

impl BubbleRenderCache {
    fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&mut self, key: u64, normalized_text: &str) -> Option<&CachedBubbleRender> {
        if let Some(entry) = self.entries.get(&key)
            && entry.normalized_text == normalized_text
        {
            self.tick = self.tick.saturating_add(1);
            let next_tick = self.tick;
            if let Some(entry_mut) = self.entries.get_mut(&key) {
                entry_mut.last_used = next_tick;
            }
            return self.entries.get(&key);
        }
        None
    }

    fn insert(
        &mut self,
        key: u64,
        normalized_text: String,
        translated_text: String,
        provider_name: String,
        rendered: LiveRenderedBlock,
    ) {
        self.tick = self.tick.saturating_add(1);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= MAX_BUBBLE_CACHE_ENTRIES
            && let Some((&evict_key, _)) =
                self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
        {
            self.entries.remove(&evict_key);
        }
        self.entries.insert(
            key,
            CachedBubbleRender {
                normalized_text,
                translated_text,
                provider_name,
                rendered,
                last_used: self.tick,
            },
        );
    }
}

#[derive(Clone)]
struct SettledPage {
    frame: CaptureFrame,
    pairs: Vec<(TextBlock, String)>,
    cache_provider: String,
    provider_name: String,
    vision_fallback_notice: bool,
}

struct RenderedOutcome {
    settled: SettledPage,
    used_prefs: (LiveBackdropMode, bool),
    blocks: Vec<LiveRenderedBlock>,
    status_text: String,
}

enum PipelineEvent {
    Succeeded {
        gen_id: u64,
        sig: FrameSignature,
        outcome: RenderedOutcome,
    },
    Failed {
        gen_id: u64,
        sig: FrameSignature,
        error_event: UiEvent,
    },
}

struct LiveCoordinatorState {
    config: LiveLoopConfig,
    tracker: LiveDebounceTracker,
    in_flight_sig: Option<FrameSignature>,
    last_settled: Option<SettledPage>,
    vision_fallback_notified: bool,
    bubble_cache: Arc<Mutex<BubbleRenderCache>>,
    ui_tx: UnboundedSender<UiEvent>,
}

impl LiveCoordinatorState {
    fn new(
        config: LiveLoopConfig,
        bubble_cache: Arc<Mutex<BubbleRenderCache>>,
        ui_tx: UnboundedSender<UiEvent>,
    ) -> Self {
        let motion_threshold = sanitize_motion_threshold(config.motion_threshold);
        let tracker = LiveDebounceTracker::new(config.debounce, motion_threshold);
        Self {
            config,
            tracker,
            in_flight_sig: None,
            last_settled: None,
            vision_fallback_notified: false,
            bubble_cache,
            ui_tx,
        }
    }

    fn on_render_prefs_changed(&mut self, backdrop_mode: LiveBackdropMode, auto_match_font: bool) {
        self.config.backdrop_mode = backdrop_mode;
        self.config.auto_match_font = auto_match_font;
        if let Some(settled) = &self.last_settled {
            let blocks = render_pairs_with_cache(
                &settled.frame,
                &settled.pairs,
                &self.config,
                backdrop_mode,
                auto_match_font,
                &settled.cache_provider,
                &settled.provider_name,
                &self.bubble_cache,
            );
            let status_text = format_live_status_text(
                self.config.ui_language,
                blocks.len(),
                &settled.provider_name,
                settled.vision_fallback_notice,
            );
            let _ = self.ui_tx.send(UiEvent::LiveBlocksUpdated {
                blocks,
                status_text,
            });
        }
    }

    fn on_pipeline_event(
        &mut self,
        event: PipelineEvent,
        active_gen: u64,
        in_flight: &Mutex<Option<JoinHandle<()>>>,
        pending_prefs: Option<(LiveBackdropMode, bool)>,
    ) {
        let gen_id = match &event {
            PipelineEvent::Succeeded { gen_id, .. } | PipelineEvent::Failed { gen_id, .. } => {
                *gen_id
            }
        };
        if gen_id != active_gen {
            return;
        }

        if let Some((backdrop_mode, auto_match_font)) = pending_prefs {
            self.config.backdrop_mode = backdrop_mode;
            self.config.auto_match_font = auto_match_font;
        }

        match event {
            PipelineEvent::Succeeded { sig, outcome, .. } => {
                self.tracker.mark_translated(sig);
                self.in_flight_sig = None;
                clear_finished_in_flight(in_flight);

                if outcome.settled.vision_fallback_notice && !self.vision_fallback_notified {
                    self.vision_fallback_notified = true;
                    let _ = self.ui_tx.send(UiEvent::ShowToast {
                        message: i18n::live_vision_unconfigured_fallback(self.config.ui_language)
                            .to_owned(),
                    });
                }

                let current_prefs = (self.config.backdrop_mode, self.config.auto_match_font);
                let (blocks, status_text) = if outcome.used_prefs == current_prefs {
                    (outcome.blocks, outcome.status_text)
                } else {
                    let blocks = render_pairs_with_cache(
                        &outcome.settled.frame,
                        &outcome.settled.pairs,
                        &self.config,
                        current_prefs.0,
                        current_prefs.1,
                        &outcome.settled.cache_provider,
                        &outcome.settled.provider_name,
                        &self.bubble_cache,
                    );
                    let status_text = format_live_status_text(
                        self.config.ui_language,
                        blocks.len(),
                        &outcome.settled.provider_name,
                        outcome.settled.vision_fallback_notice,
                    );
                    (blocks, status_text)
                };

                self.last_settled = Some(outcome.settled);
                let _ = self.ui_tx.send(UiEvent::LiveBlocksUpdated {
                    blocks,
                    status_text,
                });
            }
            PipelineEvent::Failed {
                sig, error_event, ..
            } => {
                self.tracker.mark_translated(sig);
                self.in_flight_sig = None;
                clear_finished_in_flight(in_flight);
                let _ = self.ui_tx.send(error_event);
            }
        }
    }
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

fn normalize_cache_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn compute_crop_signature_64(frame: &CaptureFrame, bbox: PhysicalRect) -> u64 {
    if frame.width == 0 || frame.height == 0 || bbox.is_empty() {
        return 0;
    }
    if frame.rgba.len() != frame.expected_byte_len()
        || bbox.x >= frame.width
        || bbox.y >= frame.height
    {
        return 0;
    }

    let w = bbox.width.min(frame.width - bbox.x);
    let h = bbox.height.min(frame.height - bbox.y);
    if w == 0 || h == 0 {
        return 0;
    }

    let mut hash = FNV1A_OFFSET_BASIS;
    hash = fnv1a_update(hash, &w.to_le_bytes());
    hash = fnv1a_update(hash, &h.to_le_bytes());

    let frame_w = frame.width as usize;
    for gy in 0..8u32 {
        let local_y = (((2 * gy + 1) * h) / 16).min(h - 1);
        let py = (bbox.y + local_y) as usize;
        let row_offset = py * frame_w;
        for gx in 0..8u32 {
            let local_x = (((2 * gx + 1) * w) / 16).min(w - 1);
            let px = (bbox.x + local_x) as usize;
            let idx = (row_offset + px) * 4;
            if let Some([r, g, b, _]) = frame.rgba.get(idx..idx + 4) {
                let luma =
                    ((77 * u32::from(*r) + 150 * u32::from(*g) + 29 * u32::from(*b)) >> 8) as u8;
                hash = fnv1a_update(hash, &[*r >> 3, *g >> 3, *b >> 3, luma >> 3]);
            }
        }
    }

    hash
}

const fn backdrop_mode_tag(mode: LiveBackdropMode) -> u8 {
    match mode {
        LiveBackdropMode::Erase => 0,
        LiveBackdropMode::Blur => 1,
        LiveBackdropMode::SolidFill => 2,
    }
}

const fn ocr_mode_tag(mode: LiveOcrMode) -> u8 {
    match mode {
        LiveOcrMode::LocalOcr => 0,
        LiveOcrMode::VisionAi => 1,
    }
}

fn build_bubble_cache_key(
    frame: &CaptureFrame,
    bbox: PhysicalRect,
    normalized_text: &str,
    provider_name: &str,
    config: &LiveLoopConfig,
    backdrop_mode: LiveBackdropMode,
    auto_match_font: bool,
) -> u64 {
    let crop_sig = compute_crop_signature_64(frame, bbox);
    let scale = sanitize_scale_factor(frame.scale_factor);
    let qx = bbox.x >> 2;
    let qy = bbox.y >> 2;
    let qw = bbox.width >> 2;
    let qh = bbox.height >> 2;

    let mut hash = FNV1A_OFFSET_BASIS;
    hash = fnv1a_update(hash, &qx.to_le_bytes());
    hash = fnv1a_update(hash, &qy.to_le_bytes());
    hash = fnv1a_update(hash, &qw.to_le_bytes());
    hash = fnv1a_update(hash, &qh.to_le_bytes());
    hash = fnv1a_update(hash, &crop_sig.to_le_bytes());
    hash = fnv1a_update(hash, normalized_text.as_bytes());
    hash = fnv1a_update(hash, &[0xff]);
    hash = fnv1a_update(hash, provider_name.as_bytes());
    hash = fnv1a_update(hash, &[0xff]);
    hash = fnv1a_update(hash, config.source_lang.trim().as_bytes());
    hash = fnv1a_update(hash, &[0xff]);
    hash = fnv1a_update(hash, config.target_lang.trim().as_bytes());
    hash = fnv1a_update(
        hash,
        &[
            backdrop_mode_tag(backdrop_mode),
            u8::from(auto_match_font),
            ocr_mode_tag(config.ocr_mode),
        ],
    );
    hash = fnv1a_update(hash, &config.base_font_size.to_bits().to_le_bytes());
    hash = fnv1a_update(hash, &config.min_font_size.to_bits().to_le_bytes());
    hash = fnv1a_update(hash, &scale.to_bits().to_le_bytes());
    hash
}

fn sanitize_motion_threshold(threshold: f32) -> f32 {
    if threshold.is_finite() {
        threshold.clamp(0.0, 1.0)
    } else {
        DEFAULT_MOTION_THRESHOLD
    }
}

fn sanitize_scale_factor(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn abort_in_flight(in_flight: &Mutex<Option<JoinHandle<()>>>, generation: &AtomicU64) -> bool {
    generation.fetch_add(1, Ordering::SeqCst);
    let prev = match in_flight.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    if let Some(handle) = prev {
        let was_running = !handle.is_finished();
        handle.abort();
        was_running
    } else {
        false
    }
}

fn store_in_flight(in_flight: &Mutex<Option<JoinHandle<()>>>, handle: JoinHandle<()>) {
    let prev = match in_flight.lock() {
        Ok(mut guard) => guard.replace(handle),
        Err(poisoned) => poisoned.into_inner().replace(handle),
    };
    if let Some(old) = prev {
        old.abort();
    }
}

fn clear_finished_in_flight(in_flight: &Mutex<Option<JoinHandle<()>>>) {
    let mut guard = match in_flight.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.as_ref().is_some_and(JoinHandle::is_finished) {
        *guard = None;
    }
}

fn capture_target(
    capturer: &dyn ScreenCapturer,
    target: &LiveTarget,
) -> Result<CaptureFrame, PlatformError> {
    match target {
        LiveTarget::ScreenRegion {
            monitor,
            crop_physical,
            ..
        } => {
            let full = capturer.capture_monitor(monitor.id)?;
            crop_frame(&full, *crop_physical)
        }
        LiveTarget::Window { window_id } => {
            let (_geometry, frame) = capturer.capture_window(*window_id)?;
            Ok(frame)
        }
    }
}

fn format_live_status_text(
    lang: UiLanguage,
    block_count: usize,
    provider_name: &str,
    vision_fallback_notice: bool,
) -> String {
    let base = if block_count == 0 || provider_name.trim().is_empty() {
        i18n::live_status_blocks(lang, block_count)
    } else {
        format!(
            "{} · {}",
            i18n::live_status_blocks(lang, block_count),
            provider_name
        )
    };
    if vision_fallback_notice {
        format!("{} — {base}", i18n::live_vision_unconfigured_fallback(lang))
    } else {
        base
    }
}

fn crop_backdrop_patch_to_rect(
    patch: &BackdropPatch,
    target: PhysicalRect,
) -> Option<BackdropPatch> {
    if patch.width == 0 || patch.height == 0 || target.is_empty() {
        return None;
    }
    let expected_len = (patch.width as usize)
        .checked_mul(patch.height as usize)?
        .checked_mul(4)?;
    if patch.rgba.len() != expected_len {
        return None;
    }

    let px0 = patch.rect.x;
    let py0 = patch.rect.y;
    let px1 = px0.saturating_add(patch.width);
    let py1 = py0.saturating_add(patch.height);

    let tx0 = target.x;
    let ty0 = target.y;
    let tx1 = tx0.saturating_add(target.width);
    let ty1 = ty0.saturating_add(target.height);

    let ix0 = tx0.max(px0);
    let iy0 = ty0.max(py0);
    let ix1 = tx1.min(px1);
    let iy1 = ty1.min(py1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return None;
    }

    let iw = ix1 - ix0;
    let ih = iy1 - iy0;
    let ox = (ix0 - px0) as usize;
    let oy = (iy0 - py0) as usize;
    let src_stride = (patch.width as usize) * 4;
    let row_bytes = (iw as usize) * 4;
    let mut rgba = Vec::with_capacity((ih as usize).saturating_mul(row_bytes));
    for row in 0..(ih as usize) {
        let src_start = (oy + row) * src_stride + ox * 4;
        rgba.extend_from_slice(&patch.rgba[src_start..src_start + row_bytes]);
    }

    Some(BackdropPatch {
        rect: PhysicalRect {
            x: ix0,
            y: iy0,
            width: iw,
            height: ih,
        },
        width: iw,
        height: ih,
        rgba,
    })
}

fn render_single_block(
    index: usize,
    frame: &CaptureFrame,
    block: &TextBlock,
    translated_text: &str,
    config: &LiveLoopConfig,
    backdrop_mode: LiveBackdropMode,
    auto_match_font: bool,
) -> LiveRenderedBlock {
    let scale = sanitize_scale_factor(frame.scale_factor);
    let logical_rect = LogicalRect {
        x: block.bbox.x as f32 / scale,
        y: block.bbox.y as f32 / scale,
        width: block.bbox.width as f32 / scale,
        height: block.bbox.height as f32 / scale,
    };
    let bg_rgba = sample_bubble_background(frame, block.bbox);
    let fallback_lines = [block.bbox];
    let line_rects: &[PhysicalRect] = if block.lines.is_empty() {
        &fallback_lines
    } else {
        &block.lines
    };

    let (backdrop_patch, masks) = match backdrop_mode {
        LiveBackdropMode::Erase => match render_erase_patch(frame, line_rects) {
            Some((patch, masks)) => (crop_backdrop_patch_to_rect(&patch, block.bbox), Some(masks)),
            None => (None, None),
        },
        LiveBackdropMode::Blur => match render_blur_patch(frame, line_rects, bg_rgba) {
            Some((patch, masks)) => (crop_backdrop_patch_to_rect(&patch, block.bbox), Some(masks)),
            None => (None, None),
        },
        LiveBackdropMode::SolidFill => {
            let masks = if auto_match_font {
                extract_text_masks(frame, line_rects)
            } else {
                None
            };
            (None, masks)
        }
    };

    let (
        display_text,
        text_rgba,
        style_class,
        weight,
        italic,
        has_stroke,
        stroke_rgba,
        stroke_width,
        preferred_base_font,
    ) = if auto_match_font {
        if let Some(masks) = masks.as_ref() {
            let has_ink = masks.core_mask.iter().any(|&on| on);
            let all_caps = has_ink && is_all_caps_text(&block.text);
            let display_text = if all_caps {
                translated_text.to_uppercase()
            } else {
                translated_text.to_owned()
            };
            let mut profile = analyze_typography(frame, line_rects, masks, bg_rgba);
            profile.all_caps_hint = all_caps;
            let base_px = profile.initial_font_px.max(config.min_font_size);
            (
                display_text,
                profile.text_rgba,
                profile.style_class,
                profile.weight,
                profile.italic,
                profile.has_stroke,
                profile.stroke_rgba,
                profile.stroke_width_px,
                base_px,
            )
        } else {
            (
                translated_text.to_owned(),
                contrasting_text_color(bg_rgba),
                FontStyleClass::ComicDialogue,
                600,
                false,
                false,
                [0, 0, 0, 0],
                0.0,
                config.base_font_size,
            )
        }
    } else {
        (
            translated_text.to_owned(),
            contrasting_text_color(bg_rgba),
            FontStyleClass::ComicDialogue,
            600,
            false,
            false,
            [0, 0, 0, 0],
            0.0,
            config.base_font_size,
        )
    };

    let font_size = compute_fitted_font_size(
        &display_text,
        logical_rect.width,
        logical_rect.height,
        preferred_base_font,
        config.min_font_size,
    );

    LiveRenderedBlock {
        index,
        logical_rect,
        original_text: block.text.clone(),
        translated_text: display_text,
        bg_rgba,
        text_rgba,
        font_size,
        backdrop_patch,
        backdrop_mode,
        style_class,
        weight,
        italic,
        has_stroke,
        stroke_rgba,
        stroke_width,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_pairs_with_cache(
    frame: &CaptureFrame,
    pairs: &[(TextBlock, String)],
    config: &LiveLoopConfig,
    backdrop_mode: LiveBackdropMode,
    auto_match_font: bool,
    cache_provider: &str,
    display_provider: &str,
    bubble_cache: &Mutex<BubbleRenderCache>,
) -> Vec<LiveRenderedBlock> {
    if pairs.is_empty() {
        return Vec::new();
    }

    let mut rendered = Vec::with_capacity(pairs.len());
    let mut keys = Vec::with_capacity(pairs.len());
    {
        let mut cache = match bubble_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for (idx, (block, _)) in pairs.iter().enumerate() {
            let norm = normalize_cache_text(&block.text);
            let key = build_bubble_cache_key(
                frame,
                block.bbox,
                &norm,
                cache_provider,
                config,
                backdrop_mode,
                auto_match_font,
            );
            let hit = cache.get(key, &norm).map(|entry| {
                let mut cached_block = entry.rendered.clone();
                cached_block.index = idx + 1;
                cached_block
            });
            keys.push((key, norm));
            rendered.push(hit);
        }
    }

    let mut to_insert = Vec::new();
    let mut out = Vec::with_capacity(pairs.len());
    for (idx, (((block, translated), (key, norm)), hit)) in
        pairs.iter().zip(keys).zip(rendered).enumerate()
    {
        if let Some(hit_block) = hit {
            out.push(hit_block);
        } else {
            let built = render_single_block(
                idx + 1,
                frame,
                block,
                translated,
                config,
                backdrop_mode,
                auto_match_font,
            );
            to_insert.push((key, norm, translated.clone(), built.clone()));
            out.push(built);
        }
    }

    if !to_insert.is_empty() {
        let mut cache = match bubble_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for (key, norm, raw_translated, built) in to_insert {
            cache.insert(
                key,
                norm,
                raw_translated,
                display_provider.to_owned(),
                built,
            );
        }
    }

    out
}

fn encode_vision_png(
    frame: &CaptureFrame,
    max_dim: u32,
    lang: UiLanguage,
) -> Result<Vec<u8>, String> {
    let limit = sanitize_max_ocr_dim(max_dim);
    let max_edge = frame.width.max(frame.height);
    if max_edge <= limit || frame.width == 0 || frame.height == 0 {
        return encode_frame_as_png(frame, lang);
    }
    if frame.rgba.len() != frame.expected_byte_len() {
        return encode_frame_as_png(frame, lang);
    }

    let limit_f = f64::from(limit);
    let max_edge_f = f64::from(max_edge);
    let new_w = ((f64::from(frame.width) * limit_f) / max_edge_f)
        .round()
        .clamp(1.0, limit_f) as u32;
    let new_h = ((f64::from(frame.height) * limit_f) / max_edge_f)
        .round()
        .clamp(1.0, limit_f) as u32;

    let Some(src) = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
        frame.width,
        frame.height,
        frame.rgba.as_slice(),
    ) else {
        return encode_frame_as_png(frame, lang);
    };
    let resized =
        image::imageops::resize(&src, new_w, new_h, image::imageops::FilterType::Triangle);
    let scaled = CaptureFrame {
        width: new_w,
        height: new_h,
        scale_factor: frame.scale_factor,
        rgba: resized.into_raw(),
    };
    encode_frame_as_png(&scaled, lang)
}

/// Spawns the asynchronous continuous Live Translate loop on the current Tokio runtime with
/// optional multimodal [`VisionAiProvider`] support for single-pass [`LiveOcrMode::VisionAi`].
///
/// The loop polls `capturer` on `tokio::time::interval(config.sample_interval)` using
/// `tokio::time::Instant` (supporting deterministic virtual-time tests via `tokio::time::pause()`).
/// Active scrolling is suppressed via [`LiveDebounceTracker`]; rapid page flips bump a monotonic
/// [`AtomicU64`] generation guard and abort any stale in-flight OCR/translation task so older pages
/// can never overwrite newer pages.
#[must_use]
pub fn spawn_live_session(
    target: LiveTarget,
    mut config: LiveLoopConfig,
    capturer: Arc<dyn ScreenCapturer>,
    ocr: Arc<dyn OcrEngine>,
    translator: Arc<dyn Translator>,
    vision_ai: Option<Arc<dyn VisionAiProvider>>,
    ui_tx: UnboundedSender<UiEvent>,
) -> LiveSessionHandle {
    config.max_ocr_dim = sanitize_max_ocr_dim(config.max_ocr_dim);
    let (paused_tx, mut paused_rx) = watch::channel(false);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (render_prefs_tx, mut render_prefs_rx) =
        watch::channel((config.backdrop_mode, config.auto_match_font));
    let generation = Arc::new(AtomicU64::new(0));
    let in_flight: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let bubble_cache = Arc::new(Mutex::new(BubbleRenderCache::new()));

    let loop_generation = Arc::clone(&generation);
    let loop_in_flight = Arc::clone(&in_flight);
    let loop_cache = Arc::clone(&bubble_cache);

    let loop_handle = tokio::spawn(async move {
        let motion_threshold = sanitize_motion_threshold(config.motion_threshold);
        let sample_interval = config.sample_interval.max(MIN_SAMPLE_INTERVAL);
        let start_instant = Instant::now();
        let mut ticker = tokio::time::interval(sample_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut coordinator = LiveCoordinatorState::new(config, loop_cache, ui_tx);
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel::<PipelineEvent>();

        loop {
            tokio::select! {
                biased;

                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }

                changed = paused_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let paused = *paused_rx.borrow();
                    coordinator.tracker.set_paused(paused);
                    if paused {
                        let _ = abort_in_flight(&loop_in_flight, &loop_generation);
                        coordinator.in_flight_sig = None;
                    }
                }

                changed = render_prefs_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let (backdrop_mode, auto_match_font) = *render_prefs_rx.borrow_and_update();
                    coordinator.on_render_prefs_changed(backdrop_mode, auto_match_font);
                }

                completed = completed_rx.recv() => {
                    if let Some(event) = completed {
                        let active_gen = loop_generation.load(Ordering::SeqCst);
                        let is_active_success = matches!(
                            &event,
                            PipelineEvent::Succeeded { gen_id, .. } if *gen_id == active_gen
                        );
                        let pending_prefs = if is_active_success
                            && matches!(render_prefs_rx.has_changed(), Ok(true))
                        {
                            Some(*render_prefs_rx.borrow_and_update())
                        } else {
                            None
                        };
                        coordinator.on_pipeline_event(
                            event,
                            active_gen,
                            &loop_in_flight,
                            pending_prefs,
                        );
                    }
                }

                _ = ticker.tick() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                    if coordinator.tracker.is_paused() {
                        continue;
                    }

                    let cropped = match capture_target(capturer.as_ref(), &target) {
                        Ok(frame) => frame,
                        Err(err) => {
                            tracing::debug!(error = %err, "live capture tick failed; retrying on next interval");
                            continue;
                        }
                    };

                    let Some(sig) = FrameSignature::from_frame(&cropped) else {
                        continue;
                    };

                    if let Some(active_sig) = &coordinator.in_flight_sig {
                        let diff = active_sig.diff_ratio(&sig);
                        if diff == 0.0 || diff < motion_threshold {
                            // Still translating this exact settled frame; let the in-flight task finish.
                            continue;
                        }
                        // Screen moved away from the in-flight frame: cancel stale pipeline immediately.
                        let _ = abort_in_flight(&loop_in_flight, &loop_generation);
                        coordinator.in_flight_sig = None;
                    }

                    let now = Instant::now().saturating_duration_since(start_instant);
                    match coordinator.tracker.observe(sig.clone(), now) {
                        DebounceDecision::NoChange | DebounceDecision::Scrolling => {}
                        DebounceDecision::TriggerPipeline => {
                            let _ = abort_in_flight(&loop_in_flight, &loop_generation);
                            let my_gen = loop_generation.fetch_add(1, Ordering::SeqCst) + 1;
                            coordinator.in_flight_sig = Some(sig.clone());

                            let pipeline_gen = Arc::clone(&loop_generation);
                            let pipeline_ocr = Arc::clone(&ocr);
                            let pipeline_translator = Arc::clone(&translator);
                            let pipeline_vision = vision_ai.clone();
                            let pipeline_done_tx = completed_tx.clone();
                            let pipeline_cfg = coordinator.config.clone();
                            let pipeline_cache = Arc::clone(&coordinator.bubble_cache);
                            let pipeline_prefs_rx = render_prefs_rx.clone();

                            let task = tokio::spawn(async move {
                                run_page_pipeline(
                                    my_gen,
                                    pipeline_gen,
                                    cropped,
                                    sig,
                                    pipeline_cfg,
                                    pipeline_ocr,
                                    pipeline_translator,
                                    pipeline_vision,
                                    pipeline_cache,
                                    pipeline_prefs_rx,
                                    pipeline_done_tx,
                                )
                                .await;
                            });
                            store_in_flight(&loop_in_flight, task);
                        }
                    }
                }
            }
        }

        let _ = abort_in_flight(&loop_in_flight, &loop_generation);
    });

    LiveSessionHandle {
        paused_tx,
        stop_tx,
        render_prefs_tx,
        generation,
        in_flight,
        loop_handle: Some(loop_handle),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_page_pipeline(
    my_gen: u64,
    current_gen: Arc<AtomicU64>,
    cropped: CaptureFrame,
    sig: FrameSignature,
    config: LiveLoopConfig,
    ocr: Arc<dyn OcrEngine>,
    translator: Arc<dyn Translator>,
    vision_ai: Option<Arc<dyn VisionAiProvider>>,
    bubble_cache: Arc<Mutex<BubbleRenderCache>>,
    render_prefs_rx: watch::Receiver<(LiveBackdropMode, bool)>,
    completed_tx: UnboundedSender<PipelineEvent>,
) {
    if current_gen.load(Ordering::SeqCst) != my_gen {
        return;
    }

    let vision_fallback = matches!(config.ocr_mode, LiveOcrMode::VisionAi) && vision_ai.is_none();
    let pass_result = match (config.ocr_mode, vision_ai.as_ref()) {
        (LiveOcrMode::VisionAi, Some(vision)) => {
            run_vision_ocr_pass(my_gen, &current_gen, &cropped, &config, vision.as_ref())
                .await
                .map(|opt| {
                    opt.map(|(pairs, provider_name)| {
                        (
                            pairs,
                            vision.provider_name().to_owned(),
                            provider_name,
                            false,
                        )
                    })
                })
        }
        _ => run_local_ocr_pass(
            my_gen,
            &current_gen,
            &cropped,
            &config,
            ocr.as_ref(),
            translator.as_ref(),
            &bubble_cache,
            &render_prefs_rx,
            vision_fallback,
        )
        .await
        .map(|opt| {
            opt.map(|(pairs, provider_name)| {
                (
                    pairs,
                    translator.provider_name().to_owned(),
                    provider_name,
                    vision_fallback,
                )
            })
        }),
    };

    let (pairs, cache_provider, provider_name, used_vision_fallback) = match pass_result {
        Ok(Some(res)) => res,
        Ok(None) => return,
        Err(error_event) => {
            if current_gen.load(Ordering::SeqCst) == my_gen {
                let _ = completed_tx.send(PipelineEvent::Failed {
                    gen_id: my_gen,
                    sig,
                    error_event,
                });
            }
            return;
        }
    };

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return;
    }

    let used_prefs = *render_prefs_rx.borrow();
    let blocks = render_pairs_with_cache(
        &cropped,
        &pairs,
        &config,
        used_prefs.0,
        used_prefs.1,
        &cache_provider,
        &provider_name,
        &bubble_cache,
    );

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return;
    }

    let status_text = format_live_status_text(
        config.ui_language,
        blocks.len(),
        &provider_name,
        used_vision_fallback,
    );
    let _ = completed_tx.send(PipelineEvent::Succeeded {
        gen_id: my_gen,
        sig,
        outcome: RenderedOutcome {
            settled: SettledPage {
                frame: cropped,
                pairs,
                cache_provider,
                provider_name,
                vision_fallback_notice: used_vision_fallback,
            },
            used_prefs,
            blocks,
            status_text,
        },
    });
}

async fn run_vision_ocr_pass(
    my_gen: u64,
    current_gen: &AtomicU64,
    cropped: &CaptureFrame,
    config: &LiveLoopConfig,
    vision: &dyn VisionAiProvider,
) -> Result<Option<(Vec<(TextBlock, String)>, String)>, UiEvent> {
    let png_bytes =
        encode_vision_png(cropped, config.max_ocr_dim, config.ui_language).map_err(|detail| {
            UiEvent::ShowToast {
                message: i18n::live_error_ocr(config.ui_language, &detail),
            }
        })?;

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return Ok(None);
    }

    let prompt = build_vision_ocr_prompt(
        &config.source_lang,
        &config.target_lang,
        config.reading_direction,
    );
    let request = VisionAiRequest {
        image_png: Some(png_bytes),
        ocr_text: None,
        prompt,
    };

    let response = match vision.ask(&request).await {
        Ok(resp) => resp,
        Err(TranslateError::RateLimited(detail)) => {
            tracing::warn!(detail = %detail, "live vision OCR rate-limited");
            return Err(UiEvent::LiveRateLimited {
                message: i18n::live_error_rate_limited(config.ui_language).to_owned(),
            });
        }
        Err(err) => {
            tracing::warn!(error = %err, "live vision OCR request failed");
            return Err(UiEvent::ShowToast {
                message: i18n::live_error_translate(config.ui_language, &err.to_string()),
            });
        }
    };

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return Ok(None);
    }

    let pairs = parse_vision_ocr_response(&response.answer, cropped.width, cropped.height)
        .map_err(|err| UiEvent::ShowToast {
            message: i18n::live_error_translate(config.ui_language, &err.to_string()),
        })?;
    tracing::info!(
        block_count = pairs.len(),
        provider = %response.provider_name,
        "live Vision AI OCR pass completed"
    );
    Ok(Some((pairs, response.provider_name)))
}

#[allow(clippy::too_many_arguments)]
async fn run_local_ocr_pass(
    my_gen: u64,
    current_gen: &AtomicU64,
    cropped: &CaptureFrame,
    config: &LiveLoopConfig,
    ocr: &dyn OcrEngine,
    translator: &dyn Translator,
    bubble_cache: &Mutex<BubbleRenderCache>,
    render_prefs_rx: &watch::Receiver<(LiveBackdropMode, bool)>,
    vision_fallback: bool,
) -> Result<Option<(Vec<(TextBlock, String)>, String)>, UiEvent> {
    let lines = match ocr
        .recognize_with_max_dim(
            cropped,
            config.ocr_pack,
            config.ocr_tier,
            Some(config.max_ocr_dim),
        )
        .await
    {
        Ok(lines) => {
            tracing::info!(line_count = lines.len(), "live OCR pass completed");
            lines
        }
        Err(OcrError::ModelNotInstalled(_, _)) if vision_fallback => {
            tracing::warn!("vision AI unconfigured and no local OCR pack installed");
            return Err(UiEvent::ShowToast {
                message: i18n::live_vision_unconfigured_no_local(config.ui_language).to_owned(),
            });
        }
        Err(err) => {
            tracing::warn!(error = %err, "live OCR pass failed");
            return Err(UiEvent::ShowToast {
                message: i18n::live_error_ocr(config.ui_language, &err.to_string()),
            });
        }
    };

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return Ok(None);
    }

    let blocks = cluster_ocr_lines(&lines, config.reading_direction);
    if blocks.is_empty() {
        return Ok(Some((Vec::new(), String::new())));
    }

    let (backdrop_mode, auto_match_font) = *render_prefs_rx.borrow();
    let active_provider = translator.provider_name();

    let mut cached_translations: Vec<Option<String>> = vec![None; blocks.len()];
    let mut cached_provider: Option<String> = None;
    let mut miss_indices = Vec::new();
    let mut miss_texts = Vec::new();
    {
        let mut cache = match bubble_cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for (idx, block) in blocks.iter().enumerate() {
            let norm = normalize_cache_text(&block.text);
            let key = build_bubble_cache_key(
                cropped,
                block.bbox,
                &norm,
                active_provider,
                config,
                backdrop_mode,
                auto_match_font,
            );
            if let Some(hit) = cache.get(key, &norm) {
                cached_translations[idx] = Some(hit.translated_text.clone());
                if cached_provider.is_none() {
                    cached_provider = Some(hit.provider_name.clone());
                }
            } else {
                miss_indices.push(idx);
                miss_texts.push(block.text.clone());
            }
        }
    }

    let (miss_translations, provider_name) = if miss_texts.is_empty() {
        (
            Vec::new(),
            cached_provider.unwrap_or_else(|| active_provider.to_owned()),
        )
    } else {
        let request = TranslateRequest::new(
            config.source_lang.clone(),
            config.target_lang.clone(),
            miss_texts,
        );
        match translator.translate(&request).await {
            Ok(resp) => (resp.translations, resp.provider_name),
            Err(TranslateError::RateLimited(detail)) => {
                tracing::warn!(detail = %detail, "live translator rate-limited");
                return Err(UiEvent::LiveRateLimited {
                    message: i18n::live_error_rate_limited(config.ui_language).to_owned(),
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "live translation failed");
                return Err(UiEvent::ShowToast {
                    message: i18n::live_error_translate(config.ui_language, &err.to_string()),
                });
            }
        }
    };

    if current_gen.load(Ordering::SeqCst) != my_gen {
        return Ok(None);
    }

    for (miss_pos, block_idx) in miss_indices.into_iter().enumerate() {
        let translated = miss_translations
            .get(miss_pos)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| blocks[block_idx].text.clone());
        cached_translations[block_idx] = Some(translated);
    }

    let pairs: Vec<(TextBlock, String)> = blocks
        .into_iter()
        .zip(cached_translations)
        .map(|(block, translated)| {
            let text = translated.unwrap_or_else(|| block.text.clone());
            (block, text)
        })
        .collect();

    Ok(Some((pairs, provider_name)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use sts_core::i18n;
    use sts_core::types::{LiveBackdropMode, LiveOcrMode, OcrLine, UiLanguage};
    use sts_ocr::OcrError;
    use sts_translate::{
        TranslateResponse, Translator, VisionAiProvider, VisionAiRequest, VisionAiResponse,
    };

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct StaticCapturer {
        monitor: MonitorGeometry,
        frame: CaptureFrame,
    }

    impl ScreenCapturer for StaticCapturer {
        fn list_monitors(&self) -> Result<Vec<MonitorGeometry>, PlatformError> {
            Ok(vec![self.monitor.clone()])
        }

        fn capture_monitor(&self, monitor_id: u32) -> Result<CaptureFrame, PlatformError> {
            if monitor_id == self.monitor.id {
                Ok(self.frame.clone())
            } else {
                Err(PlatformError::MonitorNotFound(monitor_id))
            }
        }

        fn capture_active_monitor(&self) -> Result<(MonitorGeometry, CaptureFrame), PlatformError> {
            Ok((self.monitor.clone(), self.frame.clone()))
        }
    }

    struct MutableCapturer {
        monitor: MonitorGeometry,
        frame: Mutex<CaptureFrame>,
    }

    impl MutableCapturer {
        fn new(monitor: MonitorGeometry, frame: CaptureFrame) -> Self {
            Self {
                monitor,
                frame: Mutex::new(frame),
            }
        }

        fn set_frame(&self, frame: CaptureFrame) {
            match self.frame.lock() {
                Ok(mut guard) => *guard = frame,
                Err(poisoned) => *poisoned.into_inner() = frame,
            }
        }
    }

    impl ScreenCapturer for MutableCapturer {
        fn list_monitors(&self) -> Result<Vec<MonitorGeometry>, PlatformError> {
            Ok(vec![self.monitor.clone()])
        }

        fn capture_monitor(&self, monitor_id: u32) -> Result<CaptureFrame, PlatformError> {
            if monitor_id != self.monitor.id {
                return Err(PlatformError::MonitorNotFound(monitor_id));
            }
            let guard = match self.frame.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            Ok(guard.clone())
        }

        fn capture_active_monitor(&self) -> Result<(MonitorGeometry, CaptureFrame), PlatformError> {
            Ok((self.monitor.clone(), self.capture_monitor(self.monitor.id)?))
        }
    }

    struct EmptyOcr;

    impl OcrEngine for EmptyOcr {
        fn recognize<'a>(
            &'a self,
            _frame: &'a CaptureFrame,
            _pack: OcrLanguagePack,
            _tier: OcrModelTier,
        ) -> sts_ocr::engine::BoxFuture<'a, Result<Vec<OcrLine>, OcrError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    type OcrFn = dyn Fn(&CaptureFrame) -> Result<Vec<OcrLine>, OcrError> + Send + Sync;

    struct StubOcr {
        responder: Box<OcrFn>,
        calls: AtomicUsize,
        last_max_dim: Mutex<Option<Option<u32>>>,
    }

    impl StubOcr {
        fn new(
            responder: impl Fn(&CaptureFrame) -> Result<Vec<OcrLine>, OcrError> + Send + Sync + 'static,
        ) -> Self {
            Self {
                responder: Box::new(responder),
                calls: AtomicUsize::new(0),
                last_max_dim: Mutex::new(None),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn last_max_dim(&self) -> Option<Option<u32>> {
            match self.last_max_dim.lock() {
                Ok(g) => *g,
                Err(poisoned) => *poisoned.into_inner(),
            }
        }
    }

    impl OcrEngine for StubOcr {
        fn recognize<'a>(
            &'a self,
            frame: &'a CaptureFrame,
            _pack: OcrLanguagePack,
            _tier: OcrModelTier,
        ) -> sts_ocr::engine::BoxFuture<'a, Result<Vec<OcrLine>, OcrError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                (self.responder)(frame)
            })
        }

        fn recognize_with_max_dim<'a>(
            &'a self,
            frame: &'a CaptureFrame,
            pack: OcrLanguagePack,
            tier: OcrModelTier,
            max_dim: Option<u32>,
        ) -> sts_ocr::engine::BoxFuture<'a, Result<Vec<OcrLine>, OcrError>> {
            match self.last_max_dim.lock() {
                Ok(mut g) => *g = Some(max_dim),
                Err(poisoned) => *poisoned.into_inner() = Some(max_dim),
            }
            self.recognize(frame, pack, tier)
        }
    }

    struct CountingTranslator {
        calls: AtomicUsize,
        prefix: Option<String>,
        gate_marker: Option<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    impl CountingTranslator {
        fn echo() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                prefix: None,
                gate_marker: None,
            }
        }

        fn prefixed(prefix: &str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                prefix: Some(prefix.to_owned()),
                gate_marker: None,
            }
        }

        fn gated(
            prefix: &str,
            marker: &str,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        ) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                prefix: Some(prefix.to_owned()),
                gate_marker: Some((marker.to_owned(), entered, release)),
            }
        }
    }

    impl Translator for CountingTranslator {
        fn provider_name(&self) -> &'static str {
            "counting"
        }

        fn translate<'a>(
            &'a self,
            request: &'a TranslateRequest,
        ) -> sts_translate::BoxFuture<'a, Result<TranslateResponse, TranslateError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some((marker, entered, release)) = &self.gate_marker
                    && request.texts.iter().any(|t| t == marker)
                {
                    entered.notify_one();
                    release.notified().await;
                }
                let translations = match &self.prefix {
                    Some(prefix) => request
                        .texts
                        .iter()
                        .map(|t| format!("{prefix}{t}"))
                        .collect(),
                    None => request.texts.clone(),
                };
                Ok(TranslateResponse {
                    translations,
                    provider_name: "counting".to_owned(),
                })
            })
        }
    }

    struct MockVisionAi {
        answer: Result<String, TranslateError>,
        calls: AtomicUsize,
        last_request: Mutex<Option<VisionAiRequest>>,
    }

    impl MockVisionAi {
        fn ok(answer: &str) -> Self {
            Self {
                answer: Ok(answer.to_owned()),
                calls: AtomicUsize::new(0),
                last_request: Mutex::new(None),
            }
        }
    }

    impl VisionAiProvider for MockVisionAi {
        fn provider_name(&self) -> &'static str {
            "mock-vision"
        }

        fn ask<'a>(
            &'a self,
            request: &'a VisionAiRequest,
        ) -> sts_translate::BoxFuture<'a, Result<VisionAiResponse, TranslateError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                match self.last_request.lock() {
                    Ok(mut g) => *g = Some(request.clone()),
                    Err(poisoned) => *poisoned.into_inner() = Some(request.clone()),
                }
                match &self.answer {
                    Ok(answer) => Ok(VisionAiResponse {
                        answer: answer.clone(),
                        provider_name: "mock-vision".to_owned(),
                    }),
                    Err(err) => Err(err.clone()),
                }
            })
        }
    }

    fn test_monitor(width: u32, height: u32) -> MonitorGeometry {
        MonitorGeometry {
            id: 1,
            name: "M1".to_owned(),
            x: 0,
            y: 0,
            width,
            height,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn test_target(monitor: MonitorGeometry, width: u32, height: u32) -> LiveTarget {
        LiveTarget::ScreenRegion {
            monitor,
            crop_physical: PhysicalRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            crop_logical: LogicalRect {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            },
        }
    }

    fn frame_with_bubble(
        width: u32,
        height: u32,
        bubble: PhysicalRect,
        outside_luma: u8,
    ) -> CaptureFrame {
        let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for y in 0..height {
            for x in 0..width {
                let in_bubble = x >= bubble.x
                    && x < bubble.x + bubble.width
                    && y >= bubble.y
                    && y < bubble.y + bubble.height;
                if in_bubble {
                    let in_glyph = x >= bubble.x + 6
                        && x < bubble.x + bubble.width.saturating_sub(6)
                        && y >= bubble.y + 8
                        && y < bubble.y + bubble.height.saturating_sub(8)
                        && (x % 4 < 2);
                    if in_glyph {
                        rgba.extend_from_slice(&[18, 18, 18, 255]);
                    } else {
                        rgba.extend_from_slice(&[250, 250, 250, 255]);
                    }
                } else {
                    rgba.extend_from_slice(&[outside_luma, outside_luma, outside_luma, 255]);
                }
            }
        }
        CaptureFrame {
            width,
            height,
            scale_factor: 1.0,
            rgba,
        }
    }

    async fn recv_next_event(
        ui_rx: &mut mpsc::UnboundedReceiver<UiEvent>,
        predicate: impl Fn(&UiEvent) -> bool,
    ) -> Option<UiEvent> {
        for _ in 0..40 {
            tokio::time::advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                if predicate(&ev) {
                    return Some(ev);
                }
            }
        }
        None
    }

    #[test]
    fn live_loop_config_sanitizes_non_finite_font_and_empty_languages() {
        let mut cfg = AppConfig::default();
        cfg.live.overlay_font_size = f32::NAN;
        cfg.live.source_lang = "   ".to_owned();
        cfg.live.target_lang = String::new();
        cfg.translate.source_lang = "ja".to_owned();
        cfg.translate.target_lang = "vi".to_owned();

        let live_cfg = LiveLoopConfig::from_app_config(&cfg);
        assert!((live_cfg.base_font_size - 16.0).abs() < f32::EPSILON);
        assert_eq!(live_cfg.source_lang, "ja");
        assert_eq!(live_cfg.target_lang, "vi");
        assert!(live_cfg.min_font_size <= live_cfg.base_font_size);
        assert_eq!(live_cfg.ui_language, UiLanguage::Vietnamese);
        assert_eq!(live_cfg.backdrop_mode, LiveBackdropMode::Erase);
        assert!(live_cfg.auto_match_font);
        assert_eq!(live_cfg.ocr_mode, LiveOcrMode::LocalOcr);
        assert_eq!(live_cfg.max_ocr_dim, 1280);
    }

    #[tokio::test]
    async fn textless_page_emits_empty_blocks_without_calling_translator_and_stop_finishes_task() {
        tokio::time::pause();

        let monitor = test_monitor(64, 64);
        let frame = CaptureFrame {
            width: 64,
            height: 64,
            scale_factor: 1.0,
            rgba: vec![240; 64 * 64 * 4],
        };
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(StaticCapturer {
            monitor: monitor.clone(),
            frame,
        });
        let ocr: Arc<dyn OcrEngine> = Arc::new(EmptyOcr);
        let translator = Arc::new(CountingTranslator::echo());
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.sample_interval = Duration::ZERO; // Must safely clamp to MIN_SAMPLE_INTERVAL

        let mut handle = spawn_live_session(
            test_target(monitor, 64, 64),
            cfg,
            capturer,
            ocr,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
            ui_tx,
        );

        let ev = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await;
        assert!(matches!(
            ev,
            Some(UiEvent::LiveBlocksUpdated { ref blocks, .. }) if blocks.is_empty()
        ));
        assert_eq!(translator.calls.load(Ordering::SeqCst), 0);

        handle.stop();
        tokio::task::yield_now().await;
        assert!(handle.is_finished());
    }

    #[test]
    fn render_single_block_crops_backdrop_patch_to_exact_block_bbox()
    -> Result<(), Box<dyn std::error::Error>> {
        let bbox = PhysicalRect {
            x: 30,
            y: 30,
            width: 60,
            height: 24,
        };
        // Outer padding region (beyond 6px around bbox, still inside 14px patch_rect)
        // is painted bright magenta, while the bubble interior + 6px border is white with dark ink.
        let mut frame = CaptureFrame {
            width: 160,
            height: 120,
            scale_factor: 1.0,
            rgba: vec![255; 160 * 120 * 4],
        };
        for y in 0..120u32 {
            for x in 0..160u32 {
                let in_bubble_and_strip = x >= bbox.x - 6
                    && x < bbox.x + bbox.width + 6
                    && y >= bbox.y - 6
                    && y < bbox.y + bbox.height + 6;
                let px = if in_bubble_and_strip {
                    [250, 250, 250, 255]
                } else {
                    [255, 0, 255, 255]
                };
                let idx = ((y * 160 + x) * 4) as usize;
                frame.rgba[idx..idx + 4].copy_from_slice(&px);
            }
        }
        // Dark ink stripe strictly inside bbox
        for y in 36..48u32 {
            for x in 38..82u32 {
                let idx = ((y * 160 + x) * 4) as usize;
                frame.rgba[idx..idx + 4].copy_from_slice(&[20, 20, 20, 255]);
            }
        }

        // Also directly verify crop_backdrop_patch_to_rect extracts exact inner bbox pixels
        // from a 14px-padded BackdropPatch without outer border bleed.
        let padded_rect = PhysicalRect {
            x: bbox.x - 14,
            y: bbox.y - 14,
            width: bbox.width + 28,
            height: bbox.height + 28,
        };
        let mut padded_rgba =
            vec![0u8; (padded_rect.width as usize) * (padded_rect.height as usize) * 4];
        for py in 0..padded_rect.height {
            for px in 0..padded_rect.width {
                let fx = padded_rect.x + px;
                let fy = padded_rect.y + py;
                let in_bbox = fx >= bbox.x
                    && fx < bbox.x + bbox.width
                    && fy >= bbox.y
                    && fy < bbox.y + bbox.height;
                let color = if in_bbox {
                    [(fx - bbox.x) as u8, (fy - bbox.y) as u8, 200, 255]
                } else {
                    [255, 0, 255, 255]
                };
                let idx = ((py * padded_rect.width + px) * 4) as usize;
                padded_rgba[idx..idx + 4].copy_from_slice(&color);
            }
        }
        let synthetic_padded = BackdropPatch {
            rect: padded_rect,
            width: padded_rect.width,
            height: padded_rect.height,
            rgba: padded_rgba,
        };
        let cropped =
            crop_backdrop_patch_to_rect(&synthetic_padded, bbox).ok_or("expected cropped patch")?;
        assert_eq!(cropped.rect, bbox);
        assert_eq!((cropped.width, cropped.height), (bbox.width, bbox.height));
        for by in 0..bbox.height {
            for bx in 0..bbox.width {
                let idx = ((by * bbox.width + bx) * 4) as usize;
                assert_eq!(&cropped.rgba[idx..idx + 4], &[bx as u8, by as u8, 200, 255]);
            }
        }

        let block = TextBlock {
            bbox,
            lines: vec![bbox],
            text: "HELLO".to_owned(),
            is_vertical: false,
        };
        let cfg = LiveLoopConfig::from_app_config(&AppConfig::default());

        for mode in [LiveBackdropMode::Erase, LiveBackdropMode::Blur] {
            let rendered = render_single_block(1, &frame, &block, "Xin chào", &cfg, mode, true);
            let patch = rendered
                .backdrop_patch
                .as_ref()
                .ok_or("expected backdrop_patch")?;
            assert_eq!(
                patch.rect, bbox,
                "patch.rect must match exact block.bbox without 14px padding bleed for {mode:?}"
            );
            assert_eq!((patch.width, patch.height), (bbox.width, bbox.height));
            assert_eq!(
                patch.rgba.len(),
                (bbox.width as usize) * (bbox.height as usize) * 4
            );
            for px in patch.rgba.as_chunks::<4>().0 {
                assert!(
                    !(px[0] > 230 && px[1] < 30 && px[2] > 230),
                    "outer magenta padding bled into cropped backdrop patch for {mode:?}: {px:?}"
                );
            }

            let rows = crate::ui_bridge::live_blocks_to_rows(&[rendered]);
            assert_eq!(rows.len(), 1);
            assert_eq!(
                (
                    rows[0].backdrop_image.size().width,
                    rows[0].backdrop_image.size().height
                ),
                (bbox.width, bbox.height)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_pipeline_uses_incremental_cache_on_identical_bubble_crop() -> TestResult {
        tokio::time::pause();

        let bubble = PhysicalRect {
            x: 16,
            y: 16,
            width: 80,
            height: 32,
        };
        let monitor = test_monitor(200, 200);
        let frame1 = frame_with_bubble(200, 200, bubble, 245);
        let frame2 = frame_with_bubble(200, 200, bubble, 25);

        let capturer = Arc::new(MutableCapturer::new(monitor.clone(), frame1));
        let ocr = Arc::new(StubOcr::new(move |_| {
            Ok(vec![OcrLine {
                bbox: bubble,
                text: "HELLO".to_owned(),
                confidence: 0.98,
                is_vertical: false,
            }])
        }));
        let translator = Arc::new(CountingTranslator::prefixed("dịch: "));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.sample_interval = Duration::from_millis(50);
        cfg.debounce = Duration::from_millis(100);

        let mut handle = spawn_live_session(
            test_target(monitor, 200, 200),
            cfg,
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
            ui_tx,
        );

        let first = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing first LiveBlocksUpdated")?;
        match first {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].translated_text, "DỊCH: HELLO");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(ocr.last_max_dim(), Some(Some(1280)));
        assert_eq!(translator.calls.load(Ordering::SeqCst), 1);

        // Mutate pixels strictly outside the bubble so FrameSignature diff triggers a second pass.
        capturer.set_frame(frame2);
        let second = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing second LiveBlocksUpdated")?;
        match second {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].translated_text, "DỊCH: HELLO");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        assert_eq!(ocr.call_count(), 2);
        assert_eq!(
            translator.calls.load(Ordering::SeqCst),
            1,
            "second frame with identical bubble crop must reuse cached translation"
        );

        handle.stop();
        Ok(())
    }

    #[tokio::test]
    async fn vision_ocr_mode_single_pass_renders_without_calling_local_ocr_or_translator()
    -> TestResult {
        tokio::time::pause();

        let monitor = test_monitor(800, 600);
        let bubble = PhysicalRect {
            x: 80,
            y: 120,
            width: 240,
            height: 60,
        };
        let frame = frame_with_bubble(800, 600, bubble, 235);
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(StaticCapturer {
            monitor: monitor.clone(),
            frame,
        });
        let ocr = Arc::new(StubOcr::new(|_| Ok(Vec::new())));
        let translator = Arc::new(CountingTranslator::echo());
        let vision = Arc::new(MockVisionAi::ok(
            r#"[{"bbox_norm":[0.1,0.2,0.3,0.1],"original_text":"こんにちは","translated_text":"Xin chào","is_vertical":false}]"#,
        ));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.ocr_mode = LiveOcrMode::VisionAi;
        cfg.max_ocr_dim = 640;
        cfg.ui_language = UiLanguage::English;
        cfg.sample_interval = Duration::from_millis(50);
        cfg.debounce = Duration::from_millis(100);

        let mut handle = spawn_live_session(
            test_target(monitor, 800, 600),
            cfg,
            capturer,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            Some(Arc::clone(&vision) as Arc<dyn VisionAiProvider>),
            ui_tx,
        );

        let ev = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing Vision AI LiveBlocksUpdated")?;
        match ev {
            UiEvent::LiveBlocksUpdated {
                blocks,
                status_text,
            } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].original_text, "こんにちは");
                assert_eq!(blocks[0].translated_text, "Xin chào");
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::Erase);
                assert!(blocks[0].backdrop_patch.is_some());
                assert!(status_text.contains("mock-vision"));
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }

        assert_eq!(ocr.call_count(), 0);
        assert_eq!(translator.calls.load(Ordering::SeqCst), 0);
        assert_eq!(vision.calls.load(Ordering::SeqCst), 1);

        let captured_req = match vision.last_request.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
        .ok_or("expected recorded VisionAiRequest")?;
        let png = captured_req
            .image_png
            .ok_or("expected PNG image attached to VisionAiRequest")?;
        let decoded = image::load_from_memory(&png)?;
        assert!(decoded.width().max(decoded.height()) <= 640);

        handle.stop();
        Ok(())
    }

    #[tokio::test]
    async fn unconfigured_vision_ocr_falls_back_gracefully_with_status_notice() -> TestResult {
        tokio::time::pause();

        // Case A: vision_ai is None, local OCR succeeds -> emits fallback notice + translated block.
        let bubble = PhysicalRect {
            x: 16,
            y: 16,
            width: 80,
            height: 32,
        };
        let monitor = test_monitor(160, 120);
        let frame = frame_with_bubble(160, 120, bubble, 240);
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(StaticCapturer {
            monitor: monitor.clone(),
            frame: frame.clone(),
        });
        let ocr = Arc::new(StubOcr::new(move |_| {
            Ok(vec![OcrLine {
                bbox: bubble,
                text: "テスト".to_owned(),
                confidence: 0.95,
                is_vertical: false,
            }])
        }));
        let translator = Arc::new(CountingTranslator::prefixed("fallback: "));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.ocr_mode = LiveOcrMode::VisionAi;
        cfg.ui_language = UiLanguage::English;
        cfg.sample_interval = Duration::from_millis(50);
        cfg.debounce = Duration::from_millis(100);

        let mut handle = spawn_live_session(
            test_target(monitor.clone(), 160, 120),
            cfg,
            capturer,
            ocr,
            translator,
            None,
            ui_tx,
        );

        let mut saw_notice = false;
        let mut saw_blocks = false;
        for _ in 0..40 {
            tokio::time::advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            while let Ok(ev) = ui_rx.try_recv() {
                match ev {
                    UiEvent::ShowToast { message }
                        if message
                            == i18n::live_vision_unconfigured_fallback(UiLanguage::English) =>
                    {
                        saw_notice = true;
                    }
                    UiEvent::LiveBlocksUpdated {
                        blocks,
                        status_text,
                    } if blocks.len() == 1 => {
                        assert_eq!(blocks[0].translated_text, "fallback: テスト");
                        assert!(
                            status_text.contains(i18n::live_vision_unconfigured_fallback(
                                UiLanguage::English
                            ))
                        );
                        saw_blocks = true;
                    }
                    _ => {}
                }
            }
            if saw_notice && saw_blocks {
                break;
            }
        }
        assert!(saw_notice, "expected bilingual fallback notice toast");
        assert!(saw_blocks, "expected local OCR fallback translated block");
        handle.stop();

        // Case B: vision_ai is None and local OCR pack is missing -> emits combined VI notice.
        let capturer_b: Arc<dyn ScreenCapturer> = Arc::new(StaticCapturer {
            monitor: monitor.clone(),
            frame,
        });
        let missing_ocr: Arc<dyn OcrEngine> = Arc::new(StubOcr::new(|_| {
            Err(OcrError::ModelNotInstalled(
                OcrLanguagePack::CjkEn,
                OcrModelTier::Mobile,
            ))
        }));
        let translator_b: Arc<dyn Translator> = Arc::new(CountingTranslator::echo());
        let (ui_tx_b, mut ui_rx_b) = mpsc::unbounded_channel();

        let mut cfg_b = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg_b.ocr_mode = LiveOcrMode::VisionAi;
        cfg_b.ui_language = UiLanguage::Vietnamese;
        cfg_b.sample_interval = Duration::from_millis(50);
        cfg_b.debounce = Duration::from_millis(100);

        let mut handle_b = spawn_live_session(
            test_target(monitor, 160, 120),
            cfg_b,
            capturer_b,
            missing_ocr,
            translator_b,
            None,
            ui_tx_b,
        );
        let toast = recv_next_event(&mut ui_rx_b, |ev| matches!(ev, UiEvent::ShowToast { .. }))
            .await
            .ok_or("expected missing-local-pack fallback toast")?;
        match toast {
            UiEvent::ShowToast { message } => {
                assert_eq!(
                    message,
                    i18n::live_vision_unconfigured_no_local(UiLanguage::Vietnamese)
                );
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        handle_b.stop();
        Ok(())
    }

    #[tokio::test]
    async fn update_render_prefs_rerenders_last_settled_frame_without_reocr_or_retranslate()
    -> TestResult {
        tokio::time::pause();

        let bubble = PhysicalRect {
            x: 16,
            y: 16,
            width: 80,
            height: 32,
        };
        let monitor = test_monitor(160, 120);
        let frame = frame_with_bubble(160, 120, bubble, 240);
        let capturer: Arc<dyn ScreenCapturer> = Arc::new(StaticCapturer {
            monitor: monitor.clone(),
            frame,
        });
        let ocr = Arc::new(StubOcr::new(move |_| {
            Ok(vec![OcrLine {
                bbox: bubble,
                text: "SHOUTING!".to_owned(),
                confidence: 0.99,
                is_vertical: false,
            }])
        }));
        let translator = Arc::new(CountingTranslator::prefixed("nói: "));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.backdrop_mode = LiveBackdropMode::Erase;
        cfg.auto_match_font = true;
        cfg.sample_interval = Duration::from_millis(50);
        cfg.debounce = Duration::from_millis(100);

        let mut handle = spawn_live_session(
            test_target(monitor, 160, 120),
            cfg,
            capturer,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
            ui_tx,
        );

        let initial = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing initial LiveBlocksUpdated")?;
        match initial {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::Erase);
                assert!(blocks[0].backdrop_patch.is_some());
                assert_eq!(blocks[0].translated_text, "NÓI: SHOUTING!");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.calls.load(Ordering::SeqCst), 1);

        handle.update_render_prefs(LiveBackdropMode::SolidFill, false);
        let solid = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing SolidFill re-render LiveBlocksUpdated")?;
        match solid {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::SolidFill);
                assert!(blocks[0].backdrop_patch.is_none());
                assert_eq!(blocks[0].translated_text, "nói: SHOUTING!");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.calls.load(Ordering::SeqCst), 1);

        handle.update_render_prefs(LiveBackdropMode::Blur, true);
        let blur = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing Blur re-render LiveBlocksUpdated")?;
        match blur {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::Blur);
                assert!(blocks[0].backdrop_patch.is_some());
                assert_eq!(blocks[0].translated_text, "NÓI: SHOUTING!");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }
        assert_eq!(ocr.call_count(), 1);
        assert_eq!(translator.calls.load(Ordering::SeqCst), 1);

        handle.stop();
        Ok(())
    }

    #[test]
    fn bubble_cache_caps_at_128_entries() {
        let mut cache = BubbleRenderCache::new();
        for idx in 0..150u64 {
            let block = LiveRenderedBlock {
                index: 1,
                logical_rect: LogicalRect::default(),
                original_text: format!("src-{idx}"),
                translated_text: format!("dst-{idx}"),
                bg_rgba: [255, 255, 255, 255],
                text_rgba: [17, 24, 39, 255],
                font_size: 16.0,
                backdrop_patch: None,
                backdrop_mode: LiveBackdropMode::SolidFill,
                style_class: FontStyleClass::ComicDialogue,
                weight: 600,
                italic: false,
                has_stroke: false,
                stroke_rgba: [0, 0, 0, 0],
                stroke_width: 0.0,
            };
            cache.insert(
                idx,
                format!("src-{idx}"),
                format!("dst-{idx}"),
                "counting".to_owned(),
                block,
            );
        }
        assert_eq!(cache.len(), 128);
        assert!(cache.get(0, "src-0").is_none());
        assert!(cache.get(21, "src-21").is_none());
        assert!(cache.get(22, "src-22").is_some());
        assert!(cache.get(149, "src-149").is_some());
    }

    #[tokio::test]
    async fn update_render_prefs_during_inflight_pipeline_emits_latest_page_with_latest_prefs()
    -> TestResult {
        tokio::time::pause();

        let bubble = PhysicalRect {
            x: 16,
            y: 16,
            width: 80,
            height: 32,
        };
        let monitor = test_monitor(160, 120);
        let page1 = frame_with_bubble(160, 120, bubble, 245);
        let page2 = frame_with_bubble(160, 120, bubble, 30);

        let capturer = Arc::new(MutableCapturer::new(monitor.clone(), page1));
        let ocr = Arc::new(StubOcr::new(move |frame| {
            let is_page1 = frame.rgba.first().copied().unwrap_or(0) > 128;
            Ok(vec![OcrLine {
                bbox: bubble,
                text: if is_page1 { "PAGE_ONE" } else { "PAGE_TWO" }.to_owned(),
                confidence: 0.99,
                is_vertical: false,
            }])
        }));

        let entered_page2 = Arc::new(tokio::sync::Notify::new());
        let release_page2 = Arc::new(tokio::sync::Notify::new());
        let translator = Arc::new(CountingTranslator::gated(
            "dịch: ",
            "PAGE_TWO",
            Arc::clone(&entered_page2),
            Arc::clone(&release_page2),
        ));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();

        let mut cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        cfg.backdrop_mode = LiveBackdropMode::Erase;
        cfg.auto_match_font = true;
        cfg.sample_interval = Duration::from_millis(50);
        cfg.debounce = Duration::from_millis(100);

        let mut handle = spawn_live_session(
            test_target(monitor, 160, 120),
            cfg,
            Arc::clone(&capturer) as Arc<dyn ScreenCapturer>,
            Arc::clone(&ocr) as Arc<dyn OcrEngine>,
            Arc::clone(&translator) as Arc<dyn Translator>,
            None,
            ui_tx,
        );

        // Settle Page 1 first so `last_settled` holds Page 1.
        let p1 = recv_next_event(&mut ui_rx, |ev| {
            matches!(ev, UiEvent::LiveBlocksUpdated { .. })
        })
        .await
        .ok_or("missing Page 1 LiveBlocksUpdated")?;
        match p1 {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].original_text, "PAGE_ONE");
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::Erase);
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }

        // Flip to Page 2 and wait until Page 2 enters the gated translator.
        capturer.set_frame(page2);
        let mut entered = false;
        for _ in 0..40 {
            tokio::time::advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            if translator.calls.load(Ordering::SeqCst) >= 2 {
                entered = true;
                break;
            }
        }
        assert!(entered, "Page 2 should enter gated translator");

        // Release Page 2 and trigger update_render_prefs in the same scheduling window,
        // racing against `completed_rx.recv()` inside the biased coordinator loop.
        release_page2.notify_one();
        tokio::task::yield_now().await;
        handle.update_render_prefs(LiveBackdropMode::SolidFill, false);

        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(20)).await;
            tokio::task::yield_now().await;
        }

        let mut updates = Vec::new();
        while let Ok(ev) = ui_rx.try_recv() {
            if let UiEvent::LiveBlocksUpdated { blocks, .. } = ev {
                updates.push(blocks);
            }
        }
        let latest = updates
            .last()
            .ok_or("expected at least one LiveBlocksUpdated after Page 2 release")?;
        assert_eq!(latest.len(), 1);
        assert_eq!(
            latest[0].original_text, "PAGE_TWO",
            "latest LiveBlocksUpdated must belong to Page 2, never stale Page 1; got updates: {updates:?}"
        );
        assert_eq!(latest[0].backdrop_mode, LiveBackdropMode::SolidFill);
        assert!(latest[0].backdrop_patch.is_none());
        assert_eq!(latest[0].translated_text, "dịch: PAGE_TWO");

        handle.stop();
        Ok(())
    }

    #[test]
    fn coordinator_rerenders_stale_pref_outcome_without_overwriting_newer_page() -> TestResult {
        let bubble = PhysicalRect {
            x: 16,
            y: 16,
            width: 80,
            height: 32,
        };
        let page1 = frame_with_bubble(160, 120, bubble, 245);
        let page2 = frame_with_bubble(160, 120, bubble, 30);
        let sig1 = FrameSignature::from_frame(&page1).ok_or("missing sig1")?;
        let sig2 = FrameSignature::from_frame(&page2).ok_or("missing sig2")?;

        let cfg = LiveLoopConfig::from_app_config(&AppConfig::default());
        let cache = Arc::new(Mutex::new(BubbleRenderCache::new()));
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let in_flight: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

        let mut coordinator = LiveCoordinatorState::new(cfg.clone(), Arc::clone(&cache), ui_tx);

        let p1_block = TextBlock {
            bbox: bubble,
            lines: vec![bubble],
            text: "PAGE_ONE".to_owned(),
            is_vertical: false,
        };
        let p1_pairs = vec![(p1_block, "trang 1".to_owned())];
        let p1_rendered = render_pairs_with_cache(
            &page1,
            &p1_pairs,
            &cfg,
            LiveBackdropMode::Erase,
            true,
            "counting",
            "counting",
            &cache,
        );
        coordinator.on_pipeline_event(
            PipelineEvent::Succeeded {
                gen_id: 1,
                sig: sig1,
                outcome: RenderedOutcome {
                    settled: SettledPage {
                        frame: page1,
                        pairs: p1_pairs,
                        cache_provider: "counting".to_owned(),
                        provider_name: "counting".to_owned(),
                        vision_fallback_notice: false,
                    },
                    used_prefs: (LiveBackdropMode::Erase, true),
                    blocks: p1_rendered,
                    status_text: "p1".to_owned(),
                },
            },
            1,
            &in_flight,
            None,
        );

        // Failure Mode A + B:
        // 1) Page 2 finished rendering under old prefs (Erase, true), then update_render_prefs
        //    switches to (SolidFill, false) before coordinator processes Page 2 completion.
        let p2_block = TextBlock {
            bbox: bubble,
            lines: vec![bubble],
            text: "PAGE_TWO".to_owned(),
            is_vertical: false,
        };
        let p2_pairs = vec![(p2_block, "trang 2".to_owned())];
        let p2_stale_rendered = render_pairs_with_cache(
            &page2,
            &p2_pairs,
            &cfg,
            LiveBackdropMode::Erase,
            true,
            "counting",
            "counting",
            &cache,
        );

        coordinator.on_render_prefs_changed(LiveBackdropMode::SolidFill, false);
        coordinator.on_pipeline_event(
            PipelineEvent::Succeeded {
                gen_id: 2,
                sig: sig2,
                outcome: RenderedOutcome {
                    settled: SettledPage {
                        frame: page2,
                        pairs: p2_pairs,
                        cache_provider: "counting".to_owned(),
                        provider_name: "counting".to_owned(),
                        vision_fallback_notice: false,
                    },
                    used_prefs: (LiveBackdropMode::Erase, true),
                    blocks: p2_stale_rendered,
                    status_text: "p2-stale".to_owned(),
                },
            },
            2,
            &in_flight,
            None,
        );

        let mut emitted = Vec::new();
        while let Ok(ev) = ui_rx.try_recv() {
            if let UiEvent::LiveBlocksUpdated { blocks, .. } = ev {
                emitted.push(blocks);
            }
        }
        let final_blocks = emitted.last().ok_or("expected LiveBlocksUpdated events")?;
        assert_eq!(final_blocks.len(), 1);
        assert_eq!(final_blocks[0].original_text, "PAGE_TWO");
        assert_eq!(final_blocks[0].backdrop_mode, LiveBackdropMode::SolidFill);
        assert!(final_blocks[0].backdrop_patch.is_none());
        assert_eq!(final_blocks[0].translated_text, "trang 2");

        // Subsequent pref toggle must also re-render Page 2 (not Page 1).
        coordinator.on_render_prefs_changed(LiveBackdropMode::Blur, true);
        let ev = ui_rx
            .try_recv()
            .map_err(|e| format!("missing blur event: {e}"))?;
        match ev {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].original_text, "PAGE_TWO");
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::Blur);
                assert!(blocks[0].backdrop_patch.is_some());
                assert_eq!(blocks[0].translated_text, "TRANG 2");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }

        // Direct pending_prefs passed to on_pipeline_event re-renders Page 3 in one emission,
        // and stale generation events (gen_id != active_gen) are discarded cleanly.
        let page3 = frame_with_bubble(160, 120, bubble, 120);
        let sig3 = FrameSignature::from_frame(&page3).ok_or("missing sig3")?;
        let p3_block = TextBlock {
            bbox: bubble,
            lines: vec![bubble],
            text: "PAGE_THREE".to_owned(),
            is_vertical: false,
        };
        let p3_pairs = vec![(p3_block, "trang 3".to_owned())];
        let p3_stale_rendered = render_pairs_with_cache(
            &page3,
            &p3_pairs,
            &cfg,
            LiveBackdropMode::Blur,
            true,
            "counting",
            "counting",
            &cache,
        );
        coordinator.on_pipeline_event(
            PipelineEvent::Succeeded {
                gen_id: 2, // stale compared to active_gen = 3
                sig: sig3.clone(),
                outcome: RenderedOutcome {
                    settled: SettledPage {
                        frame: page3.clone(),
                        pairs: p3_pairs.clone(),
                        cache_provider: "counting".to_owned(),
                        provider_name: "counting".to_owned(),
                        vision_fallback_notice: false,
                    },
                    used_prefs: (LiveBackdropMode::Blur, true),
                    blocks: p3_stale_rendered.clone(),
                    status_text: "stale-gen".to_owned(),
                },
            },
            3,
            &in_flight,
            None,
        );
        assert!(
            ui_rx.try_recv().is_err(),
            "stale generation completion must not emit LiveBlocksUpdated"
        );

        coordinator.on_pipeline_event(
            PipelineEvent::Succeeded {
                gen_id: 3,
                sig: sig3,
                outcome: RenderedOutcome {
                    settled: SettledPage {
                        frame: page3,
                        pairs: p3_pairs,
                        cache_provider: "counting".to_owned(),
                        provider_name: "counting".to_owned(),
                        vision_fallback_notice: false,
                    },
                    used_prefs: (LiveBackdropMode::Blur, true),
                    blocks: p3_stale_rendered,
                    status_text: "p3-old-prefs".to_owned(),
                },
            },
            3,
            &in_flight,
            Some((LiveBackdropMode::SolidFill, false)),
        );
        let ev3 = ui_rx
            .try_recv()
            .map_err(|e| format!("missing Page 3 event: {e}"))?;
        match ev3 {
            UiEvent::LiveBlocksUpdated { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].original_text, "PAGE_THREE");
                assert_eq!(blocks[0].backdrop_mode, LiveBackdropMode::SolidFill);
                assert!(blocks[0].backdrop_patch.is_none());
                assert_eq!(blocks[0].translated_text, "trang 3");
            }
            other => return Err(format!("unexpected event: {other:?}").into()),
        }

        Ok(())
    }
}
