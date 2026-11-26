//! System tray icon and 5-item bilingual context menu forwarding commands to Tokio channels.

#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::sync::{Mutex, Once, OnceLock};

use sts_core::i18n;
use sts_core::types::UiLanguage;
use tokio::sync::mpsc::UnboundedSender;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use tracing::{debug, warn};
#[cfg(any(target_os = "windows", target_os = "linux"))]
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
#[cfg(any(target_os = "windows", target_os = "linux"))]
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::PlatformError;

/// Default tooltip shown on the system tray icon.
pub const DEFAULT_TRAY_TOOLTIP: &str = "Square to Search";

/// Menu item identifier for *Open Main Window*.
pub const MENU_ID_OPEN_MAIN: &str = "sts.open_main";
/// Menu item identifier for *Square to Search*.
pub const MENU_ID_SQUARE_TO_SEARCH: &str = "sts.square_to_search";
/// Menu item identifier for *Live Translate*.
pub const MENU_ID_LIVE_TRANSLATE: &str = "sts.live_translate";
/// Menu item identifier for *Settings*.
pub const MENU_ID_SETTINGS: &str = "sts.settings";
/// Menu item identifier for *Quit*.
pub const MENU_ID_QUIT: &str = "sts.quit";

/// Commands emitted when the user activates the tray icon or a context menu item (Spec §5.2.A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrayCommand {
    /// Show and focus the main desktop window.
    OpenMainWindow,
    /// Start Square to Search freeze-frame snipping.
    SquareToSearch,
    /// Toggle Continuous Live Translate.
    ToggleLiveTranslate,
    /// Open the 5-tab Settings window.
    OpenSettings,
    /// Exit the background tray application.
    Quit,
}

/// Returns the localized labels for the 5 tray menu items in display order:
/// `[open_main, square_to_search, live_translate, settings, quit]`.
#[must_use]
pub fn menu_labels(lang: UiLanguage) -> [&'static str; 5] {
    [
        i18n::tray_open_main(lang),
        i18n::tray_square_to_search(lang),
        i18n::tray_live_translate(lang),
        i18n::tray_settings(lang),
        i18n::tray_quit(lang),
    ]
}

/// Maps a tray menu item identifier string back to its corresponding [`TrayCommand`].
#[must_use]
pub fn command_from_menu_id(id: &str) -> Option<TrayCommand> {
    match id {
        MENU_ID_OPEN_MAIN => Some(TrayCommand::OpenMainWindow),
        MENU_ID_SQUARE_TO_SEARCH => Some(TrayCommand::SquareToSearch),
        MENU_ID_LIVE_TRANSLATE => Some(TrayCommand::ToggleLiveTranslate),
        MENU_ID_SETTINGS => Some(TrayCommand::OpenSettings),
        MENU_ID_QUIT => Some(TrayCommand::Quit),
        _ => None,
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn is_open_main_tray_event(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
static TRAY_SENDER: OnceLock<Mutex<Option<UnboundedSender<TrayCommand>>>> = OnceLock::new();
#[cfg(any(target_os = "windows", target_os = "linux"))]
static TRAY_HANDLER_INSTALLED: Once = Once::new();

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn tray_sender() -> &'static Mutex<Option<UnboundedSender<TrayCommand>>> {
    TRAY_SENDER.get_or_init(|| Mutex::new(None))
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn send_tray_command(command: TrayCommand) {
    let Ok(guard) = tray_sender().lock() else {
        warn!("tray event sender mutex poisoned");
        return;
    };

    if let Some(tx) = guard.as_ref()
        && tx.send(command).is_err()
    {
        debug!("tray command channel closed before delivering {command:?}");
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn handle_menu_event(event: MenuEvent) {
    if let Some(command) = command_from_menu_id(event.id.as_ref()) {
        send_tray_command(command);
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn handle_tray_icon_event(event: TrayIconEvent) {
    if is_open_main_tray_event(&event) {
        send_tray_command(TrayCommand::OpenMainWindow);
    }
}

/// Generates a crisp 32x32 RGBA tray icon (indigo rounded badge with white selection frame).
fn default_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE as usize) * (SIZE as usize) * 4];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) as usize) * 4;
            let in_rounded_box = (4..SIZE - 4).contains(&x) || (4..SIZE - 4).contains(&y);
            if !in_rounded_box {
                continue;
            }

            let on_frame_edge = (x == 8 || x == 9 || x == SIZE - 9 || x == SIZE - 10)
                && (8..=SIZE - 9).contains(&y)
                || (y == 8 || y == 9 || y == SIZE - 9 || y == SIZE - 10)
                    && (8..=SIZE - 9).contains(&x);

            let pixel = if on_frame_edge {
                [255, 255, 255, 255]
            } else {
                [79, 70, 229, 255]
            };

            if let Some(slot) = rgba.get_mut(idx..idx + 4) {
                slot.copy_from_slice(&pixel);
            }
        }
    }

    (rgba, SIZE, SIZE)
}

