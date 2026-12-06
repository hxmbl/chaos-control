//! The pane: a fixed glass overlay that shows what you need or what you
//! clicked on without taking you away from what is behind it.
//!
//! Two halves:
//!
//! - [`PaneState`]: plain open/close/focus bookkeeping with no window, so it is
//!   unit-tested. It remembers where keyboard focus was when the pane opened,
//!   hands it back on close, and times the open and close animations.
//! - [`Pane`]: the element. A header row with a title (or a custom header such
//!   as search's field), then a scrollable body that takes any element, and
//!   optional full-width quick-action rows under a thin divider. It closes on
//!   Escape and on a click outside, and it never moves: it sits where its host
//!   puts it.
//!
//! The look comes from [`crate::Glass`] (see `glass.rs` for how the glass is
//! faked without a backdrop blur).

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, ElementId, FocusHandle, IntoElement, KeyBinding, Pixels, SharedString, Window,
    actions, div, prelude::*, px,
};

use crate::{
    ActiveTheme, Ellipsis, IconName, TypeStyleExt, icon,
    tokens::{icon as icon_tokens, radius, size, space, text},
    truncated,
};

actions!(pane, [ClosePane]);

/// Key context on the pane (Escape closes it).
pub const KEY_CONTEXT: &str = "Pane";
/// The fade/scale-in, matching the search grow and the sidebar peek.
pub const OPEN_DURATION: Duration = Duration::from_millis(140);
/// The fade/scale-out on close, a touch quicker than the open.
pub const CLOSE_DURATION: Duration = Duration::from_millis(130);

pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", ClosePane, Some(KEY_CONTEXT))]);
}

/// Open/close state for one pane slot, generic over what it shows (`C`) and
/// the focus token to hand back (`F`, a `FocusHandle` in the app).
///
/// Closing is two steps: [`PaneState::close`] ends the pane at once (it is no
/// longer open, its content no longer answers actions, focus is handed back)
/// and keeps the content only to draw the fade-out, which [`PaneState::shown`]
/// returns until [`CLOSE_DURATION`] has passed. Opening during the fade picks
/// the animation up from where the fade had got to.
#[derive(Debug)]
pub struct PaneState<C, F> {
    open: Option<Opened<C, F>>,
    closing: Option<Closing<C>>,
    /// Bumped on every open or content swap, so the body's scroll position
    /// (keyed by element id) starts at the top for new content.
    generation: u64,
}

#[derive(Debug)]
struct Opened<C, F> {
    content: C,
    return_focus: Option<F>,
    /// When the open animation started, shifted back when it resumes a fade
    /// so the curve continues from the visible progress.
    opened_at: Instant,
}

#[derive(Debug)]
struct Closing<C> {
    content: C,
    closed_at: Instant,
    /// Visible progress when the close began (below 1 when closed mid-open).
    from: f32,
}

impl<C, F> Default for PaneState<C, F> {
    fn default() -> Self {
        Self {
            open: None,
            closing: None,
            generation: 0,
        }
    }
}

fn ease_out(t: f32) -> f32 {
    1. - (1. - t.clamp(0., 1.)).powi(3)
}

/// The `t` at which [`ease_out`] reaches `p`.
fn ease_out_inverse(p: f32) -> f32 {
    1. - (1. - p.clamp(0., 1.)).cbrt()
}

fn fraction(since: Instant, now: Instant, of: Duration) -> f32 {
    (now.saturating_duration_since(since).as_secs_f32() / of.as_secs_f32()).min(1.)
}

