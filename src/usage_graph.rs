//! The cairo-painted usage charts (CPU, memory, frequency/temperature,
//! disk, GPU) with their series colours and legends.

use cairo::Context;

use crate::disk_status::DiskSample;
use crate::metrics::Sample;

/// Normalizes an `(r, g, b)` value in `0–255` to `0–1` for cairo drawing.
fn rgb_to_f64(rgb: (u8, u8, u8)) -> (f64, f64, f64) {
    (
        rgb.0 as f64 / 255.0,
        rgb.1 as f64 / 255.0,
        rgb.2 as f64 / 255.0,
    )
}

/// RGB triplet in `0–1` (cairo convention), used for legend text; callers pass
/// the theme foreground so labels read on light and dark themes.
pub type Rgba = (f64, f64, f64);

/// Fixed 0–255 RGB palette every series draws from, ordered so neighbours
/// contrast. All series colours come from [`palette_color`] of a fixed index,
/// so line, axis tick, and legend swatch agree by construction.
pub const PALETTE: [(u8, u8, u8); 8] = [
    (76, 175, 80),  // green
    (33, 150, 243), // blue
    (229, 57, 53),  // red
    (171, 71, 189), // purple
    (255, 152, 0),  // amber
    (0, 150, 136),  // teal
    (233, 30, 99),  // pink
    (255, 87, 34),  // orange
];

/// Conventional palette indices per named metric series, so a bare number at
/// the use site reads as a word. Green — system CPU%.
pub const SERIES_CPU: usize = 0;
/// Blue — memory used%.
pub const SERIES_MEM: usize = 1;
/// Red — CPU temperature.
pub const SERIES_TEMP: usize = 2;
/// Purple — CPU frequency.
pub const SERIES_FREQ: usize = 3;

/// Colour of the `index`-th item: [`PALETTE`] wrapped by length, so items
/// beyond the palette reuse colours and nothing is out of range.
pub fn palette_color(index: usize) -> (u8, u8, u8) {
    PALETTE[index % PALETTE.len()]
}
/// Translucent fill alpha, so overlapping areas read as distinct bands.
pub const FILL_ALPHA: f64 = 0.22;
/// Series line width in px (thicker than a hairline so a low trace still
/// reads as a curve).
pub const LINE_WIDTH: f64 = 2.5;
/// Radius of the "latest sample" marker dot, in px.
pub const DOT_RADIUS: f64 = 2.5;
const GRID_ALPHA: f64 = 0.28;
const GRID_RGB: (f64, f64, f64) = (0.55, 0.55, 0.55);
const BASELINE_RGB: (f64, f64, f64) = (0.42, 0.42, 0.42);

/// Fraction of the measured span padded at both ends of an auto-scaled sensor
/// axis, so the trace does not hug the plot edges.
const AUTO_DOMAIN_PAD: f64 = 0.10;
/// Minimum span (°C) the auto-scaled temperature axis shows, so a near-constant
/// reading does not collapse into a flat line.
const TEMP_MIN_SPAN: f64 = 15.0;
/// Minimum span (MHz) of the auto-scaled frequency axis.
const FREQ_MIN_SPAN: f64 = 500.0;

/// Vertical padding above the plot, reserved for the topmost tick label. (Pane
/// titles are GTK labels in `ui.rs`, so they cost no cairo pixels.)
pub const TOP_PAD: f64 = 14.0;
/// Whitespace between a label gutter and the plot boundary.
pub const GUTTER_PAD: f64 = 4.0;
/// Bottom band for the per-disk legend (one line of 10 pt text + margins).
pub const LEGEND_PAD: f64 = 20.0;
/// Baseline offset from a tick row, to keep the first/last tick on-canvas.
const TICK_BASELINE: f64 = 3.0;

/// Index ranges of the maximal contiguous stretches of `Some` in `values`; the
/// painter draws each run as one connected path and leaves `None` gaps blank.
fn iter_some_runs(values: &[Option<f64>]) -> Vec<std::ops::Range<usize>> {
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    for (i, v) in values.iter().enumerate() {
        let active = start.is_some();
        if v.is_some() {
            if !active {
                start = Some(i);
            }
        } else if active {
            runs.push(start.take().unwrap()..i);
        }
    }
    if let Some(s) = start {
        runs.push(s..values.len());
    }
    runs
}

/// X offset (px) of the i-th of `n` samples (0 = oldest) in a plot of width `w`.
///
/// Two phases, continuous at the boundary: during warm-up (`n <= fill`) the plot
/// is left-anchored and the newest sample reaches `w` only when `fill` samples
/// have arrived; afterwards (`n > fill`) it is right-anchored and the slot
/// spacing eases from `w / (fill - 1)` to `w / (capacity - 1)` as the window
/// stretches from `fill` to `capacity` samples, then scrolls.
///
/// Samples that have scrolled off the left edge report a **negative** x: the
/// painter clips them to the plot rectangle and must not clamp them to `x = 0`,
/// which would stack the whole stale history into one vertical line.
pub fn sample_x(i: usize, n: usize, fill: usize, capacity: usize, w: f64) -> f64 {
    if n == 0 {
        return 0.0;
    }
    let i = i.min(n - 1);
    let fill = fill.max(2);
    // The steady window is never narrower than the warm-up window.
    let capacity = capacity.max(fill).max(2);
    let warm_slot = w / (fill - 1) as f64;
    let steady_slot = w / (capacity - 1) as f64;
    if n <= fill {
        // Warm-up: left-anchored; the newest sample lands on the right edge
        // exactly when `fill` samples have arrived (the pane is "full").
        return (i as f64 * warm_slot).clamp(0.0, w.max(0.0));
    }
    // Settle + scroll: right-anchored; the slot eases warm -> steady as the
    // window stretches from `fill` to `capacity` samples, then holds steady.
    let ramp = (capacity - fill).max(1);
    let t = ((n - fill) as f64 / ramp as f64).clamp(0.0, 1.0);
    let slot = warm_slot + t * (steady_slot - warm_slot);
    let steps_back = (n - 1 - i) as f64;
    // No low clamp: once a sample's slot offset exceeds `w` it has scrolled off
    // the left edge and reports a negative x. The painter (`draw_series`) clips
    // the series to the plot rectangle and so discards these; clamping them to
    // `0.0` here would instead stack the whole stale history into a vertical
    // line at the left edge.
    w - steps_back * slot
}

/// Maps `value` in the band `(min, max)` to a normalized y position (0..=1,
/// `max` at the top). Clamped to the band; a degenerate `min >= max` maps
/// everything to the bottom instead of dividing by zero.
pub fn frac_range(value: f64, min: f64, max: f64) -> f64 {
    if max <= min {
        return 1.0;
    }
    1.0 - ((value - min) / (max - min)).clamp(0.0, 1.0)
}

/// Auto-scaled `(min, max)` domain for a sensor axis (°C or MHz), zoomed to the
/// band the samples actually span so a 50–85 °C trace fills the pane height.
/// All-`None` samples return `fallback` verbatim; the span is floored at
/// `min_span` (widened symmetrically, so a constant reading is a band not a dot)
/// and then padded by `pad_frac * span`. Always returns `max > min`.
pub fn auto_domain(
    values: &[Option<f64>],
    fallback: (f64, f64),
    min_span: f64,
    pad_frac: f64,
) -> (f64, f64) {
    // The floor applies only when the measured band is narrower than the floor;
    // the band is then widened around the measured extremes.
    let (measured_min, measured_max) = {
        let mut lo: Option<f64> = None;
        let mut hi: Option<f64> = None;
        for x in values.iter().flatten() {
            lo = Some(lo.map_or(*x, |p| p.min(*x)));
            hi = Some(hi.map_or(*x, |p| p.max(*x)));
        }
        match (lo, hi) {
            (Some(l), Some(h)) => (l, h),
            _ => return fallback,
        }
    };

    let (lo, hi) = {
        let width = (measured_max - measured_min).max(0.0).max(min_span);
        // Center the `min_span`-wide band on the measured midpoint so the floor
        // widens the band symmetrically instead of only pulling one end down.
        let mid = (measured_min + measured_max) / 2.0;
        (mid - width / 2.0, mid + width / 2.0)
    };

    // Headroom padding: push both ends out so the trace clears the plot edges.
    let span = (hi - lo).max(0.0);
    let pad = pad_frac * span;
    let min = lo - pad;
    let max = hi + pad;
    (min.clamp(0.0, max), max)
}

/// Inner drawable rectangle of a pane; the surrounding chrome (title band,
/// top padding, label gutters) keeps series and axis labels from overlapping.
/// Dimensions clamp to 0 rather than go negative when chrome exceeds the widget.
struct Plot {
    ox: f64,
    oy: f64,
    w: f64,
    h: f64,
}

impl Plot {
    /// Plot dimensions are non-negative (see the struct doc).
    fn non_negative(&self) -> bool {
        self.ox >= 0.0 && self.oy >= 0.0 && self.w >= 0.0 && self.h >= 0.0
    }
}

