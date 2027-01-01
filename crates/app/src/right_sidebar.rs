//! Floating, detached activity panel mirroring the left sidebar: mentions and
//! agent status. It docks, collapses, or peeks based on window width and
//! sidebar mode (see `panels.rs`).
//!
//! The Agents panel is the roster of who is in the room and what each one is
//! up to (STRM-1088/1115): each row is the agent's mark, one single-line name
//! and one muted line for its current activity. The status dot sits at the
//! right of the name and the "..." menu below it; force-sleep, stop and the
//! other scoped lifecycle actions live inside that menu. Provider/model
//! identity stays on the tooltip. The header's "+" adds a model, and the
//! roster scrolls under the header with both edges fading.
//!
//! The wireframe's catch-up card ("Summarizing what happened while you were
//! gone…") is not drawn until summaries exist: a card that shimmers forever
//! for a feature that isn't there reads as fake, and it repainted every frame.

use std::{sync::Arc, time::Instant};

use gpui::{
    AnyElement, Context, Corner, Entity, FocusHandle, Hsla, KeyDownEvent, LinearColorStop,
    MouseButton, MouseDownEvent, Pixels, Point, SharedString, Window, anchored, deferred, div,
    linear_gradient, prelude::*, px,
};
use ui::{
    ActiveTheme, Elevation, Ellipsis, IconName, Theme, Tooltip, TooltipText, TypeStyleExt,
    brand_icon, icon, pill,
    tokens::{icon as icons, radius, size, space, text},
    truncated,
};

use crate::{
    composer::working_word_line,
    lifecycle_controls::{self, LifecycleCommand},
    lifecycle_runtime::ControlScope,
    model_picker::ModelPicker,
    pane_host::PaneHost,
    store::{ChangedFile, ChatStore, StoreEvent},
};

#[derive(Clone)]
struct LifecycleMenu {
    agent: model::Id,
    name: Arc<str>,
    /// On the project's roster, so the menu offers removing it.
    removable: bool,
    position: Point<Pixels>,
}

/// One row of the Agents panel (STRM-1115): the agent's mark, one name and
/// one current activity line. Provider/model stay on the tooltip.
struct AgentRow {
    id: model::Id,
    name: Arc<str>,
    provider: Option<Arc<str>>,
    model: Option<Arc<str>>,
    brand: model::Brand,
    state: model::AgentState,
    /// The single muted second line when no turn is in flight: the agent's
    /// state now, or the unresponsive reason (STRM-1119).
    working: SharedString,
    /// What the harness is doing during an in-flight turn, when it has
    /// reported a concrete activity label (STRM-1119); `None` falls back to
    /// the cycling working verbs.
    in_flight_note: Option<SharedString>,
    /// Authoritative turn-in-flight signal for this channel; while true the
    /// static `working` text is replaced by the animated working line
    /// (STRM-1115/1119).
    working_now: bool,
    /// When the harness last reported in for this agent in this channel
    /// (STRM-1120): the working line counts quiet time from here.
    last_activity: Option<Instant>,
    /// The tooltip: identity, state, aliases and unread counts.
    label: String,
    removable: bool,
}

impl AgentRow {
    /// "OpenAI · gpt-5.1-codex": the provider and model appended to the
    /// tooltip (the row itself shows one name, STRM-1115). A roster that
    /// records no model still shows its provider, unless the provider only
    /// repeats the name (some harnesses are the product and the provider in
    /// one, like "Devin").
    fn provider_model(&self) -> Option<String> {
        let provider = self.provider.as_deref().filter(|p| !p.is_empty());
        let model = self.model.as_deref().filter(|m| !m.is_empty());
        match (provider, model) {
            (Some(provider), Some(model)) => Some(format!("{provider} · {}", short_model(model))),
            (None, Some(model)) => Some(short_model(model).to_string()),
            (Some(provider), None)
                if !self
                    .name
                    .to_ascii_lowercase()
                    .starts_with(&provider.to_ascii_lowercase()) =>
            {
                Some(provider.to_string())
            }
            _ => None,
        }
    }
}

/// A model id as a row shows it: the last path segment, without the routing
/// the provider name already covers ("openrouter/tencent/hy4-flash" reads
/// "hy4-flash").
fn short_model(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// The row's one muted status line while nothing is in flight (STRM-1119):
/// the agent's state now, never a note left over from an earlier turn. An
/// unresponsive agent shows why (billing/auth, missing harness, repeated
/// failures, or the stopped-answering reason) instead of hiding it in the
/// tooltip.
fn idle_line(state: model::AgentState, presence: Option<&str>) -> SharedString {
    match state {
        model::AgentState::Active => SharedString::from("active"),
        model::AgentState::Sleeping => SharedString::from("sleeping"),
        model::AgentState::Unresponsive => presence
            .filter(|p| !p.is_empty())
            .map(|p| SharedString::from(p.to_string()))
            .unwrap_or_else(|| SharedString::from("not responding")),
    }
}

/// What the harness is doing during an in-flight turn (STRM-1119), from the
/// current busy presence. The generic forms carry no activity and fall back
/// to the cycling verbs; a concrete `working: <label>` keeps the label.
fn in_flight_note(presence: Option<&str>) -> Option<SharedString> {
    let presence = presence?.trim();
    if presence.is_empty() || presence == "working" || presence == "working (no activity reported)"
    {
        return None;
    }
    let note = presence
        .strip_prefix("working: ")
        .unwrap_or(presence)
        .trim();
    (!note.is_empty()).then(|| SharedString::from(note.to_string()))
}

/// The provider behind a mark, for rosters that do not record a harness.
fn provider_name(brand: model::Brand) -> &'static str {
    match brand {
        model::Brand::OpenAi => "OpenAI",
        model::Brand::Claude => "Anthropic",
        model::Brand::Copilot => "GitHub",
        model::Brand::Gemini => "Google",
        model::Brand::Mistral => "Mistral",
        model::Brand::Opencode => "OpenCode",
        model::Brand::Devin => "Devin",
        model::Brand::Cursor => "Cursor",
        model::Brand::Kiro => "Kiro",
        model::Brand::Antigravity => "Google",
        model::Brand::Grok => "xAI",
        model::Brand::Pi => "Pi",
        model::Brand::GitHub => "GitHub",
        model::Brand::Linear => "Linear",
        model::Brand::Zed => "Zed",
        model::Brand::Vercel => "Vercel",
    }
}

