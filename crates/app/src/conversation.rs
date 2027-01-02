//! The selected channel's messages.
//!
//! History is shown through GPUI's `list`, which only lays out and paints the rows
//! in view (plus a little overdraw) and remembers measured row heights, so a
//! channel with 100k messages costs about the same per frame as one with 20.
//! Messages arrive whole; appending splices rows onto the end of the list state
//! without touching the heights already measured.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use chaos_core::types::ReviewOutcome;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, Corner, ElementId, Entity, FocusHandle,
    KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent, Pixels, Point,
    ScrollHandle, ScrollWheelEvent, SharedString, Subscription, TouchPhase, WeakEntity, Window,
    anchored, deferred, div, list, prelude::*, px,
};
use model::{Author, Id, Message, PaneContent, ReplyRef, Stance, pane};
use ui::{
    ActiveTheme, Elevation, Ellipsis, IconName, Tooltip, TypeStyleExt, brand_icon, icon,
    tokens::{icon as icons, radius, size, space, text},
    truncated,
};

use crate::{
    claims::{ClaimStatus, ClaimView},
    composer::Composer,
    mention_highlight::KnownMentions,
    pane_host::PaneHost,
    store::{ChatStore, ReactionChip, Reader, StoreEvent},
};

/// Emoji reactions offered in the message actions menu.
const QUICK_REACTIONS: [&str; 6] = ["👍", "✅", "👀", "😂", "❤️", "💀"];

/// The empty state's blurb wraps at about 50 characters.
const EMPTY_MAX_W: f32 = 384.;
/// Hover highlight fade duration for message rows.
const HOVER_FADE: Duration = Duration::from_millis(140);
/// How long a ping keeps pulsing its message row: two soft fades in and out
/// (STRM-818).
const PING_PULSE: Duration = Duration::from_millis(2400);
/// Peak background tint of the ping pulse. Deliberately below a hover's
/// strength: noticeable in peripheral vision, not a flash.
const PING_PEAK_ALPHA: f32 = 0.22;
/// Space above a row that continues the current speaker's group.
const CONTINUED_TOP: Pixels = space::X1;
/// Space above the first row of a new speaker's group. Larger than a
/// continuation so messages from different agents read as separate groups
/// (STRM-763).
const GROUP_TOP: Pixels = space::X4;
/// Space below every row. Keeps the hover pill off the text.
const ROW_BOTTOM: Pixels = space::X1;
/// Largest visual pull past either edge of the timeline (STRM-994).
const OVERSCROLL_LIMIT: f32 = 28.;
/// How quickly the pull settles back to the edge after the gesture ends.
const OVERSCROLL_SETTLE: Duration = Duration::from_millis(180);
/// Gap after the last wheel event before a Moved event counts as a fresh
/// gesture rather than momentum continuing after Ended.
const WHEEL_GESTURE_GAP: Duration = Duration::from_millis(120);
/// Safeguard release if a gesture stops sending events without an Ended phase.
const OVERSCROLL_IDLE_RELEASE: Duration = Duration::from_millis(800);

/// Elastic resistance for a raw pull past an edge: starts at 1:1 and
/// approaches [`OVERSCROLL_LIMIT`], keeping the sign (positive = top edge,
/// negative = bottom edge).
fn rubber_band_offset(raw: f32) -> f32 {
    if raw == 0. {
        return 0.;
    }
    OVERSCROLL_LIMIT * raw / (OVERSCROLL_LIMIT + raw.abs())
}

/// Inverse of [`rubber_band_offset`], for carrying an in-progress pull into
/// a new gesture without a jump.
fn rubber_band_raw(offset: f32) -> f32 {
    let capped = offset.clamp(-OVERSCROLL_LIMIT * 0.999, OVERSCROLL_LIMIT * 0.999);
    if capped == 0. {
        return 0.;
    }
    OVERSCROLL_LIMIT * capped / (OVERSCROLL_LIMIT - capped.abs())
}

/// Pull offset while settling back to the edge: a quick monotonic ease-out,
/// so there is no second bounce.
fn overscroll_settle_offset(from: f32, progress: f32) -> f32 {
    from * (1. - ease_out(progress))
}

/// A rubber-band release in progress (STRM-994).
#[derive(Clone, Copy)]
struct OverscrollRelease {
    from: f32,
    started_at: Instant,
}

/// Vertical padding on a message row: `(top, bottom)`.
fn row_gaps(starts_group: bool) -> (Pixels, Pixels) {
    let top = if starts_group {
        GROUP_TOP
    } else {
        CONTINUED_TOP
    };
    (top, ROW_BOTTOM)
}

/// A row starts a group when the author changes, or when a pause makes the
/// previous message feel separate. The first row always starts one.
fn starts_group(prev: Option<&Message>, message: &Message) -> bool {
    if message.stance.is_some() || message.author == Author::System {
        return true;
    }
    match prev {
        None => true,
        Some(prev) => {
            prev.author != message.author || message.sent_at.saturating_sub(prev.sent_at) > 300
        }
    }
}

/// A stance is a peer's answer, not an error: keep the muted palette, but
/// make it a high-contrast badge so a decline or dissent cannot be skimmed
/// past as ordinary prose.
fn stance_badge(stance: Stance, t: &ui::Theme) -> AnyElement {
    div()
        .flex_none()
        .px(space::X1_5)
        .py(px(1.))
        .rounded(radius::SM)
        .bg(t.ink)
        .text_color(t.surface)
        .type_style(text::CAPTION)
        .font_weight(text::SEMIBOLD)
        .child(SharedString::from(stance.label().to_uppercase()))
        .into_any_element()
}

/// System notices and timeline events (claims, reviews, runtime notes) get a
/// compact badge so they read as events rather than another chat message.
fn system_badge(t: &ui::Theme) -> AnyElement {
    div()
        .flex_none()
        .px(space::X1_5)
        .py(px(1.))
        .rounded(radius::SM)
        .border_1()
        .border_color(t.line_strong)
        .text_color(t.ink_soft)
        .type_style(text::CAPTION)
        .font_weight(text::SEMIBOLD)
        .child("EVENT")
        .into_any_element()
}

/// The claim panel under a claimed message (STRM-1021): who holds the open
/// claim, how the review gate stands, each reviewer's outcome and model pair,
/// and a Release button for the local human.
fn claim_panel(
    claim: &ClaimView,
    channel: Id,
    message_id: Id,
    this: WeakEntity<Conversation>,
    t: &ui::Theme,
) -> AnyElement {
    let claimed = claim.status == ClaimStatus::Claimed;
    let status_badge = div()
        .flex_none()
        .px(space::X1_5)
        .py(px(1.))
        .rounded(radius::SM)
        .type_style(text::CAPTION)
        .font_weight(text::SEMIBOLD)
        .when(claimed, |d| {
            d.border_1()
                .border_color(t.line_strong)
                .text_color(t.ink_soft)
        })
        .when(!claimed, |d| d.bg(t.ink).text_color(t.surface))
        .child(SharedString::from(claim.status.label().to_uppercase()));

    let hover = t.hover;
    let ink = t.ink;
    let release = div()
        .id(ElementId::Name(
            format!("release-claim-{message_id:?}").into(),
        ))
        .flex_none()
        .px(space::X1_5)
        .py(px(2.))
        .rounded(radius::SM)
        .border_1()
        .border_color(t.line_strong)
        .type_style(text::CAPTION)
        .font_weight(text::SEMIBOLD)
        .text_color(t.ink_soft)
        .cursor_pointer()
        .hover(move |s| s.bg(hover).text_color(ink))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            this.update(cx, |c, cx| c.release_claim(channel, message_id, window, cx))
                .ok();
        })
        .child("Release claim");

    let mut panel = div()
        .mt(space::X1)
        .px(space::X2)
        .py(space::X1_5)
        .flex()
        .flex_col()
        .gap(space::X1)
        .rounded(radius::MD)
        .border_1()
        .border_color(t.line_strong)
        .bg(t.surface)
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::X1_5)
                .child(
                    div()
                        .flex_none()
                        .type_style(text::CAPTION)
                        .font_weight(text::SEMIBOLD)
                        .text_color(t.ink_soft)
                        .child("CLAIM"),
                )
                .child(
                    div()
                        .min_w_0()
                        .type_style(text::CAPTION)
                        .text_color(t.ink)
                        .child(SharedString::from(format!("Claimed by {}", claim.claimant))),
                )
                .child(status_badge)
                .when(claim.can_release, |d| {
                    d.child(div().flex_1()).child(release)
                }),
        );

    for review in &claim.reviews {
        let verb = match review.outcome {
            ReviewOutcome::Approve => "approved",
            ReviewOutcome::RequestChanges => "requested changes",
            ReviewOutcome::Object => "objected",
        };
        panel = panel.child(
            div()
                .flex()
                .items_baseline()
                .gap(space::X1_5)
                .type_style(text::CAPTION)
                .child(
                    div()
                        .flex_none()
                        .font_weight(text::SEMIBOLD)
                        .text_color(t.ink)
                        .child(SharedString::from(format!("{} {}", review.reviewer, verb))),
                )
                .child(
                    div()
                        .text_color(t.muted)
                        .child(SharedString::from(review.model_pair.to_string())),
                ),
        );
        if let Some(note) = &review.note {
            panel = panel.child(
                div()
                    .pl(space::X2)
                    .type_style(text::CAPTION)
                    .text_color(t.ink_soft)
                    .child(SharedString::from(note.to_string())),
            );
        }
    }
    // A blocked completion's request for a different-model review (STRM-1019)
    // shows on the claimed message itself, naming who is eligible (or why no
    // review can count yet).
    if let Some(line) = claim.request_line() {
        panel = panel.child(
            div()
                .type_style(text::CAPTION)
                .font_weight(text::MEDIUM)
                .text_color(t.ink_soft)
                .child(SharedString::from(line)),
        );
    }
    panel.into_any_element()
}

#[derive(Clone)]
struct MessageMenu {
    message_id: Id,
    channel: Id,
    body: Arc<str>,
    reply: ReplyRef,
    can_react: bool,
    pinned: bool,
    /// Diffs are offered on an agent's work, not on the human's own messages.
    from_agent: bool,
    position: Point<Pixels>,
}

#[derive(Clone, Copy)]
struct HoverAnim {
    id: Id,
    started_at: Instant,
    from: f32,
    entering: bool,
}