/// Inner plot rectangle for a `(w, h)` widget with `left`/`right` gutters.
fn plot_rect(w: f64, h: f64, left: f64, right: f64) -> Plot {
    let p = Plot {
        ox: left.max(0.0),
        oy: TOP_PAD.max(0.0),
        w: (w - left - right).max(0.0),
        h: (h - TOP_PAD).max(0.0),
    };
    debug_assert!(p.non_negative(), "plot dimensions must be non-negative");
    p
}

/// Gutter width holding the widest of `labels`: `widest + 2 * GUTTER_PAD`.
fn measure_gutter(ctx: &Context, labels: &[String]) -> f64 {
    if labels.is_empty() {
        return 0.0;
    }
    let width = labels
        .iter()
        .map(|t| ctx.text_extents(t).map(|e| e.width()).unwrap_or(0.0))
        .fold(0.0f64, f64::max);
    width + 2.0 * GUTTER_PAD
}

/// Faint horizontal gridlines (25/50/75 %) plus a darker baseline, drawn before
/// the series as a backdrop. No-op for a zero-size plot.
fn draw_gridlines(ctx: &Context, plot: &Plot) {
    if plot.w <= 0.0 || plot.h <= 0.0 {
        return;
    }
    for &frac in &[0.25_f64, 0.5, 0.75] {
        let y = plot.oy + frac * plot.h;
        ctx.set_source_rgba(GRID_RGB.0, GRID_RGB.1, GRID_RGB.2, GRID_ALPHA);
        ctx.set_line_width(1.0);
        ctx.move_to(plot.ox, y);
        ctx.line_to(plot.ox + plot.w, y);
        let _ = ctx.stroke();
    }
    // Baseline (value 0) a touch darker than the interior gridlines.
    let y = plot.oy + plot.h;
    ctx.set_source_rgba(BASELINE_RGB.0, BASELINE_RGB.1, BASELINE_RGB.2, GRID_ALPHA);
    ctx.set_line_width(1.0);
    ctx.move_to(plot.ox, y);
    ctx.line_to(plot.ox + plot.w, y);
    let _ = ctx.stroke();
}

/// Draws one series (area fill, line, latest-sample dot) inside `plot`; a `None`
/// value leaves a blank gap at that x. `domain` is the `(min, max)` band mapped
/// to the plot's bottom/top, so a series on any scale reads as a normal curve.
fn draw_series(
    ctx: &Context,
    plot: &Plot,
    values: &[Option<f64>],
    fill: usize,
    capacity: usize,
    domain: (f64, f64),
    rgb: (u8, u8, u8),
) {
    if plot.w <= 0.0 || plot.h <= 0.0 {
        return;
    }
    let runs = iter_some_runs(values);
    let n = values.len();
    let (r, g, b) = rgb_to_f64(rgb);
    let x_at = |i: usize| plot.ox + sample_x(i, n, fill, capacity, plot.w);
    let y_at =
        |i: usize| plot.oy + frac_range(values[i].unwrap_or(0.0), domain.0, domain.1) * plot.h;
    let bottom = plot.oy + plot.h;
    for run in &runs {
        let (a, z) = (run.start, run.end);
        // Clip to the plot: `sample_x` reports a negative x for samples that have
        // scrolled off the left edge, and without a clip they would paint into
        // the left gutter.
        let _ = ctx.save();
        ctx.new_path();
        ctx.rectangle(plot.ox, plot.oy, plot.w, plot.h);
        ctx.clip();
        // 1) Area fill (low alpha) from the plot bottom up to the curve.
        ctx.new_path();
        ctx.move_to(x_at(a), bottom);
        for i in a..z {
            ctx.line_to(x_at(i), y_at(i));
        }
        ctx.line_to(x_at(z - 1), bottom);
        ctx.close_path();
        ctx.set_source_rgba(r, g, b, FILL_ALPHA);
        let _ = ctx.fill();

        // 2) Series outline for the run.
        ctx.new_path();
        ctx.move_to(x_at(a), y_at(a));
        for i in (a + 1)..z {
            ctx.line_to(x_at(i), y_at(i));
        }
        ctx.set_source_rgb(r, g, b);
        ctx.set_line_width(LINE_WIDTH);
        let _ = ctx.stroke();
        let _ = ctx.restore();
    }
    // 3) "Latest sample" marker, so the now-value shows before a 2nd sample.
    if let Some(last) = runs.last() {
        if last.end == n {
            ctx.new_path();
            ctx.arc(
                x_at(n - 1),
                y_at(n - 1),
                DOT_RADIUS,
                0.0,
                std::f64::consts::TAU,
            );
            ctx.set_source_rgb(r, g, b);
            let _ = ctx.fill();
        }
    }
}

/// Which pair of series a `DrawingArea` paints. Panes are side-by-side so each
/// pair of series has room to read; all read the same rolling history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChartPane {
    /// CPU% + MEM% on a shared 0–100 % axis.
    CpuMem,
    /// CPU frequency (MHz) + temperature (°C), each auto-scaled.
    FreqTemp,
    /// GPU use + VRAM, both 0–100 %.
    GpuUseVram,
    /// GPU temperature (°C); both axis slots carry the same reading so the
    /// shared two-axis drawing path needs no change.
    GpuTemp,
    /// One line per physical disk (read + write bytes/s) on a single axis, with
    /// a colour + device-name legend below the plot.
    DiskThroughput,
    /// One line per physical disk (0–100 % of the interval in I/O), single axis,
    /// same legend layout as [`ChartPane::DiskThroughput`].
    DiskUtil,
}

/// Series layout config, decoupled from the GTK widgets holding the samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartConfig {
    /// Top of the frequency-axis domain, in MHz.
    pub freq_max_mhz: f64,
    /// Top of the memory-axis domain, in MB (installed RAM).
    pub mem_max_mb: f64,
    /// Samples needed to fill the plot width (≈ 10 s at the default refresh).
    pub fill: usize,
    /// Steady rolling-window width, in samples.
    pub capacity: usize,
}

impl Default for ChartConfig {
    fn default() -> Self {
        Self {
            freq_max_mhz: 4000.0,
            // A typical desktop; overridden by the live `MemTotal` at runtime.
            mem_max_mb: 16384.0,
            // 7 samples ≈ 10 s at the default 1.5 s refresh — the time the
            // trace takes to grow from the left edge to fill the pane width.
            fill: 7,
            // Keep in sync with `SystemMetrics::MAX_HISTORY`.
            capacity: 120,
        }
    }
}

/// Formats a frequency-axis tick in MHz as a compact label: `"4 GHz"`,
/// `"1.5 GHz"`, `"550 MHz"`.
pub fn axis_tick_mhz(mhz: f64) -> String {
    if mhz >= 1000.0 {
        let ghz = mhz / 1000.0;
        if ghz.fract() == 0.0 {
            format!("{:.0} GHz", ghz)
        } else {
            format!("{:.1} GHz", ghz)
        }
    } else {
        format!("{:.0} MHz", mhz)
    }
}

/// Formats a temperature-axis tick in °C as a compact label: `"100 °C"`.
pub fn axis_tick_celsius(celsius: f64) -> String {
    format!("{:.0} °C", celsius)
}

/// Formats a percent-axis tick as a compact label: `"100%"`, `"50%"`.
pub fn axis_tick_percent(p: f64) -> String {
    format!("{:.0}%", p)
}

/// Sum of a per-disk rate across `disks`, `None` when no disk reports one (so
/// the series paints a gap rather than a spurious zero).
fn disks_total(
    disks: &[crate::disk_status::DiskSample],
    field: fn(&crate::disk_status::DiskSample) -> Option<f64>,
) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    for d in disks {
        if let Some(v) = field(d) {
            sum += v;
            any = true;
        }
    }
    any.then_some(sum)
}

/// Legend + plot device names, in the newest *non-empty* sample's
/// `/proc/diskstats` order; each disk's colour comes from its position via
/// [`palette_color`].
pub fn disk_names(samples: &[Sample]) -> Vec<String> {
    samples
        .iter()
        .rev()
        .find(|s| !s.disks.is_empty())
        .map(|s| s.disks.iter().map(|d| d.name.clone()).collect())
        .unwrap_or_default()
}

/// Per-sample read + write bytes/s for the disk `name`, oldest first. A sample
/// without that disk (or with no measurable field) is `None` there, leaving a
/// blank gap.
pub fn per_disk_throughput(samples: &[Sample], name: &str) -> Vec<Option<f64>> {
    samples
        .iter()
        .map(|s| match s.disks.iter().find(|d| d.name == name) {
            None => None,
            Some(d) => {
                if d.read_bps.is_none() && d.write_bps.is_none() {
                    None
                } else {
                    Some(d.read_bps.unwrap_or(0.0) + d.write_bps.unwrap_or(0.0))
                }
            }
        })
        .collect()
}

/// Per-sample utilization (0–100 %) for the disk `name`, with the same `None`-
/// gap semantics as [`per_disk_throughput`].
pub fn per_disk_util(samples: &[Sample], name: &str) -> Vec<Option<f64>> {
    samples
        .iter()
        .map(|s| {
            s.disks
                .iter()
                .find(|d| d.name == name)
                .and_then(|d| d.util_pct)
        })
        .collect()
}

