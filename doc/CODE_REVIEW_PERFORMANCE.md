# Code Review — Performance & Optimization

Findings from the full-codebase review (2026-06). Ordered by expected
impact. Line numbers refer to `src/` as of the review.

Companion files: [CODE_REVIEW_BUGS.md](CODE_REVIEW_BUGS.md),
[CODE_REVIEW_COMPLEXITY.md](CODE_REVIEW_COMPLEXITY.md),
[CODE_REVIEW_PLAN.md](CODE_REVIEW_PLAN.md).

---

## P1. `SystemMetrics::history()` clones the whole ring buffer per pane draw

**Where:** `src/metrics.rs` — `history()` (line 262); called from every
pane's draw func in `src/ui.rs` — `build_graph_pane` (line 540).

**What happens:** Each `queue_draw` of each pane calls `history()`, which
clones up to `MAX_HISTORY` (120) `Sample`s, and each `Sample` owns a
`Vec<DiskSample>` (an allocation per sample). With the CPU, Freq/Temp,
GPU×2 and Disk×2 panes that is **five full clones of the history per tick**,
plus every resize/scroll redraw. This is the largest per-tick allocation
hotspot found in the review.

**Fix:** Keep the history snapshot as an `Rc<Vec<Sample>>` (or
`Arc<[Sample]>`) updated once per tick in `State::refresh`, and hand
`&[Sample]` to the draw funcs. Clone-on-write: the draw side never mutates,
so one clone per tick replaces N per tick.

---

## P2. `/proc/meminfo` is read twice per tick

**Where:** `src/process_list.rs` — `read_mem_total_kb()` (line 113, every
tick) and `src/metrics.rs` — `sample_mem` (line 372, every tick, reads the
whole file again for the used-%).

**What happens:** Two full reads + parses of `/proc/meminfo` per refresh
tick. `MemTotal` is static for the life of the host; the used-% is a
different parse of the same file.

**Fix:** Read meminfo **once** per tick (or once at startup for `MemTotal`)
in `State::refresh` and pass `(mem_total_kb, used_pct)` down to
`refresh_process_list` and `push_sample`. `State` already caches
`mem_max_mb` for the chart axis — same data, different parse; unify.

---

## P3. `push_sample` carry-forward clones the whole previous sample

**Where:** `src/metrics.rs` — `push_sample` (line 294) via `latest()`
(line 338).

**What happens:** Every tick clones the previous `Sample` in full (six
scalars + the disks `Vec`) just to carry forward the `None` GPU/freq/temp
fields. Small, but it is one avoidable allocation per tick on every host.

**Fix:** Carry forward only the scalar fields, or restructure the history as
in P1 so the "previous sample" is a borrowed reference.

---

## P4. rocm-smi fallback spawns a blocking subprocess on the main thread

**Where:** `src/gpu_status.rs` — `read_rocm_smi` (line 317) via
`read_gpu_card` (line 307), called every tick from `State::refresh_gpu`
(`src/ui.rs` line 278).

**What happens:** On an AMD host where the sysfs backend lacks
`gpu_busy_percent` (older kernels), `read_gpu_card` falls back to spawning
`rocm-smi` **every tick** (0.5–3 s apart). Each spawn blocks the GTK main
loop for the tool's full runtime (bounded at 2 s by `run_with_timeout`),
causing visible stutter. The throttled re-probe path
(`GPU_REPROBE_EVERY_TICKS`, `ui.rs:124`) has the same shape while the card
is asleep — that cadence is documented as intentional, so only the
*success-path fallback rate* is worth revisiting here.

**Options:** throttle the rocm-smi fallback (e.g. every N ticks, or only
while its pane is visible); or move GPU sampling off the main thread and
post results back. The sysfs-preferred path stays as-is (instant, no
subprocess).

---

## P5. `read_cpu_temp_c()` runs every tick even with no CPU hwmon sensor

**Where:** `src/cpu_status.rs` — `read_cpu_temp_c` (line 273), called every
tick from `SystemMetrics::push_sample` (`src/metrics.rs` line 307).

**What happens:** On VMs/containers where `cpu_sensors_available` is false
(the Freq/Temp pane is hidden — `cpu_graph_row_panes`, `ui.rs`), the app
still walks `/sys/class/hwmon` and reads every `name` file per tick to find
a sensor that cannot exist.

**Fix:** Gate the call on the already-computed `cpu_sensors_available`
flag; sample temp only when at least one source is readable.

---

## P6. `ViewRow::set_item` allocates per row per tick

**Where:** `src/process_view.rs` — `ViewRow::set_item` (the changed-column
detection builds a `Vec<(&str, bool)>`, then filter/map/collects it).

**What happens:** With hundreds of rows refreshed every 0.5–3 s this is
measurable but small — a heap allocation per row per tick.

**Fix (micro):** a fixed-size array of the eight column keys, or an enum
bitmask of changed columns, avoids the `Vec` traffic. Take it or leave it.

---

## Notes — reviewed and deliberately left alone

- `ProcessView::update` builds three collections (`HashMap`, `order` Vec,
  `want` HashSet) per tick; the structures earn their keep (in-place update,
  stable order, membership diff) — see `doc/PROCESS_LIST_VIEW_SPEC.md`.
- The per-tick `/proc/[pid]` walk dominates everything above on large
  process tables; the early `ruid` bail (`process_list.rs:150`) already
  mirrors `top`'s readproc optimisation.
- `CpuTracker`/`IoTracker` HashMap growth for dead PIDs is bounded in
  practice: baselines are keyed by PID and overwritten on reuse; the
  documented blank-vs-zero divergence is a correctness decision, not perf.