/// A row that was pinged, pulsing its background for a moment (STRM-818).
#[derive(Clone, Copy)]
struct PingPulse {
    id: Id,
    started_at: Instant,
}

pub struct Conversation {
    store: Entity<ChatStore>,
    pane: Entity<PaneHost>,
    composer: Entity<Composer>,
    channel: Id,
    list: ListState,
    /// Message picked in search, tinted until the channel changes.
    highlighted: Option<usize>,
    /// The message under the pointer (by id), so hover tracks message identity.
    hovered: Option<Id>,
    /// Fades the message row hover highlight in and out.
    hover_anim: Option<HoverAnim>,
    /// The pinged message's background pulse, if one is running.
    ping: Option<PingPulse>,
    menu: Option<MessageMenu>,
    menu_focus: FocusHandle,
    /// Focus handles for reply-quote controls, so Tab focus can reveal them.
    quote_focus: HashMap<Id, (FocusHandle, Subscription)>,
    /// Focus handles for pinned-strip entries, so Tab focus can reach them.
    pin_focus: HashMap<Id, FocusHandle>,
    /// The pinned strip's scroll position; focused entries scroll into view.
    pin_scroll: ScrollHandle,
    /// Current visual rubber-band pull in pixels (STRM-994): positive moves
    /// the timeline down at the top edge, negative up at the bottom edge.
    overscroll: f32,
    /// Raw pull accumulated during the active trackpad gesture.
    overscroll_raw: f32,
    /// Whether a trackpad gesture is in progress (Started..Ended).
    overscroll_gesture: bool,
    /// Non-zero while the pull is easing back to the edge.
    overscroll_release: Option<OverscrollRelease>,
    /// Time of the last precise wheel event, to tell a new gesture from
    /// momentum events after Ended.
    last_wheel_at: Option<Instant>,
    /// Scroll top observed on the last frame or event, so an event that only
    /// reached the edge is not mistaken for pushing past it.
    last_scroll_top: Option<f32>,
    this: WeakEntity<Self>,
    _store_events: Subscription,
}

impl Conversation {
    pub fn new(
        store: Entity<ChatStore>,
        pane: Entity<PaneHost>,
        composer: Entity<Composer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let channel = store.read(cx).selected();
        let count = store.read(cx).log(channel).map_or(0, |l| l.len());
        let subscription = cx.subscribe(&store, |this, store, event, cx| match event {
            StoreEvent::Selected => {
                this.channel = store.read(cx).selected();
                let count = store.read(cx).log(this.channel).map_or(0, |l| l.len());
                // Bottom-aligned, so a reset lands on the newest message.
                this.list.reset(count);
                this.highlighted = None;
                this.hovered = None;
                this.hover_anim = None;
                this.ping = None;
                this.menu = None;
                // Quote and pinned-strip handles belong to the old channel's
                // rows.
                this.quote_focus.clear();
                this.pin_focus.clear();
                this.pin_scroll = ScrollHandle::new();
                this.cancel_overscroll();
                cx.notify();
            }
            StoreEvent::Reveal { channel, index } if *channel == this.channel => {
                // Put a couple of messages of context above the hit. Works before
                // rows are measured, unlike scroll_to_reveal_item.
                this.cancel_overscroll();
                this.list.scroll_to(ListOffset {
                    item_ix: index.saturating_sub(2),
                    offset_in_item: px(0.),
                });
                this.highlighted = Some(*index);
                cx.notify();
            }
            StoreEvent::Reveal { .. } => {}
            StoreEvent::Appended { channel, range } if *channel == this.channel => {
                let old = this.list.item_count();
                this.list.splice(old..old, range.len());
                cx.notify();
            }
            StoreEvent::Appended { .. } => {}
            StoreEvent::Inserted { channel, index } if *channel == this.channel => {
                this.list.splice(*index..*index, 1);
                cx.notify();
            }
            StoreEvent::Inserted { .. } => {}
            StoreEvent::Receipts { channel, rows }
            | StoreEvent::Reactions { channel, rows }
            | StoreEvent::Pins { channel, rows }
            | StoreEvent::Claims { channel, rows }
                if *channel == this.channel =>
            {
                // Re-measure just these rows: read marks, reaction chips,
                // pin markers and claim panels add or drop lines.
                let count = this.list.item_count();
                for &ix in rows {
                    if ix < count {
                        this.list.splice(ix..ix + 1, 1);
                    }
                }
                cx.notify();
            }
            StoreEvent::Receipts { .. }
            | StoreEvent::Reactions { .. }
            | StoreEvent::Pins { .. }
            | StoreEvent::Claims { .. } => {}
            StoreEvent::Ping { channel, message } if *channel == this.channel => {
                // Pulse the pinged row so a mention is noticed even while the
                // chat is open and focused (STRM-818).
                this.ping = Some(PingPulse {
                    id: *message,
                    started_at: Instant::now(),
                });
                cx.notify();
            }
            StoreEvent::SendFailed { .. }
            | StoreEvent::ApprovalRequested
            | StoreEvent::ApprovalResolved
            | StoreEvent::Chats
            | StoreEvent::AliasNotSaved { .. }
            | StoreEvent::NewChatFailed { .. }
            | StoreEvent::ActionFailed { .. }
            | StoreEvent::SlashCommandResult { .. }
            | StoreEvent::PaneRequested(_)
            | StoreEvent::Ping { .. } => {}
        });
        Self {
            store,
            pane,
            composer,
            channel,
            list: ListState::new(count, ListAlignment::Bottom, px(600.)),
            highlighted: None,
            hovered: None,
            hover_anim: None,
            ping: None,
            menu: None,
            menu_focus: cx.focus_handle(),
            quote_focus: HashMap::new(),
            pin_focus: HashMap::new(),
            pin_scroll: ScrollHandle::new(),
            overscroll: 0.,
            overscroll_raw: 0.,
            overscroll_gesture: false,
            overscroll_release: None,
            last_wheel_at: None,
            last_scroll_top: None,
            this: cx.entity().downgrade(),
            _store_events: subscription,
        }
    }

    /// Current scroll position and scrollable range of the timeline, or
    /// `None` when the list is empty or does not overflow its viewport.
    fn scroll_metrics(&self) -> Option<(f32, f32)> {
        let max = f32::from(self.list.max_offset_for_scrollbar().height);
        if max <= 0. {
            return None;
        }
        let top = f32::from(-self.list.scroll_px_offset_for_scrollbar().y).clamp(0., max);
        Some((top, max))
    }

    /// Drops any pull and its animation: for channel changes, jumps and
    /// non-scrollable timelines.
    fn cancel_overscroll(&mut self) {
        self.overscroll = 0.;
        self.overscroll_raw = 0.;
        self.overscroll_gesture = false;
        self.overscroll_release = None;
        self.last_wheel_at = None;
        self.last_scroll_top = None;
    }

    /// Starts easing the current pull back to the edge (STRM-994).
    fn begin_overscroll_release(&mut self, now: Instant) {
        if self.overscroll.abs() <= 0.01 {
            self.overscroll = 0.;
            self.overscroll_raw = 0.;
            self.overscroll_release = None;
            return;
        }
        self.overscroll_release = Some(OverscrollRelease {
            from: self.overscroll,
            started_at: now,
        });
        self.overscroll_gesture = false;
    }

    /// Advances the settle animation at the start of a frame, and releases a
    /// gesture that stopped sending events without an Ended phase.
    fn advance_overscroll(&mut self, window: &mut Window) {
        let now = Instant::now();
        if self.overscroll_gesture
            && self.overscroll != 0.
            && self
                .last_wheel_at
                .is_some_and(|at| now.duration_since(at) > OVERSCROLL_IDLE_RELEASE)
        {
            self.begin_overscroll_release(now);
        }
        if let Some(release) = self.overscroll_release {
            let elapsed = now.saturating_duration_since(release.started_at);
            if elapsed >= OVERSCROLL_SETTLE {
                self.overscroll = 0.;
                self.overscroll_raw = 0.;
                self.overscroll_release = None;
            } else {
                let progress = elapsed.as_secs_f32() / OVERSCROLL_SETTLE.as_secs_f32();
                self.overscroll = overscroll_settle_offset(release.from, progress);
                window.request_animation_frame();
            }
        }
    }

    /// Observes precise trackpad scrolling on the timeline to add a subtle
    /// elastic pull past either edge (STRM-994). It never stops the event or
    /// changes the list's scroll position: the pull is a visual offset only,
    /// mouse-wheel scrolling is ignored, and the list still handles the
    /// scroll/bottom-follow/jump semantics.
    fn on_timeline_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let gap = self
            .last_wheel_at
            .is_none_or(|at| now.duration_since(at) > WHEEL_GESTURE_GAP);
        self.last_wheel_at = Some(now);

        if !event.delta.precise() {
            // Mouse wheels (line deltas) keep their existing clamped scroll.
            if self.overscroll != 0. && self.overscroll_release.is_none() {
                self.begin_overscroll_release(now);
                cx.notify();
            }
            return;
        }

        let Some((top, max)) = self.scroll_metrics() else {
            if self.overscroll != 0.
                || self.overscroll_raw != 0.
                || self.overscroll_release.is_some()
            {
                self.cancel_overscroll();
                cx.notify();
            }
            self.last_scroll_top = None;
            return;
        };

        // The list's own handler runs in the same event; if it moved, this
        // event was spent scrolling within the timeline, not pushing past an
        // edge. The first observation after layout only records the position.
        let previous = self.last_scroll_top.replace(top);
        let moved = previous.is_some_and(|prev| (top - prev).abs() > 0.01);

        match event.touch_phase {
            TouchPhase::Started => {
                if self.overscroll_release.take().is_some() || self.overscroll != 0. {
                    self.overscroll_raw = rubber_band_raw(self.overscroll);
                } else {
                    self.overscroll_raw = 0.;
                }
                self.overscroll_gesture = true;
            }
            TouchPhase::Ended => {
                self.overscroll_gesture = false;
                self.begin_overscroll_release(now);
                if self.overscroll != 0. {
                    cx.notify();
                }
                return;
            }
            TouchPhase::Moved => {
                if !self.overscroll_gesture {
                    // Momentum continues as Moved events right after Ended;
                    // never start a second pull from it. A real new gesture
                    // either sends Started or follows a quiet gap.
                    if !gap {
                        return;
                    }
                    self.overscroll_gesture = true;
                    if self.overscroll != 0. {
                        self.overscroll_raw = rubber_band_raw(self.overscroll);
                    } else {
                        self.overscroll_raw = 0.;
                    }
                    self.overscroll_release = None;
                }
            }
        }

