# Design Specification: Complete Desktop GUI, First-Install Greeting Screen & Live Translate Core Upgrade

**Date:** 2026-11-25  
**Repo:** `square-to-search` (`c:\Users\epicg\Downloads\Square to search`)  
**Status:** Ready for user approval (builder-checked)  
**Selected Scope:** Package A (Full Desktop GUI + Onboarding + Full Bilingual VI/EN + Live Translate Core Upgrade + Windows Installer) · Architecture 1 (Unified `MainWindow` with Home, 5 Settings tabs, and Integrated 3-Step Greeting)

---

## 1. Intent & Why

Currently `square-to-search` launches silently into the system tray (`main.rs`), shows no main landing window when the user double-clicks `sts-app.exe` or relaunches the app while an instance is already running (`SingleInstanceGuard` exits silently), has no guided first-install welcome/setup flow (`FirstRunOcrWindow` only pops up lazily when OCR fails due to missing models), and renders Live Translate translations in `LiveInPlaceWindow` using semi-transparent flat colored rectangles with a single system font (`Segoe UI`).

The goal of this design is to turn `square-to-search` into a complete, polished desktop application:
1. **Approachable from the first launch:** On first install (`onboarding_completed = false`), opening the app presents a clean **3-step Greeting Screen** to pick UI language & reading profile, install local PP-OCRv5 or configure Vision AI API, choose backdrop replacement & auto font matching, and inspect the 3 global shortcuts.
2. **Usable by mouse or hotkey every day:** Normal launches open a unified **Main Window** combining a **Trang chủ (Home)** quick-launch/status hub with all 5 Settings tabs (`Chung`, `Live Translate`, `OCR & Models`, `Dịch & AI`, `Tìm ảnh`). Clicking the tray icon or re-launching the exe brings `MainWindow` to the foreground; closing (`X`) minimizes to tray cleanly.
3. **High-craft comic/manga Live Translate core:** Integrates the prototype-verified **Phương án 1 + Vision AI API OCR** pipeline directly into Rust/Slint — adaptive OCR downscaling, per-bubble incremental frame caching, CPU **Tẩy chữ (Harmonic Inpainting)** and **Làm mờ (Separable Frosted Blur)** backdrop modes, automatic Vietnamese font & stroke-outline matching across 4 bundled OFL font families, HUD toggles on `LiveControlsWindow`, and optional multimodal Vision AI API OCR.
4. **Complete Windows user-scope distribution:** Preserves the portable zero-CUDA `.zip` bundle (`scripts/package-windows.ps1`) and adds a 1-click user-scope Windows installer/uninstaller (`scripts/install-windows.ps1`) with Start Menu & Desktop shortcuts and Add/Remove Programs registration without requiring UAC admin elevation.

> **Working-tree preservation:** This work builds directly on top of the existing uncommitted runtime fixes in `crates/sts-platform/src/overlay.rs`, `crates/sts-app/src/{lib,live,main,state,ui_bridge}.rs`, `crates/sts-app/ui/{live-controls,snip-overlay}.slint`, and `crates/sts-ocr/src/engine.rs`.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
1. **First-Install Greeting Screen (3 Steps):** Guided, non-blocking onboarding embedded in `MainWindow` driven by `AppConfig.onboarding_completed` (default `false`), with a permanent button in `Chung` to replay it later.
2. **Unified `MainWindow` (Home + 5 Settings Tabs):** Quick-action cards on Home (*Quét vùng*, *Bật Live Translate*), live readiness badges (OCR pack, Vision AI, hotkeys, active Live status), quick toggles for Backdrop Mode and Auto Match Font, plus full parity for all 5 Settings tabs.
3. **Standard Desktop App Lifecycle:**
   - Normal start: Greeting (first run) or Home (`MainWindow`) visible and focused.
   - Autostart / `--minimized` (or `start_minimized_to_tray = true` after onboarding): start quietly in system tray.
   - Tray click / tray menu *"Mở Square to Search"* / second-instance launch: wake & focus `MainWindow`.
   - Window close (`X`): hide `MainWindow` to tray (unless explicit Quit).
   - Real OS login autostart registration (`sts-platform::autostart`) on Windows Registry (`HKCU\...\Run`) and Linux XDG (`~/.config/autostart/*.desktop`).
