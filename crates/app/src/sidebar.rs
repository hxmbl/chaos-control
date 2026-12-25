//! Floating, detached left sidebar: the cross-project chat list, quick links,
//! settings.
//!
//! STRM-737 replaced "the open project's channels" with a chat list that spans
//! every project core knows. Each row is one chat (a channel) annotated with
//! its project badge and name; the open project's chats sit under **Active**,
//! the rest under **Settled**. Opening a chat from another project switches the
//! window to it without changing either project's folder identity.

use std::sync::Arc;

use gpui::{Context, Entity, SharedString, Window, div, prelude::*, px};
use model::{ChatEntry, ChatProject, PaneContent};
use ui::{
    ActiveTheme, Elevation, Ellipsis, IconName, Tooltip, TypeStyleExt, brand_icon, icon, pill,
    tokens::{icon as icons, radius, size, space, text},
    truncated,
};

use crate::{directory_picker::DirectoryPicker, pane_host::PaneHost, store::ChatStore};

/// One chat row: room for the name and the project caption, plus the gap
/// below it.
const CHAT_ROW: f32 = 48.;
/// A section label ("Active", "Settled") or a quiet empty row.
const SECTION_ROW: f32 = 32.;

/// Stable row id for a chat: channel numbers repeat in every project, so the
/// project id has to be part of the key or two `#main`s would share one
/// element id.
fn row_key(project: &str, channel: Option<model::Id>) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let bytes = project
        .bytes()
        .chain(channel.into_iter().flat_map(|c| c.0.to_le_bytes()));
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash as usize
}

pub struct Sidebar {
    store: Entity<ChatStore>,
    pane: Entity<PaneHost>,
    directory_picker: Entity<DirectoryPicker>,
    /// The chat/project row under the pointer (shows its delete button).
    hovered_row: Option<usize>,
}