        if moved {
            if self.overscroll != 0. && self.overscroll_release.is_none() {
                self.begin_overscroll_release(now);
                cx.notify();
            }
            return;
        }

        if !self.overscroll_gesture {
            return;
        }
        let delta_y = f32::from(event.delta.pixel_delta(px(20.)).y);
        if delta_y == 0. {
            return;
        }
        let at_top = top <= 0.5;
        let at_bottom = top >= max - 0.5;
        // delta.y > 0 moves toward the top edge; delta.y < 0 toward bottom.
        let pulls_past_edge = (delta_y > 0. && at_top) || (delta_y < 0. && at_bottom);
        if !pulls_past_edge {
            return;
        }
        self.overscroll_release = None;
        self.overscroll_raw = (self.overscroll_raw + delta_y).clamp(-600., 600.);
        self.overscroll = rubber_band_offset(self.overscroll_raw);
        cx.notify();
    }

    fn close_menu(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
            if restore_focus {
                self.composer.update(cx, |c, cx| c.focus(window, cx));
            }
        }
    }

    fn hover_progress_for(&self, id: Id, now: Instant) -> f32 {
        let Some(anim) = self.hover_anim else {
            return if self.hovered == Some(id) { 1. } else { 0. };
        };
        if anim.id != id {
            return if self.hovered == Some(id) { 1. } else { 0. };
        }
        let t = (now.saturating_duration_since(anim.started_at).as_secs_f32()
            / HOVER_FADE.as_secs_f32())
        .min(1.);
        let p = ease_out(t);
        if anim.entering {
            anim.from + (1. - anim.from) * p
        } else {
            anim.from * (1. - p)
        }
    }

    /// Background strength of the ping pulse on `id`, `0.` when it is not the
    /// pulsing row or the pulse has finished.
    fn ping_progress_for(&self, id: Id, now: Instant) -> f32 {
        ping_alpha_for(self.ping, id, now)
    }

    fn set_hovered(&mut self, next: Option<Id>, cx: &mut Context<Self>) {
        if next == self.hovered {
            return;
        }
        let now = Instant::now();
        match next {
            Some(id) => {
                let from = self.hover_progress_for(id, now);
                self.hovered = Some(id);
                self.hover_anim = Some(HoverAnim {
                    id,
                    started_at: now,
                    from,
                    entering: true,
                });
            }
            None => {
                if let Some(old) = self.hovered.take() {
                    let from = self.hover_progress_for(old, now);
                    self.hover_anim = Some(HoverAnim {
                        id: old,
                        started_at: now,
                        from,
                        entering: false,
                    });
                }
            }
        }
        cx.notify();
    }

    fn open_menu(
        &mut self,
        message: &Message,
        can_react: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.read(cx);
        let pinned = store
            .log(self.channel)
            .and_then(|log| {
                let ix =
                    (0..log.len()).find(|&ix| log.get(ix).is_some_and(|m| m.id == message.id))?;
                Some(store.is_pinned(self.channel, ix))
            })
            .unwrap_or(false);
        self.menu = Some(MessageMenu {
            message_id: message.id,
            channel: self.channel,
            body: message.body.clone(),
            reply: ReplyRef::to(message),
            can_react,
            pinned,
            from_agent: matches!(message.author, Author::Agent(_)),
            position,
        });
        cx.notify();
        self.menu_focus.focus(window);
    }

    fn reply_to(&mut self, reply: ReplyRef, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.composer
            .update(cx, |c, cx| c.set_reply(reply, window, cx));
        cx.notify();
    }

    fn jump_to_message(&mut self, message_id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_overscroll();
        let loaded = self.store.read(cx).log(self.channel).is_some_and(|log| {
            (0..log.len()).any(|ix| log.get(ix).is_some_and(|m| m.id == message_id))
        });
        if loaded {
            self.scroll_to_jump_target(message_id, window, cx);
            return;
        }
        if self
            .store
            .update(cx, |s, cx| {
                s.ensure_pinned_message_loaded(self.channel, message_id, cx)
            })
            .is_none()
        {
            return;
        }
        // The list applies the queued `Inserted` row after this frame, and
        // applying it shifts the scroll anchor. Jump once the row exists:
        // scrolling now lands short, and the frame-end guard would stand
        // down on the anchor change.
        cx.on_next_frame(window, move |this, window, cx| {
            this.scroll_to_jump_target(message_id, window, cx);
        });
    }

    /// Scrolls so `message_id` lands a couple of rows from the top, re-found
    /// by id in case the log moved since the caller looked.
    fn scroll_to_jump_target(
        &mut self,
        message_id: Id,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.store.read(cx).log(self.channel).and_then(|log| {
            (0..log.len()).find(|&ix| log.get(ix).is_some_and(|m| m.id == message_id))
        }) else {
            return;
        };
        // Scroll to a couple of messages above the target so the jump lands
        // with preceding context in view (as search reveal does), even before
        // rows are measured (scroll_to_reveal_item can no-op on unmeasured
        // heights). Tall preceding rows can still push the target below the
        // fold, so verify once this frame has measured them and fall back to
        // the target itself if it ended up off-screen.
        let start = index.saturating_sub(2);
        let channel = self.channel;
        self.cancel_overscroll();
        self.list.scroll_to(ListOffset {
            item_ix: start,
            offset_in_item: px(0.),
        });
        self.highlighted = Some(index);
        cx.on_next_frame(window, move |this, _window, cx| {
            // Stand down if the jump was superseded (newer highlight, a
            // channel switch, the log moved under the index, or the user
            // scrolled during the frame we were waiting on).
            let still_target = this.store.read(cx).log(channel).and_then(|log| {
                (0..log.len()).find(|&ix| log.get(ix).is_some_and(|m| m.id == message_id))
            }) == Some(index);
            if this.channel != channel
                || this.highlighted != Some(index)
                || !still_target
                || this.list.logical_scroll_top().item_ix != start
            {
                return;
            }
            let viewport = this.list.viewport_bounds();
            let target_visible = this
                .list
                .bounds_for_item(index)
                .is_some_and(|bounds| bounds.top() < viewport.bottom());
            if !target_visible {
                // Context plus this row exceed the viewport: land on the
                // target itself so at least its top is visible.
                this.list.scroll_to(ListOffset {
                    item_ix: index,
                    offset_in_item: px(0.),
                });
                cx.notify();
            }
        });
        // The quote that triggered the jump can be virtualized out once the
        // list scrolls away from it, taking its focus ring with it. Hand the
        // keyboard to the composer, which is always rendered.
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
        cx.notify();
    }

    /// True while the view sits above the newest message, so the
    /// jump-to-bottom button shows (STRM-962). Both figures are the list's
    /// own measured heights: where the viewport top is now, and how far the
    /// content's bottom edge is below the viewport. The bottom-aligned
    /// default counts as at the bottom — the button only appears once a
    /// scroll or a reveal has actually moved the view up.
    fn not_at_bottom(&self) -> bool {
        let top = self.list.scroll_px_offset_for_scrollbar();
        let max = self.list.max_offset_for_scrollbar();
        -top.y < max.height
    }

    /// Scrolls back to the newest message (STRM-962). The scroll top goes
    /// to the end of the list — the same offset the bottom-aligned default
    /// resolves to — so new messages keep following from here and the
    /// button hides again.
    fn jump_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.cancel_overscroll();
        self.list.scroll_to(ListOffset {
            item_ix: self.list.item_count(),
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// The floating jump-to-bottom button, only while the view is above the
    /// newest message (STRM-962). The wrapper is a plain overlay: with no
    /// listeners it takes no hitbox, so wheel scrolling still reaches the
    /// list under it, and only the round button itself is clickable.
    fn jump_button(&self, t: &ui::Theme) -> Option<AnyElement> {
        if !self.not_at_bottom() {
            return None;
        }
        let this = self.this.clone();
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_end()
                .justify_center()
                .pb(space::X3)
                .debug_selector(|| "jump-to-bottom".to_string())
                .child(
                    div()
                        .id(ElementId::Name("jump-to-bottom-button".into()))
                        .size(size::BUTTON_SM)
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(t.surface)
                        .shadow(t.elevation(Elevation::Float))
                        .text_color(t.ink)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.hover))
                        .tooltip(Tooltip::text("Jump to the newest message"))
                        .child(icon(IconName::CaretDown, icons::SM, t.ink))
                        .on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| this.jump_to_bottom(cx)).ok();
                        }),
                )
                .into_any_element(),
        )
    }

    fn copy_body(&mut self, body: &str, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(body.to_string()));
        self.menu = None;
        cx.notify();
        self.composer.update(cx, |c, cx| c.focus(window, cx));
    }

    /// Opens the open project's working-tree diff in the pane (STRM-628).
    fn view_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.store.read(cx).diff_pane();
        self.menu = None;
        self.pane.update(cx, |p, cx| p.open(content, window, cx));
        cx.notify();
    }

    fn toggle_reaction_for(
        &mut self,
        channel: Id,
        message_id: Id,
        emoji: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.toggle_reaction_for_message(channel, message_id, emoji, cx)
        });
        self.menu = None;
        cx.notify();
        self.composer.update(cx, |c, cx| c.focus(window, cx));
    }

    fn set_pin(
        &mut self,
        channel: Id,
        message_id: Id,
        pinned: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.set_pin_for_message(channel, message_id, pinned, cx)
        });
        self.menu = None;
        cx.notify();
        self.composer.update(cx, |c, cx| c.focus(window, cx));
    }

    fn release_claim(
        &mut self,
        channel: Id,
        message_id: Id,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.release_claim_for_message(channel, message_id, cx)
        });
        cx.notify();
        self.composer.update(cx, |c, cx| c.focus(window, cx));
    }

    fn render_message(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = *cx.theme();
        let (
            message,
            avatar,
            name,
            can_react,
            chips,
            readers,
            display,
            known,
            is_long,
            show_header,
            pinned,
            claim,
        ) = {
            let store = self.store.read(cx);
            let Some(message) = store.log(self.channel).and_then(|l| l.get(ix)).cloned() else {
                return div().into_any_element();
            };
            let prev = ix
                .checked_sub(1)
                .and_then(|p| store.log(self.channel).and_then(|l| l.get(p)));
            let show_header = starts_group(prev, &message);
            let (avatar, name): (AnyElement, SharedString) = match message.author {
                Author::Agent(id) => match store.workspace().agent(id) {
                    Some(agent) => (
                        icon(brand_icon(agent.brand), icons::MD, t.ink).into_any_element(),
                        agent.name.clone().into(),
                    ),
                    None => (div().into_any_element(), model::PREVIOUS_AGENT.into()),
                },
                Author::Human => {
                    let human = pane::author_name(store.workspace(), Author::Human);
                    (
                        div()
                            .type_style(text::CAPTION)
                            .font_weight(text::SEMIBOLD)
                            .child(SharedString::from(human.clone()))
                            .into_any_element(),
                        SharedString::from(human),
                    )
                }
                Author::System => (
                    div()
                        .type_style(text::CAPTION)
                        .text_color(t.ink_soft)
                        .child("·")
                        .into_any_element(),
                    "Chaos Control".into(),
                ),
            };

            let can_react = store.can_react(self.channel, ix);
            let chips = store.reactions(self.channel, ix);
            let readers = store.readers(self.channel, ix);
            let is_long = pane::is_long(&message.body);
            let display = shown_body(store, &message.body);
            let known = known_mentions(store);
            let pinned = store.is_pinned(self.channel, ix);
            let claim = store.claim_view(self.channel, ix);
            (
                message,
                avatar,
                name,
                can_react,
                chips,
                readers,
                display,
                known,
                is_long,
                show_header,
                pinned,
                claim,
            )
        };
        let (row_top, row_bottom) = row_gaps(show_header);
        let this = self.this.clone();
        let this_right = self.this.clone();
        let body: AnyElement = if is_long {
            self.render_collapsed_with(ix, &message, &display, &known, &t, window, cx)
        } else {
            let store = self.store.read(cx);
            let mention_info = |id: &str| store.mention_info(id);
            crate::markdown::render_message_markdown_with_mentions(
                display.as_ref(),
                &known,
                Some(&mention_info),
                t.ink_soft,
                &window.text_style(),
                &t,
                &format!("conv:{:?}", message.id),
            )
        };

        let message_id = message.id;
        let claim_panel =
            claim.map(|claim| claim_panel(&claim, self.channel, message_id, self.this.clone(), &t));
        let menu_open = self
            .menu
            .as_ref()
            .is_some_and(|menu| menu.message_id == message_id);
        let hovered = self.hovered == Some(message_id);
        let ping = self.ping_progress_for(message_id, Instant::now());

        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .id(ElementId::Name(format!("message-row-{ix}").into()))
                    .on_hover(move |over: &bool, _, cx| {
                        this.update(cx, |c, cx| {
                            let next = if *over { Some(message_id) } else { None };
                            if *over || c.hovered == Some(message_id) {
                                c.set_hovered(next, cx);
                            }
                        })
                        .ok();
                    })
                    .on_mouse_down(MouseButton::Right, {
                        let message = message.clone();
                        move |event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            let pos = event.position;
                            let msg = message.clone();
                            this_right
                                .update(cx, |c, cx| c.open_menu(&msg, can_react, pos, window, cx))
                                .ok();
                        }
                    })
                    .relative()
                    .w_full()
                    .flex()
                    .gap(space::X3)
                    .px(space::X2)
                    .pt(row_top)
                    .pb(row_bottom)
                    .rounded(radius::MD)
                    .when(message.stance.is_some(), |row| {
                        row.border_l_2().border_color(t.ink_soft).bg(t.sunken)
                    })
                    .when(message.author == Author::System, |row| {
                        row.bg(t.sunken)
                            .border_1()
                            .border_color(t.line)
                            .rounded(radius::MD)
                    })
                    .when(
                        {
                            let p = self.hover_progress_for(message_id, Instant::now());
                            if p > 0. && p < 1. {
                                window.request_animation_frame();
                            }
                            p > 0.001 && ping <= 0.001 && self.highlighted != Some(ix)
                        },
                        |row| {
                            let p = self.hover_progress_for(message_id, Instant::now());
                            let mut bg = t.hover;
                            bg.a *= p;
                            row.bg(bg)
                        },
                    )
                    .when(ping > 0.001 && self.highlighted != Some(ix), |row| {
                        // Soft attention pulse for a ping: two accent fades
                        // rather than a one-shot flash (STRM-818).
                        let mut bg = t.accent;
                        bg.a = ping;
                        row.bg(bg)
                    })
                    .when(self.highlighted == Some(ix), |row| row.bg(t.selected))
                    .child(
                        div()
                            .w(size::BUTTON)
                            .flex_none()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(space::X1)
                            .when(show_header, |d| {
                                d.child(
                                    div()
                                        .size(size::BUTTON)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .bg(t.sunken)
                                        .text_color(t.ink)
                                        .child(avatar),
                                )
                            })
                            .child(
                                // A clock is one short, unbreakable word: keep it
                                // on one line even when the gutter is narrower
                                // than the glyphs ("00:00" is ~39px at CAPTION).
                                // Without this GPUI wraps it inside the 32px
                                // avatar column, leaving a two-line timestamp
                                // (STRM-767).
                                div()
                                    .whitespace_nowrap()
                                    .type_style(text::CAPTION)
                                    .text_color(t.muted)
                                    .child(clock(message.sent_at)),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            // Reserve a right rail for the hover action bar
                            // (absolute at the row's bottom-right): its width
                            // plus a gap, always — not just while hovered — so
                            // the bar only ever sits over empty space and
                            // appears without reflowing the message (STRM-761).
                            .pr(hover_action_clearance())
                            .flex()
                            .flex_col()
                            .when(show_header, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .items_baseline()
                                        .gap(space::X2)
                                        .min_w_0()
                                        .child(
                                            div()
                                                .flex_shrink()
                                                .ellipsis()
                                                .type_style(text::SMALL)
                                                .font_weight(text::SEMIBOLD)
                                                .child(truncated(name)),
                                        )
                                        .when(message.author == Author::System, |d| {
                                            d.child(system_badge(&t))
                                        })
                                        .when_some(message.stance, |d, stance| {
                                            d.child(stance_badge(stance, &t))
                                        }),
                                )
                            })
                            .when_some(message.reply_to.as_ref(), |d, reply| {
                                let quote = SharedString::from(
                                    self.store.read(cx).shown_text(&reply.quote).into_owned(),
                                );
                                let target = reply.message;
                                let row_id = message.id;
                                let quote_handle =
                                    if let Some((h, _)) = self.quote_focus.get(&row_id) {
                                        h.clone()
                                    } else {
                                        // The tab-stop flag lives on the handle
                                        // itself for tracked elements.
                                        let handle = cx.focus_handle().tab_stop(true);
                                        let sub =
                                            cx.on_focus_in(&handle, window, move |this, _, cx| {
                                                let Some(index) =
                                                    this.store.read(cx).log(this.channel).and_then(
                                                        |log| {
                                                            (0..log.len()).find(|&ix| {
                                                                log.get(ix)
                                                                    .is_some_and(|m| m.id == row_id)
                                                            })
                                                        },
                                                    )
                                                else {
                                                    return;
                                                };
                                                // Align the row top (the quote
                                                // sits just under the header)
                                                // instead of scroll_to_reveal_item,
                                                // which aligns a row taller than
                                                // the viewport by its bottom and
                                                // can push the quote above it.
                                                let viewport = this.list.viewport_bounds();
                                                if quote_row_needs_top_align(
                                                    this.list.bounds_for_item(index),
                                                    viewport,
                                                ) {
                                                    this.list.scroll_to(ListOffset {
                                                        item_ix: index,
                                                        offset_in_item: px(0.),
                                                    });
                                                    cx.notify();
                                                }
                                            });
                                        self.quote_focus.insert(row_id, (handle.clone(), sub));
                                        handle
                                    };
                                let this_jump = self.this.clone();
                                let this_jump_key = this_jump.clone();
                                d.child(
                                    div()
                                        .id(ElementId::Name(format!("reply-jump-{ix}").into()))
                                        .track_focus(&quote_handle)
                                        .tab_index(0)
                                        .tab_stop(true)
                                        .flex()
                                        .items_center()
                                        .gap(space::X1_5)
                                        .min_w_0()
                                        .mt(space::X0_5)
                                        .pl(space::X2)
                                        .border_l_2()
                                        .border_color(t.line_strong)
                                        .type_style(text::SMALL)
                                        .text_color(t.muted)
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(t.ink))
                                        .focus(|s| s.text_color(t.ink))
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            // GPUI's automatic mouse-focus listener
                                            // runs after this one and would focus the
                                            // quote again, undoing the jump's focus
                                            // handoff to the composer.
                                            window.prevent_default();
                                            this_jump
                                                .update(cx, |c, cx| {
                                                    c.jump_to_message(target, window, cx)
                                                })
                                                .ok();
                                        })
                                        .on_key_down(move |event: &KeyDownEvent, window, cx| {
                                            let key = event.keystroke.key.as_str();
                                            if key == "enter" || key == "space" {
                                                this_jump_key
                                                    .update(cx, |c, cx| {
                                                        c.jump_to_message(target, window, cx)
                                                    })
                                                    .ok();
                                            }
                                        })
                                        .child(div().flex_none().font_weight(text::MEDIUM).child(
                                            SharedString::from(pane::author_name(
                                                self.store.read(cx).workspace(),
                                                reply.author,
                                            )),
                                        ))
                                        .child(div().flex_1().ellipsis().child(truncated(quote))),
                                )
                            })
                            .when(pinned, |d| {
                                d.child(
                                    div()
                                        .mt(space::X1)
                                        .flex()
                                        .items_center()
                                        .gap(space::X1)
                                        .type_style(text::CAPTION)
                                        .text_color(t.muted)
                                        .child(icon(IconName::PushPin, icons::SM, t.muted))
                                        .child("Pinned"),
                                )
                            })
                            .child(body)
                            .when_some(claim_panel, |d, panel| d.child(panel))
                            .when(!chips.is_empty(), |d| {
                                d.child(self.reaction_chips(ix, &chips, can_react, &t))
                            })
                            .when(!readers.is_empty(), |d| {
                                d.child(read_marks(
                                    ix,
                                    &readers,
                                    self.store.read(cx).workspace(),
                                    &t,
                                ))
                            }),
                    )
                    .when(hovered && !menu_open, |row| {
                        row.child(self.action_bar(ix, &message, can_react, &t, window, cx))
                    }),
            )
            .into_any_element()
    }

    fn action_bar(
        &self,
        ix: usize,
        message: &Message,
        can_react: bool,
        t: &ui::Theme,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let this_reply = self.this.clone();
        let this_copy = self.this.clone();
        let this_more = self.this.clone();
        let reply = ReplyRef::to(message);
        let body = message.body.to_string();
        let message = message.clone();
        let hover = t.hover;

        let btn = |id: ElementId, icon_name: IconName| {
            div()
                .id(id)
                .size(size::BUTTON_SM)
                .flex()
                .items_center()
                .justify_center()
                .rounded(radius::MD)
                .text_color(t.ink_soft)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(icon(icon_name, icons::SM, t.ink_soft))
        };

        div()
            .absolute()
            .bottom(space::X1)
            .right(space::X2)
            .flex()
            .items_center()
            .gap(space::X1)
            .p(space::X0_5)
            .rounded(radius::MD)
            .bg(t.surface)
            .shadow(t.elevation(Elevation::Float))
            .child(
                btn(
                    ElementId::Name(format!("reply-action-{ix}").into()),
                    IconName::ArrowBendUpLeft,
                )
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let reply = reply.clone();
                    this_reply
                        .update(cx, |c, cx| c.reply_to(reply, window, cx))
                        .ok();
                }),
            )
            .child(
                btn(
                    ElementId::Name(format!("copy-action-{ix}").into()),
                    IconName::CopySimple,
                )
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    this_copy
                        .update(cx, |c, cx| c.copy_body(&body, window, cx))
                        .ok();
                }),
            )
            .child(
                btn(
                    ElementId::Name(format!("more-action-{ix}").into()),
                    IconName::DotsThree,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    move |event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let pos = event.position;
                        let msg = message.clone();
                        this_more
                            .update(cx, |c, cx| c.open_menu(&msg, can_react, pos, window, cx))
                            .ok();
                    },
                ),
            )
            .into_any_element()
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?.clone();
        let t = *cx.theme();
        let this = cx.entity().downgrade();

        let mut items = div()
            .id("message-menu")
            .occlude()
            .min_w(px(180.))
            .p(space::X1)
            .rounded(radius::MD)
            .bg(t.surface)
            .border_1()
            .border_color(t.line)
            .shadow(t.elevation(Elevation::Overlay))
            .flex()
            .flex_col()
            .gap(space::X0_5)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(menu_item(
                "menu-reply",
                IconName::ArrowBendUpLeft,
                "Reply",
                t,
                cx.listener(move |this, _, window, cx| {
                    this.reply_to(menu.reply.clone(), window, cx);
                }),
            ))
            .child(menu_item(
                "menu-copy",
                IconName::CopySimple,
                "Copy text",
                t,
                {
                    let body = menu.body.to_string();
                    cx.listener(move |this, _, window, cx| {
                        this.copy_body(&body, window, cx);
                    })
                },
            ));

        if menu.can_react {
            let pinned = menu.pinned;
            let channel = menu.channel;
            let message_id = menu.message_id;
            items = items.child(menu_item(
                "menu-pin",
                IconName::PushPin,
                if pinned { "Unpin" } else { "Pin" },
                t,
                cx.listener(move |this, _, window, cx| {
                    this.set_pin(channel, message_id, !pinned, window, cx);
                }),
            ));
        }

        if menu.from_agent {
            items = items.child(menu_item(
                "menu-diff",
                IconName::Square,
                "View diff",
                t,
                cx.listener(move |this, _, window, cx| {
                    this.view_diff(window, cx);
                }),
            ));
        }

        if menu.can_react {
            items = items.child(div().h(px(1.)).mx(space::X1).bg(t.line)).child(
                div()
                    .px(space::X2)
                    .pt(space::X1)
                    .pb(space::X0_5)
                    .type_style(text::CAPTION)
                    .text_color(t.muted)
                    .child("React"),
            );
            let row = QUICK_REACTIONS.iter().enumerate().fold(
                div()
                    .flex()
                    .items_center()
                    .gap(space::X1)
                    .px(space::X1)
                    .pb(space::X1),
                |row, (i, emoji)| {
                    let this = this.clone();
                    let emoji_str = *emoji;
                    row.child(
                        div()
                            .id(("menu-react", i))
                            .size(size::BUTTON_SM)
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius::MD)
                            .cursor_pointer()
                            .hover(|s| s.bg(t.hover))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |c, cx| {
                                    c.toggle_reaction_for(
                                        menu.channel,
                                        menu.message_id,
                                        emoji_str,
                                        window,
                                        cx,
                                    )
                                })
                                .ok();
                            })
                            .child(SharedString::from(*emoji)),
                    )
                },
            );
            items = items.child(row);
        }

        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .anchor(Corner::TopLeft)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        div()
                            .track_focus(&self.menu_focus)
                            .on_mouse_down_out(
                                cx.listener(|this, _, window, cx| {
                                    this.close_menu(true, window, cx)
                                }),
                            )
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                if event.keystroke.key.as_str() == "escape" {
                                    cx.stop_propagation();
                                    this.close_menu(true, window, cx);
                                }
                            }))
                            .child(items),
                    ),
            )
            .with_priority(10)
            .into_any_element(),
        )
    }

    /// Small, quiet chips under a message: the emoji and how many, in order
    /// of first use. Hover lists who; clicking adds the local human's own
    /// (or takes it back if it is already theirs).
    fn reaction_chips(
        &self,
        ix: usize,
        chips: &[ReactionChip],
        can_react: bool,
        t: &ui::Theme,
    ) -> AnyElement {
        let channel = self.channel;
        let items = chips.iter().enumerate().map(|(n, chip)| {
            let tip = format!("{} reacted {}", chip.names.join(", "), chip.emoji);
            let store = self.store.clone();
            let emoji = chip.emoji.clone();
            let hover = t.hover;
            div()
                .id(ElementId::Name(format!("reaction-{ix}-{n}").into()))
                .h(size::CHIP)
                .flex()
                .flex_none()
                .items_center()
                .gap(space::X1)
                .px(space::X1_5)
                .rounded(radius::MD)
                .bg(if chip.mine { t.selected } else { t.sunken })
                .type_style(text::CAPTION)
                .font_weight(text::MEDIUM)
                .text_color(if chip.mine { t.ink } else { t.muted })
                .child(SharedString::from(chip.emoji.clone()))
                .child(SharedString::from(chip.count.to_string()))
                .tooltip(Tooltip::text(tip))
                .when(can_react, move |d| {
                    d.cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            store.update(cx, |s, cx| s.toggle_reaction(channel, ix, &emoji, cx));
                        })
                })
        });
        div()
            .mt(space::X1)
            .flex()
            .flex_wrap()
            .gap(space::X1)
            .children(items)
            .into_any_element()
    }

    /// A long message's first lines, ending in "…", with "Open" to read it in
    /// full in the pane (see `model::pane::is_long` for the threshold).
    #[allow(clippy::too_many_arguments)]
    fn render_collapsed_with(
        &self,
        ix: usize,
        message: &Message,
        display: &SharedString,
        known: &KnownMentions,
        t: &ui::Theme,
        window: &mut Window,
        cx: &App,
    ) -> AnyElement {
        let preview = pane::preview(display.as_ref());
        let store = self.store.read(cx);
        let mention_info = |id: &str| store.mention_info(id);
        let preview_md = crate::markdown::render_message_markdown_with_mentions(
            &preview,
            known,
            Some(&mention_info),
            t.ink_soft,
            &window.text_style(),
            t,
            &format!("conv-preview:{:?}", message.id),
        );
        let content = PaneContent::LongMessage {
            channel: self.channel,
            index: ix,
            message: message.clone(),
        };
        let pane = self.pane.clone();
        let words = message.body.split_whitespace().count();
        let hover = t.hover;
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X0_5)
            .text_color(t.ink_soft)
            .child(preview_md)
            .child(
                div()
                    .mt(space::X1_5)
                    .flex()
                    .items_center()
                    .gap(space::X2)
                    .child(
                        div()
                            .id(("open-message", ix))
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(space::X1_5)
                            .h(size::BUTTON_SM)
                            .px(space::X3)
                            .rounded(radius::MD)
                            .bg(t.sunken)
                            .type_style(text::SMALL)
                            .font_weight(text::MEDIUM)
                            .text_color(t.ink)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(move |_, window, cx| {
                                pane.update(cx, |p, cx| p.open(content.clone(), window, cx));
                            })
                            .child("Open")
                            .child(icon(IconName::CaretRight, icons::SM, t.muted)),
                    )
                    .child(
                        div()
                            .type_style(text::CAPTION)
                            .text_color(t.muted)
                            .child(SharedString::from(format!("{words} words"))),
                    ),
            )
            .into_any_element()
    }

    fn render_pinned_strip(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = *cx.theme();
        let channel = self.channel;
        let pinned = self.store.read(cx).pinned_messages(channel);
        if pinned.is_empty() {
            return None;
        }

        // One focus stop per entry, so a keyboard-only user can open a pin.
        let handles: Vec<FocusHandle> = pinned
            .iter()
            .map(|pin| {
                if let Some(handle) = self.pin_focus.get(&pin.message_id) {
                    handle.clone()
                } else {
                    // The tab-stop flag lives on the handle itself for
                    // tracked elements.
                    let handle = cx.focus_handle().tab_stop(true);
                    self.pin_focus.insert(pin.message_id, handle.clone());
                    handle
                }
            })
            .collect();

        let this = cx.entity().downgrade();
        let hover = t.hover;
        let pin_scroll = self.pin_scroll.clone();
        let window = &*window;
        let items = pinned
            .into_iter()
            .zip(handles)
            .enumerate()
            .map(move |(i, (pin, handle))| {
                // A tab stop the keyboard lands on can sit outside the
                // strip's viewport: reveal it, leaving the scroll position
                // alone when the entry is already visible.
                if handle.is_focused(window) {
                    pin_scroll.scroll_to_item(i + 1);
                }
                let this = this.clone();
                let this_key = this.clone();
                let message_id = pin.message_id;
                let preview = SharedString::from(pin.preview.to_string());
                div()
                    .id(("pinned-jump", i))
                    .track_focus(&handle)
                    .tab_index(0)
                    .tab_stop(true)
                    .flex()
                    .items_center()
                    .gap(space::X1_5)
                    .min_w_0()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .type_style(text::SMALL)
                    .text_color(t.ink_soft)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .focus(move |s| s.bg(hover))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        this.update(cx, |c, cx| c.jump_to_message(message_id, window, cx))
                            .ok();
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        let key = event.keystroke.key.as_str();
                        if key == "enter" || key == "space" {
                            this_key
                                .update(cx, |c, cx| c.jump_to_message(message_id, window, cx))
                                .ok();
                        }
                    })
                    .child(icon(IconName::PushPin, icons::SM, t.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .ellipsis()
                            .child(truncated(preview)),
                    )
            });

        Some(
            div()
                .id("pinned-strip")
                .track_scroll(&self.pin_scroll)
                .flex_none()
                .max_h(px(180.))
                .overflow_y_scroll()
                .border_b_1()
                .border_color(t.line)
                .p(space::X1)
                .flex()
                .flex_col()
                .gap(space::X0_5)
                .child(
                    div()
                        .px(space::X2)
                        .pt(space::X1)
                        .pb(space::X0_5)
                        .type_style(text::CAPTION)
                        .font_weight(text::MEDIUM)
                        .text_color(t.muted)
                        .child("Pinned"),
                )
                .children(items)
                .into_any_element(),
        )
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let pinned_strip = self.render_pinned_strip(window, cx);
        let t = *cx.theme();
        let store = self.store.read(cx);
        let Some(channel) = store.selected_channel() else {
            return no_project_empty(&t);
        };

        let body: AnyElement = if self.list.item_count() > 0 {
            let this = cx.entity().downgrade();
            list(self.list.clone(), move |ix, window, cx| {
                this.upgrade()
                    .map(|view| {
                        view.update(cx, |view, view_cx| view.render_message(ix, window, view_cx))
                    })
                    .unwrap_or_else(|| div().into_any_element())
            })
            .size_full()
            .into_any_element()
        } else {
            let project = store.workspace().project.name.clone();
            let blurb: SharedString = if channel.project_wide {
                format!("The project-wide room. Everyone on {project}, human or AI, can talk here.")
                    .into()
            } else if let Some(issue) = &channel.linear_issue {
                format!("Linked to {issue} on Linear. Nothing here yet.").into()
            } else {
                "Nothing here yet.".into()
            };

            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(space::X6)
                .child(
                    div()
                        .max_w(px(EMPTY_MAX_W))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(space::X2)
                        .text_center()
                        .child(
                            div()
                                .size(size::ROW_LG)
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(radius::MD)
                                .bg(t.sunken)
                                .child(icon(IconName::Hash, icons::LG, t.faint)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .type_style(text::BODY)
                                .font_weight(text::SEMIBOLD)
                                .text_color(t.ink_soft)
                                .child(SharedString::from(channel.name.clone())),
                        )
                        .child(
                            div()
                                .type_style(text::SMALL)
                                .text_color(t.muted)
                                .child(blurb),
                        ),
                )
                .into_any_element()
        };

        if pinned_strip.is_none() {
            return self.render_timeline(body, cx);
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .children(pinned_strip)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_timeline(body, cx)),
            )
            .into_any_element()
    }

    /// Wraps the timeline list/empty state with the visual-only rubber-band
    /// offset (STRM-994). The wrapper clips the shifted content and observes
    /// wheel events without consuming them; only precise trackpad gestures
    /// produce a pull, and only on a scrollable timeline.
    fn render_timeline(&mut self, body: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let offset = self.overscroll;
        div()
            .id(ElementId::Name("conversation-timeline".into()))
            .debug_selector(|| "conversation-timeline".to_string())
            .size_full()
            .relative()
            .overflow_hidden()
            .on_scroll_wheel(cx.listener(Self::on_timeline_scroll))
            .child(
                div()
                    .debug_selector(|| "conversation-timeline-content".to_string())
                    .size_full()
                    .relative()
                    .top(px(offset))
                    .child(body),
            )
            .into_any_element()
    }
}