pub struct RightSidebar {
    store: Entity<ChatStore>,
    picker: Entity<ModelPicker>,
    /// Opens the working-tree diff when a Changes row is clicked.
    pane: Entity<PaneHost>,
    mentions_open: bool,
    /// The toggle tooltip follows the click, even while the pointer is still
    /// over the button and the tooltip is on screen.
    mentions_tip: Entity<TooltipText>,
    /// Snapshot for the Changes section. Git is read here, on chat selection
    /// and on the refresh button, never from `render` (which can run many
    /// times a second).
    changes: Vec<ChangedFile>,
    /// Changes already in the project before this chat was first viewed.
    older_changes: usize,
    /// Open lifecycle-control menu for one agent row.
    lifecycle_menu: Option<LifecycleMenu>,
    /// Focus target for the menu, so Escape can dismiss it.
    lifecycle_focus: FocusHandle,
    /// Stable origin for the rows' shared working-word animation cycle
    /// (STRM-1115). Fixed for the view's life so ordinary re-renders do not
    /// restart the word cycle.
    working_epoch: Instant,
}

impl RightSidebar {
    pub fn new(
        store: Entity<ChatStore>,
        picker: Entity<ModelPicker>,
        pane: Entity<PaneHost>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        let channel = store.read(cx).selected();
        store.update(cx, |s, _| s.ensure_baseline(channel));
        let changes = store.read(cx).changed_files_for(channel);
        let older_changes = store.read(cx).baseline_len(channel);
        cx.subscribe(&store, |this, store, event, cx| {
            if matches!(event, StoreEvent::Selected) {
                let channel = store.read(cx).selected();
                store.update(cx, |s, _| s.ensure_baseline(channel));
                this.changes = store.read(cx).changed_files_for(channel);
                this.older_changes = store.read(cx).baseline_len(channel);
                cx.notify();
            }
        })
        .detach();
        Self {
            store,
            picker,
            pane,
            mentions_open: true,
            mentions_tip: cx.new(|_| TooltipText::new("Collapse mentions")),
            changes,
            older_changes,
            lifecycle_menu: None,
            lifecycle_focus: cx.focus_handle(),
            working_epoch: Instant::now(),
        }
    }

    fn open_lifecycle_menu(
        &mut self,
        agent: model::Id,
        name: Arc<str>,
        removable: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.lifecycle_focus.focus(window);
        self.lifecycle_menu = Some(LifecycleMenu {
            agent,
            name,
            removable,
            position,
        });
        cx.notify();
    }

    fn close_lifecycle_menu(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lifecycle_menu.take().is_some() {
            cx.notify();
            if restore_focus {
                self.lifecycle_focus.focus(window);
            }
        }
    }

    fn run_lifecycle_command(
        &mut self,
        command: LifecycleCommand,
        scope: ControlScope,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.lifecycle_menu.take() else {
            return;
        };
        self.run_command_for(menu.agent, command, scope, cx);
    }

