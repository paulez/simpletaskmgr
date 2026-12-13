# Code Size Reduction Plan

Goal: shrink the Rust source (~10.3k lines in `src/`, ~2.9k in `tests/`)
without removing any user-visible feature. Each step below is one commit
once the standard gate passes:
`cargo check && cargo test && cargo clippy --all-targets && cargo fmt --check`.

Current bulk: `usage_graph.rs` (2157), `ui.rs` (1600),
`process_view.rs` (1438), `process.rs` (760), and the three
`*_status.rs` collectors (~670 each).

## Step 0 — Drop the rocm-smi fallback

The sysfs backend (`/sys/class/drm/cardN/device`) is the preferred path and
already covers every host where the AMD GPU tab can show data; the rocm-smi
JSON fallback never fires in practice. Dropping it:

- deletes ~300 lines from `src/gpu_status.rs` (`GpuRunError`,
  `run_with_timeout`, `rocm_fallback_due` + counter, `parse_gpu_json`,
  the rocm spawn path in `read_gpu_card`, rocm tests)
- removes the `serde_json` dependency (nothing else uses it; `serde`/`toml`
  stay for settings)
- simplifies `tests/gpu_tab_gtk.rs` fixtures to sysfs-style
- closes the open item in `doc/SKIPPED_SIMPLIFICATIONS.md`

Trade accepted: on a host where amdgpu sysfs is unreadable but rocm-smi is
installed, the GPU tab now hides instead of showing data.

Expected: **−300 src lines, −1 dependency**.

## Step 1 — Make `usage_graph.rs` data-driven

Replace the per-pane painting (`paint_usage_chart`, `paint_disk_pane`) and
the five near-identical `axis_tick_*` formatters with one renderer driven by
a declarative chart spec (series list, axis config, formatter fn). Split the
file into chart primitives + pane specs. The existing pure-geometry tests are
the safety net.

Expected: **−800 to −1,000 lines**.

## Step 2 — Unify the `*_status.rs` collectors

Post-step-0, `gpu_status.rs` is sysfs scanning + hwmon temp. Fold the shared
shape (sample struct, availability flag, `snapshot()`) into one trait or
generic sampler across cpu/gpu/disk.

Expected: **−400 to −600 lines**.

## Step 3 — Data-driven table columns

`ui.rs` + `process_view.rs` (3038 lines combined) hand-write per-column
callbacks. Define a column spec (header, width, value-format, sort key) with
one generic builder, extending the `cell_label.rs` machinery.

Expected: **−400 to −600 lines**.

## Step 4 — De-duplicate the GTK test harness

Shared `tests/common/` fixture module (app fixture, signal emission, table
inspection) across the four integration test files.

Expected: **−400 to −600 test lines**.

## Net estimate

~10.3k src lines → ~7.5k, one fewer direct dependency.