4. **Live Translate Core Upgrade:**
   - Speed: adaptive frame downscaling (`max_ocr_dim`) + line-rect preservation in `TextBlock` + per-bubble incremental frame cache (`bbox + crop signature` → skip redundant translation & backdrop work).
   - Backdrop replacement (`sts-core::backdrop`): `Erase` (harmonic SOR inpainting), `Blur` (union-box-confined 3-pass separable blur + 28% border stabilization), `SolidFill`.
   - Auto Typography (`sts-core::typography` + bundled OFL fonts): bimodal cluster + 3-pass erosion-depth separation (`textColor` vs `strokeColor`), thin-dialogue vs thick-SFX stroke width scaling, 4 style buckets (`BoldDisplay`, `ComicDialogue`, `SerifNarration`, `Handwritten`) mapped to bundled Vietnamese-complete SIL OFL fonts, plus 8-offset outline rendering in `LiveInPlaceWindow`.
   - Runtime HUD controls on `LiveControlsWindow`: cycle backdrop mode & toggle `Auto Font` without leaving fullscreen comics.
   - Optional Vision AI API OCR (`LiveOcrMode::VisionAi`): single-pass multimodal structured JSON OCR+translation via configured `VisionAiProvider`.
5. **Full Bilingual Localization (`VI / EN`):** Real, instant runtime switching between Vietnamese (`UiLanguage::Vietnamese`, default) and English (`UiLanguage::English`) across all 6 Slint windows, System Tray menu items, and Rust status/error/toast messages without restarting the app.
6. **Windows Packaging:** Add user-level installer (`scripts/install-windows.ps1`) + uninstaller while enforcing Decision 3A (no CUDA DLLs) and updating `scripts/package-windows.ps1`.

### Non-Goals
- Translation history database, searchable archive, or screenshot gallery (deferred).
- Bundling CUDA/cuDNN or adding Inno Setup / WiX external compiler dependencies.
- Cloud accounts, analytics, or third-party image-hosting intermediaries.

### Anti-Goals (Failure Conditions)
- Double-clicking `sts-app.exe` on a normal launch produces no visible window or exits silently.
- Greeting screen blocks users who lack internet or API keys (`Bỏ qua` / `Để sau` must always finish cleanly; Visual Search works without OCR models).
- Launching *Quét vùng* or *Live Translate* from Home captures `MainWindow` itself inside the frozen screenshot.
- Breaking Vietnamese diacritics in auto-matched fonts, reintroducing bright page bleed in `Blur`, or triggering `stroke=true` thick halos on thin manhwa dialogue.
- Violating `deny.toml` (any CUDA crate/DLL or unapproved license) or `clippy::unwrap_used` / `clippy::expect_used` workspace lints.

---

## 3. Approaches Considered

| Approach | Summary | Tradeoff | Decision |
|---|---|---|---|
| **1. Unified `MainWindow` (Home + 5 Settings Tabs) + Integrated 3-Step Greeting** | Single desktop window handles first-run Greeting (`show-onboarding`) and daily Home + Settings (`6` sidebar tabs). | Replaces standalone `SettingsWindow` Slint component name and shifts tab indices (`0=Home, 1..5=Settings`), requiring clean call-site updates; best cohesive desktop UX. | **Picked (by user)** |
| **2. Separate Greeting Modal + Settings-only Window** | Keep `SettingsWindow` unchanged, add a separate `WelcomeWindow` for first run only. | Smaller UI refactor, but misses a mouse-friendly Home launchpad & live status overview on everyday reopen. | Rejected |
| **3. Unified `MainWindow` + Translation History Tab** | Same as Approach 1 plus persistent history DB and search UI. | Doubles storage/UI scope alongside Live Core upgrade in one release. | Deferred |

---

## 4. Detailed Architecture & Design

### 4.1 Core Types & Configuration (`sts-core`)

#### New Enums in `crates/sts-core/src/types.rs`
- `LiveBackdropMode` (`#[serde(rename_all = "snake_case")]`, `Default = Erase`):
  - `Erase` — CPU mask extraction + harmonic SOR inpainting (`Tẩy chữ`).
  - `Blur` — union-box-confined 3-pass separable blur + 28% border stabilization (`Làm mờ`).
  - `SolidFill` — adaptive solid rectangle backdrop (`Hộp màu phẳng`).
- `LiveOcrMode` (`#[serde(rename_all = "snake_case")]`, `Default = LocalOcr`):
  - `LocalOcr` — local ONNX PP-OCRv5 + configured translator.
  - `VisionAi` — multimodal Vision AI API single-pass OCR + translation.
- `FontStyleClass` (`BoldDisplay`, `ComicDialogue`, `SerifNarration`, `Handwritten`).
- Extend `TextBlock` (`crates/sts-core/src/types.rs`) with `#[serde(default)] pub lines: Vec<PhysicalRect>` so per-line bounding boxes detected by OCR are preserved through `cluster_ocr_lines` into backdrop mask extraction and typography analysis (existing tests/JSON payloads remain backward-compatible because empty `lines` falls back to `vec![block.bbox]`).

