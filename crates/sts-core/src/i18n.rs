//! Pure-Rust bilingual (`VI` / `EN`) user-facing strings with zero external dependencies.

use crate::types::UiLanguage;

/// System tray menu label for opening the main window.
#[must_use]
pub const fn tray_open_main(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Mở Square to Search",
        UiLanguage::English => "Open Square to Search",
    }
}

/// System tray menu label for triggering Square to Search region capture.
#[must_use]
pub const fn tray_square_to_search(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Quét vùng (Square to Search)",
        UiLanguage::English => "Square to Search",
    }
}

/// System tray menu label for toggling Live Translate.
#[must_use]
pub const fn tray_live_translate(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Dịch trực tiếp (Live Translate)",
        UiLanguage::English => "Live Translate",
    }
}

/// System tray menu label for opening Settings.
#[must_use]
pub const fn tray_settings(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Cài đặt",
        UiLanguage::English => "Settings",
    }
}

/// System tray menu label for exiting the application.
#[must_use]
pub const fn tray_quit(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Thoát",
        UiLanguage::English => "Quit",
    }
}

/// System tray icon hover tooltip.
#[must_use]
pub const fn tray_tooltip(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Square to Search — Quét vùng & dịch truyện",
        UiLanguage::English => "Square to Search — Visual search & live comic translation",
    }
}

/// Live Translate HUD status when rendering `count` translated blocks.
#[must_use]
pub fn live_status_blocks(lang: UiLanguage, count: usize) -> String {
    match (lang, count) {
        (UiLanguage::Vietnamese, 0) => "Đang theo dõi — chưa phát hiện chữ".to_owned(),
        (UiLanguage::English, 0) => "Watching region — no text detected".to_owned(),
        (UiLanguage::Vietnamese, n) => format!("Đang dịch trực tiếp ({n} khung chữ)"),
        (UiLanguage::English, n) => format!("Live Translate active ({n} blocks)"),
    }
}

/// Live Translate HUD status while actively scanning a frame.
#[must_use]
pub const fn live_status_scanning(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Đang quét vùng Live Translate...",
        UiLanguage::English => "Scanning Live Translate region...",
    }
}

/// Live Translate HUD status when paused.
#[must_use]
pub const fn live_status_paused(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Đã tạm dừng Live Translate",
        UiLanguage::English => "Live Translate paused",
    }
}

/// Live Translate HUD status when overlay visibility is hidden.
#[must_use]
pub const fn live_status_hidden(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Đã ẩn lớp phủ Live Translate",
        UiLanguage::English => "Live Translate overlay hidden",
    }
}

/// Live Translate notice when the translation provider reports rate limiting.
#[must_use]
pub const fn live_error_rate_limited(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Dịch AI đang bị giới hạn tốc độ, sẽ thử lại sau giây lát.",
        UiLanguage::English => "Translation API is rate-limited; retrying shortly.",
    }
}

/// Live Translate OCR failure status message.
#[must_use]
pub fn live_error_ocr(lang: UiLanguage, detail: &str) -> String {
    match lang {
        UiLanguage::Vietnamese => format!("Lỗi OCR Live Translate: {detail}"),
        UiLanguage::English => format!("Live Translate OCR error: {detail}"),
    }
}

/// Live Translate translation failure status message.
#[must_use]
pub fn live_error_translate(lang: UiLanguage, detail: &str) -> String {
    match lang {
        UiLanguage::Vietnamese => format!("Lỗi dịch Live Translate: {detail}"),
        UiLanguage::English => format!("Live Translate error: {detail}"),
    }
}

/// Notice when Vision AI OCR is selected without a configured provider, falling back to local OCR.
#[must_use]
pub const fn live_vision_unconfigured_fallback(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Chưa cấu hình Vision AI, đã chuyển về OCR cục bộ.",
        UiLanguage::English => "Vision AI is not configured; fell back to Local OCR.",
    }
}

/// Notice when Vision AI OCR is unconfigured and no local OCR pack is installed.
#[must_use]
pub const fn live_vision_unconfigured_no_local(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => {
            "Chưa cấu hình Vision AI và chưa cài gói OCR cục bộ. Hãy tải model hoặc thêm API key."
        }
        UiLanguage::English => {
            "Vision AI is not configured and no local OCR pack is installed. Download a model or add an API key."
        }
    }
}

/// Status badge for an installed OCR model pack.
#[must_use]
pub const fn pack_status_installed(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Đã cài đặt",
        UiLanguage::English => "Installed",
    }
}

/// Status badge for an uninstalled OCR model pack.
#[must_use]
pub const fn pack_status_not_installed(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Chưa cài đặt",
        UiLanguage::English => "Not installed",
    }
}

/// Progress status while downloading an OCR model pack.
#[must_use]
pub fn pack_status_downloading(lang: UiLanguage, percent: u8) -> String {
    let clamped = percent.min(100);
    match lang {
        UiLanguage::Vietnamese => format!("Đang tải ({clamped}%)..."),
        UiLanguage::English => format!("Downloading ({clamped}%)..."),
    }
}

/// Prefix for global hotkey registration warning summary.
#[must_use]
pub const fn hotkey_warning_prefix(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Phím tắt bị xung đột hoặc không hợp lệ: ",
        UiLanguage::English => "Conflicted or invalid hotkeys: ",
    }
}

/// Suffix for global hotkey registration warning summary.
#[must_use]
pub const fn hotkey_warning_suffix(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => {
            "; các phím tắt còn lại vẫn hoạt động. Đổi phím trong Settings → Chung."
        }
        UiLanguage::English => {
            "; remaining hotkeys are still active. Change them in Settings → General."
        }
    }
}

