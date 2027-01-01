//! Floating, detached left sidebar: the cross-project room list and settings.
//!
//! STRM-1089: The sidebar is a quiet list of rooms under Active and Archived.
//! The header reads "Rooms" with "+" to start a room; each room row shows the
//! project badge and name, the room name, its age, and the marks of the agents in
//! it. The current room stands out and stays visible even when Active is closed.

use std::sync::Arc;

use gpui::{Context, Entity, SharedString, Window, div, prelude::*, px};
use model::{ChatEntry, ChatProject, PaneContent};
use ui::{
    ActiveTheme, Elevation, Ellipsis, IconName, Tooltip, TypeStyleExt, brand_icon, icon, pill,
    tokens::{icon as icons, radius, size, space, text},
    truncated,
};

use crate::{directory_picker::DirectoryPicker, pane_host::PaneHost, store::ChatStore};

/// One room card height.
const ROOM_ROW: f32 = 62.;
/// A section header ("Active", "Archived").
const SECTION_ROW: f32 = 28.;

/// What put a row in the Archived section: the room itself (STRM-1106), or
/// its whole project (STRM-951). The row's unarchive action matches the scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveScope {
    Room,
    Project,
}

/// Formats how long since a room last moved ("20s", "5m", "30m", "9d").
fn format_age(last_secs: Option<u64>) -> String {
    let Some(last) = last_secs else {
        return String::new();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let elapsed = now.saturating_sub(last);
    if elapsed < 60 {
        format!("{elapsed}s")
    } else if elapsed < 3600 {
        format!("{}m", (elapsed / 60).max(1))
    } else if elapsed < 86400 {
        format!("{}h", elapsed / 3600)
    } else {
        format!("{}d", elapsed / 86400)
    }
}

/// Latest timestamp for a room's age: the loaded log's last message when
/// there is one, else the catalog's `last_moved` (STRM-1107). Reading only the
/// tail keeps the row O(1) while staying live as messages arrive, instead of
/// freezing at the catalog build (Hx #2189).
fn last_moved_from_log(log: Option<&model::ChannelLog>, fallback: Option<u64>) -> Option<u64> {
    log.and_then(|log| {
        log.len()
            .checked_sub(1)
            .and_then(|ix| log.get(ix))
            .map(|message| message.sent_at)
    })
    .or(fallback)
}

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

/// The chevron on a section header: down when the group is open, right when
/// it is collapsed.
fn section_chevron(open: bool) -> IconName {
    if open {
        IconName::CaretDown
    } else {
        IconName::CaretRight
    }
}

/// The Active rows to draw: every room while the group is open, and only the
/// selected room while it is collapsed so the current room stays visible
/// (STRM-1089).
fn rooms_to_show<'a, 'p>(
    rooms: &'a [(&'p ChatProject, ChatEntry, bool)],
    active_open: bool,
) -> Vec<&'a (&'p ChatProject, ChatEntry, bool)> {
    rooms
        .iter()
        .filter(|(_, _, selected)| active_open || *selected)
        .collect()
}

/// Archived projects with no rooms still need a row of their own in the
/// Archived section: without one there is nothing to hover and no way to
/// unarchive the project (STRM-1105).
fn archived_projects_without_chats(archived: &[ChatProject]) -> Vec<&ChatProject> {
    archived
        .iter()
        .filter(|project| project.chats.is_empty())
        .collect()
}