#### Extensions in `crates/sts-core/src/config.rs`
- `AppConfig` gains (both `#[serde(default)]`):
  - `pub onboarding_completed: bool` (default `false`)
  - `pub start_minimized_to_tray: bool` (default `false`)
- `LiveTranslateConfig` gains (all `#[serde(default)]`):
  - `pub backdrop_mode: LiveBackdropMode` (default `Erase`)
  - `pub auto_match_font: bool` (default `true`)
  - `pub ocr_mode: LiveOcrMode` (default `LocalOcr`)
  - `pub max_ocr_dim: u32` (default `1280`, sanitized to `640..=2560`)
- No secret fields are added to TOML; API keys remain strictly inside OS Keyring via `SecretSlot`.

---

### 4.2 Unified `MainWindow` & Greeting UX (`crates/sts-app/ui/`)

#### Component Consolidation
- Rename/evolve `SettingsWindow` (`crates/sts-app/ui/settings.slint`) into `MainWindow` (or extract modular `onboarding.slint` + `home-view.slint` + `main-window.slint` compiled through `ui/app.slint`). Keeping clean modular `.slint` files imported by `main-window.slint` avoids one 2,000-line Slint file while compiling a single top-level `MainWindow`.
- Keep `FirstRunOcrWindow` (`first-run-ocr.slint`) registered in `UiWindows` as a fallback trigger when a user skips onboarding without downloading models and later presses OCR hotkeys (`Ctrl+Shift+S` / `Ctrl+Shift+T`), ensuring no broken test/hotkey edge cases.

#### Mode A: First-Install Greeting Flow (`AppState.show-onboarding == true`)
Shown inside `MainWindow` (`780x580` preferred, `700x520` min) with sidebar & save footer hidden, centered step indicator (`01 Chào mừng` · `02 OCR & Live` · `03 Sẵn sàng`), and top-right `"Bỏ qua"` link at all steps:
1. **Step 0 (`onboarding-step == 0`) — Chào mừng & Gu sử dụng:**
   - Hero summary of *Square to Search*: Quét vùng vuông bất kỳ & Dịch truyện Live.
   - `Ngôn ngữ giao diện`: `"Tiếng Việt"` / `"English"`.
   - 2 selectable profile preset cards (*Trường hợp 1: Đọc Manga / Manhwa* → `Erase` + `Auto Match Font` + `CJK + EN`, default selected; *Trường hợp 2: Lướt web & Tài liệu* → `Blur` + `Auto Match Font` + `Vietnamese/Latin`). Selecting a card updates draft onboarding properties cleanly.
2. **Step 1 (`onboarding-step == 1`) — Nguồn OCR & Kiểu dịch Live:**
   - **Card A — Nhận diện chữ (OCR):**
     - Choice tabs/toggle: **OCR Cục bộ (Miễn phí, Offline)** vs **Vision AI API (Tùy chọn)**.
     - In Local OCR: shows `PP-OCRv5 mobile (~25 MB)` status, 1-click **"Tải gói khởi đầu"** button reusing `AppActions.start-starter-download()` + live `starter-download-progress` bar (if already installed, displays green `"Đã cài đặt ✓"` badge immediately).
     - In Vision AI API: quick selector (`Gemini` / `OpenAI-compatible` / `Ollama`), masked API key input + `"Lưu Key"` (`AppActions.save-api-key`), and `"Chuyển Live OCR sang Vision AI"`.
   - **Card B — Giao diện dịch Live:** Quick selector pills for `Tẩy chữ (Inpaint)` / `Làm mờ (Blur)` / `Hộp màu phẳng` + switch `Tự động khớp font & viền chữ truyện`.
3. **Step 2 (`onboarding-step == 2`) — Phím tắt & Bắt đầu:**
   - Clear shortcut cheatsheet displaying active `hotkey-square-to-search`, `hotkey-toggle-live`, and `hotkey-toggle-visibility`.
   - Toggle `Khởi động cùng hệ thống` (+ optional `Thu nhỏ xuống khay hệ thống khi tự khởi động`).
   - Primary CTAs:
     - **"Hoàn tất & Vào Trang chủ"** → triggers `AppActions.complete-onboarding(false)`: sets `onboarding_completed = true`, persists config, closes onboarding view into `Trang chủ` (`tab = 0`).
     - **"Hoàn tất & Quét thử ngay"** → triggers `AppActions.complete-onboarding(true)`: sets `onboarding_completed = true`, saves config, hides `MainWindow`, waits `150ms`, and enters `TriggerSquareToSearch`.

