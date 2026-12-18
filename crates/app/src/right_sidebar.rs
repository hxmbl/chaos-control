//! Floating, detached activity panel mirroring the left sidebar: mentions and
//! agent status. It docks, collapses, or peeks based on window width and
//! sidebar mode (see `panels.rs`).
//!
//! The Agents section lists the project's members: each row is a model's
//! name with its harness's mark and its status dot (green active, blue
//! sleeping, red missing or unresponsive), and a remove button on hover for
//! roster members. A "working" badge on the row shows, at a glance, which
//! agents are actively running a turn across any of the open project's chats
//! (STRM-802). The last row, "Add a model", opens the model picker.
//!
//! The wireframe's catch-up card ("Summarizing what happened while you were
//! gone…") is not drawn until summaries exist: a card that shimmers forever
//! for a feature that isn't there reads as fake, and it repainted every frame.

use std::{sync::Arc, time::Duration};

use gpui::{
    Animation, AnimationExt, AnyElement, Context, Corner, Entity, FocusHandle, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Point, SharedString, Window, anchored, deferred, div,
    linear, prelude::*, px,
};
use ui::{
    ActiveTheme, Elevation, Ellipsis, IconName, Theme, Tooltip, TooltipText, TypeStyleExt,
    brand_icon, icon, pill,
    tokens::{icon as icons, radius, size, space, text},
    truncated,
};

