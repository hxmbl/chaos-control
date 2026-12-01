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

## Measured: parse cache (headless)

The ignored test `markdown::tests::profile_fresh_parse_vs_cached_events`
compares, per render:

- **parse** — `ParsedMarkdown::parse` only;
- **fresh** — the old path, a fresh parse plus element build;
- **cached** — one cached parse, then a borrow-only replay plus element build.

Run it with:

```sh
cargo test -p chaos-control --release \
  profile_fresh_parse_vs_cached_events -- --ignored --nocapture
```

Result on 2026-11-30 (release build, macOS, best of 3 rounds):

| Markdown size | parse | fresh (parse + render) | cached (events + render) |
| --- | --- | --- | --- |
| 4.8 KB (20 blocks) | 0.12 ms | 1.83 ms | 2.34 ms |
| 48 KB (200 blocks) | 1.32 ms | 24.17 ms | 22.84 ms |

Run-to-run numbers vary by roughly 10%; the ratios are what matter.

Two things follow. Element construction, not parsing, dominates a pane frame,
so the invalidating-observer change is the big win: unrelated store events now
cause **zero** pane renders instead of one each. On genuinely long messages the
cached parse also saves a measurable slice (~5–7% at 48 KB); on short messages it
is neutral or slightly worse, because replaying separately allocated event
strings costs more than the small parse it saves. The cache is kept because the
pane's problematic case is the
long message, and because it lets the parse counter prove no re-parse happened.

The old observer cannot be A/B'd in this headless environment; the before/after
for invalidation is established by code path (`pane_inputs` equality) plus
`a_large_message_ignores_repeated_agent_churn`, not by frame time. A desktop
build should still run the procedure above and the profiler step for absolute
numbers.