    /// Runs a lifecycle command for one agent straight from its row button.
    fn run_command_for(
        &mut self,
        agent: model::Id,
        command: LifecycleCommand,
        scope: ControlScope,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |store, cx| {
            store.run_lifecycle_command(agent, command, scope, cx);
        });
        cx.notify();
    }

    fn render_lifecycle_menu(&self, chat: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.lifecycle_menu.as_ref()?.clone();
        let t = *cx.theme();
        let this = cx.entity().downgrade();
        let item = |id: &'static str,
                    icon_name: IconName,
                    label: &'static str,
                    command: LifecycleCommand,
                    scope: ControlScope| {
            let this = this.clone();
            let tip = lifecycle_controls::accessible_label(
                command,
                &match scope {
                    ControlScope::Global => lifecycle_controls::LifecycleScope::Global,
                    ControlScope::Chat => {
                        lifecycle_controls::LifecycleScope::Chat(chat.to_string())
                    }
                },
                &menu.name,
            );
            div()
                .id(id)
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
                .tooltip(Tooltip::text(tip))
                .on_click(move |_, _, cx| {
                    let (command, scope) = (command, scope);
                    this.update(cx, |this, cx| {
                        this.run_lifecycle_command(command, scope, cx)
                    })
                    .ok();
                })
                .child(icon(icon_name, icons::SM, t.ink_soft))
                .child(label)
        };

        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .anchor(Corner::TopLeft)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        div()
                            .track_focus(&self.lifecycle_focus)
                            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                                this.close_lifecycle_menu(false, window, cx)
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                if event.keystroke.key.as_str() == "escape" {
                                    cx.stop_propagation();
                                    this.close_lifecycle_menu(true, window, cx);
                                }
                            }))
                            .child(
                                div()
                                    .id("lifecycle-menu")
                                    .occlude()
                                    .min_w(px(216.))
                                    .p(space::X1)
                                    .rounded(radius::MD)
                                    .bg(t.surface)
                                    .border_1()
                                    .border_color(t.line)
                                    .shadow(t.elevation(Elevation::Overlay))
                                    .flex()
                                    .flex_col()
                                    .gap(space::X0_5)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .child(
                                        div()
                                            .px(space::X2)
                                            .pt(space::X1)
                                            .pb(space::X0_5)
                                            .type_style(text::CAPTION)
                                            .text_color(t.muted)
                                            .child(truncated(format!(
                                                "Controls for {}",
                                                menu.name
                                            ))),
                                    )
                                    // One Stop and one Force sleep, both
                                    // scoped to this chat (STRM-1115): the
                                    // same agent cannot be in another room
                                    // right now, so the agent-wide variants
                                    // were deliberately removed from this
                                    // menu. Core still supports the Global
                                    // scope; this is a UI removal, not dead
                                    // core code.
                                    .child(item(
                                        "lifecycle-stop-chat",
                                        IconName::Square,
                                        "Stop",
                                        LifecycleCommand::Stop,
                                        ControlScope::Chat,
                                    ))
                                    .child(item(
                                        "lifecycle-sleep-chat",
                                        IconName::Minus,
                                        "Force sleep",
                                        LifecycleCommand::ForceSleep,
                                        ControlScope::Chat,
                                    ))
                                    .child(item(
                                        "lifecycle-check-chat",
                                        IconName::ChatCircle,
                                        "Stop and check chat",
                                        LifecycleCommand::StopAndCheckChat,
                                        ControlScope::Chat,
                                    ))
                                    // Roster members can be taken out of the
                                    // project from here (STRM-1088).
                                    .when(menu.removable, |list| {
                                        list.child(
                                            div()
                                                .id("lifecycle-remove")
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
                                                .tooltip(Tooltip::text(format!(
                                                    "Remove {} from this project",
                                                    menu.name
                                                )))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let Some(menu) = this.lifecycle_menu.take()
                                                    else {
                                                        return;
                                                    };
                                                    this.store.update(cx, |s, cx| {
                                                        s.remove_agent(menu.agent, cx)
                                                    });
                                                    cx.notify();
                                                }))
                                                .child(icon(IconName::X, icons::SM, t.ink_soft))
                                                .child("Remove from this project"),
                                        )
                                    }),
                            ),
                    ),
            )
            .with_priority(10)
            .into_any_element(),
        )
    }
}

/// The status dot's diameter.
const DOT: f32 = 8.;

/// Height of a compact two-line Agents row (STRM-1115): 4+4 vertical padding,
/// an 18px name line, the 2px inter-line gap and a 22px control/working line.
const AGENT_ROW: f32 = 50.;

/// Gap between roster rows (`space::X0_5`), which the nominal cap must also
/// count or the last visible row is cut mid-row.
const AGENT_ROW_GAP: f32 = 2.;

/// Row pitches the roster shows before scrolling. Six pitches fit six compact
/// rows exactly; Hx's STRM-1115 requirement was at least five agents visible
/// at the reviewed window size (the old six-nominal-height cap cut the third
/// multi-line row).
const AGENT_VISIBLE_PITCHES: f32 = 6.;

/// Scroll-viewport cap: whole row pitches including the gaps between them.
const AGENT_LIST_MAX_H: f32 =
    AGENT_ROW * AGENT_VISIBLE_PITCHES + AGENT_ROW_GAP * (AGENT_VISIBLE_PITCHES - 1.);

/// The roster's top or bottom edge, fading into the section behind it so rows
/// pass under the header and off the panel instead of clipping (STRM-1088).
fn edge_fade(color: Hsla, top: bool) -> gpui::Div {
    let clear = color.opacity(0.0);
    div()
        .absolute()
        .left_0()
        .right_0()
        .h(px(12.))
        .when(top, |d| d.top_0())
        .when(!top, |d| d.bottom_0())
        .bg(if top {
            linear_gradient(
                180.,
                LinearColorStop {
                    color,
                    percentage: 0.0,
                },
                LinearColorStop {
                    color: clear,
                    percentage: 1.0,
                },
            )
        } else {
            linear_gradient(
                0.,
                LinearColorStop {
                    color: clear,
                    percentage: 0.0,
                },
                LinearColorStop {
                    color,
                    percentage: 1.0,
                },
            )
        })
}

/// A mention row (`size::ROW`) plus the gap after it (`space::X1`).
const MENTION_ROW: f32 = 36. + 4.;
/// The mentions section's toggle row plus its padding.
const MENTIONS_CHROME: f32 = 50.;

/// A section is a background step only: no outline inside the panel's.
fn section(t: &Theme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .rounded(radius::LG)
        .bg(t.sunken)
}

/// "21:01" for a receipt time, seconds since the epoch.
fn clock(secs: u64) -> String {
    let minutes = secs / 60;
    format!("{:02}:{:02}", (minutes / 60) % 24, minutes % 60)
}