#### Mode B: Normal App (`AppState.show-onboarding == false`)
- **6 Sidebar Tabs (`settings-active-tab`):**
  - `0`: **Trang chủ** (`Home`)
  - `1`: **Chung**
  - `2`: **Live Translate**
  - `3`: **OCR & Models**
  - `4`: **Dịch & AI**
  - `5`: **Tìm ảnh**
  - Sidebar footer displays active readiness summary + subtle **"Thoát app"** action (`AppActions.quit-app()`).
  - Note: Update all `OpenSettingsTab(tab)` callers (`AskAiUnconfigured` → tab `4`, Tray `"Cài đặt..."` → tab `1`, Tray `"Mở Square to Search"` → `ShowMainWindow(Some(0))`).
- **Tab 0 (`Trang chủ`) Layout (Operate mode — scannable, restraint, task-first):**
  - **2 Primary Launch Cards:**
    - *Quét vùng màn hình (Square to Search)*: shows `hotkey-square-to-search`, button **"Quét ngay"** (`AppActions.launch-square-to-search()`).
    - *Dịch truyện trực tiếp (Live Translate)*: shows live active/paused state & `hotkey-toggle-live`, button **"Chọn vùng & Bật Live"** / **"Dừng Live"** (`AppActions.launch-live-translate()` or `live-stop()`).
  - **System Status Row:** Chips showing:
    1. OCR Cục bộ (`Đã sẵn sàng: CJK+EN ...` or `Chưa tải — bấm vào OCR & Models`)
    2. Dịch / Vision AI (`Google/Bing Free` or configured provider/key badge)
    3. Phím tắt toàn cục (`3/3 hoạt động` or warning notice)
  - **Quick Live Customization Strip:** Direct pills for `Tẩy chữ` / `Làm mờ` / `Hộp phẳng`, `Auto Font` switch, and `OCR cục bộ` vs `Vision AI OCR` selector (auto-saved immediately via `AppActions.update-live-quick-prefs` or reflected in config).
  - **Quick Guide / Onboarding link:** Subtle row *"Chưa quen phím tắt? Mở lại hướng dẫn ban đầu"* (`AppActions.reopen-onboarding()`).
- **Tab 1 (`Chung`):** Adds `Thu nhỏ về khay hệ thống khi mở bình thường` (`start_minimized_to_tray`) switch alongside existing `ui_language`, `autostart`, 3 hotkeys, plus **"Mở lại màn hình chào mừng"** button.
- **Tab 2 (`Live Translate`):** Adds:
  - `Chế độ nền chữ`: `Tẩy chữ (Inpaint)` / `Làm mờ (Blur)` / `Hộp màu phẳng`
  - `Tự động khớp font & viền chữ`: `Switch`
  - `Nguồn OCR Live`: `PP-OCRv5 cục bộ (nhanh, offline)` / `Vision AI API (cần key / Ollama)`
  - `Độ phân giải tối đa cho OCR`: `ComboBox` / `SpinBox` (`960 px — Siêu nhanh`, `1280 px — Cân bằng (mặc định)`, `1600 px — Chữ nhỏ`, `2048 px — Siêu nét`)
- **Tabs 3, 4, 5:** Keep existing `OCR & Models`, `Dịch & AI`, and `Tìm ảnh` controls intact. Bottom `"Lưu cài đặt"` bar remains visible on Settings tabs `1..=5` (hidden on Tab `0` Home since Home triggers immediate actions cleanly).

---

### 4.3 Desktop Lifecycle, IPC & Autostart (`sts-platform` + `sts-app`)

1. **Single-Instance Wakeup IPC (`crates/sts-platform/src/instance.rs`):**
   - Alongside lock file `square-to-search.lock`, store a sibling `square-to-search.port` file written by the primary process after binding `std::net::TcpListener::bind("127.0.0.1:0")` (while holding the exclusive lock).
   - Add `SingleInstanceGuard::bind_wakeup_listener(&self) -> Result<Option<TcpListener>, PlatformError>` and `notify_existing_instance(lock_path: &Path) -> bool` sending `"STS_WAKE_V1\n"` with a 300ms connect/write timeout.
   - In `main.rs`, primary spawns a lightweight `tokio::spawn(async move { ... })` reading incoming connections on a `tokio::net::TcpListener::from_std(...)`; valid `"STS_WAKE_V1"` packets send `AppCommand::ShowMainWindow(Some(0))`. Secondary instances call `notify_existing_instance(&lock_path)` before exiting cleanly so double-clicking the app icon always surfaces the running GUI!
2. **System Tray Activation (`crates/sts-platform/src/tray.rs`):**
   - Add `TrayCommand::OpenMainWindow` and top menu item `"Mở Square to Search"` (`MENU_ID_OPEN_MAIN`).
   - Register `TrayIconEvent::set_event_handler` forwarding left single-click (`Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }`) or double-click (`DoubleClick { button: MouseButton::Left, .. }`) to `TrayCommand::OpenMainWindow`.