/// Zero-anchored `(min, max)` domain floored at `floor`, shared by every series
/// passed in so disks read on one common axis.
pub fn shared_floor_domain(series: &[Vec<Option<f64>>], floor: f64) -> (f64, f64) {
    let max = series
        .iter()
        .flat_map(|v| v.iter().copied())
        .map(|v| v.unwrap_or(0.0))
        .fold(0.0f64, f64::max);
    (0.0, max.max(floor))
}

/// `(label, colour)` pairs of a pane's legend band. Pure, so legends are
/// unit-testable without a cairo context.
pub fn legend_items_for_pane(pane: ChartPane) -> Vec<(String, (u8, u8, u8))> {
    match pane {
        ChartPane::CpuMem => vec![
            ("CPU".to_string(), palette_color(SERIES_CPU)),
            ("Memory".to_string(), palette_color(SERIES_MEM)),
        ],
        ChartPane::FreqTemp => vec![
            ("Freq".to_string(), palette_color(SERIES_FREQ)),
            ("Temp".to_string(), palette_color(SERIES_TEMP)),
        ],
        ChartPane::GpuUseVram => vec![
            ("Use".to_string(), palette_color(SERIES_CPU)),
            ("VRAM".to_string(), palette_color(SERIES_MEM)),
        ],
        ChartPane::GpuTemp => vec![("GPU Temp".to_string(), palette_color(SERIES_TEMP))],
        // Disk panes never reach this function: `paint_usage_chart` routes them to
        // `paint_disk_pane` first. The arm only makes the `match` exhaustive.
        ChartPane::DiskThroughput | ChartPane::DiskUtil => Vec::new(),
    }
}

/// Compact bytes/second label: `"16 GB/s"`, `"128 MB/s"`, `"512 KB/s"`.
pub fn axis_tick_bytes(bps: f64) -> String {
    format_bytes_per_s(Some(bps))
}

/// Human bytes/second label (`"12.3 MB/s"`); `None` reads as `"-"`, and a
/// sub-KiB rate reads as `"<1 B/s"` rather than `0`.
fn format_bytes_per_s(bps: Option<f64>) -> String {
    let Some(v) = bps else {
        return "-".into();
    };
    const UNITS: [&str; 4] = ["B/s", "KB/s", "MB/s", "GB/s"];
    let mut value = v;
    let mut idx = 0;
    while value >= 1024.0 && idx < UNITS.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        if value < 1.0 {
            return "<1 B/s".into();
        }
        format!("{:.0} B/s", value)
    } else {
        format!("{:.1} {}", value, UNITS[idx])
    }
}

/// Compact MB label: a whole GiB multiple reads as GB, anything else as MB.
fn gig_label(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

/// CPU & MEM pane header readout: `Cpu 4.5% · Mem 14.2 GB`. `mem_max_mb` scales
/// the percent into an absolute amount matching the right axis.
pub fn cpu_mem_readout(cpu: f64, mem: f64, mem_max_mb: f64) -> String {
    format!(
        "Cpu {cpu:.1}% \u{b7} Mem {}",
        gig_label(mem / 100.0 * mem_max_mb)
    )
}

/// GPU Use & VRAM pane header readout: `Use 12% · Vram 97%`; `None` reads as
/// `"-"`, never as `0`.
pub fn gpu_use_vram_readout(use_pct: Option<f64>, vram_pct: Option<f64>) -> String {
    let use_lbl = use_pct
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "-".into());
    let vram_lbl = vram_pct
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "-".into());
    format!("Use {use_lbl} \u{b7} Vram {vram_lbl}")
}

/// GPU Temp pane header readout: `Temp 68.4 °C`; `None` reads as `"-"`.
pub fn gpu_temp_readout(temp_c: Option<f64>) -> String {
    let temp = temp_c
        .map(|c| format!("{c:.1} °C"))
        .unwrap_or_else(|| "-".into());
    format!("Temp {temp}")
}

/// Disk Throughput header readout: one disk shows its name and R/W rates
/// (`nvme0n1 R 1.2 MB/s · W 3.4 MB/s`), several show the count and totals
/// (`2 disks · R 4.0 MB/s · W 6.0 MB/s`); no disk reads as `"no disk"`.
pub fn disk_throughput_readout(disks: &[DiskSample]) -> String {
    if disks.is_empty() {
        return "no disk".into();
    }
    let total_read = disks_total(disks, |d| d.read_bps);
    let total_write = disks_total(disks, |d| d.write_bps);
    if disks.len() == 1 {
        let d = &disks[0];
        format!(
            "{} R {} · W {}",
            d.name,
            format_bytes_per_s(d.read_bps),
            format_bytes_per_s(d.write_bps)
        )
    } else {
        format!(
            "{} disks · R {} · W {}",
            disks.len(),
            format_bytes_per_s(total_read),
            format_bytes_per_s(total_write)
        )
    }
}

/// Disk Utilization header readout: `Util 12%` — the *busiest* disk (the max, so
/// a multi-disk host cannot exceed 100 %); `None` reads as `"-"`.
pub fn disk_util_readout(disks: &[DiskSample]) -> String {
    let util = disks
        .iter()
        .filter_map(|d| d.util_pct)
        .fold(None, |acc: Option<f64>, u: f64| {
            Some(acc.map_or(u, |p| p.max(u)))
        })
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "-".into());
    format!("Util {util}")
}

/// CPU Freq & Temp pane header readout: `Freq 3.7 GHz · Temp 56 °C`; `None`
/// reads as `"-"`.
pub fn freq_temp_readout(freq_mhz: Option<f64>, temp_c: Option<f64>) -> String {
    let freq = freq_mhz.map(axis_tick_mhz).unwrap_or_else(|| "-".into());
    let temp = temp_c.map(axis_tick_celsius).unwrap_or_else(|| "-".into());
    format!("Freq {freq} \u{b7} Temp {temp}")
}