/// Owns the OS system tray icon and forwards menu/click activations to an [`UnboundedSender`].
pub struct TrayService {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    tray_icon: TrayIcon,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    open_main_item: MenuItem,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    square_item: MenuItem,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    live_item: MenuItem,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    settings_item: MenuItem,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    quit_item: MenuItem,
}

impl TrayService {
    /// Creates the system tray icon with Vietnamese menu labels and forwards menu & click events
    /// to `tx`.
    pub fn new(tx: UnboundedSender<TrayCommand>) -> Result<Self, PlatformError> {
        Self::new_with_language(tx, UiLanguage::Vietnamese)
    }

    /// Creates the system tray icon localized for `lang`.
    pub fn new_with_language(
        tx: UnboundedSender<TrayCommand>,
        lang: UiLanguage,
    ) -> Result<Self, PlatformError> {
        Self::with_tooltip_and_language(tx, i18n::tray_tooltip(lang), lang)
    }

    /// Creates the system tray icon with a custom tooltip string and default Vietnamese labels.
    pub fn with_tooltip(
        tx: UnboundedSender<TrayCommand>,
        tooltip: &str,
    ) -> Result<Self, PlatformError> {
        Self::with_tooltip_and_language(tx, tooltip, UiLanguage::Vietnamese)
    }

