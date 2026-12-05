//! Transient notifications in the app shell (STRM-833).
//!
//! Toasts are short-lived and never block the room: one app-level [`show`]
//! call puts a card at the top centre of the window, over the room and under
//! the profile editor and search. The card is fluid — the width is capped but
//! never fixed, its height follows the message, and the text wraps — so it
//! adapts to the window instead of assuming the measured desktop frame.
//!
//! Severity never relies on colour alone: info, warning and error each use a
//! different icon and the title/body carry the meaning. GPUI 0.2.2 has no
//! accessibility tree yet, so assistive-tech announcement stays a follow-up;
//! the copy is written to stand on its own until then.
//!
//! Repeated reports can share a [`Toast::key`]: a later toast with the same
//! key replaces the older card and resets its timeout, so flapping states
//! (an agent cycling offline and back) leave one line instead of a stack.
//!
//! Manual check (there is no UI test harness for the window yet):
//!
//! 1. Rename the profile to a taken name three times quickly. Three cards
//!    stack newest first; a fourth pushes the oldest off. Warning cards leave
//!    on their own after 8 seconds, counting from when each appeared.
//! 2. Press the ✕ on the middle card. It fades out and the others stay put.
//! 3. While a card is up, type in the composer and open a pane: nothing below
//!    the card moves, because the host floats without taking layout space.
//! 4. Narrow the window: the card stops at the window edges and its text
//!    wraps instead of clipping.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationElement, AnimationExt, App, Context, Div, Entity, Global, Hsla, Render,
    SharedString, Stateful, WeakEntity, Window, div, ease_out_quint, prelude::*, px,
};
use ui::{
    ActiveTheme, Elevation, IconName, Theme, Tooltip, TypeStyleExt, icon,
    tokens::{icon as icons, radius, size, space, text},
};

/// How many cards may be on screen at once. A fourth drops the oldest.
const MAX_VISIBLE: usize = 3;
/// A ceiling, not a fixed width. The card is as wide as the window allows
/// below this, and its height follows the text.
const MAX_WIDTH: gpui::Pixels = px(440.);
/// Enter and exit motion. Short enough to stay out of the way.
const ENTER: Duration = Duration::from_millis(180);
const EXIT: Duration = Duration::from_millis(160);

#[allow(dead_code)] // Info and Error are part of the system; the rename uses Warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    fn timeout(self) -> Duration {
        match self {
            Severity::Info => Duration::from_secs(4),
            Severity::Warning => Duration::from_secs(8),
            Severity::Error => Duration::from_secs(10),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Severity::Info => IconName::Info,
            Severity::Warning => IconName::Warning,
            Severity::Error => IconName::XCircle,
        }
    }

    /// The severity as a word, so it never rests on colour or icon shape
    /// alone. Also shown as the badge's tooltip.
    fn label(self) -> &'static str {
        match self {
            Severity::Info => "Info",
            Severity::Warning => "Warning",
            Severity::Error => "Error",
        }
    }

    fn color(self, theme: &Theme) -> Hsla {
        match self {
            Severity::Info => theme.notice_info,
            Severity::Warning => theme.notice_warning,
            Severity::Error => theme.notice_error,
        }
    }
}

/// One notification. Build it with [`Toast::new`], then optionally add a
/// [`Toast::body`], a custom [`Toast::timeout`] and a dedupe [`Toast::key`].
#[derive(Clone, Debug)]
pub struct Toast {
    pub severity: Severity,
    pub title: SharedString,
    pub body: Option<SharedString>,
    pub timeout: Duration,
    /// When set, a newer toast with the same key replaces this one instead of
    /// stacking beside it. Use the transition that is being reported, not just
    /// the agent, so different outcomes can still be seen in turn.
    pub key: Option<SharedString>,
}

impl Toast {
    pub fn new(severity: Severity, title: impl Into<SharedString>) -> Self {
        Self {
            severity,
            title: title.into(),
            body: None,
            timeout: severity.timeout(),
            key: None,
        }
    }

    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body = Some(body.into());
        self
    }

    #[allow(dead_code)] // part of the reusable API; severity defaults cover today's callers
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Collapses repeated reports of the same thing. Showing a toast with a key
    /// that is already on screen replaces that card and resets its timeout, so
    /// a flapping state cannot fill the stack with duplicates.
    pub fn key(mut self, key: impl Into<SharedString>) -> Self {
        self.key = Some(key.into());
        self
    }
}

struct Entry {
    id: u64,
    toast: Toast,
    closing: Option<Instant>,
}

/// The order and lifetime bookkeeping, kept free of GPUI so stacking and
/// dismissal can be unit-tested.
#[derive(Default)]
struct ToastQueue {
    /// Newest first: it renders at the top and the oldest falls off the bottom.
    entries: Vec<Entry>,
    next_id: u64,
}

