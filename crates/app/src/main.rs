//! Chaos Control: a group chat for a project's AI agents and the people running it.

mod agents;
mod agents_file;
mod alert;
mod chats;
mod composer;
mod conversation;
mod debug;
mod directory_picker;
#[cfg(target_os = "macos")]
mod dock;
mod instance;
mod lifecycle_controls;
mod lifecycle_runtime;
mod markdown;
mod mention_highlight;
mod model_picker;
mod pane_host;
mod panels;
mod profile;
mod project;
mod project_context;
mod recents;
mod refused;
mod right_sidebar;
mod search;
mod settings;
mod sidebar;
mod smoke;
mod store;
mod terminal;
mod titlebar;
mod toast;
mod workspace;

use gpui::{
    App, Application, Bounds, ClipboardItem, KeyBinding, TitlebarOptions, WindowBounds,
    WindowDecorations, WindowOptions, actions, point, prelude::*, px, size,
};

actions!(
    chaos_control,
    [Quit, RevealLogFolder, CopyRecentLogs, OpenInTerminal]
);

fn main() {
    // `chaos-control mcp-bridge`: the stdio MCP server agents start when they
    // can't take our chat tools over HTTP. URL and token arrive in the env.
    if std::env::args().nth(1).as_deref() == Some("mcp-bridge") {
        if let Err(err) = chaos_core::mcp::bridge_main() {
            chaos_log::log(
                chaos_log::Level::Error,
                "mcp",
                format!("chaos-control mcp-bridge: {err}"),
            );
            std::process::exit(1);
        }
        return;
    }
    // Acquire instance lock early to avoid polluting session state with a duplicate launch.
    let instance_lock = match instance::acquire(&agents::data_dir()) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("another Chaos Control instance is already running");
            return;
        }
        Err(error) => {
            eprintln!("could not acquire the app instance lock: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = instance::ignore_terminal_hangup() {
        eprintln!("could not detach from terminal hangup: {error}");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().collect();
    let no_color = args.iter().any(|a| a == "--no-color");
    let verbose = args.iter().any(|a| a == "--verbose" || a == "-v");
    let quiet = args.iter().any(|a| a == "--quiet" || a == "-q");
    let log_level = args
        .iter()
        .position(|a| a == "--log-level")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| chaos_log::Verbosity::parse(v));
    let log_file = args
        .iter()
        .position(|a| a == "--log-file")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);
    debug::init(debug::Init {
        no_color_flag: no_color,
        verbose,
        quiet,
        log_level,
        log_file,
    });
    debug::log(debug::Level::Info, "startup", "Chaos Control CLI starting");
    debug::log(
        debug::Level::Info,
        "startup",
        "Loading configuration/runtime...",
    );
    let _instance_lock = instance_lock;
    // The agent runtime, when a harness is installed or an agents.json
    // exists (see agents.rs).
    let core = agents::start();

    // STRM-996: env-gated smoke mode for the packaged-app startup smoke
    // test; off unless CHAOS_CONTROL_SMOKE=1.
    let smoke = smoke::SmokeConfig::from_env();

    Application::new()
        .with_assets(ui::Assets)
        .run(|cx: &mut App| {
            if let Err(err) = ui::load_fonts(cx) {
                debug::log(
                    debug::Level::Error,
                    "ui",
                    format!("could not load bundled fonts: {err:#}"),
                );
            }
            ui::init(cx);
            settings::init(cx);

            cx.on_app_quit(|_cx| async {
                debug::log(debug::Level::Info, "shutdown", "application quitting");
                debug::shutdown();
            })
            .detach();

            cx.on_action(|_: &RevealLogFolder, _cx| reveal_log_folder());
            cx.on_action(|_: &CopyRecentLogs, cx| copy_recent_logs(cx));
            cx.set_menus(vec![gpui::Menu {
                name: "Chaos Control".into(),
                items: vec![
                    gpui::MenuItem::action("Reveal Log Folder", RevealLogFolder),
                    gpui::MenuItem::action("Copy Recent Log Lines", CopyRecentLogs),
                    gpui::MenuItem::separator(),
                    gpui::MenuItem::action("Quit Chaos Control", Quit),
                ],
            }]);
            // Shortcuts stay conventional (see "Shortcuts" in ARCHITECTURE.md): a
            // combo people already know keeps its usual meaning here.
            cx.bind_keys([
                KeyBinding::new("secondary-q", Quit, None),
                // Plain cmd/ctrl-[ and ] stay free for back/forward through
                // channel history; cmd/ctrl-B stays free for bold in the composer.
                KeyBinding::new("secondary-alt-[", panels::ToggleLeftSidebar, None),
                KeyBinding::new("secondary-alt-]", panels::ToggleRightSidebar, None),
                // TODO: cmd/ctrl-F and ctrl-shift-P will focus the bar too once it
                // doubles as the command palette. Reserved, not bound yet.
                KeyBinding::new("secondary-k", search::FocusSearch, None),
                // GPUI does not bind Tab to focus traversal by default, so we
                // do: Tab / Shift-Tab walk the window's tab stops (handled at
                // the workspace root). Bound under the `Workspace` context,
                // not globally: a no-context binding outranks contextual ones
                // in GPUI's keymap and would shadow the composer's Tab. Here
                // AcceptSuggestion (deeper `Composer` context) runs first and
                // only propagates to traversal when no suggestion is open.
                KeyBinding::new("tab", workspace::FocusNext, Some(workspace::KEY_CONTEXT)),
                KeyBinding::new(
                    "shift-tab",
                    workspace::FocusPrev,
                    Some(workspace::KEY_CONTEXT),
                ),
                KeyBinding::new("secondary-alt-t", OpenInTerminal, None),
                KeyBinding::new("down", search::SelectNext, Some(search::KEY_CONTEXT)),
                KeyBinding::new("up", search::SelectPrevious, Some(search::KEY_CONTEXT)),
                KeyBinding::new("escape", search::Dismiss, Some(search::KEY_CONTEXT)),
                KeyBinding::new(
                    "down",
                    model_picker::SelectNext,
                    Some(model_picker::KEY_CONTEXT),
                ),
                KeyBinding::new(
                    "up",
                    model_picker::SelectPrevious,
                    Some(model_picker::KEY_CONTEXT),
                ),
                KeyBinding::new(
                    "escape",
                    model_picker::Dismiss,
                    Some(model_picker::KEY_CONTEXT),
                ),
                KeyBinding::new(
                    "escape",
                    directory_picker::Dismiss,
                    Some(directory_picker::KEY_CONTEXT),
                ),
            ]);
            cx.bind_keys(composer::bindings());
            // The menu bar item is disabled for now (see tray.rs).
            #[cfg(target_os = "macos")]
            dock::init();

            let core = match core {
                Ok(core) => {
                    match &core {
                        Some(_) => {
                            debug::log(debug::Level::Success, "startup", "agent runtime attached")
                        }
                        None => debug::log(
                            debug::Level::Info,
                            "startup",
                            "no agent runtime (no project/agents configured)",
                        ),
                    }
                    core
                }
                Err(e) => {
                    debug::log(debug::Level::Error, "startup", format!("{e}"));
                    refused::open(e.to_string().into(), cx);
                    // No store exists on this path, so quit directly.
                    cx.on_action(|_: &Quit, cx| cx.quit());
                    return;
                }
            };
            let mut workspace = model::sample();
            if let Some(count) = demo_count("CHAOS_DEMO_CHANNELS") {
                workspace.channels.extend(model::demo_channels(count));
            }
            let store = cx.new(|_| store::ChatStore::new(workspace));
            match core {
                Some(link) => store.update(cx, |store, cx| store.attach_core(link, cx)),
                None => store.update(cx, |store, cx| store.load_sample_history(cx)),
            }
            // #207: quit runs the core's graceful shutdown first, so the
            // per-step shutdown lines land between "quit requested" and
            // "application quitting"; without a runtime it quits at once.
            let quitting = std::rc::Rc::new(std::cell::Cell::new(false));
            let quit_store = store.clone();
            let quit_flag = quitting.clone();
            cx.on_action(move |_: &Quit, cx| {
                debug::log(debug::Level::Info, "shutdown", "quit requested");
                quit_gracefully(&quit_store, &quit_flag, cx);
            });
            let quit_store = store.clone();
            cx.on_window_closed(move |cx| {
                if cx.windows().is_empty() {
                    debug::log(
                        debug::Level::Info,
                        "shutdown",
                        "last window closed; quitting",
                    );
                    quit_gracefully(&quit_store, &quitting, cx);
                }
            })
            .detach();
            if let Some(count) = demo_count("CHAOS_DEMO_MESSAGES") {
                store.update(cx, |store, cx| store.load_demo_history(count, cx));
            }

            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(760.), px(520.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Chaos Control".into()),
                    // macOS: draw our own titlebar under the native traffic lights,
                    // vertically centred on the 52px bar.
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(18.), px(19.))),
                }),
                // Linux: ask for client-side decorations so the titlebar is ours there too.
                // The compositor may still insist on server decorations; the view adapts.
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some("chaos-control".into()),
                ..Default::default()
            };

            let opened = cx.open_window(options, |window, cx| {
                cx.new(|cx| workspace::Workspace::new(store.clone(), window, cx))
            });
            match opened {
                Ok(_) => {
                    debug::log(debug::Level::Success, "startup", "window opened");
                    cx.activate(true);
                    if let Some(smoke) = smoke {
                        // STRM-996: explicit marker for the smoke harness,
                        // then a clean self-quit after the picker action and
                        // any project open have had time to settle.
                        smoke::mark("startup-window-opened");
                        cx.spawn(async move |cx| {
                            cx.background_executor().timer(smoke.quit_delay).await;
                            let _ = cx.update(|cx| cx.quit());
                        })
                        .detach();
                    }
                }
                Err(err) => {
                    debug::log(
                        debug::Level::Error,
                        "ui",
                        format!("could not open a window: {err:#}"),
                    );
                    cx.quit();
                }
            }
        });
}