/// Localized hotkey action label for Square to Search.
#[must_use]
pub const fn hotkey_label_square_to_search(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Square to Search",
        UiLanguage::English => "Square to Search",
    }
}

/// Localized hotkey action label for toggling Live Translate.
#[must_use]
pub const fn hotkey_label_toggle_live(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Live Translate",
        UiLanguage::English => "Live Translate",
    }
}

/// Localized hotkey action label for toggling Live Translate overlay visibility.
#[must_use]
pub const fn hotkey_label_toggle_visibility(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Ẩn/hiện Live Overlay",
        UiLanguage::English => "Show/Hide Live Overlay",
    }
}

/// Readiness summary when all global hotkeys registered cleanly.
#[must_use]
pub const fn hotkey_all_ready(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Tất cả phím tắt đã sẵn sàng",
        UiLanguage::English => "All hotkeys ready",
    }
}

/// Status message shown when starter OCR setup completes cleanly.
#[must_use]
pub const fn first_run_ready(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Đã sẵn sàng quét & dịch!",
        UiLanguage::English => "Ready to scan & translate!",
    }
}

/// Home readiness chip when a local OCR model pack is installed.
#[must_use]
pub fn readiness_ocr_installed(lang: UiLanguage, pack_name: &str) -> String {
    match lang {
        UiLanguage::Vietnamese => format!("OCR cục bộ: Đã cài ({pack_name})"),
        UiLanguage::English => format!("Local OCR: Installed ({pack_name})"),
    }
}

/// Home readiness chip when no local OCR model pack is installed yet.
#[must_use]
pub const fn readiness_ocr_missing(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "OCR cục bộ: Chưa tải gói model",
        UiLanguage::English => "Local OCR: Model pack not downloaded",
    }
}

/// Home readiness chip when an AI / Vision provider is configured.
#[must_use]
pub fn readiness_ai_configured(lang: UiLanguage, provider_name: &str) -> String {
    match lang {
        UiLanguage::Vietnamese => format!("Dịch & AI: {provider_name}"),
        UiLanguage::English => format!("Translate & AI: {provider_name}"),
    }
}

/// Home readiness chip when using free web translation without a BYOK AI provider.
#[must_use]
pub const fn readiness_ai_free_web(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Vietnamese => "Dịch & AI: Dịch miễn phí (Google/Bing)",
        UiLanguage::English => "Translate & AI: Free web translation",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_messages_differ_meaningfully_between_vi_and_en() {
        let vi = UiLanguage::Vietnamese;
        let en = UiLanguage::English;

        assert_eq!(tray_open_main(vi), "Mở Square to Search");
        assert_eq!(tray_open_main(en), "Open Square to Search");

        let static_pairs: [(&str, &str); 15] = [
            (tray_open_main(vi), tray_open_main(en)),
            (tray_square_to_search(vi), tray_square_to_search(en)),
            (tray_live_translate(vi), tray_live_translate(en)),
            (tray_settings(vi), tray_settings(en)),
            (tray_quit(vi), tray_quit(en)),
            (tray_tooltip(vi), tray_tooltip(en)),
            (live_status_scanning(vi), live_status_scanning(en)),
            (live_status_paused(vi), live_status_paused(en)),
            (live_status_hidden(vi), live_status_hidden(en)),
            (live_error_rate_limited(vi), live_error_rate_limited(en)),
            (
                live_vision_unconfigured_fallback(vi),
                live_vision_unconfigured_fallback(en),
            ),
            (
                live_vision_unconfigured_no_local(vi),
                live_vision_unconfigured_no_local(en),
            ),
            (pack_status_installed(vi), pack_status_installed(en)),
            (pack_status_not_installed(vi), pack_status_not_installed(en)),
            (first_run_ready(vi), first_run_ready(en)),
        ];

        for (vi_str, en_str) in static_pairs {
            assert!(!vi_str.trim().is_empty());
            assert!(!en_str.trim().is_empty());
            assert_ne!(vi_str, en_str);
        }

        assert_ne!(hotkey_warning_prefix(vi), hotkey_warning_prefix(en));
        assert_ne!(hotkey_warning_suffix(vi), hotkey_warning_suffix(en));
        assert_ne!(hotkey_all_ready(vi), hotkey_all_ready(en));
        assert_ne!(
            hotkey_label_toggle_visibility(vi),
            hotkey_label_toggle_visibility(en)
        );
        assert_ne!(live_status_blocks(vi, 3), live_status_blocks(en, 3));
        assert_ne!(live_status_blocks(vi, 0), live_status_blocks(en, 0));
        assert_ne!(live_error_ocr(vi, "boom"), live_error_ocr(en, "boom"));
        assert_ne!(
            live_error_translate(vi, "timeout"),
            live_error_translate(en, "timeout")
        );
        assert_ne!(
            pack_status_downloading(vi, 42),
            pack_status_downloading(en, 42)
        );
        assert_ne!(
            readiness_ocr_installed(vi, "CJK + EN"),
            readiness_ocr_installed(en, "CJK + EN")
        );
        assert_ne!(readiness_ocr_missing(vi), readiness_ocr_missing(en));
        assert_ne!(
            readiness_ai_configured(vi, "Gemini"),
            readiness_ai_configured(en, "Gemini")
        );
        assert_ne!(readiness_ai_free_web(vi), readiness_ai_free_web(en));
    }
}
