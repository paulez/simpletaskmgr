# Code Review — Unneeded Complexity & Cleanup

Findings from the full-codebase review (2026-06). These are simplification
candidates, not bugs. Each item says what to remove/collapse and why the
current form is redundant. Line numbers refer to `src/` as of the review.

Companion files: [CODE_REVIEW_BUGS.md](CODE_REVIEW_BUGS.md),
[CODE_REVIEW_PERFORMANCE.md](CODE_REVIEW_PERFORMANCE.md),
[CODE_REVIEW_PLAN.md](CODE_REVIEW_PLAN.md).

---

## S1. Double user filtering in `refresh_process_list`

**Where:** `src/process_list.rs` — the `filter_map` closure applies the
`ruid` check in the `!want_all` branch (comment at line 150), and then
`filter_by_user` runs over the result (line 269).

**Why it is redundant:** `filter_by_user` is a guaranteed no-op in both
branches: with `show_all` it returns the input unchanged; without it, every
row already passed the same `ruid` check. Two mechanisms for one rule.

**Fix:** keep exactly one. The early bail inside `filter_map` is the more
valuable one (it skips the `stat`/`status`/`io` reads for foreign rows — the
`top`-style optimisation), so drop the trailing `filter_by_user` call, or
keep `filter_by_user` and remove the early check (losing the read-skipping
win). Recommend: keep the early bail, delete the trailing call and the
now-unneeded function (its unit tests move or go).

---

## S2. Dead copy `let save = saved;` in `ProcessView::update`

**Where:** `src/process_view.rs` line 1349.

**Why it is redundant:** a no-op alias inside the scroll-restore block.

**Fix:** delete the line; use `saved` directly.

---

## S3. Stray root artifacts

**Where:** repo root — `all_tests_output.txt`, `test_output.txt`,
`stderr.txt` (all already git-ignored; they contain stale compiler warnings
from older builds).

**Fix:** delete them (or move to a `scratch/` dir that is ignored). While
there, confirm `.gitignore` covers `generated_docs/`, `dist/`,
`screenshots/`, `target/` consistently.

---

## S4. `Cargo.toml` `include` omits `doc/**`

**Where:** `Cargo.toml` lines 11–18.

**Why it matters:** rustdoc comments in `src/` reference `doc/…` paths as
plain text (e.g. "see `doc/PROCESS_LIST_VIEW_SPEC.md`"); a `cargo package`
consumer gets dangling references. docs.rs would not render them as links
anyway, but the package should at least be self-consistent.

**Fix:** add `"doc/**"` to `include` (cheap), or accept the dangling plain
text references. Low priority; decide once.

---

## S5. Duplicated chart constants

**Where:** `src/ui.rs` — `build_graph_pane` constructs `ChartConfig`
inline per draw (line 540–548) with a hardcoded `fill: 7`, while
`ChartConfig::default()` exists with the same values and
`SystemMetrics::MAX_HISTORY` is referenced for `capacity`.

**Why it is redundant:** the config is immutable for the session; building
it per draw duplicates the defaults and invites drift (e.g. someone changes
`MAX_HISTORY` but not the inline `fill`).

**Fix:** build one `ChartConfig` per `State` (or per window) and clone/pass
it to the draw funcs. Pin `fill` against `MAX_HISTORY`/interval in a test if
the relationship matters.

---

## S6. Magic key constant `65_307` for Escape

**Where:** `src/ui.rs` line 943 (`keyval.into_glib() == 65_307`).

**Fix:** use `gdk::enums::Key::Escape` (or a named const with a pointer to
the gtk4 source) so the value is self-documenting and version-checked.
Trivial.

---

## Reviewed and deliberately kept

- `cell_label`'s thread-local parking scheme — necessary because GTK recycles
  `Label`s and dropping the Rust handle does not disconnect the C-side
  binding; documented and tested.
- `ProcessView::update`'s three-collection bookkeeping (`HashMap`, `order`,
  `want`) — each structure earns its keep; see
  `doc/PROCESS_LIST_VIEW_SPEC.md`.
- `usage_graph::sample_x`'s two-stage warm-up/settling mapping and
  `shared_floor_domain` — documented, unit-tested, intentional.
- `ProcessView::connect_*` replace-on-connect semantics — the app installs
  exactly one callback of each kind; a multi-callback emitter would be
  unused complexity.
- `run_with_timeout`'s kill-and-drop on timeout (zombie acceptance) — see
  [CODE_REVIEW_BUGS.md](CODE_REVIEW_BUGS.md) B4 for the trade-off.