fn ease_out(t: f32) -> f32 {
    1. - (1. - t.clamp(0., 1.)).powi(3)
}

/// Width of the hover action bar: three small buttons (Reply, Copy, More),
/// the gaps between them and the bar's own padding (STRM-761).
fn hover_action_bar_width() -> Pixels {
    size::BUTTON_SM * 3. + space::X1 * 2. + space::X0_5 * 2.
}

/// Right-hand space the message content column keeps clear of hover actions:
/// the bar's width plus a gap between the text and the bar. The bar is
/// absolutely positioned at the row's bottom-right, so reserving this rail
/// unconditionally is what keeps it off the message text, reaction chips
/// and read marks without any layout shift when it appears (STRM-761).
fn hover_action_clearance() -> Pixels {
    hover_action_bar_width() + space::X2
}

/// Background strength of the ping pulse on `id`, `0.` when `pulse` names a
/// different message or the pulse has finished. Keyed on the message's own
/// identity, so a pinged reply pulses itself, not its quoted parent or any
/// other row in the reply chain (STRM-818, STRM-834).
fn ping_alpha_for(pulse: Option<PingPulse>, id: Id, now: Instant) -> f32 {
    let Some(pulse) = pulse else {
        return 0.;
    };
    if pulse.id != id {
        return 0.;
    }
    let t = now
        .saturating_duration_since(pulse.started_at)
        .as_secs_f32()
        / PING_PULSE.as_secs_f32();
    ping_pulse_alpha(t)
}