3. **Window Close, Show & Anti-Self-Capture (`crates/sts-app/src/ui_bridge.rs` + `state.rs`):**
   - Handle `main_window.window().on_close_requested(...)` by hiding the window and returning `slint::CloseRequestResponse::HideWindow`.
   - Explicit quit (`TrayCommand::Quit` or Sidebar *"Thoát app"*) sends `AppCommand::Quit` → stops active live session + emits `UiEvent::QuitApp` calling `slint::quit_event_loop()`.
   - When Home buttons trigger `LaunchSquareToSearch` or `LaunchLiveTranslate`, `ui_bridge` hides `MainWindow` immediately and `state.rs` awaits `tokio::time::sleep(Duration::from_millis(160))` before invoking `capturer.capture_monitor(...)` so the Desktop Compositor finishes unmapping `MainWindow` before screenshot freeze!
4. **OS Login Autostart (`crates/sts-platform/src/autostart.rs`):**
   - Add `Win32_System_Registry` feature to `windows-sys` in root `Cargo.toml` (zero new crates; `deny.toml` unaffected).
   - Provide `sync_autostart(enabled: bool, exe_path: &Path) -> Result<(), PlatformError>` + testable inner helpers:
     - **Windows:** Sets or deletes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value `SquareToSearch` = `"\"<exe_path>\" --minimized"`.
     - **Linux:** Writes or removes `$XDG_CONFIG_HOME/autostart/square-to-search.desktop` with `Exec="<exe_path>" --minimized`.
   - Call `sync_autostart` when onboarding finishes with autostart enabled, when Settings are saved (`AppCommand::SaveSettings`), and reconcile at startup if `config.autostart` is `true` after relocation/install.
5. **Startup CLI Argument (`crates/sts-app/src/main.rs`):**
   - Detect `--minimized` in `std::env::args()`.
   - Startup decision after initializing services & `UiWindows`:
     - If `!initial_config.onboarding_completed` (even if launched normally after install): show `MainWindow` in Onboarding Step 0 and focus it. (If explicitly invoked with `--minimized` AND `onboarding_completed == true`, stay in tray.)
     - Else if `args_minimized || initial_config.start_minimized_to_tray`: stay hidden in tray.
     - Else: show `MainWindow` on Tab `0` (`Trang chủ`) and focus it.

---

### 4.4 Live Translate Core Upgrade (`sts-core`, `sts-ocr`, `sts-translate`, `sts-app`)

#### A. Fast Adaptive OCR & Incremental Frame Caching
- **Adaptive Downscaling (`sts-ocr/src/engine.rs`):** Add `recognize_with_max_dim(&self, frame, pack, tier, max_dim)` (default `OcrEngine::recognize` delegates with no downscale or `None`; Live uses `config.live.max_ocr_dim`). When `max(w, h) > max_dim`, scale RGB with `imageops::FilterType::Triangle`, run `OAROCR`, and map each `OcrLine.bbox` back by `(orig_w / scaled_w, orig_h / scaled_h)`.
- **Line-level Preservation:** `cluster_ocr_lines` populates `TextBlock.lines: Vec<PhysicalRect>` with every merged `OcrLine.bbox` so downstream masking targets tight text glyphs rather than huge diagonal box unions.
- **Per-Bubble Incremental Cache (`sts-app/src/live.rs`):** After OCR+clustering produces `blocks`, compute a compact `64-bit` crop pixel signature (e.g. `FrameSignature`-style `8x8` mean-quantized luma + color sample inside each `block.bbox`) plus `normalized_text` and active `(backdrop_mode, auto_match_font, translation_provider, source_lang, target_lang)`. Unchanged blocks reuse cached `(translated_text, TypographyProfile, BackdropPatch)` without hitting the translation provider or re-running inpainting/blur!

#### B. CPU Backdrop Engine (`crates/sts-core/src/backdrop.rs`)
Pure-Rust implementation matching the visually verified preview algorithm:
1. **`extract_text_masks(frame: &CaptureFrame, lines: &[PhysicalRect]) -> ExtractedMasks`:**
   - Pads a local work patch (`+14px` clamped to frame bounds).
   - Per line rect, samples `5px` top/bottom/left/right median border strips, bilinearly interpolates local background color across `(tx, ty)`, and classifies foreground pixels with adaptive Euclidean RGB threshold `clamp(22.0 + edge_diff * 0.14, 22.0, 42.0)`.
   - Applies BFS border-protection filter that drops hollow thin frame/box borders (`fill_density < 0.24` touching frame edge) while preserving large solid SFX letters (`fill_density >= 0.24`) and tall strokes.
   - Dilates `core_mask` by `2..3px` into `erase_mask` (clamped inside padded line bands `erase_band_mask`).