impl ToastQueue {
    fn push(&mut self, toast: Toast) -> u64 {
        // A keyed report replaces the older card with the same key. Removing it
        // first also gives the replacement a fresh id, so any timeout or exit
        // task still aimed at the old card cannot touch the new one.
        if let Some(key) = toast.key.clone() {
            self.entries
                .retain(|entry| entry.toast.key.as_ref() != Some(&key));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.entries.insert(
            0,
            Entry {
                id,
                toast,
                closing: None,
            },
        );
        self.entries.truncate(MAX_VISIBLE);
        id
    }

    /// Begins the exit animation. False when the card is already closing or
    /// gone, so a timeout that races a manual dismiss is harmless.
    fn close(&mut self, id: u64) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        if entry.closing.is_some() {
            return false;
        }
        entry.closing = Some(Instant::now());
        true
    }

    fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }
}

struct ToastLink(WeakEntity<ToastHost>);

impl Global for ToastLink {}

/// Makes `host` the window's toast target. Called once by the workspace.
pub fn init(host: &Entity<ToastHost>, cx: &mut App) {
    cx.set_global(ToastLink(host.downgrade()));
}

/// Shows a toast from anywhere in the app. A no-op (logged) before the
/// workspace has installed its host, so early startup paths stay harmless.
pub fn show(cx: &mut App, toast: Toast) {
    let Some(host) = cx.try_global::<ToastLink>().map(|link| link.0.clone()) else {
        crate::debug::log(
            crate::debug::Level::Warn,
            "toast",
            "toast dropped: no host installed",
        );
        return;
    };
    if host.update(cx, |host, cx| host.show(toast, cx)).is_err() {
        crate::debug::log(
            crate::debug::Level::Warn,
            "toast",
            "toast dropped: host was released",
        );
    }
}

/// A warning built for the profile rename path: the display name was saved,
/// but the `@` alias could not change.
pub fn alias_not_saved(
    refused: chaos_core::host::AliasRefusal,
    kept: Option<Arc<str>>,
    handle: &str,
) -> Toast {
    use chaos_core::host::AliasRefusal;

    let reason = match refused {
        AliasRefusal::Taken => "Name already taken".to_string(),
        AliasRefusal::Empty => "Name can't be empty".to_string(),
        AliasRefusal::TooLong => "Name is too long for an @mention".to_string(),
        AliasRefusal::NotAToken => "Name can't be used as an @mention".to_string(),
        AliasRefusal::Reserved => "That name is reserved".to_string(),
    };
    let keep = match kept {
        Some(alias) => format!("kept \"{alias}\""),
        None => format!("@{handle} still reaches you"),
    };
    Toast::new(Severity::Warning, "Alias not saved")
        .body(format!("{reason}, {keep}"))
        .key("profile-alias")
}

pub struct ToastHost {
    queue: ToastQueue,
}

impl ToastHost {
    pub fn new() -> Self {
        Self {
            queue: ToastQueue::default(),
        }
    }

    pub fn show(&mut self, toast: Toast, cx: &mut Context<Self>) {
        let timeout = toast.timeout;
        let id = self.queue.push(toast);
        Self::arm_timeout(id, timeout, cx);
        cx.notify();
    }

    fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.queue.close(id) {
            cx.notify();
            Self::arm_removal(id, cx);
        }
    }

    fn arm_timeout(id: u64, after: Duration, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            this.update(cx, |this, cx| {
                if this.queue.close(id) {
                    cx.notify();
                    Self::arm_removal(id, cx);
                }
            })
            .ok();
        });
        task.detach();
    }

    fn arm_removal(id: u64, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(EXIT).await;
            this.update(cx, |this, cx| {
                if this.queue.remove(id) {
                    cx.notify();
                }
            })
            .ok();
        });
        task.detach();
    }

    fn card(entry: &Entry, cx: &mut Context<Self>) -> AnimationElement<Stateful<Div>> {
        let t = *cx.theme();
        let severity = entry.toast.severity;
        let color = severity.color(&t);
        let closing = entry.closing.is_some();
        let id = entry.id;
        let host = cx.entity().downgrade();
        let enter_id = SharedString::from(format!("toast-enter-{id}"));
        let exit_id = SharedString::from(format!("toast-exit-{id}"));
        let card_id = SharedString::from(format!("toast-{id}"));
        let severity_id = SharedString::from(format!("toast-severity-{id}"));
        let dismiss_id = SharedString::from(format!("toast-dismiss-{id}"));
        let body = entry.toast.body.clone();

        let card = div()
            .id(card_id)
            .occlude()
            .w_full()
            .flex()
            .items_start()
            .gap(space::X3)
            .px(space::X4)
            .py(space::X3)
            .rounded(radius::LG)
            .bg(t.surface)
            .border_1()
            .border_color(t.line)
            .shadow(t.elevation(Elevation::Overlay))
            .child(
                div()
                    .id(severity_id)
                    .size(size::BUTTON_SM)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius::MD)
                    .bg(color.opacity(0.14))
                    .tooltip(Tooltip::text(severity.label()))
                    .child(icon(severity.icon(), icons::MD, color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(space::X0_5)
                    .child(
                        div()
                            .type_style(text::BODY)
                            .font_weight(text::SEMIBOLD)
                            .text_color(t.ink)
                            .child(entry.toast.title.clone()),
                    )
                    .when_some(body, |d, body| {
                        d.child(
                            div()
                                .type_style(text::SMALL)
                                .text_color(t.muted)
                                .child(body),
                        )
                    }),
            )
            .child(
                div()
                    .id(dismiss_id)
                    .size(size::CHIP)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius::SM)
                    .cursor_pointer()
                    .hover(move |s| s.bg(t.hover))
                    .tooltip(Tooltip::text("Dismiss"))
                    .on_click(move |_, _, cx| {
                        let _ = host.update(cx, |host, cx| host.dismiss(id, cx));
                    })
                    .child(icon(IconName::X, icons::SM, t.muted)),
            );

        // The margin shift is the "rise": 4px on the way in, and the reverse
        // on the way out. Opacity carries the rest.
        card.with_animation(
            if closing { exit_id } else { enter_id },
            Animation::new(if closing { EXIT } else { ENTER }).with_easing(ease_out_quint()),
            move |el, delta| {
                if closing {
                    el.opacity(1.0 - delta).mt(space::X1 * -delta)
                } else {
                    el.opacity(delta).mt(space::X1 * (1.0 - delta))
                }
            },
        )
    }
}

