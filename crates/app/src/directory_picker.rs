//! "New chat" directory prompt, drawn in the pane layer.
//!
//! STRM-950: New Chat always asks for a directory before creating anything —
//! prefilled with the previously selected one, editable, with a native
//! Browse button. Nothing is created until the user confirms. A first-run
//! user (no project open) picks a folder and lands in a working chat;
//! agents work in the directory the chat chose, never the launch cwd.

use std::{path::PathBuf, time::Instant};

use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Pixels, SharedString, Subscription,
    Window, actions, div, prelude::*,
};
use ui::{
    ActiveTheme, IconName, Pane, TextInput, TextInputEvent, TypeStyleExt, icon,
    tokens::{icon as icons, radius, size, space, text},
};

use crate::store::ChatStore;

actions!(directory_picker, [Dismiss]);

/// Key context for the picker's field (see the bindings in `main.rs`).
pub const KEY_CONTEXT: &str = "DirectoryPicker";

/// How long the pane takes to grow in.
const GROW: std::time::Duration = std::time::Duration::from_millis(140);

pub enum DirectoryPickerEvent {
    /// The user confirmed a folder. The workspace hands it to the store.
    Confirmed(PathBuf),
    /// Closed without confirming; the workspace hands the keyboard back.
    Dismissed,
}

