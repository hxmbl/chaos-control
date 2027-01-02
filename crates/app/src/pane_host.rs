//! Opens `model::PaneContent` in the glass pane and turns its quick actions
//! into app behaviour.
//!
//! Anything can open a pane through `PaneHost::open`: the chat's "Open" on a
//! long message and the sidebar's Settings today, the agent runtime later.
//! One pane at a time; opening another swaps the content in place. Closing
//! (the close dot, Escape, a click outside) hands the keyboard back to
//! whatever had it before the pane opened, while the pane fades out.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Pixels, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use model::{Author, Brand, Message, PaneActionKind, PaneContent, ReplyRef, pane::author_name};
use ui::{
    ActiveTheme, IconName, Pane, PaneState, QuickAction, TextInput, TextInputEvent, TypeStyleExt,
    brand_icon, icon, switch,
    tokens::{icon as icons, radius, space, text},
};

use crate::{
    markdown::ParsedMarkdown,
    mention_highlight::KnownMentions,
    settings,
    store::{
        ApprovalRulesSetting, ChatStore, MemberPingAnswers, ModeSetting, NicknamesSetting,
        PingAnswersSetting, ProtectedPathsSetting,
    },
};

/// Lightweight counters for the pane's render path. STRM-788's profiling
/// procedure is to read these before and after exercising a scenario (open a
/// long message, let agents react/read while it is open, animate it closed):
/// renders should stay flat for unrelated store noise, and markdown parses
/// should stay flat while the displayed text is unchanged (theme and text
/// style changes still rebuild elements, but do not re-parse). Frame time
/// still needs a real profiler; these counters say whether the frame had any
/// pane work to do at all.
static PANE_RENDERS: AtomicU64 = AtomicU64::new(0);
static PANE_MARKDOWN_PARSES: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)] // Profiling hook: read from a debug build or a future UI.
pub fn pane_render_metrics() -> (u64, u64) {
    (
        PANE_RENDERS.load(Ordering::Relaxed),
        PANE_MARKDOWN_PARSES.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
#[allow(dead_code)] // Paired with pane_render_metrics for repeatable profiles.
pub fn reset_pane_render_metrics() {
    PANE_RENDERS.store(0, Ordering::Relaxed);
    PANE_MARKDOWN_PARSES.store(0, Ordering::Relaxed);
}

/// How long "Copy" reads "Copied".
const COPIED_FOR: Duration = Duration::from_millis(1400);

pub enum PaneEvent {
    /// "Reply" on a message: put a reply reference in the composer.
    Reply(ReplyRef),
    /// The pane closed and nothing had focus before it opened, so the
    /// workspace should pick (the composer).
    ClosedWithoutFocus,
    /// A quick action this host doesn't handle itself (attachments, reviews,
    /// drafts); the agent runtime will route these.
    #[allow(dead_code)]
    Action(PaneActionKind),
    /// The current approval was resolved or dismissed; show the next queued one.
    ApprovalClosed,
}

/// The store data this pane actually renders. Recomputed on every store
/// notification, but cheap enough to compare: unrelated agent/read/reaction
/// notifications leave it identical, so the pane is not invalidated at all.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PaneInputs {
    LongMessage {
        body: Arc<str>,
        display: SharedString,
        known: KnownMentions,
        author: Arc<str>,
        brand: Option<Brand>,
    },
    Settings {
        ping_answers: Option<PingAnswersSetting>,
        member_ping_answers: Option<MemberPingAnswers>,
        protected_paths: Option<ProtectedPathsSetting>,
        approval_rules: Option<ApprovalRulesSetting>,
        nicknames: Option<NicknamesSetting>,
        mode: Option<ModeSetting>,
    },
    Other,
}

/// Derives only what the pane body reads from the store. Kept as a free
/// function so the "unrelated notifications do not change inputs" property is
/// testable without a window.
fn pane_inputs(store: &ChatStore, content: Option<&PaneContent>) -> PaneInputs {
    match content {
        Some(PaneContent::LongMessage { message, .. }) => {
            let (display, known) = long_message_parts(store, message);
            let ws = store.workspace();
            let author = author_name(ws, message.author);
            let brand = match message.author {
                Author::Agent(id) => ws.agent(id).map(|a| a.brand),
                Author::Human | Author::System => None,
            };
            PaneInputs::LongMessage {
                body: message.body.clone(),
                display,
                known,
                author,
                brand,
            }
        }
        Some(PaneContent::Settings) => PaneInputs::Settings {
            ping_answers: store.ping_answers(),
            member_ping_answers: store.member_ping_answers(),
            protected_paths: store.protected_paths(),
            approval_rules: store.approval_rules(),
            nicknames: store.nicknames(),
            mode: store.mode_setting(),
        },
        _ => PaneInputs::Other,
    }
}

/// Parsed markdown events, kept with the text they came from. GPUI discards
/// the element tree each frame, so the events (not elements) are what we reuse.
struct MarkdownCache {
    key: SharedString,
    parsed: ParsedMarkdown,
}

fn long_message_parts(store: &ChatStore, message: &Message) -> (SharedString, KnownMentions) {
    let display = match store.shown_text(message.body.as_ref()) {
        std::borrow::Cow::Borrowed(_) => SharedString::from(message.body.clone()),
        std::borrow::Cow::Owned(s) => SharedString::from(s),
    };
    let mut known = KnownMentions::new();
    for member in store.highlight_members() {
        known.insert_member(
            member.handle.as_ref(),
            member.handle.as_ref(),
            &member.nicknames,
        );
    }
    known.insert_broadcasts();
    (display, known)
}

pub struct PaneHost {
    store: Entity<ChatStore>,
    state: PaneState<PaneContent, FocusHandle>,
    focus: FocusHandle,
    copied_at: Option<Instant>,
    _copied_timer: Option<Task<()>>,
    /// Last observed store data relevant to the pane; also caches the derived
    /// long-message display text and mention index; see [`pane_inputs`].
    inputs: PaneInputs,
    /// Parsed markdown for the last displayed long-message text.
    markdown: Option<MarkdownCache>,
    /// Settings: the emoji list of reactions that answer a ping.
    ping_input: Entity<TextInput>,
    /// Settings: a roster member's own list (`@handle ✅ 👍`).
    member_ping_input: Entity<TextInput>,
    /// Settings: add a protected path/glob entry (STRM-922).
    protected_path_input: Entity<TextInput>,
    /// Settings: add or remove an approval rule (STRM-925).
    approval_rule_input: Entity<TextInput>,
    /// Settings: the execution mode (`mode ask-all|accept-edits|yolo`,
    /// `mode default` to clear; STRM-920 slice 1 / STRM-1010).
    mode_input: Entity<TextInput>,
    /// Settings: an agent's nicknames (`@handle cody -cx`).
    nickname_input: Entity<TextInput>,
    /// Settings: the terminal command to use.
    terminal_input: Entity<TextInput>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PaneEvent> for PaneHost {}

impl PaneHost {
    pub fn new(store: Entity<ChatStore>, cx: &mut Context<Self>) -> Self {
        let ping_input = cx.new(|cx| TextInput::new("e.g. ✅ 👍, * for any, or default", cx));
        let member_ping_input =
            cx.new(|cx| TextInput::new("e.g. @codex ✅ 👍, or @codex default", cx));
        let protected_path_input =
            cx.new(|cx| TextInput::new("e.g. deploy/ or *.secret, then Enter", cx));
        let approval_rule_input = cx.new(|cx| {
            TextInput::new(
                "e.g. allow cargo test *, deny @bot rm -rf *, remove rule-…",
                cx,
            )
        });
        let mode_input =
            cx.new(|cx| TextInput::new("e.g. mode yolo, or mode default to clear", cx));
        let nickname_input = cx.new(|cx| TextInput::new("e.g. @codex cody, or @codex -cody", cx));
        let terminal_input = cx.new(|cx| {
            let placeholder = if cfg!(target_os = "macos") {
                "e.g. Terminal.app, iTerm, or Warp"
            } else {
                "e.g. gnome-terminal, konsole, or xterm"
            };
            TextInput::new(placeholder, cx)
        });
        let subscriptions = vec![
            cx.subscribe(&ping_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.set_ping_answers(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&member_ping_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.set_member_ping_answers(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&protected_path_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.add_protected_path(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&approval_rule_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.submit_approval_rule(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&mode_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.submit_mode_input(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&nickname_input, |this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let started = this
                        .store
                        .update(cx, |store, cx| store.edit_nicknames(&text, cx));
                    if started {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
            }),
            cx.subscribe(&terminal_input, |_this, input, event, cx| {
                if let TextInputEvent::Submit = event {
                    let text = input.read(cx).text().to_string();
                    let trimmed = text.trim();
                    let terminal = if trimmed.is_empty() {
                        None
                    } else {
                        Some(Arc::from(trimmed))
                    };
                    settings::update(cx, |s| s.terminal = terminal);
                    input.update(cx, |input, cx| input.clear(cx));
                    cx.notify();
                }
            }),
            // Settings values (and refusals) arrive from core later, as do
            // roster changes that affect mentions and the byline. Only
            // invalidate when one of *those* inputs changes: agent status,
            // read receipts, reactions and approval outcomes notify the store
            // constantly but draw nothing different in this pane.
            cx.observe(&store, |this, store, cx| {
                let next = pane_inputs(store.read(cx), this.state.content());
                if next != this.inputs {
                    this.inputs = next;
                    cx.notify();
                }
            }),
        ];
        Self {
            store,
            state: PaneState::new(),
            focus: cx.focus_handle(),
            copied_at: None,
            _copied_timer: None,
            inputs: PaneInputs::Other,
            markdown: None,
            ping_input,
            member_ping_input,
            protected_path_input,
            approval_rule_input,
            mode_input,
            nickname_input,
            terminal_input,
            _subscriptions: subscriptions,
        }
    }

    /// Shows `content` and takes the keyboard (so Escape closes it),
    /// remembering what had focus to give it back on close.
    pub fn open(&mut self, content: PaneContent, window: &mut Window, cx: &mut Context<Self>) {
        let is_settings = matches!(content, PaneContent::Settings);
        let focused = window
            .focused(cx)
            .filter(|f| !self.focus.contains(f, window));
        self.state.open(content, focused, Instant::now());
        self.inputs = pane_inputs(self.store.read(cx), self.state.content());
        self.copied_at = None;
        // Initialize terminal_input with the current setting when opening Settings
        if is_settings {
            let terminal = settings::get(cx)
                .terminal
                .as_deref()
                .unwrap_or("")
                .to_string();
            let len = terminal.len();
            self.terminal_input.update(cx, |input, cx| {
                input.restore_draft_state(terminal.into(), 0..len, false, cx);
            });
        }
        window.focus(&self.focus);
        cx.notify();
    }

    /// Closes the pane (it fades out, taking no input) and restores focus. The restore waits a beat and only
    /// happens if the pane still has the keyboard: when a click outside both
    /// closed the pane and focused something (the search pill, the
    /// composer), that click wins.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let approval = self.visible_approval();
        let Some(restore) = self.state.close(Instant::now()) else {
            return;
        };
        self.finish_approval_close(approval, cx);
        cx.notify();
        cx.defer_in(window, move |this, window, cx| {
            let pane_had_it = this.focus.is_focused(window) || window.focused(cx).is_none();
            if !pane_had_it {
                return;
            }
            match restore {
                Some(handle) => window.focus(&handle),
                None => cx.emit(PaneEvent::ClosedWithoutFocus),
            }
        });
    }

    /// Closes without touching focus, for when something else is taking the
    /// keyboard on purpose (cmd/ctrl-K opening search).
    pub fn close_quietly(&mut self, cx: &mut Context<Self>) {
        let approval = self.visible_approval();
        if self.state.close(Instant::now()).is_some() {
            self.finish_approval_close(approval, cx);
            cx.notify();
        }
    }

    /// Close an approval that was already resolved elsewhere. Leaves other
    /// pane content (long messages, project identity) alone.
    pub fn close_resolved_approval(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible_approval().is_some() {
            self.close(window, cx);
        }
    }

    fn visible_approval(&self) -> Option<model::ApprovalQuestion> {
        match self.state.content() {
            Some(PaneContent::Approval(request)) => Some(request.clone()),
            _ => None,
        }
    }

    fn finish_approval_close(
        &mut self,
        approval: Option<model::ApprovalQuestion>,
        cx: &mut Context<Self>,
    ) {
        if let Some(request) = approval {
            self.store
                .update(cx, |store, cx| store.answer_approval(&request.id, None, cx));
            cx.emit(PaneEvent::ApprovalClosed);
        }
    }

    fn run(&mut self, kind: PaneActionKind, window: &mut Window, cx: &mut Context<Self>) {
        match (&kind, self.state.content()) {
            (PaneActionKind::Reply, Some(PaneContent::LongMessage { message, .. })) => {
                let reply = ReplyRef::to(message);
                self.close(window, cx);
                cx.emit(PaneEvent::Reply(reply));
            }
            (PaneActionKind::Copy, Some(PaneContent::LongMessage { message, .. })) => {
                cx.write_to_clipboard(ClipboardItem::new_string(message.body.to_string()));
                self.copied_at = Some(Instant::now());
                self._copied_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(COPIED_FOR).await;
                    this.update(cx, |this, cx| {
                        this.copied_at = None;
                        cx.notify();
                    })
                    .ok();
                }));
                cx.notify();
            }
            (
                PaneActionKind::KeepProject
                | PaneActionKind::UseProposedProject
                | PaneActionKind::NewProject
                | PaneActionKind::AdoptImported,
                Some(PaneContent::ProjectIdentity(_)),
            ) => {
                self.store
                    .update(cx, |store, cx| store.answer_identity(&kind, cx));
                self.close(window, cx);
            }
            (PaneActionKind::ConfirmDelete, Some(PaneContent::ProjectDelete(q))) => {
                self.store.update(cx, |store, cx| {
                    store.confirm_delete_project(&q.project_id, cx)
                });
                self.close(window, cx);
            }
            (PaneActionKind::CancelDelete, Some(PaneContent::ProjectDelete(_))) => {
                self.close(window, cx);
            }
            (PaneActionKind::ConfirmArchive, Some(PaneContent::ProjectArchive(q))) => {
                self.store.update(cx, |store, cx| {
                    store.confirm_archive_project(&q.project_id, cx)
                });
                self.close(window, cx);
            }
            (PaneActionKind::CancelArchive, Some(PaneContent::ProjectArchive(_))) => {
                self.close(window, cx);
            }
            (PaneActionKind::ApprovalChoice(choice), Some(PaneContent::Approval(request))) => {
                self.store.update(cx, |store, cx| {
                    store.answer_approval(&request.id, Some(choice), cx)
                });
                self.close(window, cx);
            }
            (PaneActionKind::CancelApproval, Some(PaneContent::Approval(request))) => {
                self.store
                    .update(cx, |store, cx| store.answer_approval(&request.id, None, cx));
                self.close(window, cx);
            }
            _ => {
                self.close(window, cx);
                cx.emit(PaneEvent::Action(kind));
            }
        }
    }

    /// The pane, ready to drop into the workspace's pane layer, or `None`
    /// once closed and faded out. `max_width` comes from [`pane_frame`].
    pub fn render_overlay(
        &mut self,
        max_width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        PANE_RENDERS.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let content = self.state.shown(now)?.clone();
        let closing = !self.state.is_open();
        if self.state.animating(now) {
            window.request_animation_frame();
        }
        let title = SharedString::from(content.title(self.store.read(cx).workspace()));
        let copied = self.copied_at.is_some();
        let actions = content
            .actions()
            .into_iter()
            .enumerate()
            .map(|(ix, action)| {
                let label: SharedString = match action.kind {
                    PaneActionKind::Copy if copied => "Copied".into(),
                    _ => action.label.into(),
                };
                let kind = action.kind;
                let action_kind = kind.clone();
                let this = cx.entity();
                let mut quick = QuickAction::new(("pane-action", ix), label, move |window, cx| {
                    this.update(cx, |this, cx| this.run(action_kind.clone(), window, cx))
                });
                quick = match kind {
                    PaneActionKind::Reply => quick.icon(IconName::ArrowBendUpLeft),
                    PaneActionKind::Copy => quick.icon(IconName::CopySimple),
                    _ => quick,
                };
                quick
            });
        let close = cx.entity();
        let pane = Pane::new(("pane", self.state.generation() as usize))
            .focus(&self.focus)
            .progress(self.state.progress(now))
            .closing(closing)
            .max_width(max_width)
            .title(title)
            .on_close(move |window, cx| close.update(cx, |this, cx| this.close(window, cx)))
            .actions(actions.collect::<Vec<_>>());
        let pane = match &content {
            PaneContent::LongMessage { message, .. } => {
                // `self.inputs` is refreshed only when the store data the
                // pane renders changes, so this is the cache for derived
                // display text and mention metadata across animation frames
                // and unrelated store notifications.
                let fallback: (SharedString, KnownMentions);
                let (display, known) = match &self.inputs {
                    PaneInputs::LongMessage {
                        body,
                        display,
                        known,
                        ..
                    } if body == &message.body => (display, known),
                    _ => {
                        let store = self.store.read(cx);
                        fallback = long_message_parts(store, message);
                        (&fallback.0, &fallback.1)
                    }
                };
                // The parse depends only on the text; theme and text style
                // are applied by `render_parsed_markdown` on every frame.
                let cache_changed = self
                    .markdown
                    .as_ref()
                    .is_none_or(|cache| cache.key != *display);
                if cache_changed {
                    self.markdown = Some(MarkdownCache {
                        key: display.clone(),
                        parsed: ParsedMarkdown::parse(display.as_ref()),
                    });
                    PANE_MARKDOWN_PARSES.fetch_add(1, Ordering::Relaxed);
                }
                let parsed = &self.markdown.as_ref().expect("markdown cache").parsed;
                let store = self.store.read(cx);
                let mention_info = |id: &str| store.mention_info(id);
                let body = crate::markdown::render_parsed_markdown_with_mentions(
                    parsed,
                    known,
                    Some(&mention_info),
                    cx.theme().ink_soft,
                    &window.text_style(),
                    cx.theme(),
                    &format!("pane-long:{:?}", message.id),
                );
                pane.child(self.byline(message.author, message.sent_at, cx))
                    .child(body)
            }
            PaneContent::Settings => pane.children(self.settings_rows(cx)),
            PaneContent::Attachment(a) => pane
                .child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(cx.theme().muted)
                        .child(format!("{} · {}", a.mime, human_size(a.size_bytes))),
                )
                .children(a.preview.as_deref().map(paragraphs).unwrap_or_default()),
            PaneContent::Review { summary, items, .. } => pane
                .children(paragraphs(summary))
                .children(items.iter().map(|item| {
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .font_weight(text::MEDIUM)
                                .text_color(cx.theme().ink)
                                .child(SharedString::from(item.title.clone())),
                        )
                        .child(SharedString::from(item.detail.clone()))
                })),
            PaneContent::Compose { draft, .. } => pane.children(paragraphs(draft)),
            // Search draws its own pane (see `Search::render_pane`).
            PaneContent::Search { .. } => pane,
            PaneContent::ProjectIdentity(q) => pane.children(paragraphs(&identity_text(q))),
            PaneContent::ProjectDelete(q) => pane.children(paragraphs(&delete_text(q))),
            PaneContent::ProjectArchive(q) => pane.children(paragraphs(&archive_text(q))),
            PaneContent::Approval(q) => pane.children(paragraphs(&approval_text(q))),
            PaneContent::Diff { text, .. } => pane.children(diff_lines(text, cx.theme())),
        };
        Some(pane.into_any_element())
    }

    /// "Claude Code · 10:08" with the author's mark, above a long message.
    fn byline(&self, author: Author, sent_at: u64, cx: &Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let ws = self.store.read(cx).workspace();
        let mark = match author {
            Author::Agent(id) => ws
                .agent(id)
                .map(|a| icon(brand_icon(a.brand), icons::MD, t.ink_soft).into_any_element()),
            Author::Human | Author::System => None,
        };
        let minutes = sent_at / 60;
        div()
            .flex()
            .items_center()
            .gap(space::X2)
            .type_style(text::SMALL)
            .text_color(t.muted)
            .children(mark)
            .child(SharedString::from(format!(
                "{} · {:02}:{:02}",
                author_name(ws, author),
                (minutes / 60) % 24,
                minutes % 60
            )))
            .into_any_element()
    }

    fn settings_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = *cx.theme();
        let search_in_pane = settings::get(cx).search_in_pane;
        let appearance = if t.is_dark() { "Dark" } else { "Light" };
        let well = t.glass().well;
        let row = move |label: &'static str, about: SharedString, available: bool| {
            // A feature that isn't built yet: the row is muted and says so in
            // words, rather than wearing a "Soon" badge.
            let about: SharedString = if available {
                about
            } else {
                format!("{about} Not available yet.").into()
            };
            div()
                .flex()
                .items_center()
                .gap(space::X4)
                .px(space::X3)
                .py(space::X2)
                .rounded(radius::MD)
                .bg(well)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .type_style(text::BODY)
                                .font_weight(text::MEDIUM)
                                .text_color(if available { t.ink } else { t.muted })
                                .child(label),
                        )
                        .child(
                            div()
                                .type_style(text::SMALL)
                                .text_color(t.muted)
                                .child(about),
                        ),
                )
        };
        let shortcut = if cfg!(target_os = "macos") {
            "⌘K search · ⌘⌥[ and ⌘⌥] sidebars · Esc closes the pane"
        } else {
            "Ctrl+K search · Ctrl+Alt+[ and Ctrl+Alt+] sidebars · Esc closes the pane"
        };
        vec![
            row(
                "Appearance",
                format!("Follows your system. Currently {appearance}.").into(),
                true,
            )
            .into_any_element(),
            row(
                "Search in the pane",
                "Experiment: search results open in this pane instead of the dropdown.".into(),
                true,
            )
            .child(
                switch("search-in-pane", search_in_pane, cx).on_click(cx.listener(
                    |_, _, window, cx| {
                        settings::update(cx, |s| s.search_in_pane = !s.search_in_pane);
                        // Search reads the flag while rendering.
                        window.refresh();
                        cx.notify();
                    },
                )),
            )
            .into_any_element(),
            row(
                "Long messages",
                format!(
                    "Messages over {} characters or {} lines show a preview with Open.",
                    model::pane::LONG_MESSAGE_CHARS,
                    model::pane::LONG_MESSAGE_LINES
                )
                .into(),
                true,
            )
            .into_any_element(),
            row("Shortcuts", shortcut.into(), true).into_any_element(),
            self.protected_paths_row(cx),
            self.approval_rules_row(cx),
            self.mode_row(cx),
            self.ping_answers_row(cx),
            self.member_ping_answers_row(cx),
            self.nicknames_row(cx),
            self.terminal_row(cx),
            row(
                "Agents",
                "Add Claude Code, Codex and others to this project.".into(),
                false,
            )
            .into_any_element(),
            row(
                "Notifications",
                "Mentions, direct messages and replies.".into(),
                false,
            )
            .into_any_element(),
            div()
                .flex()
                .items_center()
                .gap(space::X1_5)
                .px(space::X1)
                .type_style(text::CAPTION)
                .text_color(t.faint)
                .child(icon(IconName::GearSix, icons::SM, t.faint))
                .child("Settings aren't saved between launches yet, except protected paths, approval rules, reactions that answer a ping and nicknames (kept with the project and its members).")
                .into_any_element(),
        ]
    }
}

