// SPDX-License-Identifier: MIT

//! Cross-platform OS-native application and URL launcher for
//! `DesktopCommand::OpenApp`.
//!
//! Resolves friendly spoken app names (`"Chrome"`, `"Google Chrome"`,
//! `"Settings"`, `"VS Code"`, `"Notepad"`, `"Calculator"`, `"https://..."`,
//! etc.) to real executables or OS launch verbs without relying on fragile
//! Start-menu or Spotlight hotkey timings.

use std::process::{Command, Stdio};

/// Normalizes a user/model app string to a canonical key for alias lookup.
pub fn normalize_app_key(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Launches or focuses an application or `http(s)` URL cleanly on the host OS.
pub fn launch_app(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim_end_matches('.');
    if trimmed.is_empty() {
        return Err("empty app name".to_owned());
    }
    const FORBIDDEN: &[char] = &[';', '|', '&', '`', '$', '>', '<', '\n', '\r'];
    if trimmed.chars().any(|c| FORBIDDEN.contains(&c)) {
        return Err("refused app name with shell metacharacters".to_owned());
    }

    let key = normalize_app_key(trimmed);
    let is_url = key.starts_with("https://") || key.starts_with("http://");

    #[cfg(target_os = "windows")]
    {
        return launch_app_windows(trimmed, &key, is_url);
    }

    #[cfg(target_os = "macos")]
    {
        return launch_app_macos(trimmed, &key, is_url);
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        launch_app_linux(trimmed, &key, is_url)
    }
}

#[cfg(target_os = "windows")]
fn launch_app_windows(raw: &str, key: &str, is_url: bool) -> Result<String, String> {
    use std::path::{Path, PathBuf};

    if is_url {
        return spawn_windows_start(raw, &format!("Opened {raw}"));
    }

    if matches!(key, "settings" | "system settings" | "windows settings") {
        return spawn_windows_start("ms-settings:", "Opened Windows Settings");
    }

    let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let app_data = std::env::var("APPDATA").unwrap_or_default();

    let candidates: Vec<PathBuf> = match key {
        "chrome" | "google chrome" | "googlechrome" | "browser" => vec![
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(&local_app_data).join(r"Google\Chrome\Application\chrome.exe"),
        ],
        "edge" | "microsoft edge" | "msedge" => vec![
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        ],
        "firefox" | "mozilla firefox" => vec![
            PathBuf::from(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe"),
        ],
        "vscode" | "vs code" | "visual studio code" | "code" => vec![
            PathBuf::from(&local_app_data).join(r"Programs\Microsoft VS Code\Code.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft VS Code\Code.exe"),
        ],
        "cursor" => vec![
            PathBuf::from(&local_app_data).join(r"Programs\cursor\Cursor.exe"),
        ],
        "spotify" => vec![
            PathBuf::from(&app_data).join(r"Spotify\Spotify.exe"),
        ],
        "discord" => vec![
            PathBuf::from(&local_app_data).join(r"Discord\Update.exe"),
        ],
        "slack" => vec![
            PathBuf::from(&local_app_data).join(r"slack\slack.exe"),
        ],
        _ => Vec::new(),
    };

    for path in &candidates {
        if path.exists() {
            // Discord Update.exe needs `--processStart Discord.exe`
            let mut cmd = Command::new(path);
            if key == "discord" && path.file_name().is_some_and(|n| n == "Update.exe") {
                cmd.args(["--processStart", "Discord.exe"]);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed launching {}: {e}", path.display()))?;
            focus_matching_window_hint(key);
            return Ok(format!("Opened {raw}"));
        }
    }

    // Known built-in Windows binaries / shell verbs
    let direct_exe = match key {
        "notepad" => Some("notepad.exe"),
        "calculator" | "calc" => Some("calc.exe"),
        "explorer" | "file explorer" | "files" | "finder" => Some("explorer.exe"),
        "terminal" | "windows terminal" => Some("wt.exe"),
        "powershell" => Some("powershell.exe"),
        "cmd" | "command prompt" => Some("cmd.exe"),
        "paint" | "mspaint" => Some("mspaint.exe"),
        "snipping tool" | "screenshot" => Some("SnippingTool.exe"),
        "task manager" | "taskmgr" => Some("taskmgr.exe"),
        "control panel" => Some("control.exe"),
        "word" | "microsoft word" => Some("winword"),
        "excel" | "microsoft excel" => Some("excel"),
        "powerpoint" | "microsoft powerpoint" => Some("powerpnt"),
        "outlook" | "mail" => Some("outlook"),
        "chrome" | "google chrome" => Some("chrome"),
        "edge" | "microsoft edge" => Some("msedge"),
        "firefox" => Some("firefox"),
        "vscode" | "vs code" | "visual studio code" | "code" => Some("code"),
        _ => None,
    };

    if let Some(target) = direct_exe {
        if target.ends_with(".exe") && Path::new(target).is_absolute() {
            Command::new(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed launching {target}: {e}"))?;
            return Ok(format!("Opened {raw}"));
        }
        return spawn_windows_start(target, &format!("Opened {raw}"));
    }

    // Fallback: ask Windows Shell (`cmd /C start "" <raw>`) which resolves App Paths & PATH
    spawn_windows_start(raw, &format!("Opened {raw}"))
}

#[cfg(target_os = "windows")]
fn spawn_windows_start(target: &str, ok_msg: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = Command::new("cmd")
        .args(["/C", "start", "", target])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed invoking Windows start for `{target}`: {e}"))?;
    if status.success() {
        Ok(ok_msg.to_owned())
    } else {
        Err(format!("Windows could not launch `{target}` (exit {status})"))
    }
}

/// Gives a newly launched/existing Windows app window a tiny nudge if needed.
#[cfg(target_os = "windows")]
fn focus_matching_window_hint(_key: &str) {
    // Spawning chrome.exe / msedge.exe / notepad.exe directly with normal
    // startup info already activates/focuses the new or existing window cleanly.
}

#[cfg(target_os = "macos")]
fn launch_app_macos(raw: &str, key: &str, is_url: bool) -> Result<String, String> {
    if is_url {
        let st = Command::new("open")
            .arg(raw)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("open failed: {e}"))?;
        return if st.success() {
            Ok(format!("Opened {raw}"))
        } else {
            Err(format!("macOS could not open `{raw}`"))
        };
    }
    let app_name = match key {
        "chrome" | "google chrome" => "Google Chrome",
        "safari" => "Safari",
        "edge" | "microsoft edge" => "Microsoft Edge",
        "firefox" => "Firefox",
        "vscode" | "vs code" | "visual studio code" | "code" => "Visual Studio Code",
        "cursor" => "Cursor",
        "settings" | "system settings" | "system preferences" => "System Settings",
        "finder" | "files" => "Finder",
        "terminal" => "Terminal",
        "notes" | "notepad" => "Notes",
        "calculator" | "calc" => "Calculator",
        "mail" => "Mail",
        "calendar" => "Calendar",
        "messages" => "Messages",
        "spotify" => "Spotify",
        "slack" => "Slack",
        "discord" => "Discord",
        _ => raw,
    };
    let st = Command::new("open")
        .args(["-a", app_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("open -a failed: {e}"))?;
    if st.success() {
        Ok(format!("Opened {app_name}"))
    } else {
        Err(format!("macOS could not launch `{app_name}`"))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn launch_app_linux(raw: &str, key: &str, is_url: bool) -> Result<String, String> {
    if is_url {
        Command::new("xdg-open")
            .arg(raw)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("xdg-open failed: {e}"))?;
        return Ok(format!("Opened {raw}"));
    }
    let bin = match key {
        "chrome" | "google chrome" => "google-chrome",
        "firefox" => "firefox",
        "vscode" | "vs code" | "code" => "code",
        _ => raw,
    };
    Command::new(bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed launching `{bin}`: {e}"))?;
    Ok(format!("Opened {raw}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_app_key_cleans_punctuation_and_casing() {
        assert_eq!(normalize_app_key("  Google Chrome. "), "google chrome");
        assert_eq!(normalize_app_key("\"Chrome\""), "chrome");
    }

    #[test]
    fn launch_app_rejects_empty_and_metacharacters() {
        assert!(launch_app("   ").is_err());
        assert!(launch_app("chrome && calc").is_err());
        assert!(launch_app("notepad; whoami").is_err());
    }
}