use crate::{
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
    position: Point<Pixels>,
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
    /// The Agents row under the pointer (shows its remove button).
    hovered_agent: Option<model::Id>,
    /// Open lifecycle-control menu for one agent row.
    lifecycle_menu: Option<LifecycleMenu>,
    /// Focus target for the menu, so Escape can dismiss it.
    lifecycle_focus: FocusHandle,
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
            hovered_agent: None,
            lifecycle_menu: None,
            lifecycle_focus: cx.focus_handle(),
        }
    }

    fn open_lifecycle_menu(
        &mut self,
        agent: model::Id,
        name: Arc<str>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.lifecycle_focus.focus(window);
        self.lifecycle_menu = Some(LifecycleMenu {
            agent,
            name,
            position,
        });
        self.hovered_agent = Some(agent);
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
        self.store.update(cx, |store, cx| {
            store.run_lifecycle_command(menu.agent, command, scope, cx);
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
                                    .child(item(
                                        "lifecycle-stop-global",
                                        IconName::Square,
                                        "Stop · agent-wide",
                                        LifecycleCommand::Stop,
                                        ControlScope::Global,
                                    ))
                                    .child(item(
                                        "lifecycle-stop-chat",
                                        IconName::Square,
                                        "Stop · in this chat",
                                        LifecycleCommand::Stop,
                                        ControlScope::Chat,
                                    ))
                                    .child(item(
                                        "lifecycle-sleep-global",
                                        IconName::Minus,
                                        "Force sleep · agent-wide",
                                        LifecycleCommand::ForceSleep,
                                        ControlScope::Global,
                                    ))
                                    .child(item(
                                        "lifecycle-sleep-chat",
                                        IconName::Minus,
                                        "Force sleep · in this chat",
                                        LifecycleCommand::ForceSleep,
                                        ControlScope::Chat,
                                    ))
                                    .child(item(
                                        "lifecycle-check-chat",
                                        IconName::ChatCircle,
                                        "Stop and check chat",
                                        LifecycleCommand::StopAndCheckChat,
                                        ControlScope::Chat,
                                    )),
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let this = cx.entity().downgrade();
        let agents: Vec<_> = ws
            .agents
            .iter()
            .map(|a| {
                let seen = self.store.read(cx).agent_seen(channel, a.id);
                let presence = self.store.read(cx).agent_presence(channel, a.id);
                // Ambient "doing something" signal (STRM-802): live across
                // every channel of the open project, not just the one on screen.
                let working = self.store.read(cx).agent_working(a.id);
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
                (
                    a.id,
                    a.name.clone(),
                    a.brand,
                    a.state,
                    label,
                    a.removable,
                    seen,
                    presence,
                    working,
                )
            })
            .collect();
        let can_add = self.store.read(cx).has_core();
        // Pending permission requests (STRM-757) are the thing to notice, so
        // they sit above the historic blocked outcomes rather than behind them.
        let pending = self.store.read(cx).pending_approval_rows();
        // Blocked approvals (STRM-612): show the outcome instead of dropping it.
        let notices: Vec<_> = self
            .store
            .read(cx)
            .approval_notices()
            .iter()
            .map(|n| {
                (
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
                                .px(space::X2)
                                .type_style(text::SMALL)
                                .font_weight(text::MEDIUM)
                                .text_color(t.ink_soft)
                                .child(truncated("Blocked approvals")),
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
                                    |(i, (label, error))| {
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
            // Agents. Marks are monochrome: colour here only means
            // state (the dot).
            .child(
                section(&t)
                    .gap(space::X1)
                    .px(space::X1_5)
                    .pt(space::X3)
                    .pb(space::X1_5)
                    .child(
                        div()
                            .px(space::X2)
                            .pb(space::X1)
                            .ellipsis()
                            .type_style(text::SMALL)
                            .font_weight(text::MEDIUM)
                            .text_color(t.ink_soft)
                            .child(truncated("Agents")),
                    )
                    .child(
                        div()
                            .id("agent-rows")
                            .flex()
                            .flex_col()
                            .gap(space::X0_5)
                            .max_h(px(MENTION_ROW * 6.))
                            .overflow_y_scroll()
                            .children(agents.into_iter().map(
                                |(id, name, brand, state, label, removable, seen, presence, working)| {
                                    let hovered = self.hovered_agent == Some(id);
                                    let dot = t.agent_state(state);
                                    let presence = presence
                                        .as_deref()
                                        .filter(|p| !p.is_empty())
                                        .map(|p| p.to_owned());
                                    pill(("agent", id.0 as usize), cx)
                                        .h(size::ROW)
                                        .gap(space::X2)
                                        .pl(space::X2)
                                        .pr(space::X2)
                                        .tooltip(Tooltip::text(label))
                                        .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                                            let now = if *over { Some(id) } else { None };
                                            if *over || this.hovered_agent == Some(id) {
                                                this.hovered_agent = now;
                                                cx.notify();
                                            }
                                        }))
                                        .child(icon(brand_icon(brand), icons::MD, t.ink_soft))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .items_center()
                                                .gap(space::X1)
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .ellipsis()
                                                        .type_style(text::SMALL)
                                                        .child(truncated(SharedString::from(
                                                            name.to_string(),
                                                        ))),
                                                )
                                                .when_some(presence, |row, p| {
                                                    row.child(
                                                        div()
                                                            .max_w(px(128.))
                                                            .ellipsis()
                                                            .type_style(text::SMALL)
                                                            .text_color(t.ink_soft)
                                                            .child(truncated(SharedString::from(
                                                                format!("· {p}"),
                                                            ))),
                                                    )
                                                }),
                                        )
                                        // Always-visible, per-agent "doing
                                        // something" signal (STRM-802). A soft
                                        // pulse makes a live turn read at a
                                        // glance, without hovering, expanding,
                                        // or reading logs.
                                        .when(working, |row| {
                                            row.child(
                                                div()
                                                    .flex_none()
                                                    .px(space::X1)
                                                    .py(space::X0_5)
                                                    .rounded(radius::SM)
                                                    .type_style(text::CAPTION)
                                                    .font_weight(text::MEDIUM)
                                                    .with_animation(
                                                        ("agent-working", id.0 as usize),
                                                        Animation::new(Duration::from_millis(1400))
                                                            .repeat()
                                                            .with_easing(linear),
                                                        move |el, pulse| {
                                                            // GPUI restarts a repeating
                                                            // animation at 0 rather than
                                                            // reversing it, so fold the
                                                            // ramp into a triangle to fade
                                                            // back down within each cycle.
                                                            let tri =
                                                                1.0 - (2.0 * pulse - 1.0).abs();
                                                            el.bg(t.accent.opacity(
                                                                0.10 + 0.12 * tri,
                                                            ))
                                                            .text_color(t.accent)
                                                            .child("working")
                                                        },
                                                    ),
                                            )
                                        })
                                        // Seen everything in the open
                                        // channel: a quiet check. Behind: how
                                        // many messages it has not read yet.
                                        .when_some(seen, |row, seen| {
                                            row.child(if seen.behind == 0 {
                                                icon(IconName::Check, icons::SM, t.muted)
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .flex_none()
                                                    .type_style(text::CAPTION)
                                                    .font_weight(text::MEDIUM)
                                                    .text_color(t.ink_soft)
                                                    .child(if seen.behind > 99 {
                                                        SharedString::from("99+")
                                                    } else {
                                                        SharedString::from(seen.behind.to_string())
                                                    })
                                                    .into_any_element()
                                            })
                                        })
                                        // Lifecycle controls stay on the agent
                                        // row, so scope and identity are never
                                        // ambiguous (STRM-689).
                                        .when(hovered, |row| {
                                            let this = this.clone();
                                            let agent = id;
                                            let name = name.clone();
                                            row.child(
                                                div()
                                                    .id(("agent-controls", id.0 as usize))
                                                    .flex_none()
                                                    .size(size::CHIP)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(radius::SM)
                                                    .hover(|s| s.bg(t.selected))
                                                    .tooltip(Tooltip::text(format!(
                                                        "Lifecycle controls for {name}"
                                                    )))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |event: &MouseDownEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            let position = event.position;
                                                            let name = name.clone();
                                                            this.update(cx, |this, cx| {
                                                                this.open_lifecycle_menu(
                                                                    agent, name, position, window, cx,
                                                                )
                                                            })
                                                            .ok();
                                                        },
                                                    )
                                                    .child(icon(
                                                        IconName::DotsThree,
                                                        icons::SM,
                                                        t.ink_soft,
                                                    )),
                                            )
                                        })
                                        .when(hovered && removable, |row| {
                                            row.child(
                                                div()
                                                    .id(("agent-remove", id.0 as usize))
                                                    .flex()
                                                    .flex_none()
                                                    .items_center()
                                                    .justify_center()
                                                    .size(size::CHIP)
                                                    .rounded(radius::SM)
                                                    .hover(|s| s.bg(t.selected))
                                                    .tooltip(Tooltip::text(
                                                        "Remove from this project",
                                                    ))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.hovered_agent = None;
                                                        this.store.update(cx, |s, cx| {
                                                            s.remove_agent(id, cx)
                                                        });
                                                    }))
                                                    .child(icon(
                                                        IconName::X,
                                                        icons::SM,
                                                        t.ink_soft,
                                                    )),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_none()
                                                .size(px(DOT))
                                                .rounded_full()
                                                .bg(dot)
                                                .shadow(t.glow_shadow(dot)),
                                        )
                                },
                            )),
                    )
                    .when(can_add, |s| {
                        s.child(
                            pill("agent-add", cx)
                                .h(size::ROW)
                                .gap(space::X2)
                                .px(space::X2)
                                .text_color(t.ink_soft)
                                .type_style(text::SMALL)
                                // A second click closes the picker rather
                                // than wiping what was typed in it.
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.picker.update(cx, |p, cx| {
                                        if p.is_open() {
                                            p.close(cx)
                                        } else {
                                            p.open(window, cx)
                                        }
                                    });
                                }))
                                .child(icon(IconName::Plus, icons::MD, t.ink_soft))
                                .child("Add a model"),
                        )
                    }),
            )
            .children(lifecycle_menu)
    }
}
