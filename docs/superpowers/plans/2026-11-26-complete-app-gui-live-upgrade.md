# Complete Desktop GUI, Greeting Screen & Live Translate Core Upgrade Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver a complete desktop release of `square-to-search` featuring a first-install 3-step Greeting screen, a unified `MainWindow` (Home hub + 5 Settings tabs), full runtime bilingual `VI / EN` localization across all 6 Slint windows and System Tray, OS login autostart & second-instance wakeup IPC, upgraded Live Translate (`Erase` / `Blur` / `SolidFill` backdrops, bundled Vietnamese OFL font matching + SFX outlines, adaptive OCR downscaling, incremental frame caching, optional Vision AI API OCR), and a user-scope Windows installer alongside the portable `.zip`.

**Architecture:** Domain enums, TOML config extensions, CPU backdrop masking/inpainting/blur, typography/stroke analysis, and compile-time `VI / EN` strings live purely in `sts-core` with zero external dependencies. OCR downscaling (`sts-ocr`), Vision OCR JSON parsing (`sts-translate`), and OS lifecycle services (`sts-platform`: wakeup IPC, autostart, tray localization/click) remain isolated behind traits, while `sts-app` wires them into a unified reactive Slint `MainWindow`, 5 companion overlay/modal windows, 4 embedded SIL OFL fonts, and the async `LiveSessionHandle` / `AppController` loops.

**Tech Stack:** Rust 1.100 (edition 2024), Slint 1.19.0 (`winit` backend), Tokio 1.54, `oar-ocr` 0.11 (ONNX Runtime CPU + DirectML), `tray-icon` 0.26, `global-hotkey` 0.10, `keyring` 3.6, `image` 0.25, `reqwest` 0.13, `windows-sys` 0.61, PowerShell packaging.

**Spec:** `docs/superpowers/specs/2026-11-25-complete-app-gui-live-upgrade-design.md`

---

## Global Constraints

- **Zero new Rust crates:** Add no crates to any `Cargo.toml`; only enable the `"Win32_System_Registry"` feature on existing `windows-sys` in root `Cargo.toml`.
- **Decision 3A (Zero CUDA):** Never depend on or bundle CUDA/cuDNN DLLs or crates; CPU + DirectML only; `cargo deny --locked check` must stay clean.
- **Workspace Lints:** `clippy::all`, `clippy::perf`, `clippy::unwrap_used`, and `clippy::expect_used` are enforced under `-D warnings`.
- **Config Backward Compatibility:** All new fields in `AppConfig` and `LiveTranslateConfig` must use `#[serde(default)]` and contain zero secret/API key fields (keys stay strictly in OS Keyring via `SecretSlot`).
- **Default Language & Full Bilingualism:** `UiLanguage::Vietnamese` (`0`) stays the default so existing Vietnamese test assertions remain valid; `UiLanguage::English` (`1`) switches all 6 Slint windows, tray menu items, and Rust status/error/toast messages live without restart.
- **Working-Tree Preservation:** Preserve all existing uncommitted runtime fixes in `overlay.rs`, `ui_bridge.rs`, `snip-overlay.slint`, `live-controls.slint`, `engine.rs`, `state.rs`, `main.rs`, `lib.rs`, and `live.rs`.
- **Full Verification Gate:** Final merge must pass `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace`, `cargo deny --locked check`, `.tools/bin/slint-viewer.exe --check crates/sts-app/ui/app.slint`, visual screenshot verification, and `scripts/package-windows.ps1`.

---

## Review Focus