impl Render for RightSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.theme();
        let ws = self.store.read(cx).workspace();

        let mention_rows: Vec<_> = ws
            .mentions
            .iter()
            .map(|m| {
                let agent = ws.agent(m.agent);
                let name = agent.map_or(model::PREVIOUS_AGENT.into(), |a| a.name.clone());
                (m.channel, agent.map(|a| a.brand), name, m.text.clone())
            })
            .collect();
        // Read state is for the channel on screen: a check when the agent has
        // seen the newest message, a count when it is behind.
        let channel = self.store.read(cx).selected();
        let channel_name = ws.channel(channel).map(|c| c.name.clone());
        // Authoritative in-flight set for the animated working line (STRM-1115).
        let working_ids = self.store.read(cx).working_agent_ids(channel);
        // The shimmer runs carry only the font; size/weight inherit from the
        // row's CAPTION text style, exactly as in the composer indicator.
        let word_style = window.text_style();
        let working_epoch = self.working_epoch;
        let agent_rows: Vec<AgentRow> = ws
            .agents
            .iter()
            .map(|a| {
                let seen = self.store.read(cx).agent_seen(channel, a.id);
                let status = self.store.read(cx).agent_status(channel, a.id);
                // A failure in any chat keeps the agent's dot red; otherwise
                // this chat's effective lifecycle decides sleep vs active
                // (STRM-1119).
                let state = if a.state == model::AgentState::Unresponsive {
                    model::AgentState::Unresponsive
                } else {
                    status
                        .as_ref()
                        .map(|s| crate::store::state_from_lifecycle(s.lifecycle))
                        .unwrap_or(a.state)
                };
                let status_working = status.as_ref().is_some_and(|s| s.working)
                    && state != model::AgentState::Unresponsive;
                let working_now = status_working || working_ids.contains(&a.id);
                let presence = if state == model::AgentState::Unresponsive {
                    a.presence
                        .clone()
                        .or_else(|| status.as_ref().and_then(|s| s.presence.clone()))
                } else {
                    status
                        .as_ref()
                        .and_then(|s| s.presence.clone())
                        .or_else(|| a.presence.clone())
                };
                let working = idle_line(state, presence.as_deref());
                let in_flight_note = working_now
                    .then(|| in_flight_note(presence.as_deref()))
                    .flatten();
                let last_activity = self.store.read(cx).agent_activity_at(channel, a.id);
                let mut label = a.status_line();
                let nicks = self.store.read(cx).agent_nicknames(a.id);
                if !nicks.is_empty() {
                    let list: Vec<String> = nicks.iter().map(|n| format!("@{n}")).collect();
                    label.push_str(&format!(" · also {}", list.join(" ")));
                }
                if let Some(seen) = seen {
                    let chan = channel_name.as_deref().unwrap_or("this channel");
                    if seen.behind == 0 {
                        label.push_str(&format!(" · seen {chan} at {}", clock(seen.read_at)));
                    } else {
                        label.push_str(&format!(" · {} unread in {chan}", seen.behind));
                    }
                }
                let mut row = AgentRow {
                    id: a.id,
                    name: a.name.clone(),
                    provider: a
                        .harness
                        .clone()
                        .or_else(|| Some(Arc::from(provider_name(a.brand)))),
                    model: a.model.clone(),
                    brand: a.brand,
                    state,
                    working,
                    in_flight_note,
                    working_now,
                    last_activity,
                    label,
                    removable: a.removable,
                };
                // The row shows one name; keep the full provider/model identity
                // reachable from the tooltip (STRM-1115).
                if let Some(identity) = row.provider_model() {
                    row.label.push_str(&format!(" · {identity}"));
                }
                row
            })
            .collect();
        let can_add = self.store.read(cx).has_core();
        // Pending permission requests (STRM-757) are the thing to notice, so
        // they sit above the historic blocked outcomes rather than behind them.
        let pending = self.store.read(cx).pending_approval_rows();
        // Blocked approvals (STRM-612): show the outcome instead of dropping it.
        // Rows can be dismissed one by one or cleared (STRM-1118).
        let notices: Vec<_> = self
            .store
            .read(cx)
            .approval_notices()
            .iter()
            .map(|n| {
                (
                    n.request_id.clone(),
                    n.label(),
                    n.error
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                )
            })
            .collect();
        let count = mention_rows.len();
        let open = self.mentions_open;
        let changes = self.changes.clone();
        let older = self.older_changes;
        let lifecycle_menu =
            self.render_lifecycle_menu(channel_name.as_deref().unwrap_or("this chat"), cx);

        div()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(space::X1_5)
            .p(space::X1_5)
            .rounded(radius::XL)
            .border_1()
            .border_color(t.line)
            .bg(t.surface)
            .shadow(t.elevation(Elevation::Float))
            // Mentions: grows to show more rows, but never past its content.
            .child(
                section(&t)
                    .gap(space::X1)
                    .p(space::X1_5)
                    .when(open, |s| {
                        s.flex_grow()
                            .flex_shrink()
                            .flex_basis(px(MENTION_ROW * 3. + MENTIONS_CHROME))
                            .min_h(px(MENTION_ROW + MENTIONS_CHROME))
                            .max_h(px(MENTION_ROW * count as f32 + MENTIONS_CHROME))
                    })
                    .child(
                        pill("mentions-toggle", cx)
                            .h(size::ROW)
                            .justify_center()
                            .gap(space::X2)
                            .text_color(t.ink_soft)
                            .tooltip(Tooltip::dynamic(self.mentions_tip.clone()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let open = !this.mentions_open;
                                this.mentions_open = open;
                                let label = if open {
                                    "Collapse mentions"
                                } else {
                                    "Expand mentions"
                                };
                                this.mentions_tip.update(cx, |tip, cx| tip.set(label, cx));
                                cx.notify();
                            }))
                            .when(!open, |p| {
                                p.child(
                                    div()
                                        .type_style(text::SMALL)
                                        .font_weight(text::MEDIUM)
                                        .child(format!(
                                            "{count} {}",
                                            if count == 1 { "mention" } else { "mentions" }
                                        )),
                                )
                            })
                            .child(icon(
                                if open {
                                    IconName::CaretUp
                                } else {
                                    IconName::CaretDown
                                },
                                icons::SM,
                                t.ink_soft,
                            )),
                    )
                    .when(open, |s| {
                        s.child(
                            div()
                                .id("mentions")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(space::X1)
                                .children(mention_rows.into_iter().enumerate().map(
                                    |(ix, (channel, brand, name, text))| {
                                        let tip = format!("{name}: {text}");
                                        pill(("mention", ix), cx)
                                            .h(size::ROW)
                                            .gap(space::X2)
                                            .pl(space::X2)
                                            .pr(space::X3)
                                            .type_style(text::SMALL)
                                            .tooltip(Tooltip::text(tip))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.store
                                                    .update(cx, |s, cx| s.select(channel, cx));
                                            }))
                                            .when_some(brand, |p, brand| {
                                                p.child(
                                                    div()
                                                        .size(icons::LG)
                                                        .flex_none()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .child(icon(
                                                            brand_icon(brand),
                                                            icons::MD,
                                                            t.ink,
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .ellipsis()
                                                    .child(truncated(SharedString::from(text))),
                                            )
                                    },
                                )),
                        )
                    }),
            )
            // Permission requests at a glance (STRM-757): who asked, for what,
            // and where it applies. The pane still owns the actual decision.
            .when(!pending.is_empty(), |root| {
                let count = pending.len();
                root.child(
                    section(&t)
                        .gap(space::X1)
                        .px(space::X1_5)
                        .py(space::X2)
                        .child(
                            div()
                                .px(space::X2)
                                .type_style(text::SMALL)
                                .font_weight(text::MEDIUM)
                                .text_color(t.ink_soft)
                                .child(truncated(SharedString::from(format!(
                                    "Permission requests · {count}"
                                )))),
                        )
                        .child(
                            div()
                                .id("permission-requests")
                                .flex()
                                .flex_col()
                                .gap(space::X0_5)
                                .max_h(px(MENTION_ROW * 3.))
                                .overflow_y_scroll()
                                .children(pending.into_iter().enumerate().map(|(i, row)| {
                                    let channel = if row.channel.starts_with('#')
                                        || row.channel.starts_with("channel ")
                                    {
                                        row.channel.to_string()
                                    } else {
                                        format!("#{}", row.channel)
                                    };
                                    let tip = format!(
                                        "{} asked to {} in {} / {}{}",
                                        row.agent,
                                        row.action,
                                        row.project,
                                        channel,
                                        if row.detail.is_empty() {
                                            String::new()
                                        } else {
                                            format!(": {}", row.detail)
                                        }
                                    );
                                    pill(("permission-request", i), cx)
                                        .h(size::ROW)
                                        .gap(space::X2)
                                        .px(space::X2)
                                        .tooltip(Tooltip::text(tip))
                                        .child(
                                            div()
                                                .flex_none()
                                                .type_style(text::CAPTION)
                                                .font_weight(text::MEDIUM)
                                                .text_color(t.ink)
                                                .child(truncated(SharedString::from(
                                                    row.agent.clone(),
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .ellipsis()
                                                .type_style(text::CAPTION)
                                                .text_color(t.ink)
                                                .child(truncated(SharedString::from(row.action))),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .ellipsis()
                                                .type_style(text::CAPTION)
                                                .text_color(t.ink_soft)
                                                .child(truncated(SharedString::from(row.detail))),
                                        )
                                })),
                        ),
                )
            })
            // Blocked approvals: fail loudly in the sidebar (STRM-612). The
            // core outcome used to be dropped after clearing the pending pane.
            .when(!notices.is_empty(), |root| {
                root.child(
                    section(&t)
                        .gap(space::X1)
                        .px(space::X1_5)
                        .py(space::X2)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::X2)
                                .px(space::X2)
                                .child(
                                    div()
                                        .flex_1()
                                        .type_style(text::SMALL)
                                        .font_weight(text::MEDIUM)
                                        .text_color(t.ink_soft)
                                        .child(truncated("Blocked approvals")),
                                )
                                .child(
                                    div()
                                        .id("approval-notices-clear")
                                        .debug_selector(|| "approval-notices-clear".to_string())
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .h(size::CHIP)
                                        .px(space::X1_5)
                                        .rounded(radius::SM)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.selected))
                                        .type_style(text::CAPTION)
                                        .text_color(t.ink_soft)
                                        .tooltip(Tooltip::text("Dismiss blocked approvals"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.store.update(cx, |store, cx| {
                                                if store.clear_approval_notices() {
                                                    cx.notify();
                                                }
                                            });
                                        }))
                                        .child("Clear"),
                                ),
                        )
                        .child(
                            div()
                                .id("approval-notices")
                                .flex()
                                .flex_col()
                                .gap(space::X0_5)
                                .max_h(px(MENTION_ROW * 3.))
                                .overflow_y_scroll()
                                .children(notices.into_iter().enumerate().map(
                                    |(i, (request_id, label, error))| {
                                        let tip = if error.is_empty() {
                                            label.to_string()
                                        } else {
                                            format!("{label}: {error}")
                                        };
                                        pill(("approval-notice", i), cx)
                                            .h(size::ROW)
                                            .gap(space::X2)
                                            .px(space::X2)
                                            .tooltip(Tooltip::text(tip))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .ellipsis()
                                                    .type_style(text::CAPTION)
                                                    .text_color(t.ink)
                                                    .child(truncated(SharedString::from(label))),
                                            )
                                            .when(!error.is_empty(), |row| {
                                                row.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .ellipsis()
                                                        .type_style(text::CAPTION)
                                                        .text_color(t.ink_soft)
                                                        .child(truncated(SharedString::from(
                                                            error,
                                                        ))),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .size(px(DOT))
                                                    .rounded_full()
                                                    .bg(t.status_unresponsive)
                                                    .shadow(t.glow_shadow(t.status_unresponsive)),
                                            )
                                            .child(
                                                div()
                                                    .id(("approval-notice-dismiss", i))
                                                    .debug_selector(move || {
                                                        format!("approval-notice-dismiss-{i}")
                                                    })
                                                    .flex_none()
                                                    .size(size::CHIP)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(radius::SM)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(t.selected))
                                                    .tooltip(Tooltip::text("Dismiss"))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let request_id = request_id.clone();
                                                        this.store.update(cx, |store, cx| {
                                                            if store.dismiss_approval_notice(
                                                                request_id.as_ref(),
                                                            ) {
                                                                cx.notify();
                                                            }
                                                        });
                                                    }))
                                                    .child(icon(
                                                        IconName::X,
                                                        icons::SM,
                                                        t.ink_soft,
                                                    )),
                                            )
                                    },
                                )),
                        ),
                )
            })
            // Changes (STRM-762): the open project's working tree, with a
            // click-through to the full diff in the pane. This is deliberately
            // project-wide — there is no per-session file list to scope to yet.
            .child(
                section(&t)
                    .gap(space::X1)
                    .px(space::X1_5)
                    .py(space::X2)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::X2)
                            .px(space::X2)
                            .type_style(text::SMALL)
                            .font_weight(text::MEDIUM)
                            .text_color(t.ink_soft)
                            .child(truncated("Changes in this chat"))
                            .child(
                                div()
                                    .flex_1()
                                    .type_style(text::CAPTION)
                                    .text_color(t.muted)
                                    .child(truncated(format!("{}", changes.len()))),
                            )
                            .child(
                                div()
                                    .id("changes-refresh")
                                    .flex_none()
                                    .size(size::CHIP)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::SM)
                                    .hover(|s| s.bg(t.selected))
                                    .tooltip(Tooltip::text("Refresh changes"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let channel = this.store.read(cx).selected();
                                        this.store.update(cx, |s, _| s.ensure_baseline(channel));
                                        let changes =
                                            this.store.read(cx).changed_files_for(channel);
                                        this.changes = changes;
                                        this.older_changes =
                                            this.store.read(cx).baseline_len(channel);
                                        cx.notify();
                                    }))
                                    .child(icon(IconName::ArrowClockwise, icons::SM, t.ink_soft)),
                            ),
                    )
                    .when(changes.is_empty(), |s| {
                        s.child(
                            div()
                                .px(space::X2)
                                .type_style(text::CAPTION)
                                .text_color(t.muted)
                                .child(if older == 0 {
                                    truncated("No new changes in this chat").into_any_element()
                                } else {
                                    truncated(format!(
                                        "No new changes · {older} older in this project"
                                    ))
                                    .into_any_element()
                                }),
                        )
                    })
                    .when(!changes.is_empty(), |s| {
                        s.child(
                            div()
                                .id("change-rows")
                                .flex()
                                .flex_col()
                                .gap(space::X0_5)
                                .max_h(px(MENTION_ROW * 4.))
                                .overflow_y_scroll()
                                .children(changes.into_iter().enumerate().map(|(ix, change)| {
                                    pill(("change", ix), cx)
                                        .h(size::ROW)
                                        .gap(space::X2)
                                        .px(space::X2)
                                        .tooltip(Tooltip::text("Open the working-tree diff"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let content = this.store.read(cx).diff_pane();
                                            this.pane
                                                .update(cx, |p, cx| p.open(content, window, cx));
                                        }))
                                        .child(icon(IconName::Square, icons::SM, t.ink_soft))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .ellipsis()
                                                .type_style(text::CAPTION)
                                                .child(truncated(SharedString::from(change.path))),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .type_style(text::CAPTION)
                                                .text_color(t.ink_soft)
                                                .child(truncated(SharedString::from(change.stat))),
                                        )
                                })),
                        )
                    }),
            )
            // Spare height sits here, so agent status stays at the bottom
            // like the left sidebar's settings row.
            .child(div().flex_1())
            // Agents: who is in the room and what each one is up to
            // (STRM-1088). Marks stay monochrome: colour here only means state
            // (the dot).
            .child(
                section(&t)
                    .gap(space::X0_5)
                    .px(space::X1_5)
                    .pt(space::X2)
                    .pb(space::X1_5)
                    // The header carries the roster's one action: add a model.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(space::X2)
                            .pb(space::X1)
                            .child(
                                div()
                                    .type_style(text::SMALL)
                                    .font_weight(text::MEDIUM)
                                    .text_color(t.ink_soft)
                                    .child(truncated("Agents")),
                            )
                            .when(can_add, |header| {
                                header.child(
                                    div()
                                        .id("agent-add")
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .justify_center()
                                        .size(size::CHIP)
                                        .rounded(radius::SM)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.hover))
                                        .tooltip(Tooltip::text("Add a model"))
                                        // A second click closes the picker
                                        // rather than wiping what was typed in
                                        // it.
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.picker.update(cx, |p, cx| {
                                                if p.is_open() {
                                                    p.close(cx)
                                                } else {
                                                    p.open(window, cx)
                                                }
                                            });
                                        }))
                                        .child(icon(IconName::Plus, icons::MD, t.ink_soft)),
                                )
                            }),
                    )
                    // The roster scrolls inside the panel: rows pass under the
                    // header and off the bottom edge, fading rather than
                    // clipping.
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .child(
                                div()
                                    .id("agent-rows")
                                    .debug_selector(|| "agent-rows-viewport".to_string())
                                    .flex()
                                    .flex_col()
                                    .gap(space::X0_5)
                                    .max_h(px(AGENT_LIST_MAX_H))
                                    .overflow_y_scroll()
                                    .children(agent_rows.into_iter().map(|row| {
                                        let dot = t.agent_state(row.state);
                                        let id = row.id;
                                        let name = row.name.clone();
                                        let removable = row.removable;
                                        let menu_tip = format!("Actions for {name}");
                                        // One compact two-line roster row
                                        // (STRM-1115): the mark and a single
                                        // name over one muted working line. The
                                        // state dot rides the name line and the
                                        // "..." menu the working line, the right
                                        // rail from the STRM-1088 Figma spec.
                                        div()
                                            .id(("agent", id.0 as usize))
                                            .flex()
                                            .flex_col()
                                            .flex_none()
                                            .gap(space::X0_5)
                                            .w_full()
                                            .pl(space::X2)
                                            .pr(space::X1)
                                            .py(space::X1)
                                            .rounded(radius::MD)
                                            .hover(|s| s.bg(t.hover))
                                            .tooltip(Tooltip::text(row.label.clone()))
                                            // Line 1: mark, the one name and the
                                            // state dot at the right.
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(space::X2)
                                                    .child(icon(
                                                        brand_icon(row.brand),
                                                        icons::MD,
                                                        t.ink_soft,
                                                    ))
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .ellipsis()
                                                            .type_style(text::SMALL)
                                                            .font_weight(text::MEDIUM)
                                                            .child(truncated(
                                                                SharedString::from(
                                                                    row.name.to_string(),
                                                                ),
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_none()
                                                            .w(size::CHIP)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(
                                                                div()
                                                                    .size(px(DOT))
                                                                    .rounded_full()
                                                                    .bg(dot)
                                                                    .shadow(t.glow_shadow(dot)),
                                                            ),
                                                    ),
                                            )
                                            // Line 2 indents under the name: one
                                            // muted status line and the menu.
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(space::X2)
                                                    .pl(icons::MD + space::X2)
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .ellipsis()
                                                            .type_style(text::CAPTION)
                                                            .text_color(t.muted)
                                                            // While a turn is
                                                            // actually in flight
                                                            // the line uses the
                                                            // composer's cycling
                                                            // working words
                                                            // (STRM-1115); otherwise
                                                            // the latest activity
                                                            // or state line.
                                                            .when(
                                                                row.working_now,
                                                                |line| {
                                                                    line.child(working_word_line(
                                                                        (
                                                                            "agent-working-word",
                                                                            id.0 as usize,
                                                                        ),
                                                                        working_epoch,
                                                                        word_style.clone(),
                                                                        t.muted,
                                                                        t.ink,
                                                                        row.last_activity,
                                                                        row.in_flight_note.clone(),
                                                                    ))
                                                                },
                                                            )
                                                            .when(!row.working_now, |line| {
                                                                line.child(truncated(
                                                                    row.working.clone(),
                                                                ))
                                                            }),
                                                    )
                                                    // The "..." menu keeps the
                                                    // scoped lifecycle actions
                                                    // and removal; the inline
                                                    // sleep/stop buttons moved
                                                    // in here (STRM-1115).
                                                    .child(
                                                        div()
                                                            .id(("agent-menu", id.0 as usize))
                                                            .flex()
                                                            .flex_none()
                                                            .items_center()
                                                            .justify_center()
                                                            .size(size::CHIP)
                                                            .rounded(radius::SM)
                                                            .cursor_pointer()
                                                            .hover(|s| s.bg(t.selected))
                                                            .tooltip(Tooltip::text(menu_tip))
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                cx.listener(
                                                                    move |this,
                                                                          event: &MouseDownEvent,
                                                                          window,
                                                                          cx| {
                                                                        cx.stop_propagation();
                                                                        let position =
                                                                            event.position;
                                                                        this.open_lifecycle_menu(
                                                                            id,
                                                                            name.clone(),
                                                                            removable,
                                                                            position,
                                                                            window,
                                                                            cx,
                                                                        )
                                                                    },
                                                                ),
                                                            )
                                                            .child(icon(
                                                                IconName::DotsThree,
                                                                icons::SM,
                                                                t.ink_soft,
                                                            )),
                                                    ),
                                            )
                                    })),
                            )
                            .child(edge_fade(t.sunken, true))
                            .child(edge_fade(t.sunken, false)),
                    ),
            )
            .children(lifecycle_menu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_row_shows_state_now_never_an_earlier_note() {
        // STRM-1119: an old note must not turn a sleeping or idle row into
        // "working: running a command".
        for stale in [
            Some("working: running a command"),
            Some("turn ended without a reply"),
            Some("read, chose not to reply"),
        ] {
            assert_eq!(
                idle_line(model::AgentState::Active, stale).as_str(),
                "active"
            );
            assert_eq!(
                idle_line(model::AgentState::Sleeping, stale).as_str(),
                "sleeping"
            );
        }
        assert_eq!(
            idle_line(model::AgentState::Unresponsive, None).as_str(),
            "not responding"
        );
    }

    #[test]
    fn unresponsive_row_shows_its_reason() {
        for reason in [
            "out of usage",
            "needs sign-in: expired",
            "`codex` not found on PATH",
            "not responding: 3 failed attempts",
            "stopped answering after 20 minutes",
        ] {
            assert_eq!(
                idle_line(model::AgentState::Unresponsive, Some(reason)).as_str(),
                reason
            );
        }
    }

    #[test]
    fn in_flight_row_names_the_activity_and_falls_back_to_verbs() {
        assert_eq!(
            in_flight_note(Some("working: Reading the CI logs")).map(|s| s.to_string()),
            Some("Reading the CI logs".to_string())
        );
        assert_eq!(
            in_flight_note(Some("waiting for approval")).map(|s| s.to_string()),
            Some("waiting for approval".to_string())
        );
        assert_eq!(in_flight_note(Some("working")), None);
        assert_eq!(in_flight_note(Some("working (no activity reported)")), None);
        assert_eq!(in_flight_note(None), None);
    }

    #[test]
    fn roster_cap_fits_at_least_five_full_rows() {
        // Five compact rows plus the four gaps between them must fit inside
        // the scroll cap without cutting the fifth row mid-line (STRM-1115).
        let five_pitches = AGENT_ROW * 5. + AGENT_ROW_GAP * 4.;
        assert!(
            AGENT_LIST_MAX_H >= five_pitches,
            "cap {}px is below five full rows at {}px",
            AGENT_LIST_MAX_H,
            five_pitches
        );
        // The cap counts inter-row gaps, unlike the old nominal AGENT_ROW * 6.
        assert_eq!(
            AGENT_LIST_MAX_H,
            AGENT_ROW * AGENT_VISIBLE_PITCHES + AGENT_ROW_GAP * (AGENT_VISIBLE_PITCHES - 1.)
        );
    }

    /// Minimal host for the row's animated working line.
    struct WorkingLineHarness;

    impl Render for WorkingLineHarness {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let style = window.text_style();
            let theme = ui::Theme::light();
            div()
                .w(px(220.))
                .debug_selector(|| "agent-working-line".to_string())
                .type_style(text::CAPTION)
                .child(working_word_line(
                    "agent-working-word-test",
                    Instant::now(),
                    style,
                    theme.muted,
                    theme.ink,
                    None,
                    None,
                ))
        }
    }

    #[gpui::test]
    async fn animated_working_line_lays_out_as_one_caption_line(cx: &mut gpui::TestAppContext) {
        cx.update(ui::init);
        let (_view, cx) = cx.add_window_view(|_, _| WorkingLineHarness);
        let bounds = cx
            .debug_bounds("agent-working-line")
            .expect("working line debug bounds missing");
        assert_eq!(bounds.size.width, px(220.));
        assert_eq!(bounds.size.height, text::CAPTION.line);
    }

    #[gpui::test]
    async fn roster_viewport_is_capped_with_eight_sample_agents(cx: &mut gpui::TestAppContext) {
        // The sample workspace carries eight agents: the real sidebar must
        // render every row without panicking, and the scroll viewport must be
        // clamped to the STRM-1115 pitch cap rather than growing to all eight.
        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| crate::store::ChatStore::new(model::sample())));
        let (_view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| crate::pane_host::PaneHost::new(store.clone(), cx));
            let picker =
                cx.new(|cx| crate::model_picker::ModelPicker::new(store.clone(), window, cx));
            RightSidebar::new(store.clone(), picker, pane, cx)
        });
        let bounds = cx
            .debug_bounds("agent-rows-viewport")
            .expect("agent roster viewport bounds missing");
        assert_eq!(bounds.size.height, px(AGENT_LIST_MAX_H));
    }

    #[gpui::test]
    async fn blocked_approval_rows_can_be_dismissed_and_cleared(cx: &mut gpui::TestAppContext) {
        use chaos_core::approval::ApprovalOutcomeState;

        cx.update(|cx| {
            ui::init(cx);
            crate::settings::init(cx);
        });
        let store = cx.update(|cx| cx.new(|_| crate::store::ChatStore::new(model::sample())));
        store.update(cx, |store, _| {
            store.push_approval_notice_for_test("deny", ApprovalOutcomeState::Denied, None);
            store.push_approval_notice_for_test(
                "lost",
                ApprovalOutcomeState::NotSent,
                Some("approval unresolved"),
            );
        });
        let (_view, cx) = cx.add_window_view(|window, cx| {
            let pane = cx.new(|cx| crate::pane_host::PaneHost::new(store.clone(), cx));
            let picker =
                cx.new(|cx| crate::model_picker::ModelPicker::new(store.clone(), window, cx));
            RightSidebar::new(store.clone(), picker, pane, cx)
        });
        let notice_count = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| store.read_with(cx, |store, _| store.approval_notices().len()))
        };
        assert_eq!(notice_count(cx), 2);

        // Dismiss the newest row with its own button (STRM-1118).
        let button = cx
            .debug_bounds("approval-notice-dismiss-0")
            .expect("dismiss button missing");
        let pos = button.origin + gpui::point(button.size.width / 2., button.size.height / 2.);
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::none());
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(notice_count(cx), 1);

        // Clear removes the rest of the section.
        let button = cx
            .debug_bounds("approval-notices-clear")
            .expect("clear button missing");
        let pos = button.origin + gpui::point(button.size.width / 2., button.size.height / 2.);
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::none());
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(notice_count(cx), 0);
    }
}