/// Strength of the ping pulse `t` through its run (`0.`..`1.`): two soft
/// fades in and out, then nothing (STRM-818).
fn ping_pulse_alpha(t: f32) -> f32 {
    if !(0. ..1.).contains(&t) {
        return 0.;
    }
    // sin²(2πt): zero at 0 and 1, peaking at 1/4 and 3/4 — two pulses.
    let wave = (std::f32::consts::TAU * t).sin();
    wave * wave * PING_PEAK_ALPHA
}

/// Whether a Tab-focused quote's row must be top-aligned to reveal the quote:
/// when the row is unmeasured/off-screen, or not fully inside the viewport.
/// A row taller than the viewport is never fully inside it, so it always
/// top-aligns — unlike `scroll_to_reveal_item`, which aligns such a row by
/// its bottom and can push the quote (near the row's top) above the fold.
fn quote_row_needs_top_align(row: Option<Bounds<Pixels>>, viewport: Bounds<Pixels>) -> bool {
    row.is_none_or(|bounds| bounds.top() < viewport.top() || bounds.bottom() > viewport.bottom())
}

fn menu_item(
    id: impl Into<ElementId>,
    icon_name: IconName,
    label: &'static str,
    t: ui::Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .px(space::X2)
        .py(space::X1_5)
        .rounded(radius::SM)
        .flex()
        .items_center()
        .gap(space::X2)
        .type_style(text::SMALL)
        .text_color(t.ink)
        .cursor_pointer()
        .hover(|s| s.bg(t.hover))
        .on_click(on_click)
        .child(icon(icon_name, icons::SM, t.ink_soft))
        .child(label)
}

