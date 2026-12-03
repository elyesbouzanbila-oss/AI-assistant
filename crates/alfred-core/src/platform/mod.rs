//! Everything that touches the operating system sits behind [`Platform`].
//!
//! Only Windows is implemented for v1. The trait exists so the agent loop,
//! policy and tests never depend on the OS, and so a macOS or Linux backend is
//! an added file rather than a rewrite.

pub mod combo;
pub mod input;
pub mod recorder;
pub mod screenshot;
pub mod transcribe;

#[cfg(not(windows))]
mod stub;
#[cfg(windows)]
mod win;

use std::sync::Arc;

use anyhow::{bail, Result};
use futures_util::future::BoxFuture;

/// Result text for the model; empty when the action has nothing to report.
pub type PlatformFuture<'a> = BoxFuture<'a, Result<String>>;

pub trait Platform: Send + Sync {
    /// Human name of the backend, shown to the model so it knows what it can do.
    fn name(&self) -> &'static str;

    fn open_app<'a>(&'a self, name: &'a str) -> PlatformFuture<'a>;
    fn close_app<'a>(&'a self, target: &'a str) -> PlatformFuture<'a>;
    fn focus_window<'a>(&'a self, target: &'a str) -> PlatformFuture<'a>;
    fn list_windows(&self) -> PlatformFuture<'_>;
    /// Type text, optionally into the first window whose title contains
    /// `window` (brought to the foreground first).
    fn type_text<'a>(&'a self, text: &'a str, window: Option<&'a str>) -> PlatformFuture<'a>;
    /// Press a chord, optionally into the window whose title contains `window`.
    fn press_keys<'a>(&'a self, combo: &'a str, window: Option<&'a str>) -> PlatformFuture<'a>;
    fn click(&self, x: i32, y: i32) -> PlatformFuture<'_>;
    /// Full-screen capture, returned as a `data:image/jpeg;base64,...` URL.
    fn screenshot(&self) -> PlatformFuture<'_>;
    /// Wheel notches at the pointer, positive = down. Moves the cursor first
    /// when a position is given, because the wheel goes wherever it points.
    fn scroll(&self, clicks: i32, position: Option<(i32, i32)>) -> PlatformFuture<'_>;
    /// Text on the clipboard; empty when there is nothing on it.
    fn get_clipboard(&self) -> PlatformFuture<'_>;
    /// Replace the clipboard with `text`.
    fn set_clipboard<'a>(&'a self, text: &'a str) -> PlatformFuture<'a>;
}

pub fn current() -> Arc<dyn Platform> {
    #[cfg(windows)]
    {
        Arc::new(win::WindowsPlatform)
    }
    #[cfg(not(windows))]
    {
        Arc::new(stub::UnsupportedPlatform)
    }
}

/// The window an injected keystroke will reach, given the foreground process.
///
/// The island floats above everything and takes focus when it is clicked, so an
/// unscoped `type_text` can type into Alfred's own composer and still look like
/// it worked. Refusing is the only honest answer: the user saw nothing happen
/// in the app they asked about.
pub fn keystroke_target(self_pid: u32, foreground_pid: u32, title: &str) -> Result<String> {
    if foreground_pid == self_pid {
        bail!(
            "Alfred's own window has focus, so the keystrokes would have gone to Alfred \
             and been lost. Name the target app's window, or call focus_window first, then retry."
        );
    }

    Ok(title.trim().to_string())
}

/// The window a screen-point action would hit, or an error when there is
/// nothing there or it is Alfred itself.
///
/// The island floats over everything, so a click or wheel aimed from a
/// screenshot can land on Alfred instead of the app the user is looking at.
/// Reporting success then would be a lie about where the input went.
pub fn pointed_window(
    self_pid: u32,
    window: Option<(u32, String)>,
    x: i32,
    y: i32,
    action: &str,
) -> Result<String> {
    let Some((pid, title)) = window else {
        bail!(
            "nothing is at {x}, {y}: the point is off-screen or over no window. \
             Take a screenshot and pick a point inside an app."
        );
    };

    if pid == self_pid {
        bail!(
            "that point is over Alfred's own window, so the {action} would have hit Alfred. \
             Pick a point outside the island."
        );
    }

    Ok(title.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystrokes_into_alfred_are_refused() {
        let error =
            keystroke_target(4242, 4242, "Alfred").expect_err("typing into Alfred must fail");
        assert!(format!("{error:#}").contains("Alfred"));
    }

    #[test]
    fn a_click_needs_a_window_under_it() {
        let error =
            pointed_window(4242, None, 10, 20, "click").expect_err("a click on nothing must fail");
        assert!(format!("{error:#}").contains("off-screen"));
    }

    #[test]
    fn a_click_on_alfred_is_refused() {
        let error = pointed_window(4242, Some((4242, "Alfred".into())), 10, 20, "click")
            .expect_err("a click on Alfred must fail");
        assert!(format!("{error:#}").contains("Alfred"));
    }

    #[test]
    fn a_click_on_another_window_names_it() {
        assert_eq!(
            pointed_window(
                4242,
                Some((7, " Untitled - Notepad ".into())),
                10,
                20,
                "click"
            )
            .unwrap(),
            "Untitled - Notepad"
        );
    }

    #[test]
    fn keystrokes_elsewhere_report_the_window() {
        assert_eq!(
            keystroke_target(4242, 7, "  Untitled - Notepad ").unwrap(),
            "Untitled - Notepad"
        );
        assert_eq!(keystroke_target(4242, 7, "").unwrap(), "");
    }
}
