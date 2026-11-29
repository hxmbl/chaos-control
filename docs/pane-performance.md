# Pane performance profiling (STRM-788)

The pane keeps two cheap, process-wide counters in `crates/app/src/pane_host.rs`:

- `pane_render_metrics().0` — calls to `PaneHost::render_overlay` (one per frame
  while the pane is open or animating).
- `pane_render_metrics().1` — Markdown parse invocations. A parse happens only
  when the displayed long-message text changes; theme and text-style changes
  rebuild elements but reuse the parsed event stream.

`reset_pane_render_metrics()` is available in test builds for repeatable runs.

## Repeatable procedure

1. Build a debug binary from this checkout.
2. Open a long message in the glass pane containing lists, a table, a fenced
   code block and several `@mentions`.
3. Record both counters, then leave the pane open for 10 seconds while agents
   post status changes, reactions and read receipts. Record them again.
   The render count should stay flat (animation frames aside); the parse count
   must not move.
4. Toggle the window appearance (light/dark) and resize the window. The parse
   count must still be flat; the rendering should pick up the new theme and
   text style on the next frame.
5. Edit or reopen the message so its body changes. The parse count should
   increase by one for the new text, then stay flat again.
6. For frame time, run the same scenario under Instruments (Time Profiler) or
   `cargo flamegraph`, sampling the UI thread. Compare with the pane closed and
   with a build before the observer/caching change.

The counters tell you whether a frame had any pane work to do; a profiler is
still needed for absolute frame times. The unit tests
`pane_host::tests::a_large_message_ignores_repeated_agent_churn` and
`markdown::tests::a_cached_parse_matches_a_fresh_parse_of_the_same_text`
cover the same input shapes without a window.