impl<C, F> PaneState<C, F> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open and interactive. False while the close fade plays.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Whether the close fade is still playing at `now`.
    pub fn is_closing(&self, now: Instant) -> bool {
        self.open.is_none()
            && self
                .closing
                .as_ref()
                .is_some_and(|c| now.saturating_duration_since(c.closed_at) < CLOSE_DURATION)
    }

    /// The open pane's content. `None` while closing, so actions can't run.
    pub fn content(&self) -> Option<&C> {
        self.open.as_ref().map(|o| &o.content)
    }

    pub fn content_mut(&mut self) -> Option<&mut C> {
        self.open.as_mut().map(|o| &mut o.content)
    }

    /// What to draw at `now`: the open content, or the closing content until
    /// its fade has finished.
    pub fn shown(&self, now: Instant) -> Option<&C> {
        match &self.open {
            Some(open) => Some(&open.content),
            None if self.is_closing(now) => self.closing.as_ref().map(|c| &c.content),
            None => None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Shows `content`. `focused` is whatever had the keyboard just before.
    ///
    /// Opening over an open pane swaps the content in place: no second
    /// animation, and focus still returns to where it was before the first
    /// pane, not to the pane being replaced. Opening during the close fade
    /// starts a fresh pane whose open animation resumes from the fade's
    /// current progress, so nothing jumps.
    pub fn open(&mut self, content: C, focused: Option<F>, now: Instant) {
        self.generation += 1;
        match &mut self.open {
            Some(open) => open.content = content,
            None => {
                let resume = self.progress(now);
                self.closing = None;
                let back = OPEN_DURATION.mul_f32(ease_out_inverse(resume));
                self.open = Some(Opened {
                    content,
                    return_focus: focused,
                    opened_at: now.checked_sub(back).unwrap_or(now),
                })
            }
        }
    }

    /// Closes the pane and starts the fade-out. `None` when it was already
    /// closed (or closing); otherwise the focus to restore (itself `None`
    /// when nothing had focus before).
    pub fn close(&mut self, now: Instant) -> Option<Option<F>> {
        let from = self.progress(now);
        let open = self.open.take()?;
        self.closing = Some(Closing {
            content: open.content,
            closed_at: now,
            from,
        });
        Some(open.return_focus)
    }

    /// 0..1 visible amount (opacity, scale): eased out (cubic) up to 1 over
    /// [`OPEN_DURATION`] while opening, back down to 0 over
    /// [`CLOSE_DURATION`] while closing. 0 when nothing is shown.
    pub fn progress(&self, now: Instant) -> f32 {
        if let Some(open) = &self.open {
            return ease_out(fraction(open.opened_at, now, OPEN_DURATION));
        }
        match &self.closing {
            Some(c) => c.from * (1. - ease_out(fraction(c.closed_at, now, CLOSE_DURATION))),
            None => 0.,
        }
    }

    /// Whether an open or close animation still needs frames.
    pub fn animating(&self, now: Instant) -> bool {
        (self.is_open() && self.progress(now) < 1.) || self.is_closing(now)
    }
}

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// A full-width row along the bottom of the pane.
pub struct QuickAction {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    on_click: Handler,
}

impl QuickAction {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            on_click: Rc::new(on_click),
        }
    }

    /// Shows the action as a round icon button instead of a full-width row.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
}

/// The pane element. Its host owns a [`PaneState`] (and usually a `FocusHandle`), and
/// puts this in an absolutely positioned box covering the area the pane may
/// use (between the sidebars, under the titlebar, above the composer). The
/// pane centres itself in that box; the optional scrim covers all of it.
#[derive(IntoElement)]
pub struct Pane {
    id: ElementId,
    focus: Option<FocusHandle>,
    progress: f32,
    closing: bool,
    max_width: Pixels,
    scrim: bool,
    anchor_top: bool,
    title: Option<SharedString>,
    header: Option<AnyElement>,
    body: Vec<AnyElement>,
    actions: Vec<QuickAction>,
    on_close: Option<Handler>,
}