/// `CHAOS_DEMO_MESSAGES=100000` fills #main with synthetic history, for checking
/// that scrolling stays smooth with very large channels. `CHAOS_DEMO_CHANNELS=12`
/// adds sample issue channels, for checking the sidebar's list as it grows.
/// Quits through the core's graceful shutdown when a runtime is attached
/// (#207): awaits `Core::shutdown` — whose per-step count lines land between
/// "quit requested" and "application quitting" — before `cx.quit()`. Quitting
/// then waits for session close and cleanup, bounded by the existing
/// timeouts. Without a runtime it quits immediately, and repeated quit
/// requests are ignored once one is in flight — the ignore is logged, so
/// a repeat request stays visible in the shutdown trace instead of
/// reading as silence.
fn quit_gracefully(
    store: &gpui::Entity<store::ChatStore>,
    quitting: &std::rc::Rc<std::cell::Cell<bool>>,
    cx: &mut App,
) {
    if quitting.replace(true) {
        debug::log(
            debug::Level::Info,
            "shutdown",
            "repeated quit request ignored; one is already in flight",
        );
        return;
    }
    match store.read(cx).core_handle() {
        Some(core) => {
            cx.spawn(async move |cx| {
                core.shutdown().await;
                let _ = cx.update(|cx| cx.quit());
            })
            .detach();
        }
        None => cx.quit(),
    }
}

/// Menu/command: reveal the log folder in the OS file manager.
fn reveal_log_folder() {
    match debug::log_dir() {
        Some(dir) => {
            let _ = std::fs::create_dir_all(&dir);
            debug::log(
                debug::Level::Info,
                "app",
                format!("revealing log folder {}", dir.display()),
            );
            if let Err(e) = open::that(&dir) {
                debug::log(
                    debug::Level::Error,
                    "app",
                    format!("could not open log folder {}: {e}", dir.display()),
                );
            }
        }
        None => debug::log(
            debug::Level::Warn,
            "app",
            "no log folder (logger not initialised)",
        ),
    }
}

/// Menu/command: copy recent (redacted) log lines for a bug report.
fn copy_recent_logs(cx: &mut App) {
    let lines = debug::recent_lines(500);
    let text = if lines.is_empty() {
        "(no recent log lines)".to_string()
    } else {
        lines.join("\n")
    };
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    debug::log(
        debug::Level::Info,
        "app",
        format!("copied {} recent log lines to clipboard", lines.len()),
    );
}

fn demo_count(var: &str) -> Option<usize> {
    std::env::var(var).ok()?.parse().ok().filter(|n| *n > 0)
}