fn no_project_empty(t: &ui::Theme) -> AnyElement {
    div()
        .debug_selector(|| "no-project-empty".to_string())
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .px(space::X6)
        .child(
            div()
                .max_w(px(EMPTY_MAX_W))
                .flex()
                .flex_col()
                .items_center()
                .gap(space::X2)
                .text_center()
                .child(
                    div()
                        .type_style(text::BODY)
                        .font_weight(text::SEMIBOLD)
                        .text_color(t.ink_soft)
                        .child("No project open"),
                )
                .child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.muted)
                        .child("Choose a project folder to start chatting."),
                ),
        )
        .into_any_element()
}

impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.advance_overscroll(window);
        if self.list.item_count() == 0 || self.list.max_offset_for_scrollbar().height <= px(0.) {
            if self.overscroll != 0.
                || self.overscroll_raw != 0.
                || self.overscroll_release.is_some()
            {
                self.cancel_overscroll();
            }
        } else if let Some((top, _)) = self.scroll_metrics() {
            self.last_scroll_top = Some(top);
        }
        if let Some(anim) = self.hover_anim {
            let p = self.hover_progress_for(anim.id, Instant::now());
            if (!anim.entering && p <= 0.001) || (anim.entering && p >= 0.999) {
                self.hover_anim = None;
            } else {
                window.request_animation_frame();
            }
        }
        if let Some(pulse) = self.ping {
            if pulse.started_at.elapsed() >= PING_PULSE {
                self.ping = None;
            } else {
                window.request_animation_frame();
            }
        }
        let t = *cx.theme();
        let store = self.store.read(cx);
        let Some(channel) = store.selected_channel() else {
            return no_project_empty(&t);
        };
        let header = header(channel, &store.workspace().project, &t);
        let body = self.render_body(window, cx);
        let jump = self.jump_button(&t);
        let menu = self.render_menu(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .children(jump)
                    .children(menu),
            )
            .into_any_element()
    }
}

/// A message's text as the chat draws it.
fn shown_body(store: &ChatStore, body: &Arc<str>) -> SharedString {
    match store.shown_text(body.as_ref()) {
        std::borrow::Cow::Borrowed(_) => SharedString::from(body.clone()),
        std::borrow::Cow::Owned(shown) => SharedString::from(shown),
    }
}

/// Known mention targets for highlighting.
fn known_mentions(store: &ChatStore) -> KnownMentions {
    let mut known = KnownMentions::new();
    for member in store.highlight_members() {
        known.insert_member(
            member.handle.as_ref(),
            member.handle.as_ref(),
            &member.nicknames,
        );
    }
    known.insert_broadcasts();
    known
}

/// "HH:MM" (UTC)
fn clock(secs: u64) -> SharedString {
    let minutes = secs / 60;
    format!("{:02}:{:02}", (minutes / 60) % 24, minutes % 60).into()
}