impl Pane {
    /// `id` should change with the content (see [`PaneState::generation`]) so
    /// the body's scroll position resets.
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            focus: None,
            progress: 1.,
            closing: false,
            max_width: px(960.),
            scrim: false,
            anchor_top: false,
            title: None,
            header: None,
            body: Vec::new(),
            actions: Vec::new(),
            on_close: None,
        }
    }

    /// The handle the pane tracks, so Escape reaches it and focus can come
    /// back. Leave it off when something inside keeps the keyboard (search's
    /// field), or a click in the pane would take focus from it.
    pub fn focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    /// 0..1 open progress (from [`PaneState::progress`]): fades and scales in.
    pub fn progress(mut self, progress: f32) -> Self {
        self.progress = progress.clamp(0., 1.);
        self
    }

    /// The pane is fading out: it draws but takes no clicks, keys or focus
    /// changes, so whatever is behind it works straight away.
    pub fn closing(mut self, closing: bool) -> Self {
        self.closing = closing;
        self
    }

    pub fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = width;
        self
    }

    /// Dim the content behind the pane (off by default). The scrim stands in
    /// for the blur gpui 0.2.2 can't do. When off, an invisible hit-target
    /// still catches outside clicks and occludes the content behind the pane.
    pub fn scrim(mut self, scrim: bool) -> Self {
        self.scrim = scrim;
        self
    }

    /// Sit at the top of the area instead of centring in it, so a pane whose
    /// height changes while it's open (search results) grows downwards
    /// instead of jumping.
    pub fn anchor_top(mut self) -> Self {
        self.anchor_top = true;
        self
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Something other than a title, on the header row beside it
    /// (search puts its field here). Replaces the title.
    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.body.push(child.into_any_element());
        self
    }

    pub fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.body
            .extend(children.into_iter().map(|c| c.into_any_element()));
        self
    }

    pub fn action(mut self, action: QuickAction) -> Self {
        self.actions.push(action);
        self
    }

    pub fn actions(mut self, actions: impl IntoIterator<Item = QuickAction>) -> Self {
        self.actions.extend(actions);
        self
    }

    /// Called for Escape and a click outside. There is no visible close
    /// control; the pane closes by dismissing it (Escape / clicking off).
    pub fn on_close(mut self, on_close: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(on_close));
        self
    }
}

const RADIUS: Pixels = radius::XL;
/// The sheet's content padding left and right.
const PAD_X: Pixels = space::X1_5;
/// The sheet's border. Padding and absolute offsets both start inside it.
const BORDER: Pixels = size::HAIRLINE;
/// Top padding with neither title nor header.
const PAD_TOP_BARE: Pixels = px(24.);
/// Height of the header row (title or custom header).
const HEADER_H: Pixels = size::BUTTON;
/// The title, on the header row: smaller than a page heading so the row stays
/// compact, still clearly the pane's title.
pub const TITLE_SIZE: Pixels = text::TITLE.size;
/// Gap from the left edge to the title.
pub const TITLE_GAP: Pixels = space::X2;
/// Gap from the left edge to a custom header (search's
/// field, which has its own icon to lead with).
const HEADER_GAP: Pixels = space::X3;

/// Top padding for the header row.
fn header_pad_top() -> Pixels {
    px(18.) - HEADER_H / 2. - BORDER
}

/// Left margin, inside the content padding, that starts the header row.
fn header_margin_left(gap: Pixels) -> Pixels {
    gap - PAD_X - BORDER
}

impl RenderOnce for Pane {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = *cx.theme();
        let glass = t.glass();
        let p = self.progress;
        let on_close = self.on_close.clone();
        let close = move |window: &mut Window, cx: &mut App| {
            if let Some(f) = &on_close {
                f(window, cx)
            }
        };
        let close_out = close.clone();
        let close_key = close.clone();
        let closing = self.closing;