/// Memory-axis tick label: a clean GiB multiple reads as GB, otherwise MB.
pub fn axis_tick_mb(mb: f64) -> String {
    if mb >= 1024.0 && (mb / 1024.0).fract() == 0.0 {
        format!("{:.0} GB", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

/// `(fraction, label)` tick rows for a measured band: top, midpoint, bottom.
fn axis_range_ticks(min: f64, max: f64, format: fn(f64) -> String) -> Vec<(f64, String)> {
    let mid = (min + max) / 2.0;
    vec![(0.0, format(max)), (0.5, format(mid)), (1.0, format(min))]
}

/// Whether an axis column sits on the left or right plot edge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AxisSide {
    Left,
    Right,
}

/// Draws one axis' tick labels in the left or right gutter, tinted `rgb`.
fn draw_axis_ticks(
    ctx: &Context,
    plot: &Plot,
    domain: (f64, f64),
    rgb: (u8, u8, u8),
    label: fn(f64) -> String,
    side: AxisSide,
) {
    if plot.w <= 0.0 || plot.h <= 0.0 {
        return;
    }
    let (r, g, b) = rgb_to_f64(rgb);
    for (frac, text) in axis_range_ticks(domain.0, domain.1, label) {
        let y = plot.oy + frac * plot.h;
        let width = ctx.text_extents(&text).map(|e| e.width()).unwrap_or(0.0);
        let x = match side {
            AxisSide::Left => (plot.ox - GUTTER_PAD - width).max(0.0),
            AxisSide::Right => plot.ox + plot.w + GUTTER_PAD,
        };
        let baseline_y = if frac < 0.5 {
            y + TICK_BASELINE
        } else {
            y - TICK_BASELINE
        };
        ctx.set_source_rgb(r, g, b);
        ctx.move_to(x, baseline_y);
        let _ = ctx.show_text(&text);
    }
    // Faint guide along the plot edge this axis belongs to.
    let gx = match side {
        AxisSide::Left => plot.ox,
        AxisSide::Right => plot.ox + plot.w,
    };
    ctx.set_source_rgba(r, g, b, FILL_ALPHA);
    ctx.set_line_width(1.0);
    ctx.move_to(gx, plot.oy);
    ctx.line_to(gx, plot.oy + plot.h);
    let _ = ctx.stroke();
}

/// Paints the bottom legend band: one colour swatch + label per item, wrapping
/// to a second row on overflow. No-op when `items` is empty or `band_h <= 0`.
fn paint_legend(
    ctx: &Context,
    w: f64,
    band_top: f64,
    band_h: f64,
    items: &[(String, (u8, u8, u8))],
    text_rgba: Rgba,
) {
    if items.is_empty() || band_h <= 0.0 {
        return;
    }
    let swatch = 10.0; // swatch square edge (px)
    let swatch_to_text = 5.0; // gap between swatch and label (px)
    let item_gap = 12.0; // gap between one item and the next (px)
    let row_step = swatch + 4.0; // vertical advance when wrapping (px)
    let right_edge = w - GUTTER_PAD;
    let mut x = GUTTER_PAD;
    let mut baseline = band_top + band_h / 2.0;
    for (label, rgb) in items {
        let (r, g, b) = rgb_to_f64(*rgb);
        let text_w = ctx.text_extents(label).map(|e| e.width()).unwrap_or(0.0);
        let item_w = swatch + swatch_to_text + text_w;
        // Wrap before drawing this item if it would overflow the pane width.
        if x + item_w > right_edge && x > GUTTER_PAD {
            x = GUTTER_PAD;
            baseline += row_step;
        }
        let swatch_top = baseline - swatch / 2.0;
        ctx.set_source_rgb(r, g, b);
        ctx.rectangle(x, swatch_top, swatch, swatch);
        let _ = ctx.fill();
        ctx.set_source_rgba(text_rgba.0, text_rgba.1, text_rgba.2, 1.0);
        ctx.move_to(x + swatch + swatch_to_text, baseline);
        let _ = ctx.show_text(label);
        x += item_w + item_gap;
    }
}

/// One series to paint: per-sample values, its `(min, max)` band, colour, tick
/// formatter, and which gutter carries its axis.
struct PaneSeries {
    values: Vec<Option<f64>>,
    domain: (f64, f64),
    color: (u8, u8, u8),
    tick: fn(f64) -> String,
    side: AxisSide,
}

/// Data-driven description of one pane: the series in back-to-front z-order plus
/// the legend band. [`pane_model`] builds it, [`paint_model`] renders it, so
/// the painter has no per-pane branches.
struct PaneModel {
    series: Vec<PaneSeries>,
    legend: Vec<(String, (u8, u8, u8))>,
}

/// Builds the [`PaneModel`] for `pane` from the rolling `samples` history.
/// Pure, so each pane's axis choices are unit-testable without cairo:
/// `CpuMem` puts CPU% on a 0–100 % axis and RAM on a 0–`mem_max_mb` axis;
/// `FreqTemp` auto-scales each sensor; `GpuUseVram` is two 0–100 % series;
/// `GpuTemp` is one auto-scaled °C series; the disk panes put one series per
/// physical disk on a single shared axis (no disk yields an empty model).
fn pane_model(pane: ChartPane, samples: &[Sample], cfg: &ChartConfig) -> PaneModel {
    match pane {
        // Back-to-front: MEM (right MB axis) under CPU (left % axis).
        ChartPane::CpuMem => PaneModel {
            series: vec![
                PaneSeries {
                    values: samples
                        .iter()
                        .map(|s| Some(s.mem / 100.0 * cfg.mem_max_mb))
                        .collect(),
                    domain: (0.0, cfg.mem_max_mb),
                    color: palette_color(SERIES_MEM),
                    tick: axis_tick_mb,
                    side: AxisSide::Right,
                },
                PaneSeries {
                    values: samples.iter().map(|s| Some(s.cpu)).collect(),
                    domain: (0.0, 100.0),
                    color: palette_color(SERIES_CPU),
                    tick: axis_tick_percent,
                    side: AxisSide::Left,
                },
            ],
            legend: legend_items_for_pane(pane),
        },
        // Back-to-front: FREQ (left) under TEMP (right); both auto-scaled to
        // the measured band.
        ChartPane::FreqTemp => {
            let freq: Vec<Option<f64>> = samples.iter().map(|s| s.freq).collect();
            let temp: Vec<Option<f64>> = samples.iter().map(|s| s.temp).collect();
            let freq_dom = auto_domain(
                &freq,
                (0.0, cfg.freq_max_mhz),
                FREQ_MIN_SPAN,
                AUTO_DOMAIN_PAD,
            );
            let temp_dom = auto_domain(&temp, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
            PaneModel {
                series: vec![
                    PaneSeries {
                        values: freq,
                        domain: freq_dom,
                        color: palette_color(SERIES_FREQ),
                        tick: axis_tick_mhz,
                        side: AxisSide::Left,
                    },
                    PaneSeries {
                        values: temp,
                        domain: temp_dom,
                        color: palette_color(SERIES_TEMP),
                        tick: axis_tick_celsius,
                        side: AxisSide::Right,
                    },
                ],
                legend: legend_items_for_pane(pane),
            }
        }
        // Back-to-front: VRAM (right) under USE (left); both 0–100%.
        ChartPane::GpuUseVram => {
            let use_vals: Vec<Option<f64>> = samples.iter().map(|s| s.gpu_use).collect();
            let vram_vals: Vec<Option<f64>> = samples.iter().map(|s| s.gpu_vram).collect();
            PaneModel {
                series: vec![
                    PaneSeries {
                        values: vram_vals,
                        domain: (0.0, 100.0),
                        color: palette_color(SERIES_MEM),
                        tick: axis_tick_percent,
                        side: AxisSide::Right,
                    },
                    PaneSeries {
                        values: use_vals,
                        domain: (0.0, 100.0),
                        color: palette_color(SERIES_CPU),
                        tick: axis_tick_percent,
                        side: AxisSide::Left,
                    },
                ],
                legend: legend_items_for_pane(pane),
            }
        }
        // Single auto-scaled °C series on the left axis.
        ChartPane::GpuTemp => {
            let temp: Vec<Option<f64>> = samples.iter().map(|s| s.gpu_temp).collect();
            let domain = auto_domain(&temp, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
            PaneModel {
                series: vec![PaneSeries {
                    values: temp,
                    domain,
                    color: palette_color(SERIES_TEMP),
                    tick: axis_tick_celsius,
                    side: AxisSide::Left,
                }],
                legend: legend_items_for_pane(pane),
            }
        }
        // One series per disk on a single shared axis; the ordinal is the
        // single source of each disk's colour (legend and line agree).
        ChartPane::DiskThroughput | ChartPane::DiskUtil => {
            let throughput = matches!(pane, ChartPane::DiskThroughput);
            let names = disk_names(samples);
            if names.is_empty() {
                // No disk in any sample → blank pane (no gridlines either).
                return PaneModel {
                    series: Vec::new(),
                    legend: Vec::new(),
                };
            }
            const MIN_SPAN_BYTES: f64 = 1_000_000.0;
            let series: Vec<Vec<Option<f64>>> = names
                .iter()
                .map(|n| {
                    if throughput {
                        per_disk_throughput(samples, n)
                    } else {
                        per_disk_util(samples, n)
                    }
                })
                .collect();
            let domain = if throughput {
                shared_floor_domain(&series, MIN_SPAN_BYTES)
            } else {
                (0.0, 100.0)
            };
            let tick: fn(f64) -> String = if throughput {
                axis_tick_bytes
            } else {
                axis_tick_percent
            };
            PaneModel {
                series: series
                    .into_iter()
                    .enumerate()
                    .map(|(i, values)| PaneSeries {
                        values,
                        domain,
                        color: palette_color(i),
                        tick,
                        side: AxisSide::Left,
                    })
                    .collect(),
                legend: names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.clone(), palette_color(i)))
                    .collect(),
            }
        }
    }
}

/// The three tick labels (top, midpoint, bottom) of one series' axis band,
/// used to size its gutter.
fn tick_labels(s: &PaneSeries) -> [String; 3] {
    let tick: fn(f64) -> String = s.tick;
    let (min, max) = s.domain;
    [tick(max), tick((min + max) / 2.0), tick(min)]
}

/// Paints one pane from its [`PaneModel`]: gutters, gridlines, the series in
/// paint order, one axis per side, and the legend band. A model with no series
/// paints nothing. The pane title is a GTK label above this widget.
fn paint_model(
    ctx: &Context,
    w: f64,
    h: f64,
    model: &PaneModel,
    cfg: &ChartConfig,
    text_rgba: Rgba,
) {
    if w <= 0.0 || h <= 0.0 || model.series.is_empty() {
        return;
    }
    // Gutters sized from the widest tick label of each side's axis; a side no
    // series occupies contributes zero width.
    let gutter_of = |side: AxisSide| {
        model
            .series
            .iter()
            .find(|s| s.side == side)
            .map_or(0.0, |s| measure_gutter(ctx, &tick_labels(s)))
    };
    let mut plot = plot_rect(w, h, gutter_of(AxisSide::Left), gutter_of(AxisSide::Right));
    // Reserve the bottom `LEGEND_PAD` band for the swatch+label legend (see
    // [`paint_legend`]). A widget too small to host both clamps to a
    // zero-height plot (draws nothing).
    plot.h = (plot.h - LEGEND_PAD).max(0.0);
    debug_assert!(plot.non_negative());
    draw_gridlines(ctx, &plot);
    // Series in paint order: the back-most first, the front over it.
    for s in &model.series {
        draw_series(
            ctx,
            &plot,
            &s.values,
            cfg.fill,
            cfg.capacity,
            s.domain,
            s.color,
        );
    }
    // One axis per side, drawn by the first series on that side.
    for side in [AxisSide::Left, AxisSide::Right] {
        if let Some(s) = model.series.iter().find(|s| s.side == side) {
            draw_axis_ticks(ctx, &plot, s.domain, s.color, s.tick, side);
        }
    }
    // Legend band below the plot.
    paint_legend(
        ctx,
        w,
        plot.oy + plot.h,
        h - plot.oy - plot.h,
        &model.legend,
        text_rgba,
    );
}

/// Paints one pane of the rolling-window usage chart into `(w, h)`: [`pane_model`]
/// extracts the series, [`paint_model`] renders them. An empty history paints a
/// blank but valid chart.
pub fn paint_usage_chart(
    ctx: &Context,
    w: f64,
    h: f64,
    samples: &[Sample],
    cfg: &ChartConfig,
    pane: ChartPane,
    text_rgba: Rgba, // theme foreground colour, for the legend text
) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    ctx.select_font_face(
        "sans-serif",
        cairo::FontSlant::Normal,
        cairo::FontWeight::Normal,
    );
    // 10pt keeps the tick labels readable at the default 940px window width
    // without crowding the narrow plot — 9pt read as thin/faint on screen.
    ctx.set_font_size(10.0);
    paint_model(ctx, w, h, &pane_model(pane, samples, cfg), cfg, text_rgba);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn sample(v: f64) -> Sample {
        Sample {
            cpu: v,
            mem: v,
            freq: None,
            temp: None,
            gpu_use: None,
            gpu_vram: None,
            gpu_temp: None,
            disks: Vec::new(),
        }
    }

    fn samples(values: &[f64]) -> Vec<Sample> {
        values.iter().map(|v| sample(*v)).collect()
    }

    // ---- plot-rect geometry -----------------------------------------

    #[test]
    fn test_plot_rect_basic_geometry() {
        let p = plot_rect(100.0, 80.0, 20.0, 10.0);
        assert_eq!(p.ox, 20.0);
        assert_eq!(p.oy, TOP_PAD);
        assert_eq!(p.w, 100.0 - 20.0 - 10.0);
        assert_eq!(p.h, 80.0 - TOP_PAD);
    }

    #[test]
    fn test_plot_rect_no_gutters_is_full_width() {
        let p = plot_rect(100.0, 80.0, 0.0, 0.0);
        assert_eq!(p.ox, 0.0);
        assert_eq!(p.w, 100.0);
        assert_eq!(p.oy, TOP_PAD);
        assert_eq!(p.h, 80.0 - TOP_PAD);
    }

    #[test]
    fn test_plot_rect_clamps_to_zero_when_gutters_exceed_width() {
        let p = plot_rect(30.0, 100.0, 40.0, 20.0);
        assert_eq!(p.w, 0.0, "plot width clamps to 0");
        assert_eq!(p.ox, 40.0, "left gutter still takes its width");
    }

    #[test]
    fn test_plot_rect_clamps_to_zero_when_top_pad_exceeds_height() {
        let p = plot_rect(100.0, 5.0, 0.0, 0.0);
        assert_eq!(p.h, 0.0, "plot height clamps to 0");
        assert_eq!(p.oy, TOP_PAD, "top padding still takes its height");
    }

    #[test]
    fn test_plot_rect_dimensions_stay_non_negative() {
        // Covers both the normal case (chrome < widget) and the degenerate
        // case where gutters or the top pad exceed the widget size —
        // `plot_rect` must clamp to 0, never go negative.
        for (w, h, l, r) in [
            (100.0, 80.0, 0.0, 0.0),
            (100.0, 80.0, 20.0, 10.0),
            (50.0, 40.0, 10.0, 10.0),
            (60.0, 40.0, 80.0, 80.0), // gutters exceed width
            (0.0, 0.0, 10.0, 10.0),
            (10.0, 5.0, 0.0, 0.0), // widget height under TOP_PAD
        ] {
            let p = plot_rect(w, h, l, r);
            assert!(
                p.non_negative(),
                "plot (ox={ox}, oy={oy}, pw={pw}, ph={ph}) at widget ({w}x{h}) gutters ({l},{r}) must be non-negative",
                ox = p.ox, oy = p.oy, pw = p.w, ph = p.h
            );
        }
    }

    // ---- axis-tick labels ---------------------------------------------

    /// Percent-axis tick labels: whole percentages, no unit separator.
    #[rstest]
    #[case::hundred(100.0, "100%")]
    #[case::fifty(50.0, "50%")]
    #[case::twentyfive(25.0, "25%")]
    #[case::zero(0.0, "0%")]
    fn test_axis_tick_percent(#[case] value: f64, #[case] expected: &str) {
        assert_eq!(axis_tick_percent(value), expected);
    }

    /// MB-axis tick labels switch to GB at whole-gig multiples.
    #[rstest]
    #[case::sixteen_gib(16384.0, "16 GB")]
    #[case::two_gib(2048.0, "2 GB")]
    #[case::four_gib(4096.0, "4 GB")]
    #[case::odd_mb(1536.0, "1536 MB")]
    #[case::sub_gib_mb(512.0, "512 MB")]
    #[case::zero(0.0, "0 MB")]
    fn test_axis_tick_mb(#[case] mb: f64, #[case] expected: &str) {
        assert_eq!(axis_tick_mb(mb), expected);
    }

    /// MHz-axis tick labels render 1000+ as GHz.
    #[rstest]
    #[case::four_ghz(4000.0, "4 GHz")]
    #[case::two_ghz(2000.0, "2 GHz")]
    #[case::one_and_half_ghz(1500.0, "1.5 GHz")]
    #[case::sub_ghz(550.0, "550 MHz")]
    #[case::zero(0.0, "0 MHz")]
    fn test_axis_tick_mhz(#[case] mhz: f64, #[case] expected: &str) {
        assert_eq!(axis_tick_mhz(mhz), expected);
    }

    /// Celsius-axis tick labels.
    #[rstest]
    #[case::top(100.0, "100 °C")]
    #[case::mid(50.0, "50 °C")]
    #[case::zero(0.0, "0 °C")]
    fn test_axis_tick_celsius(#[case] celsius: f64, #[case] expected: &str) {
        assert_eq!(axis_tick_celsius(celsius), expected);
    }

    /// A 0-anchored band yields the same top/mid/bottom fractions as the old
    /// 0-anchored axis, with the top/bottom/mid labels at max / (min+max)/2 /
    /// min — here `4 GHz`, `2 GHz`, `0 MHz`.
    #[test]
    fn test_axis_range_ticks_zero_anchored() {
        let ticks = axis_range_ticks(0.0, 4000.0, axis_tick_mhz);
        assert_eq!(ticks.len(), 3);
        assert_eq!(ticks[0].0, 0.0, "top tick at the ceiling");
        assert_eq!(ticks[1].0, 0.5, "midpoint tick sits half-way down");
        assert_eq!(ticks[2].0, 1.0, "bottom tick");
        assert_eq!(ticks[0].1, "4 GHz");
        assert_eq!(ticks[1].1, "2 GHz");
        assert_eq!(ticks[2].1, "0 MHz");
    }

    /// A non-zero band (e.g. an auto-scaled 40–70 °C reading) labels the exact
    /// band edges and their average, keeping the top/mid/bottom at 0/0.5/1.
    #[test]
    fn test_axis_range_ticks_nonzero_band() {
        let ticks = axis_range_ticks(40.0, 70.0, axis_tick_celsius);
        assert_eq!(ticks[0].0, 0.0);
        assert_eq!(ticks[1].0, 0.5);
        assert_eq!(ticks[2].0, 1.0);
        assert_eq!(ticks[0].1, "70 °C");
        assert_eq!(ticks[1].1, "55 °C");
        assert_eq!(ticks[2].1, "40 °C");
    }

    #[test]
    fn test_axis_range_celsius_zero_anchored() {
        let ticks = axis_range_ticks(0.0, 100.0, axis_tick_celsius);
        assert_eq!(ticks[0].1, "100 °C");
        assert_eq!(ticks[1].1, "50 °C");
        assert_eq!(ticks[2].1, "0 °C");
    }

    // ---- pane-header live readouts -------------------------------------

    /// `gig_label` formats a GiB-multiple as GB and everything else as MB.
    #[rstest]
    #[case::one_and_half_gib(1536.0, "1.5 GB")]
    #[case::sub_gib(512.0, "512 MB")]
    #[case::sixtyfour_gib(65536.0, "64.0 GB")]
    fn test_gig_label(#[case] mb: f64, #[case] expected: &str) {
        assert_eq!(gig_label(mb), expected);
    }

    /// Pane-header live readout: "Cpu x% · Mem y" with sub-GiB fallback to MB.
    #[rstest]
    #[case::gig(4.5, 24.0, 65536.0, "Cpu 4.5% \u{b7} Mem 15.4 GB")]
    #[case::mbytes(0.0, 5.0, 100.0, "Cpu 0.0% \u{b7} Mem 5 MB")]
    fn test_cpu_mem_readout(
        #[case] cpu: f64,
        #[case] mem_percent: f64,
        #[case] mem_max_mb: f64,
        #[case] expected: &str,
    ) {
        assert_eq!(cpu_mem_readout(cpu, mem_percent, mem_max_mb), expected);
    }

    /// Freq/Temp readout: a missing sensor renders as "-" rather than "0".
    #[rstest]
    #[case::present(Some(3700.0), Some(56.0), "Freq 3.7 GHz \u{b7} Temp 56 \u{b0}C")]
    #[case::freq_absent(None, Some(56.0), "Freq - \u{b7} Temp 56 \u{b0}C")]
    #[case::temp_absent(Some(550.0), None, "Freq 550 MHz \u{b7} Temp -")]
    fn test_freq_temp_readout(
        #[case] freq: Option<f64>,
        #[case] temp: Option<f64>,
        #[case] expected: &str,
    ) {
        assert_eq!(freq_temp_readout(freq, temp), expected);
    }

    /// GPU Use/VRAM readout: both values are percents, no GB scaling; a
    /// missing value renders as "-" rather than 0.
    #[rstest]
    #[case::both(Some(42.0), Some(97.0), "Use 42% \u{b7} Vram 97%")]
    #[case::use_absent(None, Some(97.0), "Use - \u{b7} Vram 97%")]
    #[case::vram_absent(Some(12.0), None, "Use 12% \u{b7} Vram -")]
    #[case::neither(None, None, "Use - \u{b7} Vram -")]
    fn test_gpu_use_vram_readout(
        #[case] use_pct: Option<f64>,
        #[case] vram_pct: Option<f64>,
        #[case] expected: &str,
    ) {
        assert_eq!(gpu_use_vram_readout(use_pct, vram_pct), expected);
    }

    /// GPU Temp readout: a °C label, "-" when the sensor is absent.
    #[rstest]
    #[case::present(Some(68.4), "Temp 68.4 \u{b0}C")]
    #[case::absent(None, "Temp -")]
    fn test_gpu_temp_readout(#[case] temp: Option<f64>, #[case] expected: &str) {
        assert_eq!(gpu_temp_readout(temp), expected);
    }

    // ---- disk I/O readouts / formatting ---------------------------------

    /// `format_bytes_per_s` picks the largest whole unit that keeps the value
    /// >= 1, and reads `"-"` for `None`.
    #[rstest]
    #[case::none(None, "-")]
    #[case::zero(Some(0.0), "<1 B/s")]
    #[case::sub_kb(Some(512.0), "512 B/s")]
    #[case::kb(Some(512.0 * 1024.0), "512.0 KB/s")]
    #[case::mb(Some(1.2 * 1024.0 * 1024.0), "1.2 MB/s")]
    #[case::gb(Some(1.2 * 1024.0 * 1024.0 * 1024.0), "1.2 GB/s")]
    fn test_format_bytes_per_s(#[case] v: Option<f64>, #[case] expected: &str) {
        assert_eq!(format_bytes_per_s(v), expected);
    }

    /// `axis_tick_bytes` forwards to `format_bytes_per_s`.
    #[test]
    fn test_axis_tick_bytes() {
        assert_eq!(axis_tick_bytes(0.0), "<1 B/s");
        assert_eq!(axis_tick_bytes(1.0 * 1024.0 * 1024.0), "1.0 MB/s");
        assert_eq!(axis_tick_bytes(2.0 * 1024.0 * 1024.0 * 1024.0), "2.0 GB/s");
    }

    /// `disk_throughput_readout` lists a single disk's name + R/W, totals for a
    /// multi-disk host, and `"no disk"` for an empty set.
    #[test]
    fn test_disk_throughput_readout_single() {
        let disks = vec![crate::disk_status::DiskSample {
            name: "nvme0n1".into(),
            read_bps: Some(1.2 * 1024.0 * 1024.0),
            write_bps: Some(3.4 * 1024.0 * 1024.0),
            util_pct: Some(12.0),
        }];
        assert_eq!(
            disk_throughput_readout(&disks),
            "nvme0n1 R 1.2 MB/s \u{b7} W 3.4 MB/s"
        );
    }

    #[test]
    fn test_disk_throughput_readout_multi() {
        let disks = vec![
            crate::disk_status::DiskSample {
                name: "nvme0n1".into(),
                read_bps: Some(1_000_000.0),
                write_bps: Some(2_000_000.0),
                util_pct: Some(10.0),
            },
            crate::disk_status::DiskSample {
                name: "sda".into(),
                read_bps: Some(1_000_000.0),
                write_bps: Some(4_000_000.0),
                util_pct: Some(20.0),
            },
        ];
        let got = disk_throughput_readout(&disks);
        assert!(got.starts_with("2 disks"), "got {got}");
    }

    #[test]
    fn test_disk_throughput_readout_empty() {
        assert_eq!(disk_throughput_readout(&[]), "no disk");
    }

    fn disk(name: &str, rbps: Option<f64>, wbps: Option<f64>, util: Option<f64>) -> DiskSample {
        DiskSample {
            name: name.into(),
            read_bps: rbps,
            write_bps: wbps,
            util_pct: util,
        }
    }

    #[test]
    fn test_palette_color_wraps_and_is_stable() {
        // First PALETTE.len() indices are distinct and in order; the next wraps
        // back to the first colour (mod semantics, never out-of-range).
        for (i, expected) in PALETTE.iter().enumerate() {
            assert_eq!(palette_color(i), *expected);
        }
        assert_eq!(palette_color(PALETTE.len()), PALETTE[0]);
        assert_eq!(palette_color(PALETTE.len() + 1), PALETTE[1]);
        // 666 disks: pure wrap, no panic.
        assert_eq!(palette_color(666), PALETTE[666 % PALETTE.len()]);
    }

    /// Each pane's legend lists its series labels with the palette colours
    /// the drawn series use; the disk panes never reach the function (their
    /// legends come from the disk names via [`pane_model`]).
    #[test]
    fn test_legend_items_for_pane() {
        assert_eq!(
            legend_items_for_pane(ChartPane::CpuMem),
            vec![
                ("CPU".into(), palette_color(SERIES_CPU)),
                ("Memory".into(), palette_color(SERIES_MEM)),
            ]
        );
        assert_eq!(
            legend_items_for_pane(ChartPane::FreqTemp),
            vec![
                ("Freq".into(), palette_color(SERIES_FREQ)),
                ("Temp".into(), palette_color(SERIES_TEMP)),
            ]
        );
        assert_eq!(
            legend_items_for_pane(ChartPane::GpuUseVram),
            vec![
                ("Use".into(), palette_color(SERIES_CPU)),
                ("VRAM".into(), palette_color(SERIES_MEM)),
            ]
        );
        assert_eq!(
            legend_items_for_pane(ChartPane::GpuTemp),
            vec![("GPU Temp".into(), palette_color(SERIES_TEMP))]
        );
        assert!(legend_items_for_pane(ChartPane::DiskThroughput).is_empty());
        assert!(legend_items_for_pane(ChartPane::DiskUtil).is_empty());
    }

    // ---- pane_model (pure series extraction) ---------------------------

    /// The CpuMem model puts MEM on the right MB axis (back) under CPU on
    /// the left percent axis (front), each on its own band.
    #[test]
    fn test_pane_model_cpu_mem_sides_and_domains() {
        let cfg = ChartConfig::default();
        let model = pane_model(ChartPane::CpuMem, &samples(&[10.0, 20.0]), &cfg);
        assert_eq!(model.series.len(), 2);
        assert_eq!(model.series[0].side, AxisSide::Right);
        assert_eq!(model.series[0].domain, (0.0, cfg.mem_max_mb));
        assert_eq!(model.series[1].side, AxisSide::Left);
        assert_eq!(model.series[1].domain, (0.0, 100.0));
        assert_eq!(model.series[1].values, vec![Some(10.0), Some(20.0)]);
        assert_eq!(model.legend.len(), 2);
    }

    /// The disk-throughput model yields one series per disk in diskstats
    /// order, sharing the single floored domain, with legend colours from the
    /// palette ordinal; a disk-less history yields the blank (empty) model.
    #[test]
    fn test_pane_model_disk_throughput() {
        let cfg = ChartConfig::default();
        let mut a = sample(0.0);
        a.disks = vec![
            disk("sda", Some(1.0), Some(2.0), None),
            disk("sdb", Some(3.0), Some(4.0), None),
        ];
        let model = pane_model(ChartPane::DiskThroughput, &[a], &cfg);
        assert_eq!(model.series.len(), 2);
        assert!(model.series.iter().all(|s| s.side == AxisSide::Left));
        assert_eq!(model.series[0].values, vec![Some(3.0)]);
        assert_eq!(model.series[1].values, vec![Some(7.0)]);
        // One shared axis for all disks, floored at MIN_SPAN_BYTES.
        assert_eq!(model.series[0].domain, model.series[1].domain);
        assert_eq!(model.series[0].domain, (0.0, 1_000_000.0));
        assert_eq!(
            model.legend,
            vec![
                ("sda".into(), palette_color(0)),
                ("sdb".into(), palette_color(1))
            ]
        );
        // No disk in any sample → the blank model.
        assert!(pane_model(ChartPane::DiskUtil, &[sample(0.0)], &cfg)
            .series
            .is_empty());
    }

    #[test]
    fn test_disk_names_picks_newest_nonempty() {
        // Oldest sample has no disk; newest has two → the two disk names.
        let a = sample(0.0);
        let mut b = sample(1.0);
        b.disks = vec![disk("sda", None, None, None), disk("sdb", None, None, None)];
        let hist = vec![a, b];
        assert_eq!(
            disk_names(&hist),
            vec!["sda".to_string(), "sdb".to_string()]
        );
    }

    #[test]
    fn test_disk_names_empty_when_none() {
        assert_eq!(disk_names(&[]), Vec::<String>::new());
        assert_eq!(disk_names(&[sample(0.0)]), Vec::<String>::new());
    }

    #[test]
    fn test_per_disk_throughput_sums_and_gaps() {
        let mut a = sample(0.0);
        a.disks = vec![disk("sda", Some(1.0), Some(2.0), None)];
        // A sample with a *different* disk — sda is a gap here.
        let mut b = sample(1.0);
        b.disks = vec![disk("sdb", Some(10.0), Some(10.0), None)];
        let series = vec![a, b];
        assert_eq!(per_disk_throughput(&series, "sda"), vec![Some(3.0), None]);
        assert_eq!(per_disk_throughput(&series, "sdb"), vec![None, Some(20.0)]);
        // A disk absent from every sample reads all gaps.
        assert_eq!(per_disk_throughput(&series, "sdc"), vec![None, None]);
    }

    #[test]
    fn test_per_disk_util_propagates_none() {
        let mut a = sample(0.0);
        a.disks = vec![disk("sda", None, None, Some(42.0))];
        let mut b = sample(1.0);
        b.disks = vec![disk("sda", None, None, None)];
        let series = vec![a, b];
        assert_eq!(per_disk_util(&series, "sda"), vec![Some(42.0), None]);
        // A third empty sample: sda is a gap, sdc (absent everywhere) too.
        let c = sample(2.0);
        let all = vec![series[0].clone(), series[1].clone(), c];
        assert_eq!(per_disk_util(&all, "sda"), vec![Some(42.0), None, None]);
        assert_eq!(per_disk_util(&all, "sdc"), vec![None, None, None]);
    }

    #[test]
    fn test_shared_floor_domain_floors_low_values() {
        let series = vec![vec![Some(1.0), Some(2.0)], vec![Some(3.0), Some(4.0)]];
        assert_eq!(
            shared_floor_domain(&series, 1_000_000.0),
            (0.0, 1_000_000.0)
        );
    }

    #[test]
    fn test_shared_floor_domain_uses_max_value() {
        let series = vec![
            vec![Some(2_000_000.0), Some(20_000_000.0)],
            vec![Some(5_000_000.0)],
        ];
        assert_eq!(
            shared_floor_domain(&series, 1_000_000.0),
            (0.0, 20_000_000.0)
        );
    }

    #[test]
    fn test_shared_floor_domain_all_none_floor() {
        assert_eq!(
            shared_floor_domain(&[vec![None, None]], 1_000_000.0),
            (0.0, 1_000_000.0)
        );
    }

    /// `disk_util_readout` shows the busiest disk's percent (not a sum), and
    /// "-" when no disk has a reading.
    #[rstest]
    #[case::single(
        vec![crate::disk_status::DiskSample {
            name: "sda".into(),
            read_bps: Some(0.0),
            write_bps: Some(0.0),
            util_pct: Some(42.0),
        }],
        "Util 42%"
    )]
    #[case::multi(
        vec![
            crate::disk_status::DiskSample {
                name: "a".into(),
                read_bps: None,
                write_bps: None,
                util_pct: Some(10.0),
            },
            crate::disk_status::DiskSample {
                name: "b".into(),
                read_bps: None,
                write_bps: None,
                util_pct: Some(77.0),
            },
        ],
        "Util 77%"
    )]
    #[case::none(
        vec![crate::disk_status::DiskSample {
            name: "sda".into(),
            read_bps: None,
            write_bps: None,
            util_pct: None,
        }],
        "Util -"
    )]
    fn test_disk_util_readout(
        #[case] disks: Vec<crate::disk_status::DiskSample>,
        #[case] expected: &str,
    ) {
        assert_eq!(disk_util_readout(&disks), expected);
    }

    // ---- x/y mappings ---------------------------------------------------

    const FILL: usize = 10;
    const CAP: usize = 120;

    #[test]
    fn test_sample_x_single_sample_sits_at_left_edge() {
        // A lone sample is the first of the warm-up phase: it anchors the
        // trace to the left edge (not the right), so the next samples visibly
        // grow to the right.
        assert_eq!(
            sample_x(0, 1, FILL, CAP, 400.0),
            0.0,
            "a single sample anchors the left edge during warm-up"
        );
    }

    #[test]
    fn test_sample_x_warmup_left_anchored_evenly_spaced() {
        // During the warm-up (n <= fill) the trace is left-anchored: the
        // oldest pinned to the left edge and each sample one (wide) slot to
        // the right, so the newest still short of the right edge.
        let w = 1200.0;
        let warm_slot = w / (FILL - 1) as f64; // 12 = 1200/99
        for n in 1..=FILL {
            for i in 0..n {
                let expected = i as f64 * warm_slot;
                assert!(
                    (sample_x(i, n, FILL, CAP, w) - expected).abs() < 1e-9,
                    "n={n} i={i}: left-anchored, {i} slots from the left"
                );
            }
        }
        // The newest is strictly below the right edge until the last warm-up
        // sample — that is what makes the trace "fill" rather than snap.
        assert!(
            (sample_x(FILL - 2, FILL - 1, FILL, CAP, w) - w).abs() > 1e-9,
            "one short of fill the newest has not yet reached the right edge"
        );
    }

    #[test]
    fn test_sample_x_fills_full_width_at_fill() {
        // By the `fill`-th sample both edges are touched: oldest at the left,
        // newest at the right — the pane is full (≈ 10 s at the default cadence).
        let w = 400.0;
        assert_eq!(
            sample_x(0, FILL, FILL, CAP, w),
            0.0,
            "oldest is on the left edge at fill"
        );
        assert_eq!(
            sample_x(FILL - 1, FILL, FILL, CAP, w),
            w,
            "newest reaches the right edge exactly at fill"
        );
    }

    #[test]
    fn test_sample_x_settle_ramp_is_continuous_and_monotonic() {
        // Past `fill` the newest stays pinned to the right edge while the slot
        // spacing eases monotonically from the warm width down to the steady
        // width. Continuity at the boundary: the warm and settle expressions
        // agree at n = fill (both reach the left edge at i = 0).
        let w = 400.0;
        let warm_slot = w / (FILL - 1) as f64;
        let steady_slot = w / (CAP - 1) as f64;
        let ramp = (CAP - FILL) as f64;
        let mut prev_slot = warm_slot;
        for n in FILL + 1..=CAP {
            let t = (n - FILL) as f64 / ramp;
            let slot = warm_slot + t * (steady_slot - warm_slot);
            assert!(
                slot <= prev_slot + 1e-12,
                "n={n}: slot must monotonically shrink while settling"
            );
            prev_slot = slot;
            // Newest always pinned to the right edge once settled.
            assert!(
                (sample_x(n - 1, n, FILL, CAP, w) - w).abs() < 1e-9,
                "newest of {n} settles to the right edge"
            );
            // The window spans a growing time span: the oldest sample reports a
            // negative x once it scrolls off the left edge (the painter clips it),
            // rather than clamping to the left edge where a cluster would stack.
            let x_oldest = sample_x(0, n, FILL, CAP, w);
            assert!(
                x_oldest <= w,
                "n={n}: oldest x stays at or off the left edge (may be negative)"
            );
        }
        // At the steady window the full capacity of samples spans the width
        // (a float hair past 0 is fine: at the boundary the oldest just scrolls
        // off the edge).
        assert!(
            (sample_x(0, CAP, FILL, CAP, w) - 0.0).abs() < 1e-6,
            "oldest of a full window sits on (or off) the left edge"
        );
        assert_eq!(
            sample_x(CAP - 1, CAP, FILL, CAP, w),
            w,
            "newest of a full window sits on the right edge"
        );
    }

    #[test]
    fn test_sample_x_scroll_offs_the_left_edge() {
        // Beyond capacity, samples that sit more than `w` behind the newest have
        // scrolled off the left edge: `sample_x` reports a negative x for them
        // (the painter clips them away) instead of clamping them onto the left
        // edge, where the whole stale history would stack into one vertical line.
        // The newest stays pinned to the right edge and the left half is in-bounds.
        let w = 400.0;
        for n in CAP..=CAP + 50 {
            for i in 0..n {
                let x = sample_x(i, n, FILL, CAP, w);
                assert!(
                    x <= w && x > -w * 2.0,
                    "n={n} i={i}: x in (-{w2}, {w}] (negative = off the left edge)",
                    w2 = w * 2.0
                );
            }
            assert!(
                (sample_x(n - 1, n, FILL, CAP, w) - w).abs() < 1e-9,
                "newest at the right edge"
            );
            // At least the left half of the window is still in-bounds (the newest
            // samples), so the trace still reaches the left edge rather than
            // vanishing entirely.
            assert!(sample_x(n / 2, n, FILL, CAP, w) >= 0.0);
        }
    }

    // ---- value→y mapping (frac_range) -----------------------------------

    #[test]
    fn test_frac_range_maps_min_max_and_clamps() {
        // 0-anchored case (CPU/memory/frequency axes): bottom is 0, top is max.
        assert_eq!(frac_range(100.0, 0.0, 100.0), 0.0, "max -> top");
        assert_eq!(frac_range(0.0, 0.0, 100.0), 1.0, "zero -> bottom");
        assert!(
            (frac_range(50.0, 0.0, 100.0) - 0.5).abs() < 1e-9,
            "midpoint"
        );
        assert_eq!(frac_range(150.0, 0.0, 100.0), 0.0, "over clamps to top");
        assert_eq!(frac_range(-20.0, 0.0, 100.0), 1.0, "under clamps to bottom");
        assert!(
            (frac_range(3200.0, 0.0, 4000.0) - 0.2).abs() < 1e-9,
            "freq scale"
        );
        assert_eq!(
            frac_range(5000.0, 0.0, 4000.0),
            0.0,
            "freq over-domain clamps"
        );
        assert_eq!(frac_range(500.0, 0.0, 0.0), 1.0, "max <= min -> bottom");
        // Measured band (temperature): min maps to the bottom, max to the top.
        assert_eq!(frac_range(20.0, 20.0, 120.0), 1.0, "min maps to the bottom");
        assert_eq!(frac_range(120.0, 20.0, 120.0), 0.0, "max maps to the top");
        assert!(
            (frac_range(70.0, 20.0, 120.0) - 0.5).abs() < 1e-9,
            "midpoint"
        );
        // Out of band clamps to the edges rather than spilling off the plot.
        assert_eq!(
            frac_range(200.0, 20.0, 120.0),
            0.0,
            "over-band clamps to top"
        );
        assert_eq!(
            frac_range(-5.0, 20.0, 120.0),
            1.0,
            "under-band clamps to bottom"
        );
        // A degenerate band (min == max) must not divide by zero -> bottom.
        assert_eq!(
            frac_range(50.0, 50.0, 50.0),
            1.0,
            "zero-span band -> bottom"
        );
    }

    #[test]
    fn test_auto_domain_no_samples_falls_back() {
        // All `None` (no sensor present): the fallback band is returned intact,
        // so an absent frequency still anchors to the `scaling_max_freq`
        // ceiling and an absent temperature to 100 °C.
        let none: Vec<Option<f64>> = vec![None, None, None];
        assert_eq!(
            auto_domain(&none, (0.0, 4000.0), FREQ_MIN_SPAN, AUTO_DOMAIN_PAD),
            (0.0, 4000.0),
            "freq fallback is returned verbatim"
        );
        assert_eq!(
            auto_domain(&none, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD),
            (0.0, 100.0),
            "temp fallback is returned verbatim"
        );
        assert_eq!(
            auto_domain(&Vec::new(), (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD),
            (0.0, 100.0),
            "empty history falls back too"
        );
    }

    #[test]
    fn test_auto_domain_zooms_to_measured_band_with_padding() {
        // A 50–85 °C reading should yield a band that contains the measured
        // extremes with the `pad` headroom on each side (so the trace clears
        // the top/bottom plot edges). The band is `[lo - pad, hi + pad]` where
        // `pad = pad_frac * max(hi - lo, min_span)`.
        let temps: Vec<Option<f64>> = vec![Some(50.0), Some(58.0), Some(85.0), Some(80.0)];
        let (min, max) = auto_domain(&temps, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
        let (lo, hi) = (50.0, 85.0);
        assert!(
            min <= lo && max >= hi,
            "band [{min}, {max}] must contain the measured [{lo}, {hi}]"
        );
        let width = (hi - lo).max(TEMP_MIN_SPAN);
        let pad = AUTO_DOMAIN_PAD * width;
        assert!(
            (min - (lo - pad)).abs() < 1e-9,
            "min {min} == lo {lo} minus pad {pad}"
        );
        assert!(
            (max - (hi + pad)).abs() < 1e-9,
            "max {max} == hi {hi} plus pad {pad}"
        );
        assert!(max > min, "band must be non-degenerate");
    }

    #[test]
    fn test_auto_domain_constant_floors_to_min_span() {
        // A near-constant reading (85,85) must not collapse: the band widens to
        // at least `min_span` around the value, then gains the pad on each side.
        let temps: Vec<Option<f64>> = vec![Some(85.0), Some(85.0)];
        let (min, max) = auto_domain(&temps, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
        let span = max - min;
        assert!(
            span >= TEMP_MIN_SPAN,
            "span {span} must be >= the {floor} °C floor",
            floor = TEMP_MIN_SPAN
        );
        // Both ends contain the measured value.
        assert!(min <= 85.0 && max >= 85.0, "value must sit inside the band");
        assert!(
            max > min,
            "constant reading must still have a non-zero span"
        );
    }

    #[test]
    fn test_auto_domain_single_sample_floor() {
        // A lone sample below the floor still yields a band of at least the
        // min span (floored) plus pad, and never inverts.
        let one: Vec<Option<f64>> = vec![Some(10.0)];
        let (min, max) = auto_domain(&one, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
        assert!(
            max > min,
            "a single sample must produce a non-degenerate band"
        );
        assert!(min >= 0.0, "band must not run below zero after clamping");
    }

    #[test]
    fn test_auto_domain_mixed_none_values() {
        // `None` entries (sensor gaps) are ignored; present values still drive
        // the band. The band reflects the observed range of the good readings.
        let v: Vec<Option<f64>> = vec![Some(40.0), None, Some(90.0), None];
        let (min, max) = auto_domain(&v, (0.0, 100.0), TEMP_MIN_SPAN, AUTO_DOMAIN_PAD);
        assert!(
            min <= 40.0 && max >= 90.0,
            "good readings sit inside the band"
        );
        assert!(max > min, "non-degenerate band from the good readings");
    }

    // ---- run splitting --------------------------------------------------

    #[test]
    fn test_iter_some_runs_contiguous() {
        let v: Vec<Option<f64>> = vec![Some(1.0), Some(2.0), Some(3.0)];
        assert_eq!(iter_some_runs(&v), vec![0..3]);
    }

    #[test]
    fn test_iter_some_runs_blank_middle() {
        let v: Vec<Option<f64>> = vec![Some(1.0), None, Some(3.0), None, Some(5.0)];
        assert_eq!(iter_some_runs(&v), vec![0..1, 2..3, 4..5]);
    }

    #[test]
    fn test_iter_some_runs_all_none() {
        let v: Vec<Option<f64>> = vec![None, None, None];
        assert!(iter_some_runs(&v).is_empty());
    }

    #[test]
    fn test_iter_some_runs_empty() {
        let v: Vec<Option<f64>> = Vec::new();
        assert!(iter_some_runs(&v).is_empty());
    }

    #[test]
    fn test_iter_some_runs_leading_trailing_gaps() {
        let v: Vec<Option<f64>> = vec![None, Some(1.0), Some(2.0), None];
        assert_eq!(iter_some_runs(&v), vec![1..3]);
    }

    // ---- palette + layout bounds ----------------------------------------

    #[test]
    fn test_series_points_land_in_bounds() {
        let s = samples(&[0.0, 25.0, 50.0, 75.0, 100.0]);
        let w = 400.0;
        let h = 90.0;
        let left = 20.0;
        let right = 10.0;
        let plot = plot_rect(w, h, left, right);
        let n = s.len();
        for (i, smp) in s.iter().enumerate() {
            let x = plot.ox + sample_x(i, n, FILL, CAP, plot.w);
            let y = plot.oy + frac_range(smp.cpu, 0.0, 100.0) * plot.h;
            assert!((0.0..=w).contains(&x), "x at sample {i} in [0, {w})");
            assert!((0.0..=h).contains(&y), "y at sample {i} in [0, {h})");
        }
        assert_eq!(plot.w + left + right, w, "plot + gutters fill widget width");
    }

    #[test]
    fn test_four_series_values_land_in_bounds() {
        let w = 400.0;
        let h = 110.0;
        let plot = plot_rect(w, h, 30.0, 30.0);
        let vals: Vec<Option<f64>> = vec![
            Some(800.0),
            Some(1200.0),
            Some(2600.0),
            Some(4000.0),
            Some(5000.0), // over-domain clamps
        ];
        for (i, v) in vals.iter().enumerate() {
            let v = v.expect("present");
            let x = plot.ox + sample_x(i, vals.len(), FILL, CAP, plot.w);
            let y = plot.oy + frac_range(v, 0.0, 4000.0) * plot.h;
            assert!((0.0..=w).contains(&x), "freq x in [0, {w})");
            assert!((0.0..=h).contains(&y), "freq y in [0, {h})");
        }
        let temps: Vec<Option<f64>> = vec![Some(20.0), Some(45.0), Some(75.0), Some(100.0)];
        for v in temps.iter() {
            let v = v.expect("present");
            let y = plot.oy + frac_range(v, 0.0, 100.0) * plot.h;
            assert!((0.0..=h).contains(&y), "{v} °C must fit in [0, {h})");
        }
    }

    #[test]
    fn test_single_sample_is_left_anchored_in_bounds() {
        let w = 300.0;
        let h = 80.0;
        let plot = plot_rect(w, h, 25.0, 0.0);
        // A lone sample anchors the left edge of the plot (just inside the
        // left gutter), so the trace grows to the right from there.
        let x = plot.ox + sample_x(0, 1, FILL, CAP, plot.w);
        let y = plot.oy + frac_range(55.0, 0.0, 100.0) * plot.h;
        assert_eq!(x, plot.ox, "a lone 'now' sample sits on the left plot edge");
        assert!((0.0..=w).contains(&x), "x in [0, {w}]");
        assert!((0.0..=h).contains(&y));
    }
}