pub struct DirectoryPicker {
    input: Entity<TextInput>,
    open: bool,
    opened_at: Option<Instant>,
    /// Launch mode (STRM-947): confirming opens the folder as a project
    /// instead of creating a chat, and the pane labels say so.
    launch_mode: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DirectoryPickerEvent> for DirectoryPicker {}

impl Focusable for DirectoryPicker {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl DirectoryPicker {
    pub fn new(_store: Entity<ChatStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::new("Folder path", cx));
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event, _window, cx| match event {
                TextInputEvent::Changed => cx.notify(),
                TextInputEvent::Submit => this.confirm(cx),
            }),
        ];
        Self {
            input,
            open: false,
            opened_at: None,
            launch_mode: false,
            _subscriptions: subscriptions,
        }
    }

    /// Opens with the given path prefilled and selected, ready to edit.
    /// New Chat mode: confirming creates a chat in the folder.
    pub fn open(&mut self, prefill: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.launch_mode = false;
        self.open_prefill(prefill, window, cx);
    }

    /// Opens in launch mode (STRM-947): confirming opens the folder as a
    /// project instead of creating a chat.
    pub fn open_for_launch(&mut self, prefill: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.launch_mode = true;
        self.open_prefill(prefill, window, cx);
    }

    pub fn launch_mode(&self) -> bool {
        self.launch_mode
    }

    fn open_prefill(&mut self, prefill: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        self.opened_at = Some(Instant::now());
        let prefill_string: SharedString = prefill.to_string().into();
        let len = prefill.len();
        self.input.update(cx, |i, cx| {
            i.clear(cx);
            if !prefill.is_empty() {
                i.restore_draft_state(prefill_string, 0..len, false, cx);
                i.select_all_text(cx);
            }
        });
        window.focus(&self.input.focus_handle(cx));
        cx.notify();

        // STRM-996: in smoke mode, drive the picker through its normal
        // dismiss/confirm paths with no human at the keyboard.
        if let Some(action) = crate::smoke::picker_action_from_env() {
            match action {
                crate::smoke::PickerAction::Dismiss => {
                    self.close(cx);
                    crate::smoke::mark("picker-dismissed");
                }
                crate::smoke::PickerAction::Confirm(path) => {
                    // Fill the field the way Browse does, then confirm
                    // through the normal path (validation included).
                    self.input.update(cx, |input, cx| {
                        input.clear(cx);
                        let text: SharedString = path.to_string_lossy().to_string().into();
                        input.restore_draft_state(text, 0..0, false, cx);
                    });
                    self.confirm(cx);
                    crate::smoke::mark(&format!("picker-confirmed:{}", path.display()));
                }
            }
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            self.opened_at = None;
            cx.emit(DirectoryPickerEvent::Dismissed);
            cx.notify();
        }
    }

    /// Enter: confirm the current path.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();
        let path = PathBuf::from(text.trim());
        if path.as_os_str().is_empty() {
            return;
        }
        self.open = false;
        self.opened_at = None;
        cx.emit(DirectoryPickerEvent::Confirmed(path));
        cx.notify();
    }

    /// Browse: open the native folder picker and fill the field with the result.
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(if self.launch_mode {
                "Choose a project folder".into()
            } else {
                "Choose a folder for the new chat".into()
            }),
        };
        let receiver = cx.prompt_for_paths(options);
        let input = self.input.clone();
        cx.spawn_in(window, async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = input.update(cx, |i, cx| {
                    i.clear(cx);
                    let s: SharedString = path.to_string_lossy().to_string().into();
                    i.restore_draft_state(s, 0..0, false, cx);
                });
            }
        })
        .detach();
    }

    /// The pane, for the workspace's pane layer, while open.
    pub fn render_pane(
        &mut self,
        max_width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.open {
            return None;
        }
        let t = *cx.theme();
        let progress = self.opened_at.map_or(1., |at| {
            (at.elapsed().as_secs_f32() / GROW.as_secs_f32()).min(1.)
        });
        if progress < 1. {
            window.request_animation_frame();
        }
        let eased = 1. - (1. - progress).powi(3);

        let field = div()
            .w_full()
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(Self::dismiss))
            .child(self.input.clone());

        let header = div()
            .flex()
            .items_center()
            .gap(space::X2)
            .h(size::BUTTON)
            .type_style(text::TITLE)
            .font_weight(text::REGULAR)
            .child(icon(IconName::Plus, icons::MD, t.muted))
            .child(div().flex_1().min_w_0().child(field));

        let browse = div()
            .id("browse-folder")
            .flex()
            .items_center()
            .h(size::ROW)
            .px(space::X3)
            .rounded(radius::MD)
            .type_style(text::SMALL)
            .text_color(t.ink)
            .border_1()
            .border_color(t.line)
            .hover(|s| s.bg(t.hover))
            .child("Browse…")
            .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx)));

        let create = div()
            .id("create-chat")
            .flex()
            .items_center()
            .h(size::ROW)
            .px(space::X3)
            .rounded(radius::MD)
            .type_style(text::SMALL)
            .font_weight(text::MEDIUM)
            .text_color(t.ink)
            .bg(t.selected)
            .hover(|s| s.bg(t.hover))
            .child(if self.launch_mode {
                "Open project"
            } else {
                "Create chat"
            })
            .on_click(cx.listener(|this, _, _window, cx| this.confirm(cx)));

        let cancel = div()
            .id("cancel-new-chat")
            .flex()
            .items_center()
            .h(size::ROW)
            .px(space::X3)
            .rounded(radius::MD)
            .type_style(text::SMALL)
            .text_color(t.muted)
            .hover(|s| s.bg(t.hover))
            .child("Cancel")
            .on_click(cx.listener(|this, _, _window, cx| this.close(cx)));

        let hint = div().type_style(text::CAPTION).text_color(t.muted).child(if self.launch_mode {
            "The project opens in this folder. Agents work here, not where the app was launched."
        } else {
            "The chat is created in this folder. Agents work here, not where the app was launched."
        });

        let actions_row = div()
            .flex()
            .items_center()
            .gap(space::X2)
            .child(browse)
            .child(div().flex_1())
            .child(cancel)
            .child(create);

        let close = cx.entity();
        let pane = Pane::new("directory-picker")
            .anchor_top()
            .progress(eased)
            .max_width(max_width)
            .header(header)
            .on_close(move |_, cx| close.update(cx, |this, cx| this.close(cx)))
            .child(hint)
            .child(actions_row);
        Some(pane.into_any_element())
    }

    fn dismiss(&mut self, _: &Dismiss, _window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
    }
}