1. **Legacy partial `config.toml` & out-of-range `max_ocr_dim`:** A pre-upgrade `config.toml` missing `onboarding_completed`, `backdrop_mode`, `auto_match_font`, `ocr_mode`, `max_ocr_dim` or containing extreme `max_ocr_dim` (`0`, `100`, `99999`) must backfill defaults cleanly without triggering corrupt-backup recovery and clamp `max_ocr_dim` to `640..=2560` (pinned in **Task 1**).
2. **Dark narration boxes abutting white gutters & tall SFX strokes:** `Blur` must never pull outer white page gutters into dark boxes, and `Erase` BFS border protection must drop hollow perimeter frames (`fill_density < 0.24`) without dropping tall solid SFX characters touching top/bottom bounds (pinned in **Task 2**).
3. **Anti-aliased thin dialogue vs thick SFX outline detection:** Thin white text on dark navy (`#171F2C`) with JPEG/ClearType fringes must not receive a thick cartoon halo, whereas large red SFX (`#DC2626`) inside a thick white rim (`#FFFFFF`) must recover red fill + thick white outline cleanly (pinned in **Task 3**).
4. **Malformed / fenced Vision AI JSON OCR payloads:** Markdown ```` ```json ```` fences, trailing explanations, out-of-bounds floats (`-0.05`, `1.2`), or zero-size boxes returned by an LLM must sanitize/clamp cleanly or fail with `TranslateError::InvalidResponse` without panicking (pinned in **Task 4**).
5. **Onboarding skip & anti-self-capture on Home launch:** Skipping/finishing Greeting with no local OCR models must still persist `onboarding_completed = true` and route subsequent hotkey OCR triggers to `FirstRunOcrWindow`, while launching capture from Home must hide `MainWindow` before capturing the screen (pinned in **Task 9**).

---

## File Structure

| File | Action | Responsibility |
|---|---|---|
| `Cargo.toml` | Modify | Add `"Win32_System_Registry"` feature to `windows-sys` workspace dependency. |
| `crates/sts-core/src/types.rs` | Modify | Add `LiveBackdropMode`, `LiveOcrMode`, `FontStyleClass`; add `lines: Vec<PhysicalRect>` on `TextBlock`. |
| `crates/sts-core/src/config.rs` | Modify | Add `onboarding_completed`, `start_minimized_to_tray` to `AppConfig`; add `backdrop_mode`, `auto_match_font`, `ocr_mode`, `max_ocr_dim` + clamping to `LiveTranslateConfig`. |
| `crates/sts-core/src/bubbles.rs` | Modify | Populate `TextBlock.lines` from member `OcrLine.bbox` values during clustering. |
| `crates/sts-core/src/i18n.rs` | Create | Pure-Rust `VI / EN` localized messages for tray items, pack statuses, hotkey warnings, errors, and live/AI statuses. |
| `crates/sts-core/src/backdrop.rs` | Create | CPU mask extraction (`extract_text_masks`), SOR harmonic inpainting (`render_erase_patch`), confined separable blur (`render_blur_patch`). |
| `crates/sts-core/src/typography.rs` | Create | Bimodal cluster + 4-pass erosion depth stroke detector, slant/weight estimator, 4 `FontStyleClass` matcher (`analyze_typography`). |
| `crates/sts-core/src/lib.rs` | Modify | Export `backdrop`, `i18n`, `typography` and new domain enums/helpers. |
| `crates/sts-ocr/src/engine.rs` | Modify | Add `recognize_with_max_dim` (`Triangle` downscale + bbox rescale back to physical frame). |
| `crates/sts-translate/src/vision_ocr.rs` | Create | `VisionOcrBlock`, multimodal JSON OCR+translation prompt builder, fenced JSON parser with coordinate validation/clamping. |
| `crates/sts-translate/src/lib.rs` | Modify | Export `vision_ocr` types/functions. |
| `crates/sts-platform/src/instance.rs` | Modify | Add loopback `127.0.0.1` + `.port` wakeup listener (`bind_wakeup_listener`) and `notify_existing_instance`. |
| `crates/sts-platform/src/tray.rs` | Modify | Add 5th item `TrayCommand::OpenMainWindow`, left-click/double-click tray event handler, `TrayService::set_language(UiLanguage)`. |
| `crates/sts-platform/src/autostart.rs` | Create | Windows `HKCU\...\Run` and Linux XDG `.desktop` autostart synchronization with `--minimized` arg. |
| `crates/sts-platform/src/hotkeys.rs` | Modify | Add `HotkeyRegistrationReport::warning_summary(UiLanguage)` delegating via `sts-core::i18n`. |
| `crates/sts-platform/src/lib.rs` | Modify | Export `autostart`, `TrayCommand::OpenMainWindow`, and `notify_existing_instance`. |
| `crates/sts-app/ui/fonts/*` | Create | Bundle 4 SIL OFL 1.1 Vietnamese-complete TTF fonts (`BeVietnamPro-Bold.ttf`, `Mali-Bold.ttf`, `NotoSerif-Regular.ttf`, `NotoSerif-Italic.ttf`, `PatrickHand-Regular.ttf`, `OFL.txt`). |
| `crates/sts-app/ui/globals.slint` | Modify | Extend `LiveTranslatedBlockRow` (`backdrop-image`, `backdrop-mode`, `font-family`, `font-weight`, `font-italic`, `has-stroke`, `stroke-color`, `stroke-width`), onboarding/Home/HUD `AppState` & `AppActions`, plus reactive `is-english` property. |
| `crates/sts-app/ui/onboarding.slint` | Create | 3-step Greeting UI (`01 Welcome & Profile`, `02 OCR / Vision AI & Style`, `03 Hotkeys & Start`). |
| `crates/sts-app/ui/home-view.slint` | Create | Daily Home launchpad (2 CTA launch cards, readiness chips, quick Live backdrop/font/OCR toggles, replay onboarding link). |
| `crates/sts-app/ui/main-window.slint` | Create | Unified `MainWindow` integrating Greeting overlay (`show-onboarding`) + 6-tab Sidebar (`Home` + 5 Settings tabs) + bottom save/quit bar (`VI / EN`). |
| `crates/sts-app/ui/app.slint` | Modify | Import bundled TTF fonts, export `MainWindow` instead of standalone `SettingsWindow`. |
| `crates/sts-app/ui/settings.slint` | Delete / Archive | Superseded cleanly by `main-window.slint` + `onboarding.slint` + `home-view.slint`. |
| `crates/sts-app/ui/{live-inplace,live-controls,live-panel,snip-overlay,first-run-ocr}.slint` | Modify | Bilingual `VI / EN` bindings; backdrop `Image` + bundled font/outline rendering in `live-inplace`; backdrop cycle & Auto Font pills in `live-controls`; update `open-settings-tab(3)` -> `4`. |
| `crates/sts-app/src/live.rs` | Modify | Wire `backdrop_mode`, `auto_match_font`, `ocr_mode` (`VisionAi` w/ local fallback), `max_ocr_dim`, per-bubble incremental cache, `backdrop`/`typography` patch generation, and bilingual status strings. |
| `crates/sts-app/src/state.rs` | Modify | Add onboarding, Home launch (w/ 160ms hide delay), live quick-pref & HUD cycle/toggle commands, bilingual `UiEvent`s, autostart sync hook, and shifted tab routing. |
| `crates/sts-app/src/ui_bridge.rs` | Modify | Replace `SettingsWindow` with `MainWindow`, bind new `AppActions` & `on_close_requested` hide-to-tray, sync `backdrop-image` + font/stroke fields & live `TrayService::set_language`. |
| `crates/sts-app/src/main.rs` | Modify | Parse `--minimized`, spawn wakeup IPC listener, wire `TrayCommand::OpenMainWindow`, enforce first-run Greeting vs Home vs minimized tray startup logic, reconcile autostart. |
| `crates/sts-app/src/lib.rs` | Modify | Re-export updated `live`/`state`/`ui_bridge` APIs. |
| `scripts/{install-windows,uninstall-windows,package-windows}.ps1` | Create / Modify | Add user-scope Windows installer/uninstaller (shortcuts, ARP registry, Decision 3A check) and include them in `package-windows.ps1` zip output. |

---

### Task 1: Core Types, Config Extensions, Line-Preserving Clustering & `sts-core::i18n`

**Files:**
- Modify: `crates/sts-core/src/types.rs`
- Modify: `crates/sts-core/src/config.rs`
- Modify: `crates/sts-core/src/bubbles.rs`
- Create: `crates/sts-core/src/i18n.rs`
- Modify: `crates/sts-core/src/lib.rs`

**Interfaces:**
- Produces:
  - `sts_core::types::{LiveBackdropMode, LiveOcrMode, FontStyleClass}` and updated `TextBlock { bbox, lines: Vec<PhysicalRect>, text, is_vertical }`.
  - `sts_core::config::{AppConfig { onboarding_completed, start_minimized_to_tray, .. }, LiveTranslateConfig { backdrop_mode, auto_match_font, ocr_mode, max_ocr_dim, .. }, sanitize_max_ocr_dim(u32) -> u32}`.
  - `sts_core::i18n` message helpers accepting `UiLanguage` (`tray_open_main`, `tray_square_to_search`, `tray_live_translate`, `tray_settings`, `tray_quit`, `live_status_blocks`, `live_error_rate_limited`, `pack_status_installed`, `hotkey_warning_prefix`, `first_run_ready`, etc.).

- [ ] **Step 1: Write failing tests in `config.rs`, `bubbles.rs`, and `i18n.rs`**
  - Add `config::tests::backfills_new_onboarding_and_live_upgrade_fields_and_clamps_max_ocr_dim`: verifies partial legacy TOML `[live]\nmax_ocr_dim = 100` (and `0`, `99999`) loads as `ConfigLoadOutcome::Loaded` without backup recovery, backfills `onboarding_completed == false`, `start_minimized_to_tray == false`, `backdrop_mode == LiveBackdropMode::Erase`, `auto_match_font == true`, `ocr_mode == LiveOcrMode::LocalOcr`, and clamps via `sanitize_max_ocr_dim` to `640..=2560` (default `1280`).
  - Add `bubbles::tests::clustered_block_preserves_member_line_bboxes`: asserts `blocks[0].lines` equals the sorted member `OcrLine.bbox` rects.
  - Add `i18n::tests::all_messages_differ_meaningfully_between_vi_and_en`: asserts all tray, status, and error helpers return non-empty strings in both `UiLanguage::Vietnamese` and `UiLanguage::English` with expected key labels (`"Open Square to Search"` vs `"Mở Square to Search"`).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p sts-core`
  - Expected: FAIL (`LiveBackdropMode`, `onboarding_completed`, `i18n`, `lines` undefined).
- [ ] **Step 3: Implement types, config fields, `lines` tracking in `bubbles.rs`, and `sts-core::i18n`**
  - Implement enums in `types.rs` with `#[serde(rename_all = "snake_case")]`.
  - Add `#[serde(default)]` fields & `sanitize_max_ocr_dim(val: u32) -> u32` (`val.clamp(640, 2560)` when `val > 0`, else `1280`) in `config.rs`.
  - Record `members.iter().map(|m| m.bbox).collect()` into `TextBlock.lines` inside `build_text_block` in `bubbles.rs`.
  - Implement pure `sts-core/src/i18n.rs` with `&'static str` / `String` functions for both `UiLanguage::Vietnamese` and `UiLanguage::English`, re-export from `crates/sts-core/src/lib.rs`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo nextest run -p sts-core`
  - Expected: PASS (all existing + new `sts-core` tests green).
- [ ] **Step 5: Commit**
  - Commit message: `feat(core): add onboarding/live config extensions, line preservation, and VI/EN i18n module`

---

### Task 2: CPU Backdrop Engine (`sts-core::backdrop`)

**Files:**
- Create: `crates/sts-core/src/backdrop.rs`
- Modify: `crates/sts-core/src/lib.rs`

**Interfaces:**
- Consumes: `CaptureFrame`, `PhysicalRect`, `TextBlock`, `sample_bubble_background`.
- Produces:
  - `pub struct ExtractedMasks { pub patch_rect: PhysicalRect, pub union_box: PhysicalRect, pub core_mask: Vec<bool>, pub erase_mask: Vec<bool>, pub erase_band_mask: Vec<bool> }`
  - `pub struct BackdropPatch { pub rect: PhysicalRect, pub width: u32, pub height: u32, pub rgba: Vec<u8> }`
  - `pub fn extract_text_masks(frame: &CaptureFrame, lines: &[PhysicalRect]) -> Option<ExtractedMasks>`
  - `pub fn render_erase_patch(frame: &CaptureFrame, lines: &[PhysicalRect]) -> Option<(BackdropPatch, ExtractedMasks)>`
  - `pub fn render_blur_patch(frame: &CaptureFrame, lines: &[PhysicalRect], border_bg: [u8; 4]) -> Option<(BackdropPatch, ExtractedMasks)>`

- [ ] **Step 1: Write failing unit tests in `crates/sts-core/src/backdrop.rs`**
  - `erase_patch_removes_dark_text_on_gradient_and_preserves_tall_sfx`: constructs a synthetic `CaptureFrame` with gradient sky + tall red/white `"BOOOOM!!"` pixels touching line top/bottom; asserts `core_mask` preserves tall SFX glyphs (not dropped as hollow border) and `render_erase_patch` reduces ink residual within masked region close to neighboring sky pixels.
  - `blur_patch_confines_sampling_inside_dark_box_next_to_white_gutter`: constructs a white page (`255,255,255`) containing a dark `#171F2C` narration box with white text inside (`2px` from box edge); asserts `render_blur_patch` output pixels inside `union_box` keep luminance `< 80` (no white gutter fog bleeding inward) and obscure original high-contrast text edges.
  - `bfs_filter_drops_thin_hollow_box_border_touching_edges`: verifies a 2px hollow frame around a line rect with `fill_density < 0.24` is excluded from `core_mask`.
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-core backdrop::tests`
  - Expected: FAIL (`backdrop` module not found).
- [ ] **Step 3: Implement `crates/sts-core/src/backdrop.rs` and export from `lib.rs`**
  - Match the verified prototype math: `14px` padded patch; `5px` top/bottom/left/right median border strips; bilinear interpolation `(0.55 * v + 0.45 * h)`; adaptive RGB distance threshold `clamp(22.0 + edge_diff * 0.14, 22.0, 42.0)`; hollow-frame BFS drop (`fill_density < 0.24`); `2-3px` mask dilation clamped inside padded line bands (`erase_band_mask`); directional nearest-clean seed + 60-iter SOR ($\omega = 1.65$) for `render_erase_patch`; `union_box`-confined 3-pass sliding-window separable box blur (`radius = clamp((avg_h * 0.30).round(), 8, 18)`) + 28% `border_bg` stabilization + 2-pass `5x5` feathered mask alpha composite for `render_blur_patch`. Enforce zero `.unwrap()` / `.expect()`.
- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo nextest run -p sts-core`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - Commit message: `feat(core): add CPU harmonic inpainting and confined frosted blur backdrop engine`

---

### Task 3: Auto Font Matching & Bimodal Stroke Detection (`sts-core::typography`)

**Files:**
- Create: `crates/sts-core/src/typography.rs`
- Modify: `crates/sts-core/src/lib.rs`

**Interfaces:**
- Consumes: `CaptureFrame`, `PhysicalRect`, `FontStyleClass`, `ExtractedMasks` (`backdrop`).
- Produces:
  - `pub struct TypographyProfile { pub text_rgba: [u8; 4], pub has_stroke: bool, pub stroke_rgba: [u8; 4], pub stroke_width_px: f32, pub weight: u16, pub italic: bool, pub style_class: FontStyleClass, pub initial_font_px: f32, pub all_caps_hint: bool }`
  - `pub fn analyze_typography(frame: &CaptureFrame, lines: &[PhysicalRect], masks: &ExtractedMasks, border_bg: [u8; 4]) -> TypographyProfile`
  - `pub fn is_all_caps_text(text: &str) -> bool`

- [ ] **Step 1: Write failing unit tests in `crates/sts-core/src/typography.rs`**
  - `separates_thick_red_sfx_fill_and_white_outline_without_false_positive_on_thin_text`:
    - Case A: synthetic `88px` line height frame drawing thick white halo (`5px`, `[255,255,255]`) + inner red block stem (`8px` wide, `[220,38,38]`) on sunset `[155,85,115]` → asserts `has_stroke == true`, `text_rgba` is red-dominant (`R > 180, G < 90`), `stroke_rgba` is bright white (`> 220`), `stroke_width_px >= 4.0`, `style_class == FontStyleClass::BoldDisplay`.
    - Case B: synthetic `32px` line height frame drawing `2px` white glyphs (`[250,250,252]`) with `1px` anti-aliased ClearType fringe on dark navy `[23,31,44]` → asserts `has_stroke == false` and `text_rgba` luminance `> 220`.
    - Case C: slanted vertical-moment glyphs on warm cream `[252,245,220]` → asserts `italic == true` and `style_class == FontStyleClass::SerifNarration`.
  - `detects_all_caps_latin_hint`: asserts `is_all_caps_text("I SUPPOSE THIS.") == true` and `is_all_caps_text("Wait a second") == false`.
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-core typography::tests`
  - Expected: FAIL (`typography` module not found).
- [ ] **Step 3: Implement `crates/sts-core/src/typography.rs` and export from `lib.rs`**
  - Compute 4-pass erosion depth (`1..=4`) over `masks.core_mask`; extract primary peak cluster `cA` (`d >= 0.78 * max_d`); extract secondary off-segment / luminance-overshoot cluster `cB` (`d_cA >= 95`, `d_bg >= 65`, `perp_dist >= 48 || lum_outside`); require `sec_count >= max(45, 12% of ink)`; assign deeper mean-depth cluster to `text_rgba` and shallower rim to `stroke_rgba`; scale `stroke_width_px` cleanly for `thick_sfx` vs thin contours; classify slant/stroke-ratio into `FontStyleClass` with WCAG contrast fallback (`>= 3.6` when `!has_stroke`).
- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo nextest run -p sts-core`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - Commit message: `feat(core): add bimodal typography analysis and SFX outline detection`

---

### Task 4: Adaptive OCR Downscaling (`sts-ocr`) & Vision AI OCR JSON Parser (`sts-translate`)

**Files:**
- Modify: `crates/sts-ocr/src/engine.rs`
- Create: `crates/sts-translate/src/vision_ocr.rs`
- Modify: `crates/sts-translate/src/lib.rs`

**Interfaces:**
- Consumes: `CaptureFrame`, `PhysicalRect`, `ReadingDirection`, `TextBlock`, `VisionAiProvider`, `TranslateError`.
- Produces:
  - `OcrEngine::recognize_with_max_dim(&self, frame: &CaptureFrame, pack: OcrLanguagePack, tier: OcrModelTier, max_dim: Option<u32>) -> BoxFuture<'a, Result<Vec<OcrLine>, OcrError>>` (default method calling `recognize`), plus concrete downscaling implementation in `OarOcrEngine` & `IdleManagedOcrEngine` (`rescale_ocr_lines`).
  - `sts_translate::vision_ocr::{VisionOcrBlock, build_vision_ocr_prompt, parse_vision_ocr_response(raw: &str, frame_w: u32, frame_h: u32) -> Result<Vec<(TextBlock, String)>, TranslateError>}`.

- [ ] **Step 1: Write failing tests in `sts-ocr/src/engine.rs` and `sts-translate/src/vision_ocr.rs`**
  - `engine::tests::downscale_prep_and_bbox_rescale_preserve_original_coordinates`: `2560x1440` frame with `max_dim = Some(1280)` scales down to `1280x720`, and rescaling `OcrLine { bbox: (100, 50, 200, 40) }` maps cleanly back to `(200, 100, 400, 80)` within rounding tolerance; frames `<= max_dim` undergo no resize.
  - `vision_ocr::tests::parses_clean_and_markdown_fenced_json_and_clamps_oob_boxes` + `rejects_unparseable_payload_without_panic`: tests plain JSON array, ```` ```json ```` fenced + preamble chatter, OOB coords (`x=-0.05`, `w=1.2`), and invalid non-JSON returning `Err(TranslateError::InvalidResponse(_))`.
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-ocr && cargo test -p sts-translate vision_ocr`
  - Expected: FAIL (`recognize_with_max_dim` and `vision_ocr` missing).
- [ ] **Step 3: Implement OCR downscaling helper & `vision_ocr.rs`**
  - In `sts-ocr/src/engine.rs`: implement `downscale_rgb_if_needed(rgb, max_dim) -> (RgbImage, f32, f32)` using `image::imageops::FilterType::Triangle`, scale detected `OcrLine.bbox` back to original frame pixels cleanly; implement `recognize_with_max_dim` on both `OarOcrEngine` and `IdleManagedOcrEngine`.
  - In `sts-translate/src/vision_ocr.rs`: define `VisionOcrBlock`, `build_vision_ocr_prompt(source_lang, target_lang, direction)`, and `parse_vision_ocr_response` extracting JSON array slice (`[`..`]`), clamping normalized rects to `[0.0, 1.0]`, filtering empty translations/zero areas, and constructing `TextBlock` with `lines: vec![bbox]`.
- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo nextest run -p sts-ocr -p sts-translate`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - Commit message: `feat(ocr,translate): add adaptive OCR downscaling and Vision AI JSON OCR parser`

---

### Task 5: Desktop Lifecycle Platform Services (`sts-platform` + `Cargo.toml`)

**Files:**
- Modify: `Cargo.toml`
- Modify: `crates/sts-platform/src/instance.rs`
- Modify: `crates/sts-platform/src/tray.rs`
- Create: `crates/sts-platform/src/autostart.rs`
- Modify: `crates/sts-platform/src/hotkeys.rs`
- Modify: `crates/sts-platform/src/lib.rs`

**Interfaces:**
- Consumes: `sts_core::types::UiLanguage`, `sts_core::i18n`.
- Produces:
  - `SingleInstanceGuard::bind_wakeup_listener(&self) -> Result<Option<std::net::TcpListener>, PlatformError>`
  - `sts_platform::instance::notify_existing_instance(lock_path: &Path) -> bool` (sends `"STS_WAKE_V1\n"` with 300ms timeout)
  - `TrayCommand::OpenMainWindow` + `TrayService::new_with_language(tx, lang: UiLanguage)` + `TrayService::set_language(&self, lang: UiLanguage)` + tray click forwarding via `TrayIconEvent::set_event_handler`
  - `sts_platform::autostart::sync_autostart(enabled: bool, exe_path: &Path) -> Result<(), PlatformError>` (+ testable dir/registry helpers)
  - `HotkeyRegistrationReport::warning_summary(&self, lang: UiLanguage) -> Option<String>`

- [ ] **Step 1: Write failing tests in `instance.rs`, `tray.rs`, `autostart.rs`, and `hotkeys.rs`**
  - `instance::tests::wakeup_ipc_delivers_token_to_primary_listener`: acquires `SingleInstanceGuard`, binds wakeup listener, calls `notify_existing_instance(&lock_path)` on a second thread, verifies primary accepts `"STS_WAKE_V1"` packet and returns `true`, and verifies dropping guard cleans up cleanly.
  - `tray::tests::maps_all_five_tray_menu_ids_and_formats_bilingual_labels`: verifies `MENU_ID_OPEN_MAIN -> TrayCommand::OpenMainWindow` and checks VI vs EN item labels from `sts_core::i18n`.
  - `autostart::tests::sync_xdg_autostart_writes_minimized_desktop_entry_and_removes_when_disabled`: tests desktop-entry / command-line formatting `"\"<exe>\" --minimized"` creation and clean deletion.
  - `hotkeys::tests::warning_summary_supports_english_and_vietnamese`.
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-platform`
  - Expected: FAIL (`OpenMainWindow`, `bind_wakeup_listener`, `autostart`, `warning_summary` missing).
- [ ] **Step 3: Implement `Cargo.toml` feature + `sts-platform` lifecycle modules**
  - Add `"Win32_System_Registry"` to `windows-sys` features in root `Cargo.toml`.
  - Implement `port_path_for(lock_path)` + TCP loopback `"STS_WAKE_V1\n"` IPC in `instance.rs` (cleaning up `.port` file on `Drop`).
  - Store all 5 `MenuItem` handles (`open_main_item`, `square_item`, `live_item`, `settings_item`, `quit_item`) inside `TrayService` so `set_language(lang: UiLanguage)` updates menu strings cleanly without rebuilding the icon; install `TrayIconEvent::set_event_handler` on Windows/Linux forwarding left click up / double-click to `TrayCommand::OpenMainWindow`.
  - Implement `autostart.rs` (`Win32` `RegSetValueExW` / `RegDeleteValueW` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SquareToSearch` on Windows; XDG `.desktop` file on Linux).
  - Add `warning_summary(lang: UiLanguage)` in `hotkeys.rs`.
- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo nextest run -p sts-platform`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - Commit message: `feat(platform): add wakeup IPC, bilingual clickable tray, and OS autostart sync`

---

### Task 6: Upgraded Live Translate Pipeline (`crates/sts-app/src/live.rs`)

**Files:**
- Modify: `crates/sts-app/src/live.rs`

**Interfaces:**
- Consumes: `sts_core::{backdrop, typography, i18n}`, `sts_ocr::engine::OcrEngine::recognize_with_max_dim`, `sts_translate::{Translator, VisionAiProvider, vision_ocr}`.
- Produces:
  - Extended `LiveLoopConfig` (`backdrop_mode: LiveBackdropMode`, `auto_match_font: bool`, `ocr_mode: LiveOcrMode`, `max_ocr_dim: u32`, `ui_language: UiLanguage`).
  - Extended `LiveRenderedBlock` (`backdrop_patch: Option<BackdropPatch>`, `backdrop_mode: LiveBackdropMode`, `style_class: FontStyleClass`, `weight: u16`, `italic: bool`, `has_stroke: bool`, `stroke_rgba: [u8; 4]`, `stroke_width: f32`).
  - `spawn_live_session(..., vision_ai: Option<Arc<dyn VisionAiProvider>>, ui_tx: UnboundedSender<UiEvent>) -> LiveSessionHandle`.
  - `LiveSessionHandle::update_render_prefs(&self, backdrop_mode: LiveBackdropMode, auto_match_font: bool)` (via a `watch` channel) triggers immediate re-rendering of the last cached `(CaptureFrame, Vec<(TextBlock, String)>)` without waiting for another capture diff or re-OCR.

- [ ] **Step 1: Write failing tests in `crates/sts-app/src/live.rs`**
  - `live_pipeline_uses_incremental_cache_on_identical_bubble_crop`: runs stub OCR returning 1 text line across two frames where pixels only change outside the bubble; verifies `CountingTranslator.calls == 1` (second frame skips redundant translate API call).
  - `vision_ocr_mode_single_pass_renders_without_calling_local_ocr_or_translator`: uses `LiveOcrMode::VisionAi` with mock `VisionAiProvider` returning structured JSON; verifies `EmptyOcr` & `CountingTranslator` receive `0` calls while emitting `UiEvent::LiveBlocksUpdated` with 1 translated block.
  - `unconfigured_vision_ocr_falls_back_gracefully_with_status_notice`: verifies `vision_ai: None` falls back cleanly without crashing and emits bilingual fallback notice/error.
  - Update existing `live::tests::textless_page_emits_empty_blocks...` call signature for `vision_ai: None`.
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-app live::tests`
  - Expected: FAIL (`spawn_live_session` signature / `LiveRenderedBlock` fields missing).
- [ ] **Step 3: Implement upgraded Live pipeline in `crates/sts-app/src/live.rs`**
  - Add per-session `HashMap<u64, CachedBubbleRender>` (quantized bbox key + crop `64-bit` pixel signature + config tuple) capping at 128 entries to bound memory.
  - Branch cleanly between `LiveOcrMode::LocalOcr` (`recognize_with_max_dim(..., Some(config.max_ocr_dim))` + `cluster_ocr_lines` + `translator.translate`) and `LiveOcrMode::VisionAi` (downscaled PNG + `vision_ai.ask` + `parse_vision_ocr_response`, falling back to `LocalOcr` + notice if `vision_ai.is_none()`).
  - Run `backdrop::render_erase_patch` / `backdrop::render_blur_patch` and `typography::analyze_typography` when `backdrop_mode != SolidFill` or `auto_match_font == true`; preserve all-caps hint when `is_all_caps_text(&block.text)`. Retain the latest settled `(CaptureFrame, Vec<(TextBlock, String)>)` inside the session loop so `update_render_prefs` re-renders `LiveBlocksUpdated` immediately upon HUD toggle. Use `sts_core::i18n` for all emitted Live status/error strings in `config.ui_language`.
- [ ] **Step 4: Run tests to verify pass**
  - Run: `cargo nextest run -p sts-app live::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - Commit message: `feat(live): integrate backdrop inpaint/blur, auto typography, bubble cache, and Vision AI OCR`

---

### Task 7: Bundled Vietnamese OFL Fonts & Bilingual Overlay Windows (`ui/` Slint)

**Files:**
- Create: `crates/sts-app/ui/fonts/BeVietnamPro-Bold.ttf`, `Mali-Bold.ttf`, `NotoSerif-Regular.ttf`, `NotoSerif-Italic.ttf`, `PatrickHand-Regular.ttf`, `OFL.txt`
- Modify: `crates/sts-app/ui/app.slint`
- Modify: `crates/sts-app/ui/globals.slint`
- Modify: `crates/sts-app/ui/live-inplace.slint`
- Modify: `crates/sts-app/ui/live-controls.slint`
- Modify: `crates/sts-app/ui/live-panel.slint`
- Modify: `crates/sts-app/ui/snip-overlay.slint`
- Modify: `crates/sts-app/ui/first-run-ocr.slint`

**Interfaces:**
- Produces in `globals.slint`:
  - `LiveTranslatedBlockRow` fields: `backdrop-image: image`, `backdrop-mode: string`, `font-family: string`, `font-weight: int`, `font-italic: bool`, `has-stroke: bool`, `stroke-color: color`, `stroke-width: length`.
  - `AppState` properties: `show-onboarding: bool`, `onboarding-step: int`, `onboarding-profile: string`, `is-english: bool` (`false` default), `start-minimized-to-tray: bool`, `live-backdrop-mode-index: int`, `live-auto-match-font: bool`, `live-ocr-mode-index: int`, `live-max-ocr-dim-index: int`, `live-backdrop-mode-id: string`, `hotkey-status-summary: string`, `ocr-readiness-summary: string`, `ai-readiness-summary: string`.
  - `AppActions` callbacks: `complete-onboarding(bool)`, `apply-onboarding-profile(string)`, `reopen-onboarding()`, `launch-square-to-search()`, `launch-live-translate()`, `update-live-quick-prefs(int, bool, int)`, `live-cycle-backdrop()`, `live-toggle-auto-font()`, `quit-app()`.

- [ ] **Step 1: Obtain & verify the 4 SIL OFL 1.1 Vietnamese TTF fonts under `crates/sts-app/ui/fonts/`**
  - Download/place genuine `BeVietnamPro-Bold.ttf`, `Mali-Bold.ttf`, `NotoSerif-Regular.ttf`, `NotoSerif-Italic.ttf`, `PatrickHand-Regular.ttf` plus `OFL.txt` (verify each is non-empty valid SFNT TTF supporting Vietnamese glyphs).
- [ ] **Step 2: Import fonts in `app.slint` and extend `globals.slint`**
  - Add `import "./fonts/...ttf";` at top of `crates/sts-app/ui/app.slint`.
  - Add all new `LiveTranslatedBlockRow`, `AppState`, and `AppActions` entries cleanly in `globals.slint` (preserving all existing identifiers so compilation stays continuous until Task 8 swaps `SettingsWindow` -> `MainWindow`).
- [ ] **Step 3: Upgrade `live-inplace.slint` & `live-controls.slint`**
  - In `live-inplace.slint`: render `Image { source: block.backdrop-image; image-fit: fill; }` inside the clipped container when `block.backdrop-mode != "solid-fill" && block.backdrop-image.width > 0`, keeping solid rounded `Rectangle` fallback otherwise; bind `font-family`, `font-weight`, `font-italic`; render crisp 8-compass-offset outline `Text` layer in `block.stroke-color` (`offset = clamp(block.stroke-width, 0.8px, 3.2px)`) behind main `Text` when `block.has-stroke`.
  - In `live-controls.slint`: localize all HUD buttons/pills via `AppState.is-english` and add compact `LivePillButton` toggles for backdrop (`Erase`/`Blur`/`Solid` ↔ `Tẩy chữ`/`Làm mờ`/`Phẳng`) calling `AppActions.live-cycle-backdrop()` and `Font` calling `AppActions.live-toggle-auto-font()`.
- [ ] **Step 4: Localize `live-panel.slint`, `snip-overlay.slint`, and `first-run-ocr.slint` (`VI / EN`) and fix `open-settings-tab` index**
  - Bind every user-visible string across all 3 files to `AppState.is-english ? "..." : "..."`.
  - Update `"Mở Settings → Dịch & AI"` / `"Open Settings → Translate & AI"` in `live-panel.slint` (and `snip-overlay.slint`'s unconfigured AI shortcut) from `open-settings-tab(3)` to `open-settings-tab(4)` so it opens Tab `4` (`Dịch & AI`).
- [ ] **Step 5: Verify Slint compilation**
  - Run: `.tools/bin/slint-viewer.exe --check crates/sts-app/ui/app.slint`
  - Expected: Exit 0 with zero Slint compiler diagnostics.
- [ ] **Step 6: Commit**
  - Commit message: `feat(ui): bundle Vietnamese OFL fonts and add bilingual VI/EN overlay windows`

---

### Task 8: Unified `MainWindow`, 3-Step Greeting Screen & Home Hub (`ui/`)

**Files:**
- Create: `crates/sts-app/ui/onboarding.slint`
- Create: `crates/sts-app/ui/home-view.slint`
- Create: `crates/sts-app/ui/main-window.slint`
- Modify: `crates/sts-app/ui/app.slint`
- Delete: `crates/sts-app/ui/settings.slint` (after migrating all 5 Settings tabs cleanly into `main-window.slint`)

**Interfaces:**
- Consumes: `AppState`, `AppActions`, `Theme`, `ModelPackRow` from `globals.slint`.
- Produces: `export component MainWindow inherits Window` (exported in `crates/sts-app/ui/app.slint`).

- [ ] **Step 1: Create `onboarding.slint` (`export component OnboardingView`)**
  - Focused 3-step Greeting flow (`AppState.onboarding-step == 0..=2`), full bilingual `VI / EN`, top step pills + `"Bỏ qua" / "Skip"` button:
    - Step 0: UI language toggle (`Tiếng Việt` / `English`, immediately updating `ui-language-index` & `is-english`), 2 profile cards (*Manga / Manhwa* vs *Web & Documents*) invoking `AppActions.apply-onboarding-profile(...)`.
    - Step 1: Switchable **Local PP-OCRv5 (Offline)** card (inline `"Tải ngay"` / live progress / green installed badge) & **Vision AI API (Optional)** card (provider selector + Keyring key save), plus Backdrop mode pills (`Tẩy chữ` / `Làm mờ` / `Hộp phẳng`) and `Auto Match Font` switch.
    - Step 2: 3-hotkey cheatsheet (`Ctrl+Shift+S`, `T`, `H`), `Khởi động cùng hệ thống` (`autostart-enabled`) + `Thu nhỏ về khay hệ thống` (`start-minimized-to-tray`) switches, and 2 CTAs calling `AppActions.complete-onboarding(false)` and `AppActions.complete-onboarding(true)`.
- [ ] **Step 2: Create `home-view.slint` (`export component HomeView`)**
  - Bilingual Home hub:
    - 2 large action cards: *Quét vùng màn hình* (`AppActions.launch-square-to-search()`) and *Live Translate* (`AppActions.launch-live-translate()` / `AppActions.live-stop()` when active).
    - System readiness strip (`ocr-readiness-summary`, `ai-readiness-summary`, `hotkey-status-summary`).
    - Quick Live customization card (`live-backdrop-mode-index`, `live-auto-match-font`, `live-ocr-mode-index`) firing `AppActions.update-live-quick-prefs(...)`.
    - `"Mở lại hướng dẫn ban đầu"` / `"Replay welcome guide"` link calling `AppActions.reopen-onboarding()`.
- [ ] **Step 3: Create `main-window.slint` (`export component MainWindow`)**
  - If `AppState.show-onboarding` → renders `OnboardingView` full-window.
  - Otherwise renders 6-tab Sidebar (`0 = Home`, `1 = General`, `2 = Live Translate`, `3 = OCR & Models`, `4 = Translate & AI`, `5 = Visual Search`) + subtle `"Thoát app" / "Quit"` sidebar button (`AppActions.quit-app()`), `HomeView` on Tab 0, migrated & fully bilingual `VI / EN` Settings Tabs `1..=5` (with new fields in Tab 1 `start_minimized_to_tray` + replay greeting button and Tab 2 `backdrop_mode`, `auto_match_font`, `ocr_mode`, `max_ocr_dim`), and bottom `"Lưu cài đặt"` bar visible on Tabs `1..=5`.
- [ ] **Step 4: Wire `app.slint` & remove `settings.slint`**
  - Update `crates/sts-app/ui/app.slint` to `export { MainWindow } from "main-window.slint";`, remove `crates/sts-app/ui/settings.slint`.
- [ ] **Step 5: Verify Slint compilation & visual layout preview**
  - Run: `.tools/bin/slint-viewer.exe --check crates/sts-app/ui/app.slint` and capture `--screenshot` + `--load-data` renders of `MainWindow` (Greeting Steps 0–2, Home tab, Settings in both VI and EN) to visually inspect zero clipping, zero overlap, and clean contrast.
- [ ] **Step 6: Commit**
  - Commit message: `feat(ui): build unified MainWindow with 3-step Greeting screen and Home hub`

---

### Task 9: App Controller State, UI Bridge & Startup Lifecycle (`crates/sts-app/src/`)

**Files:**
- Modify: `crates/sts-app/src/state.rs`
- Modify: `crates/sts-app/src/ui_bridge.rs`
- Modify: `crates/sts-app/src/main.rs`
- Modify: `crates/sts-app/src/lib.rs`

**Interfaces:**
- Consumes: Tasks 1–8 (`AppConfig`, `i18n`, `LiveLoopConfig`, `TrayService::set_language`, `sync_autostart`, `bind_wakeup_listener`, `notify_existing_instance`, `MainWindow`).
- Produces:
  - `UiWindows { snip_overlay, first_run_ocr, main_window: MainWindow, live_inplace, live_panel, live_controls }`.
  - New `AppCommand` variants: `ShowMainWindow(Option<i32>)`, `HideMainWindow`, `CompleteOnboarding { launch_snip: bool, updated_config: AppConfig }`, `ApplyOnboardingProfile { profile: String }`, `ReopenOnboarding`, `LaunchSquareToSearch`, `LaunchLiveTranslate`, `UpdateLiveQuickPrefs { backdrop_mode, auto_match_font, ocr_mode }`, `CycleLiveBackdropMode`, `ToggleLiveAutoMatchFont`.
  - New `UiEvent` variants: `ShowMainWindow { tab: Option<i32>, onboarding: bool }`, `HideMainWindow`, `LiveQuickPrefsUpdated { config: AppConfig }`, `UpdateTrayLanguage(UiLanguage)`.
  - Optional `AutostartSyncer` callback hook cleanly decoupling OS Registry writes in headless unit tests.

- [ ] **Step 1: Write failing tests in `crates/sts-app/src/state.rs` and `ui_bridge.rs`**
  - `state::tests::completing_or_skipping_onboarding_persists_flag_and_never_reopens_on_next_boot`: simulates first run (`onboarding_completed = false`), dispatches `CompleteOnboarding { launch_snip: false, ... }`, verifies `config.toml` saves `onboarding_completed == true`, `UiEvent::ShowMainWindow { onboarding: false, .. }` emits, and subsequent `TriggerSquareToSearch` when no OCR model is installed still triggers `ShowFirstRunOcrModal` fallback cleanly while `RunVisualSearch` works immediately.
  - `state::tests::home_launch_hides_main_window_before_capturing_screen`: asserts `UiEvent::HideMainWindow` arrives BEFORE `capturer.capture_active_monitor` is invoked.
  - `state::tests::live_cycle_backdrop_and_toggle_autofont_update_config_and_active_live_overlay`: tests `CycleLiveBackdropMode` (`Erase -> Blur -> SolidFill -> Erase`) and `ToggleLiveAutoMatchFont`, verifying config persistence + `UiEvent::LiveQuickPrefsUpdated`.
  - `ui_bridge::tests::config_roundtrip_preserves_new_main_window_and_live_upgrade_fields`: verifies `apply_config_to_app_state` <-> `read_config_from_app_state` round-trip including `is_english`, `backdrop_mode`, `auto_match_font`, `ocr_mode`, `max_ocr_dim`, `start_minimized_to_tray`, plus `live_blocks_to_rows` populating font/stroke/`SharedPixelBuffer` backdrop image.
  - Update existing `SettingsTab` assertion (`OpenSettingsTab(3)` -> `4` for Ask AI unconfigured).
- [ ] **Step 2: Run tests to verify failure**
  - Run: `cargo test -p sts-app`
  - Expected: FAIL (`MainWindow`, new `AppCommand`/`UiEvent` variants, `AutostartSyncer` missing).
- [ ] **Step 3: Implement `state.rs`, `ui_bridge.rs`, `main.rs`, and `lib.rs`**
  - In `state.rs`: handle all new `AppCommand`s, emit `UiEvent`s using `sts_core::i18n` for active `self.config.ui_language`, compute `ocr_readiness_summary` / `ai_readiness_summary`, sleep `160ms` after `UiEvent::HideMainWindow` before capturing screen on Home triggers, invoke `AutostartSyncer` when `autostart` changes, pass `self.vision_ai.clone()` + `self.config` upgrade fields into `spawn_live_session`, call `live_handle.update_render_prefs(...)` immediately on HUD cycle/toggle, and restart active Live session when OCR/translation settings change on Save.
  - In `ui_bridge.rs`: replace `SettingsWindow` with `MainWindow`, set `on_close_requested` → `hide()` + `HideWindow`, wire `TrayLanguageUpdater` (`TrayService::set_language`) callback cleanly on `UiEvent::UpdateTrayLanguage`, map `LiveRenderedBlock` (`backdrop_patch`, `style_class`, stroke) into `LiveTranslatedBlockRow`, map `LiveDisplayMode`/`LiveBackdropMode`/`LiveOcrMode`/`max_ocr_dim` indices, and focus `MainWindow` cleanly via `WinitWindowAccessor`.
  - In `main.rs`: parse `--minimized`, bind wakeup IPC TCP listener forwarding `"STS_WAKE_V1"` → `AppCommand::ShowMainWindow(Some(0))`, map `TrayCommand::OpenMainWindow` → `AppCommand::ShowMainWindow(Some(0))` and `TrayCommand::OpenSettings` → `AppCommand::OpenSettingsTab(1)`, show `MainWindow` on startup according to `!onboarding_completed || !(args_minimized || start_minimized_to_tray)`, reconcile autostart if enabled.
- [ ] **Step 4: Run workspace tests & clippy to verify pass**
  - Run: `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo nextest run --workspace`
  - Expected: All workspace tests pass with zero warnings.
- [ ] **Step 5: Commit**
  - Commit message: `feat(app): wire unified MainWindow, Greeting onboarding, wakeup IPC, and upgraded Live state`

---

### Task 10: Windows User-Scope Installer, Packaging & Full Visual/Gate Verification

**Files:**
- Create: `scripts/install-windows.ps1`
- Create: `scripts/uninstall-windows.ps1`
- Modify: `scripts/package-windows.ps1`

**Interfaces:**
- Consumes: `target\release\sts-app.exe`, `DirectML.dll`, `README.md`.
- Produces: User-scope install under `%LOCALAPPDATA%\Programs\SquareToSearch` (Start Menu & Desktop shortcuts, ARP uninstall entry, zero UAC, Decision 3A zero-CUDA validation) + updated `dist\square-to-search-windows-x64.zip` + `.sha256`.

- [ ] **Step 1: Write `scripts/install-windows.ps1` and `scripts/uninstall-windows.ps1`**
  - `install-windows.ps1`: accepts `-SourceDir`, `-InstallDir` (default `$env:LOCALAPPDATA\Programs\SquareToSearch`), `-NoDesktopShortcut`, `-Launch`; validates zero CUDA DLLs (`cuda|cudnn|cublas|...`); stops running `sts-app.exe` gracefully; copies dereferenced `sts-app.exe`, `DirectML.dll`, `README.md`, `uninstall-windows.ps1`; creates Start Menu `.lnk` + Desktop `.lnk` via `WScript.Shell`; registers `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch`; optionally launches `sts-app.exe` right into Greeting Screen.
  - `uninstall-windows.ps1`: accepts `-KeepConfig`; stops running `sts-app.exe`; clears `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SquareToSearch`, ARP registry entry, Start Menu & Desktop shortcuts, and installed files (preserving or removing `%APPDATA%\square-to-search` per flag).
- [ ] **Step 2: Update `scripts/package-windows.ps1`**
  - Copy `scripts/install-windows.ps1` and `scripts/uninstall-windows.ps1` into `dist\staging\square-to-search-windows-x64` alongside `sts-app.exe`, `DirectML.dll`, `README.md` before `Compress-Archive` + `.sha256` generation.
- [ ] **Step 3: Run full release build, packaging & installer dry-run**
  - Run: `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo nextest run --workspace && cargo deny --locked check && pwsh -File scripts/package-windows.ps1` (or `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-windows.ps1`).
  - Test `scripts/install-windows.ps1 -InstallDir "$env:TEMP\sts-install-smoke"` and `uninstall-windows.ps1` cleanup (verifying zero CUDA DLLs, valid EXE, shortcuts/registry logic cleanly without polluting user's permanent path unless tested & cleaned up).
- [ ] **Step 4: Visual UI verification via launched app + `agent-desktop screenshot` (or `slint-viewer --screenshot`)**
  - Start freshly built release `sts-app.exe` (with isolated or first-run state) and capture/inspect:
    1. Greeting Steps 0, 1, 2 (`MainWindow` in both Vietnamese and English).
    2. Home tab (`Tab 0`) and Settings tabs (`Tabs 1..5`).
    3. Triggered overlay (`SnipOverlayWindow` / `LiveControlsWindow` / `LiveInPlaceWindow` or `live_smoke` visual confirmation).
  - Fix any visual clipping, alignment, contrast, or copy defects revealed by screenshot inspection, then re-run affected tests once after the final edit.
- [ ] **Step 5: Final verification & commit**
  - Ensure all quality gates pass cleanly after any final visual tweak and commit packaging/scripts (`feat(packaging): add user-scope Windows installer and update portable release bundle`).