/// The channel header
fn header(
    channel: &model::Channel,
    project: &model::Project,
    t: &ui::Theme,
) -> impl IntoElement + use<> {
    let place: SharedString = match (&project.path, channel.ordinal) {
        (Some(path), Some(n)) => format!("{path} ::{n}").into(),
        (Some(path), None) => path.to_string().into(),
        (None, Some(n)) => format!("{} ::{n}", project.name).into(),
        (None, None) => project.name.to_string().into(),
    };
    div()
        .flex_none()
        .flex()
        .flex_col()
        .px(space::X1)
        .pt(space::X3)
        .pb(space::X2)
        .child(
            div()
                .flex()
                .items_center()
                .gap(space::X1_5)
                .type_style(text::TITLE)
                .text_color(t.ink)
                .child(icon(IconName::Hash, icons::MD, t.ink))
                .child(
                    div()
                        .min_w_0()
                        .ellipsis()
                        .child(truncated(SharedString::from(channel.name.clone()))),
                ),
        )
        .child(
            div()
                .min_w_0()
                .ellipsis()
                .type_style(text::CAPTION)
                .text_color(t.muted)
                .child(truncated(place)),
        )
}

const READ_MARKS_SHOWN: usize = 4;

fn read_marks(ix: usize, readers: &[Reader], ws: &model::Workspace, t: &ui::Theme) -> AnyElement {
    let names = readers
        .iter()
        .map(|r| format!("{} at {}", r.name, clock(r.read_at)))
        .collect::<Vec<_>>()
        .join(", ");
    let tip = format!("Read by {names}");
    let shown = readers.len().min(READ_MARKS_SHOWN);
    let more = readers.len().saturating_sub(shown);
    let marks = readers.iter().take(shown).enumerate().map(|(n, r)| {
        // STRM-618: an agent's mark is its brand icon (as in Agent status); a person keeps
        // their initial.
        let face = match r.author {
            Author::Agent(id) => match ws.agent(id) {
                Some(a) => icon(brand_icon(a.brand), icons::SM, t.ink_soft).into_any_element(),
                None => initial(&r.name, t),
            },
            _ => initial(&r.name, t),
        };
        div()
            .size(size::READ_MARK)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(t.sunken)
            .border_2()
            .border_color(t.canvas)
            .when(n > 0, |d| d.ml(px(-6.)))
            .child(face)
    });
    div()
        .id(("read-marks", ix))
        .mt(space::X1)
        .flex()
        .items_center()
        .justify_end()
        .children(marks)
        .when(more > 0, |d| {
            d.child(
                div()
                    .size(size::READ_MARK)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .ml(px(-6.))
                    .rounded_full()
                    .bg(t.sunken)
                    .border_2()
                    .border_color(t.canvas)
                    .type_style(text::CAPTION)
                    .font_weight(text::MEDIUM)
                    .text_color(t.muted)
                    .child(format!("+{more}")),
            )
        })
        .tooltip(Tooltip::text(tip))
        .into_any_element()
}