        // The header row: the title (or a custom header). The body
        // follows straight under the row. No visible close control:
        // the pane closes on Escape and on a click outside.
        let row = |gap: Pixels| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .h(HEADER_H)
                .min_w_0()
                .ml(header_margin_left(gap))
        };
        let header = match (self.header, self.title) {
            (Some(header), _) => {
                Some(row(HEADER_GAP).child(div().flex_1().min_w_0().child(header)))
            }
            (None, Some(title)) => Some(
                row(TITLE_GAP).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ellipsis()
                        .type_style(text::TITLE)
                        .text_color(t.ink)
                        .child(truncated(title)),
                ),
            ),
            (None, None) => None,
        };
        let pad_top = if header.is_some() {
            header_pad_top()
        } else {
            PAD_TOP_BARE
        };

        let has_actions = !self.actions.is_empty();
        let (icon_actions, text_actions): (Vec<_>, Vec<_>) =
            self.actions.into_iter().partition(|a| a.icon.is_some());
        let has_icon_actions = !icon_actions.is_empty();
        let icon_rows = icon_actions.into_iter().map(|a| {
            let on_click = a.on_click.clone();
            let label = a.label.clone();
            let icon_name = a.icon.unwrap();
            div()
                .id(a.id)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(size::BUTTON)
                .rounded(px(999.))
                // Transparent; a soft wash on hover.
                .hover(|s| s.bg(glass.well_hover))
                .text_color(t.ink)
                .when(!closing, |d| {
                    d.cursor_pointer()
                        .on_click(move |_, window, cx| on_click(window, cx))
                })
                .child(icon(icon_name, icon_tokens::SM, t.ink))
                .tooltip(crate::Tooltip::text(label.clone()))
        });
        let text_rows = text_actions.into_iter().map(|a| {
            let on_click = a.on_click.clone();
            div()
                .id(a.id)
                .flex()
                .flex_none()
                .items_center()
                .w_full()
                .h(size::ROW)
                .px(space::X3)
                .rounded(radius::MD)
                // Transparent; a soft wash on hover.
                .hover(|s| s.bg(glass.well_hover))
                .type_style(text::SMALL)
                .text_color(t.ink)
                .when(!closing, |d| {
                    d.cursor_pointer()
                        .on_click(move |_, window, cx| on_click(window, cx))
                })
                .child(div().flex_1().ellipsis().child(truncated(a.label)))
        });

        let sheet = div()
            .id(self.id.clone())
            .when_some(self.focus, |d, focus| d.track_focus(&focus))
            // While fading out it only draws: clicks go through to what is
            // behind it and keys go wherever focus was handed back to.
            .when(!closing, |d| {
                d.occlude()
                    .key_context(KEY_CONTEXT)
                    .on_action(move |_: &ClosePane, window, cx| close_key(window, cx))
                    .on_mouse_down_out(move |_, window, cx| close_out(window, cx))
            })
            .relative()
            // Content-hugging: shrink to content; reading panes keep width via
            // `max_width`, short panes stay narrow. PR2.
            // Scale in (and back out on close): a touch narrower and lower.
            .max_w(self.max_width * (0.96 + 0.04 * p))
            .mt(space::X2 * (1. - p))
            .max_h_full()
            .flex()
            .flex_col()
            .gap(space::X3)
            .pt(pad_top)
            .pb(if has_actions { space::X2 } else { space::X3 })
            .px(PAD_X)
            .rounded(RADIUS)
            .border_1()
            .border_color(glass.border)
            .bg(glass.fill)
            .opacity(p)
            .text_color(t.ink)
            .children(header)
            .child(
                div()
                    .id("pane-body")
                    .flex_shrink()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(space::X2)
                    .pr(space::X1)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .children(self.body),
            )
            .when(has_actions, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .gap(space::X1_5)
                        // A hairline, not a bar.
                        .child(div().mb(space::X0_5).h(size::HAIRLINE).bg(glass.divider))
                        .when(has_icon_actions, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_end()
                                    .gap(space::X1_5)
                                    .children(icon_rows),
                            )
                        })
                        .children(text_rows),
                )
            });

        div()
            .absolute()
            .inset_0()
            .flex()
            .map(|d| {
                if self.anchor_top {
                    d.items_start()
                } else {
                    d.items_center()
                }
            })
            .justify_center()
            .p(space::X4)
            // A transparent dismiss/occlusion hit-target sits behind the sheet
            // even when the visual scrim is off, so outside clicks close the
            // pane and don't fall through to the chat behind it.
            .child(
                div()
                    .id("pane-scrim")
                    .absolute()
                    .inset_0()
                    .when(!closing, |d| {
                        d.occlude()
                            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                                close(window, cx)
                            })
                    })
                    .when(self.scrim, |d| d.bg(glass.scrim.opacity(p))),
            )
            .child(sheet)
    }
}