impl Render for ToastHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cards = self
            .queue
            .entries
            .iter()
            .map(|entry| Self::card(entry, cx))
            .collect::<Vec<_>>();

        div()
            .absolute()
            .top(space::X3)
            .left_0()
            .right_0()
            .px(space::X4)
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(MAX_WIDTH)
                    .flex()
                    .flex_col()
                    .gap(space::X2)
                    .children(cards),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(n: u64) -> Toast {
        Toast::new(Severity::Info, format!("toast {n}"))
    }

    #[test]
    fn newest_is_first_and_only_the_last_three_stay_visible() {
        let mut queue = ToastQueue::default();
        for n in 0..4 {
            queue.push(toast(n));
        }
        let titles: Vec<_> = queue
            .entries
            .iter()
            .map(|entry| entry.toast.title.to_string())
            .collect();
        assert_eq!(titles, ["toast 3", "toast 2", "toast 1"]);
    }

    #[test]
    fn closing_twice_is_a_no_op_and_removal_is_by_id() {
        let mut queue = ToastQueue::default();
        let first = queue.push(toast(0));
        let second = queue.push(toast(1));
        assert!(queue.close(first));
        assert!(!queue.close(first));
        assert!(queue.remove(second));
        assert!(!queue.remove(second));
        assert_eq!(queue.entries.len(), 1);
    }

    #[test]
    fn a_keyed_toast_replaces_the_older_one_and_moves_to_the_front() {
        let mut queue = ToastQueue::default();
        let first = queue.push(toast(0).key("agent:bot:state"));
        queue.push(toast(1));
        let replacement = queue.push(toast(2).key("agent:bot:state"));

        assert_ne!(first, replacement);
        assert_eq!(queue.entries.len(), 2);
        assert_eq!(queue.entries[0].id, replacement);
        assert_eq!(queue.entries[0].toast.title, "toast 2");
        // The old id is gone, so a stale timeout or exit task is harmless.
        assert!(!queue.close(first));
    }

    #[test]
    fn a_replacement_reopens_a_card_that_was_already_closing() {
        let mut queue = ToastQueue::default();
        let first = queue.push(toast(0).key("project:p1:open"));
        assert!(queue.close(first));
        let replacement = queue.push(toast(1).key("project:p1:open"));

        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.entries[0].id, replacement);
        assert!(queue.entries[0].closing.is_none());
    }

    #[test]
    fn severity_picks_the_timeout_and_a_caller_can_override_it() {
        assert_eq!(
            Toast::new(Severity::Info, "i").timeout,
            Duration::from_secs(4)
        );
        assert_eq!(
            Toast::new(Severity::Warning, "w").timeout,
            Duration::from_secs(8)
        );
        assert_eq!(
            Toast::new(Severity::Error, "e").timeout,
            Duration::from_secs(10)
        );
        assert_eq!(
            Toast::new(Severity::Error, "e")
                .timeout(Duration::from_secs(2))
                .timeout,
            Duration::from_secs(2)
        );
    }

    #[test]
    fn an_alias_refusal_names_the_reason_and_what_still_works() {
        use chaos_core::host::AliasRefusal;

        let kept = alias_not_saved(AliasRefusal::Taken, Some(Arc::from("d2k")), "hx");
        assert_eq!(kept.title, "Alias not saved");
        assert_eq!(kept.severity, Severity::Warning);
        assert_eq!(
            kept.key.as_ref().map(ToString::to_string).as_deref(),
            Some("profile-alias")
        );
        assert_eq!(
            kept.body.as_ref().map(ToString::to_string).as_deref(),
            Some("Name already taken, kept \"d2k\"")
        );

        let handle = alias_not_saved(AliasRefusal::NotAToken, None, "hx");
        assert_eq!(
            handle.body.as_ref().map(ToString::to_string).as_deref(),
            Some("Name can't be used as an @mention, @hx still reaches you")
        );
    }
}