fn initial(name: &str, t: &ui::Theme) -> AnyElement {
    let c: String = name.chars().take(1).collect();
    div()
        .type_style(text::CAPTION)
        .font_weight(text::SEMIBOLD)
        .text_color(t.ink_soft)
        .child(SharedString::from(c))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STRM-962: the jump button shows only while the view is above the
    /// newest message — hidden at the bottom (the bottom-aligned default),
    /// shown once scrolled up, hidden again after the jump.
    #[gpui::test]
    async fn jump_button_tracks_the_scroll_position(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| ChatStore::new(model::sample())));
        // Enough history that the window's viewport cannot hold it all.
        cx.update(|cx| store.update(cx, |store, cx| store.load_demo_history(300, cx)));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| PaneHost::new(store.clone(), cx));
            let composer = cx.new(|cx| Composer::new(store.clone(), window, cx, None));
            Conversation::new(store.clone(), pane, composer, cx)
        });

        // Bottom-aligned and untouched: at the newest message, no button.
        assert!(cx.debug_bounds("jump-to-bottom").is_none());

        // Scrolled to the top of the history: the button appears...
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.list.scroll_to(ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
        });
        assert!(cx.debug_bounds("jump-to-bottom").is_some());

        // ...and the jump lands back at the newest message and hides it.
        cx.update(|_, cx| {
            view.update(cx, |view, cx| view.jump_to_bottom(cx));
        });
        assert!(cx.debug_bounds("jump-to-bottom").is_none());
    }

    #[test]
    fn hover_action_clearance_covers_the_bar_plus_a_gap() {
        // 3 buttons at BUTTON_SM, 2 gaps and the bar's padding.
        assert_eq!(hover_action_bar_width(), px(96.));
        // ...plus a gap, so the reserved rail swallows the whole bar
        // without the text touching it (STRM-761).
        assert_eq!(hover_action_clearance(), px(104.));
        assert_eq!(
            hover_action_clearance() - hover_action_bar_width(),
            space::X2
        );
    }

    #[test]
    fn ping_pulse_fades_in_and_out_twice_then_stops() {
        assert_eq!(ping_pulse_alpha(-0.1), 0.);
        assert_eq!(ping_pulse_alpha(1.), 0.);
        // Two peaks, at a quarter and three quarters through.
        assert!((ping_pulse_alpha(0.25) - PING_PEAK_ALPHA).abs() < 1e-5);
        assert!((ping_pulse_alpha(0.75) - PING_PEAK_ALPHA).abs() < 1e-5);
        // Back to nothing between the pulses.
        assert!(ping_pulse_alpha(0.5) < 1e-5);
        assert!(ping_pulse_alpha(0.1) > 0.);
        assert!(ping_pulse_alpha(0.1) < ping_pulse_alpha(0.25));
    }

    #[test]
    fn pinged_reply_pulses_its_own_row_not_parent_or_others() {
        let started_at = Instant::now();
        let pulse = Some(PingPulse {
            id: Id(7),
            started_at,
        });
        // A quarter through the run the first peak hits the pinged row...
        let at_peak = started_at + Duration::from_millis(600);
        // ...keyed on the message's own id (a pinged reply pulses itself)...
        assert!(ping_alpha_for(pulse, Id(7), at_peak) > 0.);
        // ...not the parent it quotes, nor any other message in the chain.
        assert_eq!(ping_alpha_for(pulse, Id(1), at_peak), 0.);
        assert_eq!(ping_alpha_for(pulse, Id(8), at_peak), 0.);
        // No ping running, nothing pulses.
        assert_eq!(ping_alpha_for(None, Id(7), at_peak), 0.);
        // After the run finishes, the row is quiet again.
        let after = started_at + PING_PULSE + Duration::from_millis(1);
        assert_eq!(ping_alpha_for(pulse, Id(7), after), 0.);
    }

    #[test]
    fn a_quote_in_a_row_taller_than_the_viewport_needs_top_align() {
        let viewport = Bounds::new(gpui::point(px(0.), px(0.)), gpui::size(px(400.), px(600.)));
        let row = |top: f32, height: f32| {
            Bounds::new(
                gpui::point(px(0.), px(top)),
                gpui::size(px(400.), px(height)),
            )
        };
        // Taller than the viewport, wherever it starts: bottom-alignment
        // would hide the quote near the row's top, so top-align.
        assert!(quote_row_needs_top_align(Some(row(0., 800.)), viewport));
        assert!(quote_row_needs_top_align(Some(row(-100., 800.)), viewport));
        assert!(quote_row_needs_top_align(Some(row(-700., 800.)), viewport));
        // Partially below the fold, and unmeasured rows, also top-align.
        assert!(quote_row_needs_top_align(Some(row(550., 100.)), viewport));
        assert!(quote_row_needs_top_align(None, viewport));
        // A fully visible row leaves the scroll position alone.
        assert!(!quote_row_needs_top_align(Some(row(100., 100.)), viewport));
        assert!(!quote_row_needs_top_align(Some(row(500., 100.)), viewport));
    }

    fn message(author: Author, sent_at: u64) -> Message {
        Message {
            id: Id(1),
            author,
            sent_at,
            body: "hello".into(),
            reply_to: None,
            stance: None,
        }
    }

    #[test]
    fn a_speaker_change_starts_a_new_group() {
        let human = message(Author::Human, 10);
        let first_agent = message(Author::Agent(Id(2)), 11);
        let second_agent = message(Author::Agent(Id(3)), 12);

        // The first row of the channel has no previous speaker.
        assert!(starts_group(None, &human));
        // A different author starts a group even a second later...
        assert!(starts_group(Some(&human), &first_agent));
        assert!(starts_group(Some(&first_agent), &second_agent));
        // ...while the same author stays in the current group.
        assert!(!starts_group(
            Some(&first_agent),
            &message(Author::Agent(Id(2)), 12)
        ));
    }

    #[test]
    fn a_long_pause_starts_a_new_group_for_the_same_speaker() {
        let before = message(Author::Human, 100);
        // Exactly 300s still belongs to the same group; past it, a new one.
        assert!(!starts_group(Some(&before), &message(Author::Human, 400)));
        assert!(starts_group(Some(&before), &message(Author::Human, 401)));
    }

    #[test]
    fn a_new_group_gets_more_room_than_a_continuation() {
        let (group_top, group_bottom) = row_gaps(true);
        let (continued_top, continued_bottom) = row_gaps(false);

        // Every row keeps the same bottom padding...
        assert_eq!(group_bottom, continued_bottom);
        // ...but starting a group adds visibly more space above (STRM-763).
        assert_eq!(continued_top, space::X1);
        assert_eq!(group_top, space::X4);
        assert!(
            group_top + group_bottom >= continued_top + continued_bottom + space::X2,
            "a new speaker should read as a separate group"
        );
    }

    /// STRM-994: the rubber-band curve resists, caps both directions and
    /// settles monotonically with no rebound.
    #[test]
    fn rubber_band_resists_caps_and_settles_monotonically() {
        assert_eq!(rubber_band_offset(0.), 0.);
        // Starts close to 1:1, then resists and stays under the cap.
        let small = rubber_band_offset(10.);
        assert!(small > 0. && small < 10.);
        let large = rubber_band_offset(10_000.);
        assert!(large > OVERSCROLL_LIMIT * 0.95 && large < OVERSCROLL_LIMIT);
        assert!(rubber_band_offset(40.) > rubber_band_offset(20.));
        // Bottom edge mirrors the top edge.
        assert_eq!(rubber_band_offset(-40.), -rubber_band_offset(40.));
        // The inverse carries an in-progress pull into a new gesture.
        for offset in [-20., -4., 0., 7., 23.] {
            let round_trip = rubber_band_offset(rubber_band_raw(offset));
            assert!(
                (round_trip - offset).abs() < 0.01,
                "{offset} -> {round_trip}"
            );
        }
        // Settle: starts at the pull, shrinks quickly, lands on zero and
        // never crosses to the other side (no second bounce).
        let from = -24.;
        assert_eq!(overscroll_settle_offset(from, 0.), from);
        assert_eq!(overscroll_settle_offset(from, 1.), 0.);
        assert_eq!(overscroll_settle_offset(from, 1.5), 0.);
        let mut previous_abs = from.abs();
        for step in 1..=20 {
            let current = overscroll_settle_offset(from, step as f32 / 20.);
            assert!(
                current.abs() <= previous_abs,
                "settle must not bounce: {previous_abs} -> {}",
                current.abs()
            );
            assert!(current <= 0., "settle must not cross zero");
            previous_abs = current.abs();
        }
        assert!(overscroll_settle_offset(from, 0.5).abs() < from.abs() * 0.2);
    }

    fn timeline_wheel_pixels(delta_y: f32, phase: TouchPhase) -> ScrollWheelEvent {
        ScrollWheelEvent {
            position: gpui::point(px(400.), px(300.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta_y))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: phase,
        }
    }

    fn timeline_wheel_lines(lines_y: f32) -> ScrollWheelEvent {
        ScrollWheelEvent {
            position: gpui::point(px(400.), px(300.)),
            delta: gpui::ScrollDelta::Lines(gpui::point(0., lines_y)),
            modifiers: gpui::Modifiers::none(),
            touch_phase: TouchPhase::Moved,
        }
    }

    /// STRM-994: a precise trackpad pull past either edge offsets the content
    /// visually while the list's own scroll position stays put, mouse wheels
    /// and non-scrollable timelines stay still, momentum does not trigger a
    /// second pull, and the release settles back to the edge.
    #[gpui::test]
    async fn timeline_rubber_band_is_visual_only_and_preserves_scrolling(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| ChatStore::new(model::sample())));
        cx.update(|cx| store.update(cx, |store, cx| store.load_demo_history(300, cx)));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| PaneHost::new(store.clone(), cx));
            let composer = cx.new(|cx| Composer::new(store.clone(), window, cx, None));
            Conversation::new(store.clone(), pane, composer, cx)
        });
        cx.run_until_parked();

        let send = |cx: &mut gpui::VisualTestContext,
                    view: &Entity<Conversation>,
                    event: ScrollWheelEvent| {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| view.on_timeline_scroll(&event, window, cx));
            });
        };

        // The demo history opens at the bottom; pushing further down pulls
        // the content up visually.
        let (top_before, max_before) = cx.update(|_, cx| {
            view.read(cx)
                .scroll_metrics()
                .expect("long chat should be scrollable")
        });
        assert!((top_before - max_before).abs() < 1.0);
        let content_before = cx
            .debug_bounds("conversation-timeline-content")
            .expect("timeline content bounds missing");

        // A mouse wheel (line delta) never produces a pull.
        send(cx, &view, timeline_wheel_lines(-3.));
        assert_eq!(cx.update(|_, cx| view.read(cx).overscroll), 0.);

        send(cx, &view, timeline_wheel_pixels(-40., TouchPhase::Started));
        send(cx, &view, timeline_wheel_pixels(-40., TouchPhase::Moved));
        send(cx, &view, timeline_wheel_pixels(-40., TouchPhase::Moved));
        let pulled_bottom = cx.update(|_, cx| view.read(cx).overscroll);
        assert!(pulled_bottom < 0., "bottom pull should be negative");
        assert!(pulled_bottom >= -OVERSCROLL_LIMIT);
        assert!(pulled_bottom.abs() > 1., "pull should be visible");

        // Scroll position is untouched and the offset is purely visual.
        let (top_during, max_during) =
            cx.update(|_, cx| view.read(cx).scroll_metrics().expect("still scrollable"));
        assert!((top_during - top_before).abs() < 0.01);
        assert!((max_during - max_before).abs() < 0.01);
        cx.run_until_parked();
        let content_during = cx
            .debug_bounds("conversation-timeline-content")
            .expect("timeline content bounds missing");
        let shift = f32::from(content_during.origin.y - content_before.origin.y);
        assert!(
            (shift - pulled_bottom).abs() < 0.6,
            "content should move by the pull ({pulled_bottom}), moved {shift}"
        );

        // A new message still follows at the bottom while stretched; the
        // effect never touched the list's bottom-aligned scroll state.
        let channel = cx.update(|_, cx| view.read(cx).channel);
        cx.update(|_, cx| {
            store.update(cx, |store, cx| {
                store.append(
                    channel,
                    vec![model::Message {
                        id: Id(900_001),
                        author: Author::Human,
                        sent_at: 0,
                        body: "new message while stretched".into(),
                        reply_to: None,
                        stance: None,
                    }],
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert!(!cx.update(|_, cx| view.read(cx).not_at_bottom()));
        assert!(cx.update(|_, cx| view.read(cx).overscroll) < 0.);

        // Reaching Ended settles the pull; momentum Moved events arriving right
        // after it must not start a second pull.
        send(cx, &view, timeline_wheel_pixels(0., TouchPhase::Ended));
        assert!(cx.update(|_, cx| view.read(cx).overscroll_release.is_some()));
        let before_momentum = cx.update(|_, cx| {
            let view = view.read(cx);
            (view.overscroll, view.overscroll_raw)
        });
        send(cx, &view, timeline_wheel_pixels(-200., TouchPhase::Moved));
        let after_momentum = cx.update(|_, cx| {
            let view = view.read(cx);
            (view.overscroll, view.overscroll_raw)
        });
        assert!(
            after_momentum.0 >= before_momentum.0 && after_momentum.1 >= before_momentum.1,
            "momentum must not add pull: {before_momentum:?} -> {after_momentum:?}"
        );
        // Let the ease-out finish: zero offset, nothing left to animate.
        std::thread::sleep(Duration::from_millis(220));
        cx.update(|window, cx| {
            view.update(cx, |view, _| view.advance_overscroll(window));
        });
        assert_eq!(cx.update(|_, cx| view.read(cx).overscroll), 0.);

        // Now the top edge: scroll to the first message, then pull downward.
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.cancel_overscroll();
                view.list.scroll_to(ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
        });
        cx.run_until_parked();
        let (top, _) = cx.update(|_, cx| view.read(cx).scroll_metrics().unwrap());
        assert!(top < 0.5, "expected the top of the list, got {top}");
        send(cx, &view, timeline_wheel_pixels(40., TouchPhase::Started));
        send(cx, &view, timeline_wheel_pixels(40., TouchPhase::Moved));
        let pulled_top = cx.update(|_, cx| view.read(cx).overscroll);
        assert!(pulled_top > 0., "top pull should be positive");
        assert!(pulled_top <= OVERSCROLL_LIMIT);
    }

    /// STRM-994: the real scroll-wheel dispatch reaches the timeline's
    /// rubber-band observer without consuming the event: the list stays at
    /// the bottom and still scrolls normally when events are inside the range.
    #[gpui::test]
    async fn timeline_scroll_events_reach_rubber_band_without_moving_the_list(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| ChatStore::new(model::sample())));
        cx.update(|cx| store.update(cx, |store, cx| store.load_demo_history(300, cx)));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| PaneHost::new(store.clone(), cx));
            let composer = cx.new(|cx| Composer::new(store.clone(), window, cx, None));
            Conversation::new(store, pane, composer, cx)
        });
        cx.run_until_parked();
        let timeline = cx
            .debug_bounds("conversation-timeline")
            .expect("timeline bounds missing");
        let pos = gpui::point(
            timeline.origin.x + timeline.size.width / 2.,
            timeline.origin.y + timeline.size.height / 2.,
        );
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::none());

        // Pushing past the bottom edge through the real wheel dispatch pulls
        // the content while the list itself stays at the bottom.
        let mut started = timeline_wheel_pixels(-40., TouchPhase::Started);
        started.position = pos;
        cx.simulate_event(started);
        let mut moved = timeline_wheel_pixels(-40., TouchPhase::Moved);
        moved.position = pos;
        cx.simulate_event(moved);
        cx.run_until_parked();
        let (overscroll, top, max) = cx.update(|_, cx| {
            let view = view.read(cx);
            let (top, max) = view.scroll_metrics().expect("long chat scrollable");
            (view.overscroll, top, max)
        });
        assert!(overscroll < 0., "bottom overscroll should be negative");
        assert!(
            (top - max).abs() < 1.0,
            "list stays at bottom: top={top}, max={max}"
        );

        // Inside the scroll range the list scrolls normally and no pull is
        // produced (the wrapper never consumes the wheel event).
        cx.update(|_, cx| view.update(cx, |view, _| view.cancel_overscroll()));
        let mut started = timeline_wheel_pixels(60., TouchPhase::Started);
        started.position = pos;
        cx.simulate_event(started);
        let mut moved = timeline_wheel_pixels(60., TouchPhase::Moved);
        moved.position = pos;
        cx.simulate_event(moved);
        cx.run_until_parked();
        let (overscroll, top, max) = cx.update(|_, cx| {
            let view = view.read(cx);
            let (top, max) = view.scroll_metrics().expect("long chat scrollable");
            (view.overscroll, top, max)
        });
        assert_eq!(overscroll, 0.);
        assert!(
            top < max - 10.,
            "inside-range wheel scrolling should move the list: top={top}, max={max}"
        );
    }

    /// STRM-994: an empty or non-scrollable timeline stays still.
    #[gpui::test]
    async fn non_scrollable_timeline_ignores_rubber_band(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| ChatStore::new(model::sample())));
        let (view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| PaneHost::new(store.clone(), cx));
            let composer = cx.new(|cx| Composer::new(store.clone(), window, cx, None));
            Conversation::new(store, pane, composer, cx)
        });
        cx.run_until_parked();
        let send = |cx: &mut gpui::VisualTestContext,
                    view: &Entity<Conversation>,
                    event: ScrollWheelEvent| {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| view.on_timeline_scroll(&event, window, cx));
            });
        };
        assert!(cx.update(|_, cx| view.read(cx).scroll_metrics().is_none()));
        send(cx, &view, timeline_wheel_pixels(-60., TouchPhase::Started));
        send(cx, &view, timeline_wheel_pixels(-60., TouchPhase::Moved));
        assert_eq!(cx.update(|_, cx| view.read(cx).overscroll), 0.);
        assert_eq!(cx.update(|_, cx| view.read(cx).overscroll_raw), 0.);
    }
}