2. **`render_erase_patch(...) -> BackdropPatch`:**
   - Initializes masked pixels by directional 4-neighbor average from nearest clean boundary pixels, then runs **60 iterations of SOR harmonic inpainting** ($\omega = 1.65$) inside `erase_mask`, plus `5x5` 2-pass feathered mask alpha composite onto the cropped patch RGBA.
3. **`render_blur_patch(...) -> BackdropPatch`:**
   - Copies only the `union_box` pixels (strictly confined so external white page gutters never bleed fog inside dark narration boxes), runs 3 passes of $O(1)$ sliding-window separable box blur (`radius = clamp((avg_line_h * 0.30).round(), 8, 18)`), blends `28%` toward perimeter median `border_bg` (frosted stabilization), and composites through the feathered `erase_band_mask`.

#### C. Auto Font Matching & Stroke Outline (`crates/sts-core/src/typography.rs` + Bundled OFL Fonts)
1. **Bimodal Fill + Outline Separation (`analyze_typography`):**
   - Computes 4-pass erosion depth `depth(p) in 1..=4` over `core_mask`.
   - `cA`: median RGB of top peak pixels furthest from `border_bg` (`d >= 0.78 * max_d`) — avoids ClearType edge dimming.
   - `cB`: pixels with `d(p, cA) >= 95` AND `d(p, border_bg) >= 65` AND (`perp_dist_to_segment(border_bg -> cA) >= 48` OR `luminance` outside `[min_lum - 24, max_lum + 24]`).
   - If secondary cluster count `>= max(45, 12% of ink)` → `has_stroke = true`. Compare mean erosion depth (`meanDepthA` vs `meanDepthB`): deeper cluster is `text_color` (fill), shallower rim cluster is `stroke_color` (outline).
   - Scale `stroke_width` cleanly: `thick_sfx = avg_line_h >= 62 || stroke_mean_depth >= 1.65` → `clamp(avg_line_h * 0.105, 4.2, 8.0)`, thin dialogue contour → `clamp(avg_line_h * 0.036, 1.3, 2.2)`.
   - Classify into 4 `FontStyleClass` values (`BoldDisplay`, `ComicDialogue`, `SerifNarration`, `Handwritten`) using stroke-to-line-height ratio, slant moment, stroke presence, and backdrop warmth/darkness, plus uppercase preservation (`all_caps_hint`) and WCAG fallback when `!has_stroke && contrast < 3.6`.
2. **4 Bundled Vietnamese OFL Fonts (`crates/sts-app/ui/fonts/`):**
   - Add 4 SIL Open Font License 1.1 TTF fonts (with `crates/sts-app/ui/fonts/OFL.txt` attribution):
     - `BeVietnamPro-Bold.ttf` (`"Be Vietnam Pro"`) → `BoldDisplay` (manhwa boxes, bold display, SFX)
     - `Mali-Bold.ttf` (`"Mali"`) → `ComicDialogue` (comic/manga speech bubbles)
     - `NotoSerif-Regular.ttf` + `NotoSerif-Italic.ttf` (`"Noto Serif"`) → `SerifNarration` (editorial/narration boxes & italic thoughts)
     - `PatrickHand-Regular.ttf` (`"Patrick Hand"`) → `Handwritten` (whispered/hand-lettered notes)
   - Declared at the top of `crates/sts-app/ui/app.slint` with `import "./fonts/...ttf";` so Slint compiles them into the binary cleanly on both Windows and Linux.
3. **Slint Rendering (`LiveTranslatedBlockRow`, `LiveInPlaceWindow`, `LiveControlsWindow`):**
   - Extend `LiveTranslatedBlockRow` with:
     - `backdrop-image: image`, `backdrop-mode: string` (`"erase"` | `"blur"` | `"solid-fill"`), `font-family: string`, `font-weight: int`, `font-italic: bool`, `has-stroke: bool`, `stroke-color: color`, `stroke-width: length`.
   - In `LiveInPlaceWindow`:
     - When `block.backdrop-mode != "solid-fill"`, render clipped `Image { source: block.backdrop-image; image-fit: fill; }` behind text instead of solid `Rectangle`; otherwise fall back to current translucent rounded `Rectangle`.
     - When `block.has-stroke`, render 8-compass-offset `Text` copies in `block.stroke-color` (`±stroke_offset`) beneath the main `Text` in `block.text-color` for crisp outlined manga SFX & thin manhwa rims without needing external raster glyphs!
   - In `LiveControlsWindow`:
     - Add backdrop quick-cycle pill (`Nền: Tẩy chữ` / `Nền: Làm mờ` / `Nền: Phẳng`) calling `AppActions.live-cycle-backdrop()` and `Font` toggle pill (`Khớp font`) calling `AppActions.live-toggle-auto-font()`, wired through `AppCommand` to immediately update config + re-render active overlay.

