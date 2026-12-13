# Code Review — Proposed Change Plan

Priority order for acting on the review findings. Each step is one small,
focused change following the project gate (`cargo check && cargo test &&
cargo clippy --all-targets && cargo fmt --check`), committed immediately
once green. Details and rationale live in the companion docs:

- [CODE_REVIEW_BUGS.md](CODE_REVIEW_BUGS.md) — B1…B6
- [CODE_REVIEW_PERFORMANCE.md](CODE_REVIEW_PERFORMANCE.md) — P1…P6
- [CODE_REVIEW_COMPLEXITY.md](CODE_REVIEW_COMPLEXITY.md) — S1…S6

## Priority order

### Tier 1 — correctness fixes (small diffs, do first)

1. **B1** — drop `guest`/`guest_nice` from `parse_cpu_line`'s total
   (`src/metrics.rs:73`). Real accuracy bug; add a fixture unit test.
2. **B2** — guard `total > 0` in `refresh_process_list`
   (`src/process_list.rs:204`) so `mem_percent_of` can never divide by zero
   in release builds. One-line change.
3. **B3** — collapse the double GPU read in `State::with_settings_path`
   (`src/ui.rs:191`) to a single `read_gpu_card()` observation.

### Tier 2 — the two big performance wins

4. **P1 + P3** — restructure `SystemMetrics` history as an
   `Rc<Vec<Sample>>` snapshot updated once per tick; draw funcs take
   `&[Sample]`. Removes 5 full history clones per tick (and the carry-forward
   clone). One logical change, one commit.
5. **P2** — read `/proc/meminfo` once per tick and pass
   `(mem_total_kb, used_pct)` down; cache `MemTotal` at startup. Unifies the
   two meminfo parses and the existing `mem_max_mb` cache.

### Tier 3 — cleanup (single "tidy" commits)

6. **S1** — remove the redundant trailing `filter_by_user` call in
   `process_list.rs` (keep the early `ruid` bail that skips foreign-row
   reads).
7. **S2 + S3 + S6** — delete the dead `let save = saved;` alias, remove the
   stray root `*_output.txt`/`stderr.txt` artifacts, replace the `65_307`
   magic number with `gdk::enums::Key::Escape`.
8. **S5** — build one `ChartConfig` per `State` instead of per draw.

### Tier 4 — decide, then act or drop

9. **P4** — throttle or off-thread the rocm-smi fallback spawn. Needs a
   decision on approach (throttle vs worker thread) before coding.
10. **P5** — gate `read_cpu_temp_c` on `cpu_sensors_available`. Trivial once
    decided; verify no test depends on the unguarded call.
11. **P6** — `ViewRow::set_item` allocation trim. Micro-opt; only if B1–S5
    leave measurable per-tick cost.
12. **B4, B5, B6, S4** — zombie-on-timeout hardening, non-UTF-8 `to_str`
    panic path, EPERM wording, `doc/**` in `include`. Batch as one low-risk
    commit if desired.

## Not planned (verified intentional)

See the "deliberately NOT flagged" lists in
[CODE_REVIEW_BUGS.md](CODE_REVIEW_BUGS.md) and
[CODE_REVIEW_COMPLEXITY.md](CODE_REVIEW_COMPLEXITY.md): the
`CpuTracker`/`IoTracker` blank-vs-zero divergence, the PID-reuse starttime
guard, the `cell_label` parking scheme, the sort-kick no-op, and the
chart domain/mapping choices are all documented design decisions.

## Status (implemented)

All tiers are done, each step committed individually as it passed the
gate:

- **Tier 1** — B1, B2, B3: done.
- **Tier 2** — P1+P3 (history served as a borrowed `&[Sample]` slice,
  carry-forward by reference: zero history clones per tick) and P2 (one
  `/proc/meminfo` read per tick; `MemTotal` cached in `ProcessList`):
  done.
- **Tier 3** — S1, S2, S3, S6, S5: done.
- **Tier 4** — P4: **throttled** (decision: `ROCSMI_FALLBACK_EVERY = 4`
  fallback-needing ticks per `rocm-smi` spawn, first attempt always
  allowed so startup detection is unaffected; carry-forward fills the
  gaps). P5: done (temp read gated on `cpu_sensors_available`, passed
  into `push_sample` like `gpu`/`mem`). **P6 deferred** (micro-opt; the
  per-tick allocation hotspots it targeted are gone — revisit only if a
  profile shows row updates dominating). B4/B5/B6/S4: done as one batch.