impl PaneHost {
    /// "Protected paths": the built-in protect list plus user-added entries
    /// (STRM-922) and a field to add one. Edits to protected paths need
    /// approval in every mode; secret entries also gate reads. Built-ins are
    /// always in effect and cannot be removed here.
    fn protected_paths_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let setting = self.store.read(cx).protected_paths();
        let about: SharedString = match &setting {
            None => "Protected paths are always protected from edits without approval. Not available yet: no agents are running.".into(),
            Some(s) => {
                let builtin: Vec<String> = s
                    .view
                    .builtin
                    .iter()
                    .map(|e| {
                        if e.reads_need_approval {
                            format!("{} (reads too)", e.pattern)
                        } else {
                            e.pattern.to_string()
                        }
                    })
                    .collect();
                let custom = if s.view.custom.is_empty() {
                    "none".to_string()
                } else {
                    s.view.custom.join(", ")
                };
                format!(
                    "Edits to these always need approval, in every mode including YOLO; secret entries also need approval to read. Built in: {}. Added by you (edits and reads): {custom}. Type a path or glob and press Enter to add one (defaults stay).",
                    builtin.join(", ")
                )
                .into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("Protected paths"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.protected_path_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }

    /// "Approval rules": CC-owned grants remembered from the approval card
    /// and command-pattern rules typed here (STRM-925). Visible and
    /// revocable; protected paths and delegated work always ask no matter
    /// what is listed here.
    fn approval_rules_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let setting = self.store.read(cx).approval_rules();
        let about: SharedString = match &setting {
            None => "Approval grants and command rules. Not available yet: no agents are running."
                .into(),
            Some(s) => {
                let listed: Vec<String> = s
                    .rules
                    .iter()
                    .map(|rule| {
                        format!(
                            "{} {}: {}",
                            rule.id,
                            chaos_core::approval_rules::display_rule(rule),
                            if rule.source.is_empty() {
                                "rule"
                            } else {
                                rule.source.as_str()
                            }
                        )
                    })
                    .collect();
                let now = if listed.is_empty() {
                    "No stored grants or rules. Protected paths and delegated work always ask."
                        .to_string()
                } else {
                    format!(
                        "{}. Protected paths and delegated work still ask every time.",
                        listed.join(" · ")
                    )
                };
                format!(
                    "{now} Type `allow|ask|deny [@handle] <command pattern>` to add, or `remove <id>` to revoke."
                )
                .into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("Approval rules"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.approval_rule_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }

    /// "Execution mode": the STRM-1010 preset names (Ask all / Accept edits /
    /// YOLO) mapped to the project scope override (STRM-920 slice 1). Only a
    /// human can change a mode — this pane is the app's surface, no MCP tool
    /// or agent path exists — and every change is audited. Protected paths,
    /// delegated work and stored rules still ask in every mode.
    fn mode_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let (setting, open_project) = {
            let store = self.store.read(cx);
            (store.mode_setting(), store.open_project_id())
        };
        let about: SharedString = match &setting {
            None => "Execution modes (Ask all / Accept edits / YOLO). Not available yet: no agents are running.".into(),
            Some(s) => {
                // Only the open project's own override describes "this
                // project"; another project's project-scope override must not
                // show up here.
                let project_override = open_project.as_ref().and_then(|project| {
                    s.overrides.iter().find(|o| {
                        o.scope == chaos_core::execution_mode::ModeScope::Project
                            && o.scope_id == project.as_str()
                    })
                });
                let current = match project_override {
                    Some(o) => format!("this project: {}", o.mode.label()),
                    // With no project override the effective mode is inherited
                    // (workspace or model default may win before ask-all); do
                    // not label it "Ask all".
                    None => "this project: inherited (no project override)".to_string(),
                };
                let changes = if s.changes.is_empty() {
                    "no mode changes yet".to_string()
                } else {
                    format!("{} mode change(s) audited", s.changes.len())
                };
                format!(
                    "{current}; {changes}. Type `mode ask-all`, `mode accept-edits`, `mode yolo`, or `mode default` to clear. Only live-verified harnesses and protocol versions enforce these modes; unsupported harnesses have no verified mode enforcement and may use their native approval policy, so these settings (including Ask all) do not block their operations. For verified harnesses, protected paths, delegated work and stored rules still ask in every mode."
                )
                .into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("Execution mode"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.mode_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }

    /// "Reactions that answer a ping": the list in effect for this project
    /// and a field to replace it (emoji or :shortcodes:, `*` for any emoji
    /// but 👀, `default` to go back to ✅ 👍). Core validates; a refusal shows
    /// under the field and the old list stays.
    fn ping_answers_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let setting = self.store.read(cx).ping_answers();
        let about: SharedString = match &setting {
            None => "Which reactions close a ping as answered. Not available yet: no agents are running.".into(),
            Some(s) => {
                let list = if s.list == [chaos_core::reaction::ANY_EMOJI] {
                    "any emoji but 👀".to_string()
                } else if s.list.is_empty() {
                    "none".to_string()
                } else {
                    s.list.join(" ")
                };
                let source = if s.is_default { " (default)" } else { "" };
                format!(
                    "Now: {list}{source}. 👀 always means \"on it\". A member's own list (below, or in agents.json) wins. Type emoji and press Enter."
                )
                .into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("Reactions that answer a ping"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.ping_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }
}

impl PaneHost {
    /// "A member's own reactions": each roster model member's own list
    /// (which wins over the project's) and one field to set one, as
    /// `@handle ✅ 👍` (`@handle default` follows the project again). Core
    /// validates like the project field; a refusal shows under the field.
    fn member_ping_answers_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let setting = self
            .store
            .read(cx)
            .member_ping_answers()
            .filter(|s| !s.members.is_empty());
        let about: SharedString = match &setting {
            None => "A roster member's own list of reactions that answer a ping. Add a model to this project first.".into(),
            Some(s) => {
                let own: Vec<String> = s
                    .members
                    .iter()
                    .filter_map(|(handle, list)| {
                        let list = list.as_ref()?;
                        let shown = if *list == [chaos_core::reaction::ANY_EMOJI] {
                            "any emoji but 👀".to_string()
                        } else if list.is_empty() {
                            "none".to_string()
                        } else {
                            list.join(" ")
                        };
                        Some(format!("@{handle}: {shown}"))
                    })
                    .collect();
                let now = if own.is_empty() {
                    "Every member follows the project.".to_string()
                } else {
                    format!("{}; the rest follow the project.", own.join(", "))
                };
                format!("{now} Type @handle and emoji, then Enter.").into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("A member's own reactions"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.member_ping_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }
}

impl PaneHost {
    /// "Nicknames": each agent's nicknames (STRM-560), which `@` reaches
    /// exactly like its handle, and one field to change them: `@handle cody`
    /// adds, `@handle -cody` removes. Core refuses a nickname that isn't a
    /// mention token, is @everyone/@all, or already reaches someone; the refusal
    /// shows under the field.
    fn nicknames_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let setting = self
            .store
            .read(cx)
            .nicknames()
            .filter(|s| !s.members.is_empty());
        let about: SharedString = match &setting {
            None => {
                "Other names an agent answers to with @. Add a model to this project first.".into()
            }
            Some(s) => {
                let named: Vec<String> = s
                    .members
                    .iter()
                    .filter(|(_, nicks)| !nicks.is_empty())
                    .map(|(handle, nicks)| {
                        let list: Vec<String> = nicks.iter().map(|n| format!("@{n}")).collect();
                        format!("@{handle}: {}", list.join(" "))
                    })
                    .collect();
                let now = if named.is_empty() {
                    "No nicknames yet.".to_string()
                } else {
                    format!("{}.", named.join(", "))
                };
                format!(
                    "{now} @nickname wakes an agent like its handle. Type @handle and a nickname (-nickname removes), then Enter."
                )
                .into()
            }
        };
        let available = setting.is_some();
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(space::X1)
            .child(
                div()
                    .type_style(text::BODY)
                    .font_weight(text::MEDIUM)
                    .text_color(if available { t.ink } else { t.muted })
                    .child("Nicknames"),
            )
            .child(
                div()
                    .type_style(text::SMALL)
                    .text_color(t.muted)
                    .child(about),
            );
        if let Some(s) = setting {
            column = column.child(
                div()
                    .px(space::X2)
                    .py(space::X1)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(t.faint)
                    .type_style(text::BODY)
                    .text_color(t.ink)
                    .child(self.nickname_input.clone()),
            );
            if let Some(e) = s.error {
                column = column.child(
                    div()
                        .type_style(text::SMALL)
                        .text_color(t.ink_soft)
                        .child(SharedString::from(e.to_string())),
                );
            }
        }
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(column)
            .into_any_element()
    }

    /// "Terminal": the terminal app to use when opening the workspace in a terminal.
    fn terminal_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *cx.theme();
        let well = t.glass().well;
        let terminal = settings::get(cx).terminal.as_deref();
        let about: SharedString = match terminal {
            None => {
                "Which terminal to open the workspace in. Leave empty to use the system default."
                    .into()
            }
            Some(term) => format!("Currently: {term}. Press Enter to save.").into(),
        };
        div()
            .flex()
            .items_center()
            .gap(space::X4)
            .px(space::X3)
            .py(space::X2)
            .rounded(radius::MD)
            .bg(well)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(space::X1)
                    .child(
                        div()
                            .type_style(text::BODY)
                            .font_weight(text::MEDIUM)
                            .text_color(t.ink)
                            .child("Terminal"),
                    )
                    .child(
                        div()
                            .type_style(text::SMALL)
                            .text_color(t.muted)
                            .child(about),
                    )
                    .child(
                        div()
                            .px(space::X2)
                            .py(space::X1)
                            .rounded(radius::MD)
                            .border_1()
                            .border_color(t.faint)
                            .type_style(text::BODY)
                            .text_color(t.ink)
                            .child(self.terminal_input.clone()),
                    ),
            )
            .into_any_element()
    }
}

/// One element per diff line, keeping indentation and colouring added, removed
/// and header lines. Diff text is not prose: wrapping it would lose the shape
/// of the patch.
fn diff_lines(text: &str, t: &ui::Theme) -> Vec<AnyElement> {
    text.lines()
        .map(|line| {
            let color = if line.starts_with('+') && !line.starts_with("+++") {
                t.status_active
            } else if line.starts_with('-') && !line.starts_with("---") {
                t.status_unresponsive
            } else if line.starts_with("@@") || line.starts_with("diff ") {
                t.accent
            } else {
                t.ink_soft
            };
            div()
                .w_full()
                .whitespace_nowrap()
                .text_color(color)
                .child(SharedString::from(line.to_string()))
                .into_any_element()
        })
        .collect()
}

/// One element per line, with a small gap for blank lines, so bullet lists and
/// paragraphs keep their shape.
fn paragraphs(text: &str) -> Vec<AnyElement> {
    let mut out = Vec::new();
    let mut gap = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            gap = true;
            continue;
        }
        out.push(
            div()
                .w_full()
                .whitespace_normal()
                .when(gap, |d| d.mt(space::X1_5))
                .child(SharedString::from(line.to_string()))
                .into_any_element(),
        );
        gap = false;
    }
    out
}

/// The body of the project-identity pane. Says what is open, what the file
/// asks for, and that nothing switched on its own.
fn identity_text(q: &model::ProjectQuestion) -> String {
    let short: String = q.proposed_id.chars().take(8).collect();
    match &q.kind {
        model::ProjectQuestionKind::Changed => format!(
            "This folder's .chaos/project.toml now names a different project, {} ({short}…), \
             not {}, the one Chaos Control opened here before.\n\
             {} is still open. Nothing switches until you choose: using the new one shows \
             its channels and history in this folder; a new project starts empty.",
            q.proposed, q.current, q.current
        ),
        model::ProjectQuestionKind::CopiedFrom(path) => format!(
            "This folder's .chaos/project.toml names {} ({short}…), which is open from {path}, \
             and that folder still claims it. So this looks like a copy, and Chaos Control \
             opened a separate project here to keep the two chats apart.\n\
             Use {} here too only if both folders should share one chat on this computer.",
            q.proposed, q.proposed
        ),
        model::ProjectQuestionKind::Imported => format!(
            "Chaos Control kept your channels and history from before projects, but they \
             aren't tied to any folder yet, so this folder opened a fresh, empty #main.\n\
             Use them here and they become this folder's project, named {}. That history can live \
             in one folder only. Start fresh keeps this new project and stops asking here.",
            q.proposed
        ),
    }
}

fn archive_text(q: &model::ProjectArchiveQuestion) -> String {
    format!(
        "Archive \"{}\"? It disappears from the project list, but its chat \
         history and agent roster stay in the database. You can unarchive it \
         anytime from the Archived section of the sidebar. Your files on disk \
         are not touched.",
        q.name
    )
}

fn delete_text(q: &model::ProjectDeleteQuestion) -> String {
    if q.is_last {
        format!(
            "\"{}\" is the last project. Chaos Control keeps at least one project, so it \
             can't be deleted. Create another project first, then delete this one.",
            q.name
        )
    } else {
        format!(
            "Delete \"{}\"? This removes its chat history and agent roster from Chaos Control. \
             Your files on disk are not touched — the folder and its .chaos/project.toml stay \
             exactly as they are. You can reopen the folder later to start a fresh project.",
            q.name
        )
    }
}

fn approval_text(q: &model::ApprovalQuestion) -> String {
    let mut text = format!("{} requests permission for {}.", q.agent, q.action);
    let channel = if q.channel.starts_with('#') || q.channel.starts_with("channel ") {
        q.channel.to_string()
    } else {
        format!("#{}", q.channel)
    };
    text.push_str(&format!("\n\nSource: {} / {}", q.project, channel));
    if let Some(tool) = &q.tool {
        text.push_str(&format!("\n\nTool: {tool}"));
    }
    if let Some(step) = &q.step {
        text.push_str(&format!("\n\nExact step: {step}"));
    }
    if let Some(summary) = &q.summary
        && q.step.as_deref() != Some(summary.as_ref())
    {
        text.push_str(&format!("\n\nRequested operation: {summary}"));
    }
    if let Some(arguments) = &q.arguments {
        text.push_str(&format!("\n\nArguments:\n{arguments}"));
    }
    if q.grantable {
        text.push_str(
            "\n\nAllow once answers this request only. Allow for this session remembers this exact command; the command-family choice remembers a conservative prefix for same-shape commands in this session; Always allow stores an agent-scoped rule. Stored rules are visible and revocable in Settings, deny/ask and protected-path rules still win, and the harness receives a one-time answer. Cancel sends no reply.",
        );
    } else {
        text.push_str(
            "\n\nThis always asks: protected paths and delegated work cannot be remembered as grants. Cancel sends no reply.",
        );
    }
    text
}

fn human_size(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.),
        b => format!("{:.1} MB", b as f64 / (1024. * 1024.)),
    }
}

/// Where the pane goes, horizontally: the left and right edges of the area it
/// may use, and its widest width.
///
/// It stays between docked sidebars (`left_space`/`right_space` are what they
/// take from each edge, sliding with them), centred on the window like the
/// chat column when there is room, and
/// runs a bit wider than the column, as in the mock: column + 160px, at most
/// 1120px. On a narrow window it simply takes the space there is.
pub fn pane_frame(
    viewport: Pixels,
    left_space: Pixels,
    right_space: Pixels,
    column: Pixels,
) -> (Pixels, Pixels, Pixels) {
    let (left, right) = (left_space, right_space);
    let available = (viewport - left - right).max(px(0.));
    let width = (column + px(160.)).min(px(1120.)).min(available);
    // Centred on the window (where the column and the titlebar search are)
    // when that still clears both sidebars.
    let side = left.max(right);
    if viewport - side - side >= width {
        (side, side, width)
    } else {
        (left, right, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{AgentState, Id, sample};

    fn long_message(body: &str) -> PaneContent {
        PaneContent::LongMessage {
            channel: Id(1),
            index: 0,
            message: Message {
                id: Id(99),
                author: Author::Agent(Id(10)),
                sent_at: 1795890000,
                body: Arc::from(body),
                reply_to: None,
                stance: None,
            },
        }
    }

    #[test]
    fn pane_inputs_ignore_agent_presence_changes() {
        let base = sample();
        let mut changed = base.clone();
        if let Some(agent) = changed.agents.first_mut() {
            agent.state = AgentState::Sleeping;
            agent.presence = Some(Arc::from("running tests"));
        }
        let content = long_message("a **long** message");
        let a = ChatStore::new(base);
        let b = ChatStore::new(changed);
        assert_eq!(
            pane_inputs(&a, Some(&content)),
            pane_inputs(&b, Some(&content))
        );

        let settings = PaneContent::Settings;
        assert_eq!(
            pane_inputs(&a, Some(&settings)),
            pane_inputs(&b, Some(&settings))
        );
    }

    #[test]
    fn a_large_message_ignores_repeated_agent_churn() {
        // Stand-in for the long-message profile: a large list with mentions,
        // code and links, while agent presence/status notifications arrive.
        let body =
            "- [ ] @hx **item** with `code` and [a link](https://example.test)\n".repeat(200);
        let content = long_message(&body);
        let store = ChatStore::new(sample());
        let baseline = pane_inputs(&store, Some(&content));
        let mut workspace = sample();
        for i in 0..100 {
            if let Some(agent) = workspace.agents.first_mut() {
                agent.state = if i % 2 == 0 {
                    AgentState::Sleeping
                } else {
                    AgentState::Active
                };
                agent.presence = Some(Arc::from(format!("step {i}")));
            }
            let churned = ChatStore::new(workspace.clone());
            assert_eq!(pane_inputs(&churned, Some(&content)), baseline);
        }

        let parsed = ParsedMarkdown::parse(&body);
        assert_eq!(parsed, ParsedMarkdown::parse(&body));
    }

    #[test]
    fn pane_inputs_follow_the_message_body() {
        let store = ChatStore::new(sample());
        let base = long_message("first body");
        let mut edited = base.clone();
        if let PaneContent::LongMessage { message, .. } = &mut edited {
            message.body = Arc::from("second body");
        }
        assert_ne!(
            pane_inputs(&store, Some(&base)),
            pane_inputs(&store, Some(&edited))
        );
    }

    #[test]
    fn pane_is_wider_than_the_column_when_there_is_room() {
        let (l, r, w) = pane_frame(px(1920.), px(270.), px(332.), px(960.));
        assert_eq!((l, r), (px(332.), px(332.)), "centred under the search");
        assert_eq!(w, px(1120.));
        let (_, _, w) = pane_frame(px(1440.), px(0.), px(0.), px(864.));
        assert_eq!(w, px(1024.));
    }

    #[test]
    fn pane_never_overlaps_docked_sidebars() {
        // Narrow window with the left sidebar pinned: whatever is left over.
        let (l, r, w) = pane_frame(px(760.), px(270.), px(0.), px(720.));
        assert_eq!(l, px(270.));
        assert_eq!(r, px(0.));
        assert_eq!(w, px(490.));
        assert!(l + w + r <= px(760.));
    }

    #[test]
    fn pane_frame_never_goes_negative() {
        let (_, _, w) = pane_frame(px(400.), px(270.), px(332.), px(720.));
        assert_eq!(w, px(0.));
    }

    #[test]
    fn paragraphs_keep_lines_and_drop_blanks() {
        assert_eq!(paragraphs("a\n\nb\n• c").len(), 3);
        assert!(paragraphs("").is_empty());
    }

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MB");
    }

    #[test]
    fn approval_text_shows_the_exact_step_and_grant_choices() {
        let question = model::ApprovalQuestion {
            id: Arc::from("approval-1"),
            agent: Arc::from("bot"),
            action: Arc::from("acp_permission"),
            project: Arc::from("CC"),
            channel: Arc::from("main"),
            tool: Some(Arc::from("Bash")),
            step: Some(Arc::from("command: cargo test")),
            summary: Some(Arc::from("Run tests")),
            arguments: Some(Arc::from(r#"{"command":"cargo test"}"#)),
            grantable: true,
            choices: vec![
                model::ApprovalChoice {
                    id: Arc::from("grant:once"),
                    label: Arc::from("Allow once"),
                },
                model::ApprovalChoice {
                    id: Arc::from("grant:session"),
                    label: Arc::from("Allow for this session"),
                },
                model::ApprovalChoice {
                    id: Arc::from("grant:always"),
                    label: Arc::from("Always allow (Chaos Control rule)"),
                },
            ],
        };
        let text = approval_text(&question);
        assert!(text.contains("Tool: Bash"), "{text}");
        assert!(text.contains("Exact step: command: cargo test"), "{text}");
        assert!(text.contains("Allow for this session"), "{text}");
        assert!(text.contains("one-time answer"), "{text}");
        assert_eq!(
            PaneContent::Approval(question.clone()).actions()[0].label,
            Arc::from("Allow once")
        );

        let protected = model::ApprovalQuestion {
            grantable: false,
            step: Some(Arc::from("paths: /work/.git/hooks/pre-commit")),
            ..question
        };
        let text = approval_text(&protected);
        assert!(text.contains("This always asks"), "{text}");
        assert!(text.contains("delegated work"), "{text}");
    }
}