    /// Creates the system tray icon with a custom tooltip string and localized menu labels.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub fn with_tooltip_and_language(
        tx: UnboundedSender<TrayCommand>,
        tooltip: &str,
        lang: UiLanguage,
    ) -> Result<Self, PlatformError> {
        let [
            open_label,
            square_label,
            live_label,
            settings_label,
            quit_label,
        ] = menu_labels(lang);
        let open_main_item = MenuItem::with_id(MENU_ID_OPEN_MAIN, open_label, true, None);
        let separator_top = PredefinedMenuItem::separator();
        let square_item = MenuItem::with_id(MENU_ID_SQUARE_TO_SEARCH, square_label, true, None);
        let live_item = MenuItem::with_id(MENU_ID_LIVE_TRANSLATE, live_label, true, None);
        let separator_bottom = PredefinedMenuItem::separator();
        let settings_item = MenuItem::with_id(MENU_ID_SETTINGS, settings_label, true, None);
        let quit_item = MenuItem::with_id(MENU_ID_QUIT, quit_label, true, None);

        let menu = Menu::new();
        menu.append_items(&[
            &open_main_item,
            &separator_top,
            &square_item,
            &live_item,
            &separator_bottom,
            &settings_item,
            &quit_item,
        ])
        .map_err(|err| PlatformError::TrayFailed(err.to_string()))?;

        let (rgba, width, height) = default_tray_icon_rgba();
        let icon = Icon::from_rgba(rgba, width, height)
            .map_err(|err| PlatformError::TrayFailed(err.to_string()))?;

        {
            let mut guard = tray_sender().lock().map_err(|_| {
                PlatformError::TrayFailed(String::from("tray event sender mutex poisoned"))
            })?;
            *guard = Some(tx);
        }

        TRAY_HANDLER_INSTALLED.call_once(|| {
            MenuEvent::set_event_handler(Some(handle_menu_event));
            TrayIconEvent::set_event_handler(Some(handle_tray_icon_event));
        });

        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(icon)
            .build()
            .map_err(|err| PlatformError::TrayFailed(err.to_string()))?;

        Ok(Self {
            tray_icon,
            open_main_item,
            square_item,
            live_item,
            settings_item,
            quit_item,
        })
    }

    /// Creates the system tray icon with a custom tooltip string and localized menu labels.
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    pub fn with_tooltip_and_language(
        _tx: UnboundedSender<TrayCommand>,
        _tooltip: &str,
        _lang: UiLanguage,
    ) -> Result<Self, PlatformError> {
        Err(PlatformError::TrayFailed(String::from(
            "system tray is only supported on Windows and Linux",
        )))
    }

    /// Updates the menu item labels and tooltip in place when the UI language changes.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub fn set_language(&self, lang: UiLanguage) {
        let [
            open_label,
            square_label,
            live_label,
            settings_label,
            quit_label,
        ] = menu_labels(lang);
        self.open_main_item.set_text(open_label);
        self.square_item.set_text(square_label);
        self.live_item.set_text(live_label);
        self.settings_item.set_text(settings_label);
        self.quit_item.set_text(quit_label);
        if let Err(err) = self.set_tooltip(i18n::tray_tooltip(lang)) {
            debug!("failed to update tray tooltip for {lang:?}: {err}");
        }
    }

    /// Updates the menu item labels and tooltip in place when the UI language changes.
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    pub fn set_language(&self, _lang: UiLanguage) {}

    /// Updates the tooltip displayed when hovering over the tray icon.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub fn set_tooltip(&self, tooltip: &str) -> Result<(), PlatformError> {
        self.tray_icon
            .set_tooltip(Some(tooltip))
            .map_err(|err| PlatformError::TrayFailed(err.to_string()))
    }

    /// Updates the tooltip displayed when hovering over the tray icon.
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    pub fn set_tooltip(&self, _tooltip: &str) -> Result<(), PlatformError> {
        Err(PlatformError::TrayFailed(String::from(
            "system tray is only supported on Windows and Linux",
        )))
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
impl Drop for TrayService {
    fn drop(&mut self) {
        if let Ok(mut guard) = tray_sender().lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_five_tray_menu_ids_and_formats_bilingual_labels() {
        use sts_core::types::UiLanguage;

        assert_eq!(
            command_from_menu_id(MENU_ID_OPEN_MAIN),
            Some(TrayCommand::OpenMainWindow)
        );
        assert_eq!(
            command_from_menu_id(MENU_ID_SQUARE_TO_SEARCH),
            Some(TrayCommand::SquareToSearch)
        );
        assert_eq!(
            command_from_menu_id(MENU_ID_LIVE_TRANSLATE),
            Some(TrayCommand::ToggleLiveTranslate)
        );
        assert_eq!(
            command_from_menu_id(MENU_ID_SETTINGS),
            Some(TrayCommand::OpenSettings)
        );
        assert_eq!(command_from_menu_id(MENU_ID_QUIT), Some(TrayCommand::Quit));
        assert_eq!(command_from_menu_id("sts.unknown"), None);

        let vi = menu_labels(UiLanguage::Vietnamese);
        let en = menu_labels(UiLanguage::English);
        assert_eq!(
            vi[0],
            sts_core::i18n::tray_open_main(UiLanguage::Vietnamese)
        );
        assert_eq!(en[0], sts_core::i18n::tray_open_main(UiLanguage::English));
        assert_ne!(vi, en);
        assert_eq!(vi[3], "Cài đặt");
        assert_eq!(en[3], "Settings");
        assert_eq!(vi[4], "Thoát");
        assert_eq!(en[4], "Quit");
    }

    #[test]
    fn default_tray_icon_rgba_has_valid_32x32_dimensions() {
        let (rgba, width, height) = default_tray_icon_rgba();
        assert_eq!((width, height), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert!(rgba.iter().any(|&b| b != 0));
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn tray_click_filter_forwards_left_click_up_and_double_click() {
        use tray_icon::{Rect, TrayIconId, dpi::PhysicalPosition};

        let id = TrayIconId::new("test");
        let position = PhysicalPosition::default();
        let rect = Rect::default();

        assert!(is_open_main_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
        }));
        assert!(is_open_main_tray_event(&TrayIconEvent::DoubleClick {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
        }));
        assert!(!is_open_main_tray_event(&TrayIconEvent::Click {
            id: id.clone(),
            position,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Down,
        }));
        assert!(!is_open_main_tray_event(&TrayIconEvent::Click {
            id,
            position,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        }));
    }
}