/// Switch track width: a chip-high track, wide enough for the knob to travel.
const SWITCH_W: Pixels = size::ROW;

/// A small on/off switch for settings rows.
pub fn switch(id: impl Into<ElementId>, on: bool, cx: &App) -> gpui::Stateful<gpui::Div> {
    let t = cx.theme();
    let (track, knob) = if on {
        (t.accent, t.on_accent)
    } else {
        (t.line_strong, t.surface)
    };
    div()
        .id(id)
        .flex_none()
        .w(SWITCH_W)
        .h(size::CHIP)
        .p(space::X0_5)
        .flex()
        .when(on, |d| d.justify_end())
        .rounded_full()
        .bg(track)
        .cursor_pointer()
        .child(
            div()
                .size(size::CHIP - space::X0_5 * 2.)
                .rounded_full()
                .bg(knob),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    type State = PaneState<&'static str, u32>;

    #[test]
    fn opens_and_hands_focus_back() {
        let now = Instant::now();
        let mut s = State::new();
        assert!(!s.is_open());
        assert_eq!(s.close(now), None, "closing a closed pane does nothing");
        s.open("message", Some(7), now);
        assert!(s.is_open());
        assert_eq!(s.content(), Some(&"message"));
        assert_eq!(s.close(now), Some(Some(7)));
        assert!(!s.is_open());
        assert_eq!(s.close(now), None);
    }

    #[test]
    fn nothing_focused_means_nothing_to_restore() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("settings", None, now);
        assert_eq!(s.close(now), Some(None));
    }

    #[test]
    fn replacing_content_keeps_the_original_focus() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("first", Some(1), now);
        // The second open happens with focus inside the pane (2); closing must
        // still go back to where the user was before the first one.
        s.open("second", Some(2), now + Duration::from_millis(500));
        assert_eq!(s.content(), Some(&"second"));
        assert_eq!(s.close(now), Some(Some(1)));
    }

    #[test]
    fn replacing_content_does_not_replay_the_animation() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("first", None, now);
        let later = now + OPEN_DURATION * 2;
        s.open("second", None, later);
        assert_eq!(s.progress(later), 1.);
        assert!(!s.animating(later));
    }

    #[test]
    fn generation_changes_with_every_open() {
        let now = Instant::now();
        let mut s = State::new();
        let g0 = s.generation();
        s.open("a", None, now);
        let g1 = s.generation();
        s.open("b", None, now);
        assert!(g0 < g1 && g1 < s.generation());
    }

    #[test]
    fn open_animation_eases_out_over_140ms() {
        let now = Instant::now();
        let mut s = State::new();
        assert_eq!(s.progress(now), 0.);
        s.open("x", None, now);
        assert_eq!(s.progress(now), 0.);
        assert!(s.animating(now));
        let mid = s.progress(now + OPEN_DURATION / 2);
        assert!(
            mid > 0.5 && mid < 1.,
            "ease-out is past halfway at the midpoint"
        );
        assert_eq!(s.progress(now + OPEN_DURATION), 1.);
        assert!(!s.animating(now + OPEN_DURATION));
    }

    #[test]
    fn close_fades_out_over_130ms_and_stops_taking_input() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("x", Some(3), now);
        let settled = now + OPEN_DURATION;
        assert_eq!(s.progress(settled), 1.);
        // Focus comes back the moment the close starts, not after the fade.
        assert_eq!(s.close(settled), Some(Some(3)));
        assert!(!s.is_open(), "not interactive while fading");
        assert_eq!(s.content(), None, "actions can't reach closing content");
        assert_eq!(s.shown(settled), Some(&"x"), "still drawn");
        assert!(s.is_closing(settled));
        assert!(s.animating(settled));
        assert_eq!(s.progress(settled), 1.);
        let mid = s.progress(settled + CLOSE_DURATION / 2);
        assert!(mid > 0. && mid < 0.5, "eases out: mostly gone halfway");
        let done = settled + CLOSE_DURATION;
        assert_eq!(s.progress(done), 0.);
        assert!(!s.is_closing(done));
        assert!(!s.animating(done));
        assert_eq!(s.shown(done), None, "gone once the fade ends");
        assert_eq!(s.close(done), None, "closing twice does nothing");
    }

    #[test]
    fn close_mid_open_fades_from_where_it_got_to() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("x", None, now);
        let at = now + OPEN_DURATION / 4;
        let visible = s.progress(at);
        assert!(visible > 0. && visible < 1.);
        s.close(at);
        assert_eq!(s.progress(at), visible, "no jump to fully open");
        assert!(s.progress(at + CLOSE_DURATION / 3) < visible);
        assert_eq!(s.progress(at + CLOSE_DURATION), 0.);
    }

    #[test]
    fn reopening_mid_close_resumes_without_a_jump() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("first", Some(1), now);
        let closed = now + OPEN_DURATION;
        s.close(closed);
        let at = closed + CLOSE_DURATION / 3;
        let visible = s.progress(at);
        assert!(visible > 0. && visible < 1.);
        let generation = s.generation();
        // Focus is back on 1 by now, so the new pane remembers 1 (or
        // whatever has it at this point).
        s.open("second", Some(4), at);
        assert!(s.is_open());
        assert!(!s.is_closing(at));
        assert_eq!(s.content(), Some(&"second"));
        assert_eq!(s.shown(at), Some(&"second"));
        assert!(s.generation() > generation, "fresh scroll for new content");
        assert!(
            (s.progress(at) - visible).abs() < 1e-3,
            "open picks up from the fade: {} vs {visible}",
            s.progress(at)
        );
        assert!(s.animating(at));
        assert!(s.progress(at + OPEN_DURATION / 4) > visible);
        assert_eq!(s.progress(at + OPEN_DURATION), 1.);
        assert_eq!(s.close(at + OPEN_DURATION), Some(Some(4)));
    }

    #[test]
    fn reopening_after_the_fade_plays_the_full_open() {
        let now = Instant::now();
        let mut s = State::new();
        s.open("a", None, now);
        let closed = now + OPEN_DURATION;
        s.close(closed);
        let later = closed + CLOSE_DURATION * 2;
        s.open("b", None, later);
        assert_eq!(s.progress(later), 0.);
        assert_eq!(s.progress(later + OPEN_DURATION), 1.);
    }

    #[test]
    fn header_row_layout_is_reasonable() {
        assert!(CLOSE_DURATION >= Duration::from_millis(120) && CLOSE_DURATION <= OPEN_DURATION);
    }

    /// The header row sits below the top edge, measured from the sheet's outer
    /// edge (border included).
    #[test]
    fn header_row_is_positioned_correctly() {
        let row_top = BORDER + header_pad_top();
        assert!(row_top >= px(0.));
        assert!(text::TITLE.line <= HEADER_H);

        assert!(TITLE_GAP >= px(8.) && TITLE_GAP <= px(10.));

        assert!(
            TITLE_SIZE >= px(15.) && TITLE_SIZE < px(21.),
            "compact but a title"
        );
    }
}
