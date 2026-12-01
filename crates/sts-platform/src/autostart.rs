//! OS startup autostart synchronization (Windows Registry Run key & Linux XDG `.desktop`).

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

use crate::PlatformError;

/// Windows `HKCU` subkey storing per-user login startup entries.
pub const WINDOWS_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows Registry value name registered for Square to Search.
pub const WINDOWS_VALUE_NAME: &str = "SquareToSearch";
/// XDG autostart desktop entry filename on Linux.
pub const LINUX_DESKTOP_FILENAME: &str = "square-to-search.desktop";

/// Formats the quoted `"<exe>" --minimized` command line used for OS startup entries.
#[must_use]
pub fn format_launch_command(exe_path: &Path) -> String {
    format!("\"{}\" --minimized", exe_path.display())
}

/// Formats an XDG `.desktop` entry launching `exe_path` minimized to tray.
#[must_use]
pub fn format_xdg_desktop_entry(exe_path: &Path) -> String {
    let exec_line = format_launch_command(exe_path);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Square to Search\n\
         Comment=Visual search and continuous live comic translation\n\
         Exec={exec_line}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Writes or removes [`LINUX_DESKTOP_FILENAME`] inside `autostart_dir`.
pub fn sync_xdg_autostart_in_dir(
    autostart_dir: &Path,
    enabled: bool,
    exe_path: &Path,
) -> Result<(), PlatformError> {
    let desktop_path = autostart_dir.join(LINUX_DESKTOP_FILENAME);
    if enabled {
        fs::create_dir_all(autostart_dir).map_err(|err| {
            PlatformError::AutostartFailed(format!(
                "failed to create XDG autostart directory `{}`: {err}",
                autostart_dir.display()
            ))
        })?;
        fs::write(&desktop_path, format_xdg_desktop_entry(exe_path)).map_err(|err| {
            PlatformError::AutostartFailed(format!(
                "failed to write autostart entry `{}`: {err}",
                desktop_path.display()
            ))
        })?;
    } else if let Err(err) = fs::remove_file(&desktop_path)
        && err.kind() != ErrorKind::NotFound
    {
        return Err(PlatformError::AutostartFailed(format!(
            "failed to remove autostart entry `{}`: {err}",
            desktop_path.display()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn resolve_xdg_autostart_dir() -> Result<PathBuf, PlatformError> {
    if let Ok(config_home) = std::env::var("XDG_CONFIG_HOME")
        && !config_home.trim().is_empty()
    {
        return Ok(PathBuf::from(config_home).join("autostart"));
    }
    let home = std::env::var("HOME").map_err(|_| {
        PlatformError::AutostartFailed(String::from(
            "neither XDG_CONFIG_HOME nor HOME is set for XDG autostart",
        ))
    })?;
    Ok(PathBuf::from(home).join(".config").join("autostart"))
}

#[cfg(target_os = "windows")]
mod win_reg {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegCreateKeyW,
        RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    };

    use super::format_launch_command;
    use crate::PlatformError;

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an open HKEY returned by `RegCreateKeyW` or
                // `RegOpenKeyExW` and has not been closed yet.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(once(0)).collect()
    }

    pub(super) fn sync_windows_run_entry(
        subkey: &str,
        value_name: &str,
        enabled: bool,
        exe_path: &Path,
    ) -> Result<(), PlatformError> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value_name);
        let mut key: HKEY = std::ptr::null_mut();

        if enabled {
            // SAFETY: `subkey_w` is nul-terminated UTF-16 and `key` is a valid out-pointer.
            let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, subkey_w.as_ptr(), &mut key) };
            if status != ERROR_SUCCESS {
                return Err(PlatformError::AutostartFailed(format!(
                    "RegCreateKeyW failed for `{subkey}` with Win32 error {status}"
                )));
            }
            let guard = RegKeyGuard(key);

            let command = format_launch_command(exe_path);
            let command_w = to_wide_null(&command);
            let byte_len = u32::try_from(command_w.len().saturating_mul(2)).map_err(|_| {
                PlatformError::AutostartFailed(String::from("autostart command exceeds u32 bytes"))
            })?;

            // SAFETY: `guard.0` is a valid open HKEY, `value_w` and `command_w` are
            // nul-terminated UTF-16 buffers, and `byte_len` equals `command_w.len() * 2`.
            let status = unsafe {
                RegSetValueExW(
                    guard.0,
                    value_w.as_ptr(),
                    0,
                    REG_SZ,
                    command_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(PlatformError::AutostartFailed(format!(
                    "RegSetValueExW failed for `{value_name}` with Win32 error {status}"
                )));
            }
        } else {
            // SAFETY: `subkey_w` is nul-terminated UTF-16 and `key` is a valid out-pointer.
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut key,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if status != ERROR_SUCCESS {
                return Err(PlatformError::AutostartFailed(format!(
                    "RegOpenKeyExW failed for `{subkey}` with Win32 error {status}"
                )));
            }
            let guard = RegKeyGuard(key);

            // SAFETY: `guard.0` is a valid open HKEY and `value_w` is nul-terminated UTF-16.
            let status = unsafe { RegDeleteValueW(guard.0, value_w.as_ptr()) };
            if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
                return Err(PlatformError::AutostartFailed(format!(
                    "RegDeleteValueW failed for `{value_name}` with Win32 error {status}"
                )));
            }
        }

        Ok(())
    }
}

/// Synchronizes OS login autostart for `exe_path` (`--minimized`).
///
/// On Windows, writes or removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SquareToSearch`.
/// On Linux, writes or removes `$XDG_CONFIG_HOME/autostart/square-to-search.desktop`.
pub fn sync_autostart(enabled: bool, exe_path: &Path) -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win_reg::sync_windows_run_entry(WINDOWS_RUN_KEY, WINDOWS_VALUE_NAME, enabled, exe_path)
    }

    #[cfg(target_os = "linux")]
    {
        let dir = resolve_xdg_autostart_dir()?;
        sync_xdg_autostart_in_dir(&dir, enabled, exe_path)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (enabled, exe_path);
        Err(PlatformError::AutostartFailed(String::from(
            "autostart is only supported on Windows and Linux",
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::PlatformError;

    #[test]
    fn sync_xdg_autostart_writes_minimized_desktop_entry_and_removes_when_disabled()
    -> Result<(), PlatformError> {
        let dir = TempDir::new().map_err(|err| PlatformError::AutostartFailed(err.to_string()))?;
        let exe = Path::new("/opt/square-to-search/sts-app");
        let cmd = format_launch_command(exe);
        assert_eq!(cmd, "\"/opt/square-to-search/sts-app\" --minimized");

        sync_xdg_autostart_in_dir(dir.path(), true, exe)?;
        let desktop_file = dir.path().join(LINUX_DESKTOP_FILENAME);
        assert!(desktop_file.exists());
        let content = fs::read_to_string(&desktop_file)
            .map_err(|err| PlatformError::AutostartFailed(err.to_string()))?;
        assert!(content.contains("Type=Application"));
        assert!(content.contains("Exec=\"/opt/square-to-search/sts-app\" --minimized"));

        sync_xdg_autostart_in_dir(dir.path(), false, exe)?;
        assert!(!desktop_file.exists());

        // Disabling again when already absent must remain idempotent.
        sync_xdg_autostart_in_dir(dir.path(), false, exe)?;
        Ok(())
    }
}