#### D. Optional Vision AI API OCR (`crates/sts-translate` + `crates/sts-app/src/live.rs`)
- **Shared AI Provider Call (Author's Design Call):** `LiveOcrMode::VisionAi` shares `TranslateConfig.ai_provider` (and its existing `ProviderBuilder::build_vision_ai`, endpoints, models, custom prompt, and OS Keyring secrets configured in Tab `Dịch & AI` / `Translate & AI`). Setting Gemini, OpenAI-compatible, or Ollama once configures both *Ask AI* and *Live Vision OCR*; Greeting Step 1's Vision AI selector binds directly to `translate.ai_provider`.
- Add `VisionOcrBlock { bbox_norm: [f32; 4], original_text: String, translated_text: String, is_vertical: bool }` and `parse_vision_ocr_response(raw: &str, frame_w: u32, frame_h: u32) -> Result<Vec<(TextBlock, String)>, TranslateError>` in `sts-translate`.
  - Prompt instructs Vision AI (`Gemini` / `OpenAI-compatible` / `Ollama Vision`) to detect all comic speech bubbles/narration boxes sorted in `reading_direction`, return strict JSON array with normalized `[x, y, w, h]` coordinates in `0.0..=1.0`, `original_text`, and `translated_text` in `target_lang`.
  - Parser tolerantly strips optional markdown ```` ```json ```` fences, validates coordinates within `0.0..=1.0`, clamps zero-area guards, and computes `PhysicalRect` in the original cropped frame dimensions.
- In `live.rs`:
  - `LiveLoopConfig` carries `backdrop_mode`, `auto_match_font`, `ocr_mode`, `max_ocr_dim`, plus `Option<Arc<dyn VisionAiProvider>>` passed into `spawn_live_session`.
  - When `ocr_mode == LiveOcrMode::VisionAi`:
    - Downscales captured region PNG to `max_ocr_dim` (fast upload), calls `vision_ai.ask(...)` with structured JSON OCR+translation prompt, parses blocks directly without needing separate PP-OCRv5 + translator HTTP calls, and feeds them into `sts-core::backdrop` + `sts-core::typography` just like local OCR.
    - **If Vision AI provider is not configured (Author's Design Call):** Falls back cleanly to `LocalOcr` if the local pack is installed and displays a gentle non-blocking notice in `live-status-text`; if neither Vision AI nor local pack is ready, emits `UiEvent::LiveError` guiding the user to Settings (`Dịch & AI` / `OCR & Models`).

---

### 4.5 Windows Complete Packaging & Installer (`scripts/`)

1. **`scripts/install-windows.ps1`** (and sibling/generated `uninstall-windows.ps1`):
   - Installs from staged release folder (`dist\square-to-search-windows-x64`) or adjacent extracted zip folder into `%LOCALAPPDATA%\Programs\SquareToSearch` (no UAC Admin required).
   - Enforces Decision 3A check (rejects if any forbidden CUDA DLL exists), stops running `sts-app.exe` cleanly before copying `sts-app.exe`, `DirectML.dll`, `README.md`, and `uninstall-windows.ps1`.
   - Creates Start Menu shortcut (`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Square to Search.lnk`), optional Desktop shortcut, and registers `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SquareToSearch` so users can uninstall cleanly from Windows *Installed Apps / Programs & Features*.
   - Prompts (or accepts `-Launch` switch) to launch `sts-app.exe` directly into its Greeting Screen on first install.
2. **`scripts/package-windows.ps1`:**
   - Continues producing `dist/square-to-search-windows-x64.zip` + `.sha256` with strict symlink dereferencing for `DirectML.dll` and Decision 3A zero-CUDA check, and now bundles `install-windows.ps1` + `uninstall-windows.ps1` inside the archive so users can either run portable or run 1-click install.

---

### 4.6 Full Bilingual Localization (`VI / EN`) (`sts-core::i18n`, Slint, `sts-platform::tray`)

1. **Zero-Crate Rust Message Layer (`crates/sts-core/src/i18n.rs`):**
   - Pure compile-time-checked localization helpers parameterized by `UiLanguage` (`Vietnamese` | `English`) with zero new runtime dependencies or external `.ftl`/`.json` parsing failures.
   - Covers all Rust-emitted status strings, error messages, inline overlay toasts, hotkey registration warnings (`HotkeyRegistrationReport::warning_summary(lang)`), model pack descriptions/install statuses, tray menu item labels, and dynamic onboarding/Home readiness strings in `state.rs` and `ui_bridge.rs`.
2. **Instant Reactive Slint Switching:**
   - Expose `in-out property <bool> is-english` (or derived helper `AppState.ui-language-index == 1`) synced across all 6 Slint windows whenever the user changes language in Greeting Step 0 or Tab 1 (`Chung` / `General`).
   - Every visible label, button, tab heading, hint, placeholder, and banner across all 6 Slint windows (`MainWindow`, `FirstRunOcrWindow`, `SnipOverlayWindow`, `LiveControlsWindow`, `LivePanelWindow`, `LiveInPlaceWindow`) resolves reactively between Vietnamese and English without requiring an app restart.
3. **Live System Tray Language Updates (`crates/sts-platform/src/tray.rs`):**
   - Store the 5 `MenuItem` handles inside `TrayService` and expose `TrayService::set_language(&self, lang: UiLanguage)` calling `MenuItem::set_text(...)` immediately on startup and on `SaveSettings` / `UiLanguage` change (`Mở Square to Search` ↔ `Open Square to Search`, `Quét vùng (Square to Search)` ↔ `Square to Search`, `Dịch trực tiếp (Live Translate)` ↔ `Live Translate`, `Cài đặt` ↔ `Settings`, `Thoát` ↔ `Quit`).
4. **Backward Compatibility with Existing Tests:**
   - `UiLanguage::Vietnamese` remains the default (`AppConfig::default().ui_language`), keeping every existing Vietnamese-text assertion in the test suite green, while new unit/integration tests verify English string outputs across `sts-core::i18n`, `TrayService`, and `AppController`.

---

## 5. Verification Plan & Quality Gates

All code & packaging changes must pass cleanly before completion:
1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo nextest run --workspace` (all existing 199+ tests plus new unit/integration tests for `config`, `i18n` VI/EN, `backdrop`, `typography`, `autostart`, `instance` IPC, `tray` localization & clicks, `vision_ocr`, and `state` onboarding/live backdrop transitions)
4. `cargo deny --locked check` (confirming Decision 3A and clean license graph)
5. UI compile & visual verification: `.tools/bin/slint-viewer.exe --check crates/sts-app/ui/app.slint`, plus offscreen/live rendered screenshot inspection of Greeting Steps 0–2, Home tab, Settings tabs (in both VI and EN), and Live overlay backdrop/typography modes.
6. Windows packaging & installer dry-run / staging verification (`scripts/package-windows.ps1`, confirming Decision 3A check + zip contents + SHA-256).

---

## 6. Design Calls Made & Decisions Left to the Builder

### Design Calls Made (Checkable by User)
1. **Shared Multimodal Vision AI Provider (`translate.ai_provider`):** `LiveOcrMode::VisionAi` reuses the single `ai_provider` configuration (`Gemini` / `OpenAI-compatible` / `Ollama` + OS Keyring secret) rather than duplicating endpoints and keys under a second AI tab.
2. **Zero-Crate Pure-Rust & Slint Reactive `VI / EN` i18n:** Uses typed Rust message functions (`sts-core::i18n`) + reactive Slint `ui-language-index` bindings + live `TrayService::set_language` updates rather than external runtime locale dependencies.
3. **Loopback Wakeup IPC (`127.0.0.1` + sibling `.port` file):** Reuses Rust std/Tokio TCP sockets with a `"STS_WAKE_V1"` handshake token so relaunching the app wakes `MainWindow` on both Windows and Linux with zero extra OS-specific pipe/D-Bus crates.
4. **Close-to-Tray + 160ms Anti-Self-Capture Delay:** Clicking `X` on `MainWindow` hides to tray (`--minimized` keeps startup in tray); clicking *Quét vùng* / *Bật Live* on Home hides `MainWindow` for `160ms` before screen capture so `MainWindow` is never frozen inside the frame.
5. **Graceful Unconfigured Vision OCR Fallback:** When `LiveOcrMode::VisionAi` is active without a configured Vision provider/key, Live Translate falls back to local OCR if installed and surfaces a gentle HUD notice; otherwise it prompts the user cleanly to configure AI/OCR.

### Left to the Builder
- Exact internal Slint component decomposition inside `crates/sts-app/ui/` (e.g., splitting `onboarding.slint`, `home-view.slint`, `main-window.slint`) and exact layout spacing/visual hierarchy compliant with `impeccable` `Operate`/`Onboard` craft guidelines.
- Exact selection & sourcing method of the 4 SIL OFL 1.1 Vietnamese-complete TTF fonts (`Be Vietnam Pro`, `Mali`, `Noto Serif`, `Patrick Hand`) placed under `crates/sts-app/ui/fonts/`.
- Exact test fixture construction and mock implementations inside unit/integration tests.