pub struct Sidebar {
    store: Entity<ChatStore>,
    pane: Entity<PaneHost>,
    directory_picker: Entity<DirectoryPicker>,
    /// The chat/project row under the pointer (shows its action button).
    hovered_row: Option<usize>,
    active_open: bool,
    archived_open: bool,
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
            active_open: true,
            archived_open: true,
        }
    }

    fn section_header(
        id: &'static str,
        label: &'static str,
        open: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let t = *cx.theme();
        let caret = section_chevron(open);
        pill(id, cx)
            .h(px(SECTION_ROW))
            .flex_none()
            .gap(space::X1_5)
            .px(space::X2)
            .child(icon(caret, icons::SM, t.muted))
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
            .size(px(24.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(radius::MD)
            .bg(t.sunken)
            .child(
                div()
                    .type_style(text::SMALL)
                    .font_weight(text::SEMIBOLD)
                    .text_color(t.ink)
                    .child(SharedString::from(mark)),
            )
    }

    /// Hover-revealed delete button on a project row (STRM-952): opens the
    /// delete confirm pane for the row's project.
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
    /// archive confirm pane for the row's project.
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

    /// Hover-revealed unarchive button on an individually archived room row
    /// (STRM-1106): clears that room's archive without touching the project.
    fn unarchive_chat_button(
        project_id: Arc<str>,
        channel: model::Id,
        row: usize,
        tooltip: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .id(("unarchive-chat", row))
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
                    store.unarchive_chat(&project_id, channel, cx);
                });
            }))
            .child(icon(IconName::ArrowClockwise, icons::SM, t.ink_soft))
    }

    /// Hover-revealed unarchive button on an archived project row (STRM-951).
    fn unarchive_project_button(
        project_id: Arc<str>,
        row: usize,
        tooltip: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        div()
            .id(("unarchive-project", row))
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
                    store.unarchive_project(&project_id, cx);
                });
            }))
            .child(icon(IconName::ArrowClockwise, icons::SM, t.ink_soft))
    }

    /// One project-level row in the Archived section for an archived project
    /// with no rooms (STRM-1105). There is no room to open; the hover action
    /// unarchives the project so it returns to the Active list.
    fn render_archived_project_row(
        &self,
        project: &ChatProject,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        let key = row_key(&project.id, None);
        let hovered = self.hovered_row == Some(key);
        let action_button = hovered.then(|| {
            Self::unarchive_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Unarchive project {}", project.name)),
                cx,
            )
            .into_any_element()
        });
        let mark = project.mark.clone();
        let project_name = SharedString::from(project.name.clone());
        let tooltip = match &project.path {
            Some(path) => format!("{} in {} (archived)", project.name, path),
            None => format!("{} (archived)", project.name),
        };

        div().pb(space::X1).child(
            pill(("archived-project", key), cx)
                .h(px(ROOM_ROW))
                .px(px(10.))
                .py(space::X2)
                .rounded(radius::LG)
                .gap(px(10.))
                .items_center()
                .hover(|s| s.bg(t.selected))
                .tooltip(Tooltip::text(tooltip))
                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    let now = if *over { Some(key) } else { None };
                    if *over || this.hovered_row == Some(key) {
                        this.hovered_row = now;
                        cx.notify();
                    }
                }))
                .child(Self::project_badge(mark, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .ellipsis()
                                .type_style(text::SMALL)
                                .font_weight(text::MEDIUM)
                                .text_color(t.ink)
                                .child(truncated(project_name)),
                        )
                        .child(
                            div()
                                .type_style(text::CAPTION)
                                .text_color(t.muted)
                                .child("No rooms"),
                        ),
                )
                .children(action_button),
        )
    }

    /// One room card: project mark and name, room name, age, and marks of the agents in it.
    #[allow(clippy::too_many_arguments)]
    fn render_chat(
        &self,
        project: &ChatProject,
        chat: &ChatEntry,
        selected: bool,
        working: bool,
        can_open: bool,
        age: Option<u64>,
        agents: &[model::Brand],
        archive: Option<ArchiveScope>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = *cx.theme();
        let channel = chat.channel;
        let project_id = project.id.clone();
        let key = row_key(&project.id, Some(channel));
        let hovered = self.hovered_row == Some(key);
        let is_archived = archive.is_some();
        let action_button = if hovered {
            Some(match archive {
                Some(ArchiveScope::Project) => Self::unarchive_project_button(
                    project.id.clone(),
                    key,
                    SharedString::from(format!("Unarchive project {}", project.name)),
                    cx,
                )
                .into_any_element(),
                Some(ArchiveScope::Room) => Self::unarchive_chat_button(
                    project.id.clone(),
                    channel,
                    key,
                    SharedString::from(format!("Unarchive room {}", chat.name)),
                    cx,
                )
                .into_any_element(),
                None => Self::archive_project_button(
                    project.id.clone(),
                    key,
                    SharedString::from(format!("Archive project {}", project.name)),
                    cx,
                )
                .into_any_element(),
            })
        } else {
            None
        };
        let delete_button = hovered.then(|| {
            Self::delete_project_button(
                project.id.clone(),
                key,
                SharedString::from(format!("Delete project {}", project.name)),
                cx,
            )
            .into_any_element()
        });
        let mark = project.mark.clone();
        let name = SharedString::from(chat.name.clone());
        let project_name = SharedString::from(project.name.clone());
        let age_str = format_age(age);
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

        div().pb(space::X1).child(
            pill(("room", key), cx)
                .h(px(ROOM_ROW))
                .px(px(10.))
                .py(space::X2)
                .rounded(radius::LG)
                .gap(px(10.))
                .items_start()
                .when(selected, |p| {
                    p.bg(t.selected)
                        .border_1()
                        .border_color(t.line)
                        .font_weight(text::MEDIUM)
                })
                .when(!selected, |p| p.hover(|s| s.bg(t.selected)))
                .tooltip(Tooltip::text(tooltip))
                .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                    let now = if *over { Some(key) } else { None };
                    if *over || this.hovered_row == Some(key) {
                        this.hovered_row = now;
                        cx.notify();
                    }
                }))
                .when(can_open && !is_archived, |p| {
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
                        .gap(px(2.))
                        .child(
                            // Top line: Project name on left, age + status / action on right
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .min_w_0()
                                        .ellipsis()
                                        .type_style(text::CAPTION)
                                        .text_color(t.muted)
                                        .child(truncated(project_name)),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(space::X1)
                                        .when(!age_str.is_empty(), |d| {
                                            d.child(
                                                div()
                                                    .type_style(text::CAPTION)
                                                    .text_color(t.muted)
                                                    .child(age_str),
                                            )
                                        })
                                        .when(working, |d| {
                                            d.child(icon(
                                                IconName::CircleDashed,
                                                icons::SM,
                                                t.accent,
                                            ))
                                        })
                                        .when(chat.unread, |d| {
                                            d.child(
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
                                        .children(action_button)
                                        .children(delete_button),
                                ),
                        )
                        .child(
                            // Middle line: Room name
                            div()
                                .ellipsis()
                                .type_style(text::SMALL)
                                .font_weight(if selected {
                                    text::SEMIBOLD
                                } else {
                                    text::MEDIUM
                                })
                                .text_color(t.ink)
                                .child(truncated(name)),
                        )
                        .child(
                            // Bottom line: Agent marks
                            div().flex().items_center().gap(space::X1).children(
                                agents
                                    .iter()
                                    .map(|b| icon(brand_icon(*b), icons::SM, t.ink_soft)),
                            ),
                        ),
                ),
        )
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.theme();
        // Clone the catalog so the store borrow ends before the rows
        // borrow `cx` mutably (listeners and tooltips).
        let (catalog, archived, selected, can_open, has_source, working, quick_links) = {
            let store = self.store.read(cx);
            let quick_links: Vec<_> = store
                .workspace()
                .quick_links
                .iter()
                .map(|l| (l.label.clone(), l.brand, l.url.clone()))
                .collect();
            (
                store.chats().to_vec(),
                store.archived_chats().to_vec(),
                store.selected(),
                store.has_core(),
                store.has_chat_source(),
                store.working_channels(),
                quick_links,
            )
        };

        let mut active_rooms: Vec<(&ChatProject, ChatEntry, bool)> = Vec::new();
        let mut archived_rooms: Vec<(&ChatProject, ChatEntry, ArchiveScope)> = Vec::new();

        for project in &catalog {
            for chat in &project.chats {
                if chat.archived {
                    archived_rooms.push((project, chat.clone(), ArchiveScope::Room));
                } else {
                    let is_selected = project.current && chat.channel == selected;
                    active_rooms.push((project, chat.clone(), is_selected));
                }
            }
        }

        for project in &archived {
            for chat in &project.chats {
                archived_rooms.push((project, chat.clone(), ArchiveScope::Project));
            }
        }

        let mut rows: Vec<gpui::AnyElement> = Vec::new();

        if catalog.is_empty() && archived.is_empty() {
            rows.push(
                div()
                    .px(space::X3)
                    .py(space::X2)
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(if has_source {
                        "Loading rooms…"
                    } else {
                        "No rooms yet"
                    })
                    .into_any_element(),
            );
        }

        // Active group
        let active_header = Self::section_header("active-header", "Active", self.active_open, cx)
            .on_click(cx.listener(|this, _, _, cx| {
                this.active_open = !this.active_open;
                cx.notify();
            }));
        rows.push(active_header.into_any_element());

        for (project, chat, is_selected) in rooms_to_show(&active_rooms, self.active_open) {
            // Read just the log tail, not the whole log (STRM-1107): ages stay
            // live as messages arrive and cost O(1) per row.
            let last_moved = {
                let store = self.store.read(cx);
                last_moved_from_log(store.log(chat.channel), chat.last_moved)
            };
            let agents = &chat.agents[..];
            rows.push(
                self.render_chat(
                    project,
                    chat,
                    *is_selected,
                    working.contains(&chat.channel),
                    can_open,
                    last_moved,
                    agents,
                    None,
                    cx,
                )
                .into_any_element(),
            );
        }

        // Archived group
        let archived_header =
            Self::section_header("archived-header", "Archived", self.archived_open, cx).on_click(
                cx.listener(|this, _, _, cx| {
                    this.archived_open = !this.archived_open;
                    cx.notify();
                }),
            );
        rows.push(archived_header.into_any_element());

        if self.archived_open {
            for (project, chat, scope) in &archived_rooms {
                let agents = &chat.agents[..];
                rows.push(
                    self.render_chat(
                        project,
                        chat,
                        false,
                        false,
                        false,
                        chat.last_moved,
                        agents,
                        Some(*scope),
                        cx,
                    )
                    .into_any_element(),
                );
            }
            for project in archived_projects_without_chats(&archived) {
                rows.push(
                    self.render_archived_project_row(project, cx)
                        .into_any_element(),
                );
            }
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
            // Header: "Rooms" with "+" on the same line to start a room (STRM-1089)
            .child(
                div()
                    .flex_none()
                    .h(px(32.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(space::X3)
                    .pr(space::X1_5)
                    .child(
                        div()
                            .type_style(text::TITLE)
                            .font_weight(text::SEMIBOLD)
                            .text_color(t.ink)
                            .child("Rooms"),
                    )
                    .child(
                        pill("new-room", cx)
                            .size(size::CHIP)
                            .rounded(radius::SM)
                            .justify_center()
                            .tooltip(Tooltip::text("Start a room — choose a folder first"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let prefill = this.store.read(cx).new_chat_prefill();
                                this.directory_picker.update(cx, |picker, cx| {
                                    picker.open(&prefill, window, cx);
                                });
                            }))
                            .child(icon(IconName::Plus, icons::MD, t.ink_soft)),
                    ),
            )
            // Room list: Active and Archived groups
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
            // Bottom row: Settings plus quick links (kept reachable; STRM-952 delete
            // remains on room hover). STRM-1089 keeps Settings outside the room list.
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(space::X1)
                    .px(space::X1_5)
                    .child(
                        pill("settings", cx)
                            .flex_none()
                            .h(size::ROW_LG)
                            .gap(space::X2)
                            .px(space::X3)
                            .rounded(radius::LG)
                            .tooltip(Tooltip::text("Settings"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pane
                                    .update(cx, |p, cx| p.open(PaneContent::Settings, window, cx));
                            }))
                            .child(icon(IconName::GearSix, icons::MD, t.ink_soft))
                            .child(
                                div()
                                    .type_style(text::SMALL)
                                    .font_weight(text::MEDIUM)
                                    .text_color(t.ink)
                                    .child("Settings"),
                            ),
                    )
                    .children(quick_links.into_iter().enumerate().map(
                        |(ix, (label, brand, url))| {
                            pill(("quick-link", ix), cx)
                                .flex_1()
                                .h(size::ROW_LG)
                                .justify_center()
                                .rounded(radius::LG)
                                .tooltip(Tooltip::text(SharedString::from(label)))
                                .on_click(move |_, _, cx| cx.open_url(&url))
                                .child(icon(brand_icon(brand), icons::MD, t.ink_soft))
                        },
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_age_renders_intervals_concisely() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        assert_eq!(format_age(None), "");
        assert_eq!(format_age(Some(now - 20)), "20s");
        assert_eq!(format_age(Some(now - 300)), "5m");
        assert_eq!(format_age(Some(now - 1800)), "30m");
        assert_eq!(format_age(Some(now - 7200)), "2h");
        assert_eq!(format_age(Some(now - 86400 * 9)), "9d");
    }

    #[test]
    fn room_age_reads_the_live_log_tail_and_falls_back_to_the_catalog() {
        use model::{Author, ChannelLog, Id, Message};

        let message = |sent_at: u64| Message {
            id: Id(1),
            author: Author::Human,
            sent_at,
            body: "hi".into(),
            reply_to: None,
            stance: None,
        };

        // No loaded log: the catalog's last_moved is the fallback.
        assert_eq!(last_moved_from_log(None, Some(100)), Some(100));
        assert_eq!(last_moved_from_log(None, None), None);

        // An empty loaded log also falls back.
        let empty = ChannelLog::default();
        assert_eq!(last_moved_from_log(Some(&empty), Some(100)), Some(100));

        // A loaded log's tail wins over the catalog value, keeping the age
        // live even when the catalog was built earlier and is stale.
        let mut log = ChannelLog::default();
        log.extend([message(100), message(500)]);
        assert_eq!(last_moved_from_log(Some(&log), Some(100)), Some(500));
        // Once a longer log arrives, the newest tail timestamp wins.
        log.extend([message(900)]);
        assert_eq!(last_moved_from_log(Some(&log), Some(500)), Some(900));
    }

    fn room(id: u32, name: &str) -> ChatEntry {
        ChatEntry {
            channel: model::Id(id),
            name: Arc::from(name),
            ordinal: Some(id),
            unread: false,
            unread_mentions: false,
            agents: Vec::new(),
            last_moved: None,
            archived: false,
        }
    }

    #[test]
    fn closed_active_keeps_only_selected_room() {
        let project = ChatProject {
            id: Arc::from("project"),
            name: Arc::from("Project"),
            mark: Arc::from("P"),
            path: None,
            current: true,
            chats: Vec::new(),
        };
        let rooms = vec![
            (&project, room(1, "Room 1"), false),
            (&project, room(2, "Room 2"), true),
            (&project, room(3, "Room 3"), false),
        ];

        let shown_when_open = rooms_to_show(&rooms, true);
        assert_eq!(shown_when_open.len(), 3);

        let shown_when_closed = rooms_to_show(&rooms, false);
        assert_eq!(shown_when_closed.len(), 1);
        assert_eq!(shown_when_closed[0].1.name.as_ref(), "Room 2");
    }

    #[test]
    fn archived_projects_without_chats_get_a_project_row() {
        let chat = room(1, "main");
        let archived = vec![
            ChatProject {
                id: Arc::from("empty"),
                name: Arc::from("Empty Project"),
                mark: Arc::from("E"),
                path: None,
                current: false,
                chats: Vec::new(),
            },
            ChatProject {
                id: Arc::from("has-rooms"),
                name: Arc::from("Project With Rooms"),
                mark: Arc::from("P"),
                path: None,
                current: false,
                chats: vec![chat],
            },
        ];

        let rows = archived_projects_without_chats(&archived);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id.as_ref(), "empty");
    }

    #[test]
    fn chevrons_match_group_state() {
        assert_eq!(section_chevron(true), IconName::CaretDown);
        assert_eq!(section_chevron(false), IconName::CaretRight);
    }
}
