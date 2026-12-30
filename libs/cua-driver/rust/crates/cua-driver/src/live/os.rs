// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the live layer needs to know about the operating system. The rules
//! that use these facts are platform-neutral, so every platform builds and
//! tests them. Input, capture and accessibility stay in the native SDK;
//! capture backends are in `source` and process identity in `target`.

use std::time::Duration;

/// The modifier of application shortcuts.
pub const PRIMARY: &str = if cfg!(target_os = "macos") {
    "cmd"
} else {
    "ctrl"
};

/// AppKit shows hover feedback only in the active app. There a hover needs
/// foreground delivery, and it activates the view's window first.
pub const HOVER_ACTIVATES: bool = cfg!(target_os = "macos");

/// The accessibility role of a native tooltip that is its own window. Its
/// image is shown read only and never becomes the actor's window.
pub const TOOLTIP_ROLE: Option<&str> = if cfg!(target_os = "macos") {
    Some("AXHelpTag")
} else {
    None
};

/// macOS window bounds are in points. Windows reports physical pixels and
/// the Wayland desktop frame uses logical pixels.
pub const BOUNDS_IN_POINTS: bool = cfg!(target_os = "macos");

/// How long an app needs to register a pointer move as a hover where the
/// native move returns first. The X11 SDK dwells inside its own move
/// (`move_dwell_ms`).
pub fn hover_dwell() -> Option<Duration> {
    #[cfg(target_os = "windows")]
    {
        Some(platform_windows::input::mouse::hover_dwell())
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// The dwell a desktop pointer move asks of the SDK. On X11 a desktop move
/// observes hover effects only with one, so use the SDK default.
pub fn move_dwell_ms() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        (!platform_linux::wayland::is_wayland())
            .then(|| platform_linux::input::clamp_hover_dwell(None))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The budget of the single read-only retry after a cold accessibility
/// provider returned no control within the default walk. The first Windows
/// UIA call can still be loading COM or connecting to the provider.
pub const COLD_TREE_RETRY_MS: Option<u64> = if cfg!(target_os = "windows") {
    Some(5_000)
} else {
    None
};

/// Whether native menus fit the session's delivery. The X11 menu tool binds
/// the window and honors background delivery. Other native menu routes may
/// activate a window, so they need foreground delivery.
pub fn menus(foreground: bool) -> bool {
    #[cfg(target_os = "linux")]
    {
        let _ = foreground;
        platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11
    }
    #[cfg(not(target_os = "linux"))]
    {
        foreground
    }
}

/// Env override for live `computer` screenshot encoding (`jpeg` or `png`).
pub const LIVE_FORMAT_ENV: &str = "CUA_DRIVER_LIVE_FORMAT";

/// Screenshot encoding passed by live `computer` views and `Camera` previews.
/// Both callers must agree so `Camera` anchor digests match unchanged frames.
/// On Windows, defaults to `"jpeg"` (q=85) for faster encoding and smaller
/// MCP payloads; set `CUA_DRIVER_LIVE_FORMAT=png` to force PNG.
/// On Linux, `get_window_state` does not accept `screenshot_format`, so `None`.
pub fn live_screenshot_format() -> Option<&'static str> {
    resolve_live_screenshot_format(
        cfg!(target_os = "windows"),
        cfg!(target_os = "macos"),
        std::env::var(LIVE_FORMAT_ENV).ok().as_deref(),
    )
}

fn resolve_live_screenshot_format(
    windows: bool,
    macos: bool,
    env: Option<&str>,
) -> Option<&'static str> {
    if !windows && !macos {
        return None;
    }
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("png") => None,
        Some("jpeg" | "jpg") => Some("jpeg"),
        _ if windows => Some("jpeg"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_live_screenshot_format;

    #[test]
    fn live_screenshot_format_defaults_and_overrides() {
        assert_eq!(resolve_live_screenshot_format(true, false, None), Some("jpeg"));
        assert_eq!(resolve_live_screenshot_format(true, false, Some("png")), None);
        assert_eq!(resolve_live_screenshot_format(false, true, None), None);
        assert_eq!(
            resolve_live_screenshot_format(false, true, Some("jpeg")),
            Some("jpeg")
        );
        assert_eq!(
            resolve_live_screenshot_format(false, false, Some("jpeg")),
            None
        );
    }
}