impl Sidebar {
    pub fn new(
        store: Entity<ChatStore>,
        pane: Entity<PaneHost>,
        directory_picker: Entity<DirectoryPicker>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            pane,
            directory_picker,
            hovered_row: None,
        }
    }

    fn section_label(label: &'static str, cx: &Context<Self>) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .h(px(SECTION_ROW))
            .flex()
            .items_end()
            .pb(space::X1_5)
            .px(space::X3)
            .child(
                div()
                    .type_style(text::CAPTION)
                    .font_weight(text::MEDIUM)
                    .text_color(t.muted)
                    .child(label),
            )
    }

    fn project_badge(mark: Arc<str>, cx: &Context<Self>) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .size(px(18.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(radius::SM)
            .bg(t.sunken)
            .child(
                div()
                    .type_style(text::CAPTION)
                    .font_weight(text::SEMIBOLD)
                    .text_color(t.ink_soft)
                    .child(SharedString::from(mark)),
            )
    }

    /// Hover-revealed delete button on a project row (STRM-952): opens the
    /// delete confirm pane for the row's project. The click stops
    /// propagation so the row's open-chat action doesn't fire.
    fn delete_project_button(
        project_id: Arc<str>,
        row: usize,
        tooltip: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .id(("delete-project", row))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(size::CHIP)
            .rounded(radius::SM)
            .hover(|s| s.bg(t.selected))
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.store.update(cx, |store, cx| {
                    store.request_delete_project(&project_id, cx);
                });
            }))
            .child(icon(IconName::Trash, icons::SM, t.ink_soft))
    }

    /// Hover-revealed archive button on a project row (STRM-951): opens the
    /// archive confirm pane for the row's project. The click stops
    /// propagation so the row's open-chat action doesn't fire.
    fn archive_project_button(
        project_id: Arc<str>,
        row: usize,
        tooltip: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .id(("archive-project", row))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(size::CHIP)
            .rounded(radius::SM)
            .hover(|s| s.bg(t.selected))
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.store.update(cx, |store, cx| {
                    store.request_archive_project(&project_id, cx);
                });
            }))
            .child(icon(IconName::Archive, icons::SM, t.ink_soft))
    }

    /// One chat: its project badge, the channel name and the project it lives
    /// in. Unread is a dot on the right, never colour text (colour means
    /// status). A dashed circle marks a chat with an agent working right now
    /// (STRM-760).
    fn render_chat(
        &self,
        project: &ChatProject,
        chat: &ChatEntry,
        selected: bool,
        working: bool,
        can_open: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        let channel = chat.channel;
        let project_id = project.id.clone();
        let key = row_key(&project.id, Some(channel));
        let hovered = self.hovered_row == Some(key);
        let archive_button = hovered.then(|| {
            Self::archive_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Archive project {}", project.name)),
                cx,
            )
        });
        let delete_button = hovered.then(|| {
            Self::delete_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Delete project {}", project.name)),
                cx,
            )
        });
        let mark = project.mark.clone();
        let name = SharedString::from(chat.name.clone());
        let project_name = SharedString::from(project.name.clone());
        let tooltip = match (&project.path, chat.ordinal) {
            (Some(path), Some(ordinal)) => {
                format!("{} in {} ::{ordinal}", project.name, path)
            }
            (Some(path), None) => format!("{} in {}", project.name, path),
            (None, _) => format!("{} (no folder)", project.name),
        };
        let tooltip = if can_open {
            tooltip
        } else {
            match &project.path {
                Some(path) => format!("Launch Chaos Control in {path} to open it"),
                None => "Not linked to a folder on this computer".to_string(),
            }
        };
        let tooltip = if working {
            format!("{tooltip} · working")
        } else {
            tooltip
        };

        div().h(px(CHAT_ROW)).pb(space::X1).child(
            pill(("chat", key), cx)
                .h(size::ROW_LG)
                .gap(space::X2)
                .pl(space::X3)
                .pr(space::X2)
                .when(selected, |p| p.bg(t.selected).font_weight(text::MEDIUM))
                .tooltip(Tooltip::text(tooltip))
                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    let now = if *over { Some(key) } else { None };
                    if *over || this.hovered_row == Some(key) {
                        this.hovered_row = now;
                        cx.notify();
                    }
                }))
                .when(can_open, |p| {
                    p.on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |store, cx| {
                            store.open_chat(project_id.clone(), Some(channel), cx)
                        });
                    }))
                })
                .child(Self::project_badge(mark, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .ellipsis()
                                .type_style(text::SMALL)
                                .when(chat.unread, |d| d.font_weight(text::SEMIBOLD))
                                .child(truncated(name)),
                        )
                        .child(
                            div()
                                .ellipsis()
                                .type_style(text::CAPTION)
                                .text_color(t.muted)
                                .child(truncated(project_name)),
                        ),
                )
                .when(working, |p| {
                    p.child(div().flex_none().child(icon(
                        IconName::CircleDashed,
                        icons::SM,
                        t.accent,
                    )))
                })
                .when(chat.unread, |p| {
                    p.child(
                        div()
                            .size(if chat.unread_mentions {
                                space::X2
                            } else {
                                space::X1_5
                            })
                            .flex_none()
                            .rounded_full()
                            .bg(if chat.unread_mentions {
                                t.ink
                            } else {
                                t.accent
                            }),
                    )
                })
                .children(archive_button)
                .children(delete_button),
        )
    }

    /// One archived project row (STRM-951): the project badge and name plus
    /// an unarchive button that restores it to the project lists. Archived
    /// rows are not openable — only restorable.
    fn render_archived_project(
        &self,
        project: &ChatProject,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        let project_id = project.id.clone();
        let key = row_key(&project.id, None);
        let mark = project.mark.clone();
        let project_name = SharedString::from(project.name.clone());
        div().h(px(CHAT_ROW)).pb(space::X1).child(
            pill(("archived-project", key), cx)
                .h(size::ROW_LG)
                .gap(space::X2)
                .px(space::X3)
                .tooltip(Tooltip::text(SharedString::from(format!(
                    "{} (archived)",
                    project.name
                ))))
                .child(Self::project_badge(mark, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ellipsis()
                        .type_style(text::SMALL)
                        .text_color(t.muted)
                        .child(truncated(project_name)),
                )
                .child(
                    div()
                        .id(("unarchive-project", key))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(size::CHIP)
                        .rounded(radius::SM)
                        .hover(|s| s.bg(t.selected))
                        .tooltip(Tooltip::text(SharedString::from(format!(
                            "Unarchive project {}",
                            project.name
                        ))))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.store.update(cx, |store, cx| {
                                store.unarchive_project(&project_id, cx);
                            });
                        }))
                        .child(icon(IconName::ArrowClockwise, icons::SM, t.ink_soft)),
                ),
        )
    }

    /// A project with no channels: still a way to open it, since
    /// `view_project` gives it a #main if it is somehow missing.
    fn render_empty_project(
        &self,
        project: &ChatProject,
        can_open: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        let project_id = project.id.clone();
        let key = row_key(&project.id, None);
        let hovered = self.hovered_row == Some(key);
        let archive_button = hovered.then(|| {
            Self::archive_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Archive project {}", project.name)),
                cx,
            )
        });
        let delete_button = hovered.then(|| {
            Self::delete_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Delete project {}", project.name)),
                cx,
            )
        });
        let mark = project.mark.clone();
        let project_name = SharedString::from(project.name.clone());
        let tooltip = if can_open {
            "Open this project".to_string()
        } else {
            match &project.path {
                Some(path) => format!("Launch Chaos Control in {path} to open it"),
                None => "Not linked to a folder on this computer".to_string(),
            }
        };
        div().h(px(CHAT_ROW)).pb(space::X1).child(
            pill(("empty-project", key), cx)
                .h(size::ROW_LG)
                .gap(space::X2)
                .px(space::X3)
                .tooltip(Tooltip::text(tooltip))
                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    let now = if *over { Some(key) } else { None };
                    if *over || this.hovered_row == Some(key) {
                        this.hovered_row = now;
                        cx.notify();
                    }
                }))
                .when(can_open, |p| {
                    p.on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |store, cx| {
                            store.open_chat(project_id.clone(), None, cx)
                        });
                    }))
                })
                .child(Self::project_badge(mark, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ellipsis()
                        .type_style(text::SMALL)
                        .text_color(t.muted)
                        .child(truncated(project_name)),
                )
                .children(archive_button)
                .children(delete_button)
                .child(icon(IconName::CaretRight, icons::SM, t.muted)),
        )
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.theme();
        // Clone the small catalogue so the store borrow ends before the rows
        // borrow `cx` mutably (listeners and tooltips).
        let (catalog, archived, selected, can_open, has_source, working) = {
            let store = self.store.read(cx);
            (
                store.chats().to_vec(),
                store.archived_chats().to_vec(),
                store.selected(),
                store.has_core(),
                store.has_chat_source(),
                store.working_channels(),
            )
        };
        let quick_links: Vec<_> = self
            .store
            .read(cx)
            .workspace()
            .quick_links
            .iter()
            .map(|l| (l.label.clone(), l.brand, l.url.clone()))
            .collect();

        let current: Vec<&ChatProject> = catalog.iter().filter(|p| p.current).collect();
        let others: Vec<&ChatProject> = catalog.iter().filter(|p| !p.current).collect();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();

        if catalog.is_empty() {
            rows.push(
                div()
                    .px(space::X3)
                    .py(space::X2)
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(if has_source {
                        "Loading chats…"
                    } else {
                        "No projects yet"
                    })
                    .into_any_element(),
            );
        }
        if !current.is_empty() {
            rows.push(Self::section_label("Active", cx).into_any_element());
            for project in &current {
                if project.chats.is_empty() {
                    rows.push(
                        self.render_empty_project(project, can_open, cx)
                            .into_any_element(),
                    );
                }
                for chat in &project.chats {
                    let is_selected = project.current && chat.channel == selected;
                    rows.push(
                        self.render_chat(
                            project,
                            chat,
                            is_selected,
                            working.contains(&chat.channel),
                            can_open,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        if !others.is_empty() {
            rows.push(
                Self::section_label(
                    if current.is_empty() {
                        "Projects"
                    } else {
                        "Settled"
                    },
                    cx,
                )
                .into_any_element(),
            );
            for project in &others {
                if project.chats.is_empty() {
                    rows.push(
                        self.render_empty_project(project, can_open, cx)
                            .into_any_element(),
                    );
                }
                for chat in &project.chats {
                    rows.push(
                        self.render_chat(project, chat, false, false, can_open, cx)
                            .into_any_element(),
                    );
                }
            }
        }
        if !archived.is_empty() {
            rows.push(Self::section_label("Archived", cx).into_any_element());
            for project in &archived {
                rows.push(self.render_archived_project(project, cx).into_any_element());
            }
        }
        if !can_open && !catalog.is_empty() {
            rows.push(
                div()
                    .px(space::X3)
                    .py(space::X2)
                    .type_style(text::CAPTION)
                    .text_color(t.muted)
                    .child("Launch Chaos Control in a project's folder to open it.")
                    .into_any_element(),
            );
        }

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
            // STRM-750: one clear way to start a chat. The list below is
            // self-evident, so the "Chats" label, its count and the reload
            // button are gone (STRM-748).
            .child(
                pill("new-chat", cx)
                    .flex_none()
                    .h(size::ROW)
                    .gap(space::X2)
                    .px(space::X3)
                    .tooltip(Tooltip::text("Start a new chat — choose a folder first"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let prefill = this.store.read(cx).new_chat_prefill();
                        this.directory_picker.update(cx, |picker, cx| {
                            picker.open(&prefill, window, cx);
                        });
                    }))
                    .child(icon(IconName::Plus, icons::MD, t.ink_soft))
                    .child(
                        div()
                            .type_style(text::SMALL)
                            .font_weight(text::MEDIUM)
                            .child("New chat"),
                    ),
            )
            .child(
                div()
                    .id("chats-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .child(
                pill("archived", cx)
                    .flex_none()
                    .h(size::ROW)
                    .gap(space::X2)
                    .pl(space::X3)
                    .pr(space::X3)
                    .child(icon(IconName::Archive, icons::MD, t.ink_soft))
                    .child(div().flex_1().ellipsis().child(truncated("Archived")))
                    .child(icon(IconName::CaretRight, icons::SM, t.muted)),
            )
            // Bottom row (STRM-749): Settings is a small control in the
            // bottom-left corner, quick links sit beside it, and Archived is
            // the row above them.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(space::X1)
                    .px(space::X1_5)
                    .child(
                        pill("settings", cx)
                            .w(size::BUTTON_SM)
                            .h(size::BUTTON_SM)
                            .flex_none()
                            .justify_center()
                            .tooltip(Tooltip::text("Settings"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pane
                                    .update(cx, |p, cx| p.open(PaneContent::Settings, window, cx));
                            }))
                            .child(icon(IconName::GearSix, icons::MD, t.ink_soft)),
                    )
                    .children(quick_links.into_iter().enumerate().map(
                        |(ix, (label, brand, url))| {
                            pill(("quick-link", ix), cx)
                                .flex_1()
                                .h(size::ROW)
                                .justify_center()
                                .tooltip(Tooltip::text(SharedString::from(label)))
                                .on_click(move |_, _, cx| cx.open_url(&url))
                                .child(icon(brand_icon(brand), icons::MD, t.ink_soft))
                        },
                    )),
            )
    }
}
