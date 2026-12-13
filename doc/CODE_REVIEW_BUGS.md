# Code Review — Bugs & Correctness

Findings from the full-codebase review (2026-06). Each item lists the
suspect location, why it is wrong, and a suggested fix. Items were verified
against the current tree; line numbers refer to `src/` as of the review.

Companion files: [CODE_REVIEW_PERFORMANCE.md](CODE_REVIEW_PERFORMANCE.md),
[CODE_REVIEW_COMPLEXITY.md](CODE_REVIEW_COMPLEXITY.md),
[CODE_REVIEW_PLAN.md](CODE_REVIEW_PLAN.md).

---

## B1. `guest` time is double-counted in system CPU % (accuracy bug)

**Where:** `src/metrics.rs` — `parse_cpu_line` (line 73), used by
`SystemMetrics::sample_cpu` (line 342) and `lifetime_cpu_percent`.

**Why it is wrong:** In `/proc/stat` the kernel's `guest` field is *already
included* in `user`, and `guest_nice` in `nice` (see the field layout comment
at `metrics.rs:68`). `parse_cpu_line` sums all ten fields into `total`, so
guest time is counted twice. Because `used_pct = non_idle / total` and both
numerator and denominator are inflated by the guest amount, the reported
system CPU % is skewed whenever guest time is non-trivial — containers,
nested virt, WSL. `top` ignores guest for exactly this reason.

**Impact:** System-wide CPU % (the "CPU & Memory" pane and its readout) is
over-reported on guest-heavy hosts. The per-process `%CPU` column is
unaffected (`CpuTracker` uses only utime+stime).

**Fix:** Skip fields 8 and 9 (`guest`, `guest_nice`) when building `total`.
Add a unit test pinning the new sum against a fixture line.

---

## B2. `mem_percent_of` divides by zero when `MemTotal == 0`

**Where:** `src/process_list.rs` — `mem_percent_of` (line 289, guarded only
by a `debug_assert!`), called from `refresh_process_list` (line 208) whose
guard is `if let Some(total) = mem_total_kb` (line 204).

**Why it is wrong:** In release builds a zero `MemTotal` makes
`rss / total_kb as f64` produce `inf`/`NaN`, and the Mem% column renders
`inf%`. `metrics::meminfo_used_percent` (line 151) *does* guard
`total == 0`, so the two paths are inconsistent. `MemTotal == 0` does not
occur on real Linux hosts, but the guard is free and the inconsistency is a
latent trap if `read_mem_total_kb` ever returns `Some(0)` from a partial
/proc/meminfo read.

**Fix:** `if let Some(total) = mem_total_kb.filter(|t| *t > 0)` in
`refresh_process_list`; optionally make `mem_percent_of` total-agnostic
(return `None`-able or clamp) and cover with a unit test.

---

## B3. GPU is read twice at startup, and the two reads can disagree

**Where:** `src/ui.rs` — `State::with_settings_path` (lines 191–194):

```rust
let gpu_available = crate::gpu_status::gpu_available();   // read #1
let gpu = gpu_available.then(crate::gpu_status::read_gpu_card).flatten(); // read #2
```

**Why it is wrong:** `gpu_status::gpu_available()` (gpu_status.rs:360) is
itself `read_gpu_card().is_some()`, so on a rocm-smi-backend host the
subprocess is spawned twice at launch. More subtly, `gpu_available` and
`gpu` come from two different samples: if the probe succeeds but the sample
fails (or vice versa) the state is internally inconsistent — the per-tick
carry-forward mostly masks this, but the flag should describe the same
observation as the sample.

**Fix:**
```rust
let gpu = crate::gpu_status::read_gpu_card();
let gpu_available = gpu.is_some();
```
One read, one observation, one subprocess spawn at startup.

---

## B4. Zombie child left behind on rocm-smi timeout

**Where:** `src/gpu_status.rs` — `run_with_timeout` (line 130).

**Why it is wrong:** On timeout the child is killed but never reaped
(`Child::wait` is not called), leaving a zombie entry until the app exits.
Harmless in practice (the app is long-lived or exits soon), but it is a
process-table entry the app created and owns.

**Trade-off:** A blocking `wait()` after SIGKILL could hang on a
D-state child; the current "kill and drop" is a defensible choice.

**Fix (optional):** best-effort non-blocking reap after the kill, or a
comment documenting the deliberate zombie-acceptance. Low priority.

---

## B5. `e.file_name().to_str().unwrap()` panics on non-UTF-8 names

**Where:** `src/gpu_status.rs` line 297 (hwmon temp scan).

**Why it is wrong:** Panics if a directory entry under an hwmon dir has a
non-UTF-8 name. Practically impossible under `/sys`, but the panic path is
free to remove.

**Fix:** `to_string_lossy()` or `filter_map(|e| e.file_name().into_string().ok())`.

---

## B6. `State::kill` EPERM wording over-promises

**Where:** `src/ui.rs` — `describe_failure`.

**Why it is wrong:** The EPERM message asserts "The process is owned by
another user", but EPERM can also arise from other permission paths (e.g.
protected processes, LSM policies). Cosmetic only.

**Fix (optional):** soften to "the signal was refused by the kernel
(errno EPERM)" while keeping the common case spelled out.

---

## Verified intentional — deliberately NOT flagged

The following looked like bugs on first read but are documented design
decisions (see the in-source doc comments and `doc/` files):

- **`CpuTracker` reports `0.0` vs `IoTracker` reports `None` on a
  non-elapsed window** — per-column correctness (integer tick delta sorts on
  `u64`; a rate is `bytes/window`).
- **PID-reuse starttime guard + TOCTOU refusal in `State::kill`** — works as
  designed; the snapshot token comes from the last refresh, which is the
  right identity token to compare against `live_start_time_ticks`.
- **`cell_label` parking-slot scheme and its one-entry leak** — documented,
  defensive, tested.
- **`sample_x` warm-up/settling, `shared_floor_domain` + `MIN_SPAN_BYTES`,
  `auto_domain` clamping temps ≥ 0** — documented and unit-tested.
- **`ProcessView::connect_*` single-callback replacement semantics** — the
  app installs exactly one callback of each kind.
- **`is_physical_disk` prefix exclusion** — correct for real naming schemes
  (whole-disk detection via last-char-alpha holds for `sdaa` too).