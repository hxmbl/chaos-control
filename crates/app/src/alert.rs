//! Grabbing the user's attention when a chat ping arrives (STRM-685).
//!
//! When the local human is mentioned by someone else, the dock icon is marked
//! to bounce (a critical attention request, which keeps bouncing until the app
//! is activated) and badge-labelled with the number of channels holding unread
//! mentions. The badge is cleared once those channels are read.
//!
//! The workspace only asks for the bounce when the ping is not already in
//! front of the user: macOS ignores attention requests for a frontmost app, so
//! a ping in the selected chat of a focused window is left to the chat and the
//! badge.
//!
//! A user notification was considered first, but `UNUserNotificationCenter`
//! requires a bundled `.app` with a bundle identifier, and `cargo run` is
//! unbundled — so the dock is the route that always works.
//!
//! On other platforms everything here is a no-op for now.

use crate::debug;

/// Bounces the dock icon until the app is next activated. No-op when the
/// attention request cannot be made (not on the main thread, not macOS).
pub fn ping() {
    ping_impl();
}

/// Shows `count` on the dock badge; `0` clears it. No-op when the badge
/// cannot be set (not on the main thread, not macOS).
pub fn set_badge(count: usize) {
    set_badge_impl(count);
}

#[cfg(target_os = "macos")]
fn ping_impl() {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        debug::log(
            debug::Level::Warn,
            "alert",
            "ping not delivered: not on the main thread",
        );
        return;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    // CriticalRequest keeps bouncing until the user brings the app forward;
    // InformationalRequest bounces once, which is easy to miss.
    app.requestUserAttention(objc2_app_kit::NSRequestUserAttentionType::CriticalRequest);
    debug::log(debug::Level::Info, "alert", "dock attention requested");
}

#[cfg(target_os = "macos")]
fn set_badge_impl(count: usize) {
    use objc2_foundation::NSString;

    let Some(mtm) = objc2::MainThreadMarker::new() else {
        debug::log(
            debug::Level::Warn,
            "alert",
            "badge not set: not on the main thread",
        );
        return;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    let label = if count == 0 {
        None
    } else {
        Some(NSString::from_str(&count.to_string()))
    };
    app.dockTile().setBadgeLabel(label.as_deref());
}

#[cfg(not(target_os = "macos"))]
fn ping_impl() {
    debug::log(
        debug::Level::Info,
        "alert",
        "ping not delivered: no alert backend on this platform",
    );
}

#[cfg(not(target_os = "macos"))]
fn set_badge_impl(_count: usize) {}
