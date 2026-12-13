//! The application window: toolbar (filter toggle, settings popover), the
//! process view, the detail pane, and the chart tabs.

use gtk4::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::config::RefreshInterval;
use crate::metrics::{Sample, SystemMetrics};
use crate::process::ProcessItem;
use crate::process_list::ProcessList;
use crate::process_view::ProcessView;
use crate::settings::{settings_path, UserSettings};
use crate::signal::Signal;
use crate::usage_graph::{paint_usage_chart, ChartConfig, ChartPane};

const CSS: &str = include_str!("ui.css");

/// The name the window publishes as its icon. The same name must exist in the
/// user's icon theme and in the `share/` desktop entry's `Icon=`, or docks show
/// none; tests pin the two in-repo copies.
pub const WINDOW_ICON_NAME: &str = "simpletaskmgr";

/// The canonical rasterized icon, embedded so tests can verify decodability
/// without a display or a CWD dependency.
#[cfg(test)]
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../icons/simpletaskmgr-128.png");

/// Decode the embedded icon without a display: `(width, height)`, or `None` if
/// the bytes are corrupt.
#[cfg(test)]
fn window_icon_dimensions() -> Option<(i32, i32)> {
    let bytes = gtk4::glib::Bytes::from_static(WINDOW_ICON_PNG);
    let stream = gtk4::gio::MemoryInputStream::from_bytes(&bytes);
    let cancellable: Option<gtk4::gio::Cancellable> = None;
    gtk4::gdk_pixbuf::Pixbuf::from_stream(&stream, cancellable.as_ref())
        .ok()
        .map(|icon| (icon.width(), icon.height()))
}

/// The widgets of the `Settings` popover, so handlers and the reset path can
/// address them without a name lookup.
pub struct SettingsWidgets {
    /// The toolbar button that opens the popover
    pub button: gtk4::MenuButton,
    /// "Show all processes" toggle
    pub check: gtk4::CheckButton,
    /// Radio rows for the refresh-interval presets
    pub list: gtk4::ListBox,
    /// The interval rows, in `RefreshInterval::ALL` order
    pub rows: Vec<gtk4::ListBoxRow>,
    /// "Reset to defaults" button
    pub reset: gtk4::Button,
}

/// The app's mutable state, shared between the timer, the view, and the
/// settings handlers.
pub struct State {
    /// The process list being displayed and refreshed
    pub process_list: ProcessList,
    /// Rolling system-metrics history for the charts
    pub metrics: SystemMetrics,
    /// The selected process, if any (drives the detail pane)
    pub selected_pid: Option<i32>,
    /// Persisted user settings (filter, refresh interval)
    pub settings: UserSettings,
    /// Where the settings are saved (`settings.toml` path)
    pub save_path: std::path::PathBuf,
    /// Number of [`State::refresh`] calls: a correct tick performs **exactly
    /// one** (a second per tick shrinks the CPU-delta window and inflates %CPU).
    pub refresh_count: u64,
    /// The active refresh timer, so it can be cancelled when the interval
    /// setting changes
    pub timer_id: Cell<Option<glib::SourceId>>,
    /// Chart axis + series geometry, built once per `State` so the pane draw
    /// funcs cannot drift from the session config.
    pub chart_cfg: ChartConfig,
    /// A GPU is present and readable through the `amdgpu` sysfs interface. While
    /// `false` it is re-probed on the [`GPU_REPROBE_EVERY_TICKS`] cadence, so a
    /// card that becomes readable later turns GPU sampling and the tab on without
    /// a restart.
    pub gpu_available: bool,
    /// At least one CPU freq/temp source is readable; when `false` (a VM or
    /// container) the pane is omitted from the CPU graph row.
    pub cpu_sensors_available: bool,
}

/// Refresh ticks between re-probes of `/sys/class/drm` on a host that started up
/// with no readable GPU: without a re-probe a hybrid laptop's runtime-PM-
/// suspended discrete card could never turn the feature on mid-session.
pub const GPU_REPROBE_EVERY_TICKS: u64 = 20;

/// Whether refresh tick `refresh_count` is a GPU re-probe tick. Pure, so the
/// cadence is unit-testable without a live `/sys`.
pub fn gpu_reprobe_due(refresh_count: u64) -> bool {
    refresh_count > 0 && refresh_count.is_multiple_of(GPU_REPROBE_EVERY_TICKS)
}

/// Outcome of a Terminate/Kill request, for the pane's status line.
#[derive(Debug)]
pub enum KillStatus {
    /// The signal was delivered to the selected process.
    Sent,
    /// No process was selected.
    NoSelection,
    /// The signal was **refused before delivery**: the process left between the
    /// last refresh and the click and its PID was reused, so delivering would
    /// have hit a different process (TOCTOU).
    Reused {
        /// The signal that was requested.
        signal: Signal,
        /// The pid the signal was about to be aimed at.
        pid: i32,
    },
    /// `kill(2)` refused the delivery.
    Failed {
        /// The signal that was requested.
        signal: Signal,
        /// The pid the signal was aimed at.
        pid: i32,
        /// The OS error from `kill(2)` (e.g. EPERM, ESRCH).
        cause: std::io::Error,
    },
}

impl State {
    /// Constructs state at the conventional settings location.
    pub fn new() -> Self {
        Self::with_settings_path(settings_path())
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    /// Construct state that loads and persists settings at `path` (tests use a
    /// temporary path). Probes the GPU once and takes one initial sample.
    pub fn with_settings_path(path: std::path::PathBuf) -> Self {
        let settings = UserSettings::load(&path);
        let mut process_list = ProcessList::init();
        process_list.set_show_all(settings.show_all);
        // One probe, one observation: `gpu_available` describes exactly the
        // same read as `gpu`, so the two can never disagree.
        let gpu = crate::gpu_status::read_gpu_card();
        let gpu_available = gpu.is_some();
        let cpu_sensors_available = crate::cpu_status::cpu_sensors_available();
        let cpu_temp = probe_cpu_temp(cpu_sensors_available);
        let mut metrics = SystemMetrics::new();
        // Initial sample: establish the /proc/stat baseline the same way the
        // CPU path does today; pass the probe result and this tick's memory
        // used-% so the first `Sample`'s GPU and memory fields are populated.
        metrics.push_sample(gpu, crate::metrics::read_meminfo_percent(), cpu_temp);
        Self {
            process_list,
            metrics,
            selected_pid: None,
            settings,
            save_path: path,
            timer_id: Cell::new(None),
            chart_cfg: chart_config(),
            gpu_available,
            cpu_sensors_available,
            refresh_count: 0,
        }
    }

    /// Test-safe constructor around a **fixed** process list: no GPU read and no
    /// live `/proc/[pid]` walk, and `metrics` starts empty so the caller decides
    /// which samples exist.
    pub fn with_processes(path: std::path::PathBuf, items: Vec<ProcessItem>) -> Self {
        let settings = UserSettings::load(&path);
        let mut process_list = ProcessList::new();
        process_list.set_show_all(settings.show_all);
        process_list.processes = items;
        let metrics = SystemMetrics::new();
        Self {
            process_list,
            metrics,
            selected_pid: None,
            settings,
            save_path: path,
            timer_id: Cell::new(None),
            chart_cfg: chart_config(),
            gpu_available: false,
            // Fixture host: assume sensors so window-layout tests see the
            // same pane set on every machine (the probe itself is tested in
            // `cpu_status`, the layout logic in `cpu_graph_row_panes`).
            cpu_sensors_available: true,
            refresh_count: 0,
        }
    }

    /// Take the running refresh timer's id, clearing the slot.
    pub fn take_timer_id(&self) -> Option<glib::SourceId> {
        self.timer_id.take()
    }

    /// Runs one refresh tick: re-read `/proc`, sample the GPU, and push one
    /// CPU/mem/freq/temp/disk sample. Live I/O — unit tests avoid it.
    pub fn refresh(&mut self) {
        self.refresh_count += 1;
        // One `/proc/meminfo` read per tick feeds the memory series; the same
        // file's MemTotal is cached once in `ProcessList` for the MEM% cells.
        let mem_used_pct = crate::metrics::read_meminfo_percent();
        let cpu_temp = probe_cpu_temp(self.cpu_sensors_available);
        self.process_list.update_process_list();
        // Per-tick GPU read. On a host with no readable card we skip the read
        // on most ticks rather than burning work we know will fail, and
        // re-probe on the throttled cadence so a card that wakes up mid
        // session is picked up (see `refresh_gpu`). On a GPU host we read
        // every tick and pass the result; `push_sample` carries the previous
        // reading forward when the read fails, so a momentary backend hiccup
        // doesn't blank the series (same rule as `freq`/`temp`).
        let gpu = self.refresh_gpu(&crate::gpu_status::read_gpu_card);
        self.metrics.push_sample(gpu, mem_used_pct, cpu_temp);
    }

    /// Sample the GPU for one tick, re-probing for a late-appearing card. `probe`
    /// is injected so this stays unit-testable; at most one probe runs per tick.
    pub fn refresh_gpu(
        &mut self,
        probe: &dyn Fn() -> Option<crate::gpu_status::GpuSample>,
    ) -> Option<crate::gpu_status::GpuSample> {
        if self.gpu_available {
            return probe();
        }
        if !gpu_reprobe_due(self.refresh_count) {
            return None;
        }
        let sample = probe();
        if sample.is_some() {
            self.gpu_available = true;
            log::info!("GPU became readable after startup: enabling GPU sampling");
        }
        sample
    }

    /// Set and persist the show-all filter. The caller refreshes to apply it.
    pub fn set_show_all(&mut self, show_all: bool) {
        if self.settings.show_all != show_all {
            self.settings.show_all = show_all;
            self.save_settings();
        }
        self.process_list.set_show_all(show_all);
    }

    /// Set and persist the refresh interval; returns whether it changed, so the
    /// caller knows to restart the timer.
    pub fn set_refresh_interval(&mut self, interval: RefreshInterval) -> bool {
        if self.settings.refresh != interval {
            self.settings.refresh = interval;
            self.save_settings();
            true
        } else {
            false
        }
    }

    /// Reset all settings to defaults; returns whether the interval changed.
    pub fn reset_settings(&mut self) -> bool {
        let defaults = UserSettings::default();
        self.set_show_all(defaults.show_all);
        self.set_refresh_interval(defaults.refresh)
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.save_path) {
            log::error!("Failed to save settings: {e:?}");
        }
    }

    /// Sends `sig` to `selected_pid`, guarding against a reused PID (TOCTOU).
    pub fn kill(&mut self, sig: Signal) -> KillStatus {
        match self.selected_pid {
            None => KillStatus::NoSelection,
            Some(pid) => {
                // TOCTOU guard: the row holds the `starttime` of the process the
                // user *saw*. If the live occupant of that PID differs, the
                // original left and this PID belongs to a stranger — refuse.
                if let (Some(snapshot), Some(live)) = (
                    self.process_list
                        .processes
                        .iter()
                        .find(|p| p.pid == pid)
                        .map(|p| p.value.start_time_ticks)
                        .filter(|t| *t > 0),
                    crate::process::live_start_time_ticks(pid).ok(),
                ) {
                    if live != snapshot {
                        log::warn!("pid {pid} now holds a different process (starttime {live} != {snapshot}) — refusing to send {sig:?}");
                        return KillStatus::Reused { signal: sig, pid };
                    }
                }
                match crate::signal::send_signal(pid, sig) {
                    Ok(()) => KillStatus::Sent,
                    Err(e) => KillStatus::Failed {
                        signal: sig,
                        pid,
                        // Recover the root `kill(2)` error so the UI can tell
                        // EPERM / ESRCH apart.
                        cause: e
                            .root_cause()
                            .downcast_ref::<std::io::Error>()
                            .map(|io| match io.raw_os_error() {
                                Some(code) => std::io::Error::from_raw_os_error(code),
                                None => std::io::Error::other(io.to_string()),
                            })
                            .unwrap_or_else(|| std::io::Error::other(e.root_cause().to_string())),
                    },
                }
            }
        }
    }
}

/// Error pop-up wording for a kill refused because the PID was reused: the
/// process is simply gone and no signal was sent.
pub fn describe_reused(sig: Signal, pid: i32) -> (String, String) {
    let name = sig.name();
    (
        format!("{name} was not sent"),
        format!(
            "The process you selected has exited: PID {pid} already belongs to \
             a different process, so {name} was deliberately not sent."
        ),
    )
}

/// Error pop-up wording for a failed signal delivery, with a plain-language
/// line per `kill(2)` errno.
pub fn describe_failure(sig: Signal, pid: i32, cause: &std::io::Error) -> (String, String) {
    let name = sig.name();
    match cause.raw_os_error() {
        Some(code) if code == libc::EPERM => (
            format!("No permission to send {name} to pid {pid}"),
            format!(
                "The kernel refused the signal (errno EPERM) — most commonly \
                 because the process is owned by another user.\n\n{cause}"
            ),
        ),
        Some(code) if code == libc::ESRCH => (
            format!("Pid {pid} is no longer running"),
            format!("{name} could not be delivered: {cause}"),
        ),
        _ => (
            format!("Could not send {name} to pid {pid}"),
            cause.to_string(),
        ),
    }
}

/// Modal error pop-up for a failed signal delivery. Built from core GTK widgets
/// rather than `MessageDialog`/`AlertDialog`: the family is deprecated in GTK
/// 4.10 and `AlertDialog` has no synchronous response hook in our binding. The
/// OK button holds only a weak window reference to avoid a reference cycle.
pub fn show_failure_popup(window: &impl IsA<gtk4::Window>, title: &str, detail: &str) {
    let dialog = gtk4::Window::builder()
        .transient_for(window)
        .modal(true)
        .resizable(false)
        .default_width(420)
        .title(title)
        .build();

    let body = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    body.set_margin_top(24);
    body.set_margin_end(24);
    body.set_margin_bottom(12);
    body.set_margin_start(24);

    let icon = gtk4::Image::from_icon_name("dialog-error-symbolic");
    let detail_label = gtk4::Label::new(Some(detail));
    detail_label.set_wrap(true);
    detail_label.set_selectable(true);

    let ok = gtk4::Button::with_label("OK");
    // Keep the dialog alive past this function and destroy it on click.
    let held = RefCell::new(Some(dialog.clone()));
    ok.connect_clicked(move |_| {
        if let Some(dlg) = held.borrow_mut().take() {
            dlg.destroy();
        }
    });

    body.append(&icon);
    body.append(&detail_label);
    body.append(&ok);
    dialog.set_child(Some(&body));
    dialog.present();
}

/// (Re)start the refresh timer at `state`'s interval (main loop thread only).
fn restart_timer(
    state: &Rc<RefCell<State>>,
    rebuild: &Rc<dyn Fn()>,
    graph_areas: &Rc<RefCell<Vec<gtk4::DrawingArea>>>,
) {
    if let Some(old) = state.borrow().take_timer_id() {
        old.remove();
    }
    let interval = state.borrow().settings.refresh.as_duration();
    let state_t = state.clone();
    let rebuild_t = rebuild.clone();
    let graphs = graph_areas.clone();
    let id = glib::timeout_add_local(interval, move || {
        // One tick = exactly one `rebuild`; a second `State::refresh` here would
        // inflate every reported %CPU.
        rebuild_t();
        // Read the list every tick rather than snapshotting it: a GPU that appears
        // mid-session appends its panes to `graph_areas`.
        for a in graphs.borrow().iter() {
            a.queue_draw();
        }
        glib::ControlFlow::Continue
    });
    state_t.borrow_mut().timer_id.set(Some(id));
}

/// CPU temperature read, skipped entirely on a host with no CPU hwmon sensor.
fn probe_cpu_temp(sensors_available: bool) -> Option<f64> {
    if sensors_available {
        crate::cpu_status::read_cpu_temp_c()
    } else {
        None
    }
}

/// The session's [`ChartConfig`]: axis maxima read once at startup, with
/// `capacity` pinned to [`SystemMetrics::MAX_HISTORY`].
fn chart_config() -> ChartConfig {
    ChartConfig {
        freq_max_mhz: crate::cpu_status::read_max_freq_mhz().unwrap_or(4000.0),
        mem_max_mb: crate::metrics::read_mem_total_mb().unwrap_or(16.0 * 1024.0),
        // 7 samples ≈ 10 s at the default 1.5 s refresh.
        fill: 7,
        capacity: SystemMetrics::MAX_HISTORY,
    }
}

/// One pane of the usage-graph row: a centered title label above a
/// [`gtk4::DrawingArea`].
fn build_graph_pane(
    state: &Rc<RefCell<State>>,
    title: &'static str,
    pane: ChartPane,
) -> (gtk4::Box, gtk4::DrawingArea) {
    let box_v = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    box_v.set_hexpand(true);

    let label = gtk4::Label::new(Some(title));
    label.set_halign(gtk4::Align::Center);
    box_v.append(&label);

    let drawing = gtk4::DrawingArea::new();
    // Every pane carries a colour+label legend band below the plot, so every
    // pane is `80 + LEGEND_PAD` tall. `80` keeps the plot visually the same
    // size as before; `LEGEND_PAD` is the band reserved for the swatch+label
    // row (see `usage_graph::paint_legend`).
    drawing.set_content_height(80 + crate::usage_graph::LEGEND_PAD as i32);
    drawing.set_hexpand(true);
    drawing.add_css_class("graph-area");
    let st = state.clone();
    let header = label.clone();
    let readout = pane_readout(pane);
    drawing.set_draw_func(move |da, cr: &gtk4::cairo::Context, w: i32, h: i32| {
        // Hold the state borrow for the whole closure: `samples` is a borrowed
        // `&[Sample]` slice of the history (no clone), so it must not outlive
        // the `Ref` guard.
        let st_ref = st.borrow();
        let samples = st_ref.metrics.history();
        let cfg = st_ref.chart_cfg;
        // Theme foreground (text) colour for the disk-legend device *names*,
        // so they read on both light and dark themes. The swatch carries each
        // disk's colour; the name itself stays in the theme's normal text
        // colour. Falls back to a mid-grey if the lookup is unavailable.
        // `style_context()` and `lookup_color` were deprecated in GTK 4.10 in
        // favour of `gtk::CSS::resolve`, but `resolve` only works on values
        // set by us, not on the theme's built-in `theme_fg_color` — so we
        // allow the deprecation here (it is the sanctioned way to read a
        // theme-defined colour) and pull the RGBA out with the `.red()`
        // accessor (not a field — the field accessors on `gdk::RGBA` were
        // removed in 0.11).
        #[allow(deprecated)]
        let text_rgba = da
            .style_context()
            .lookup_color("theme_fg_color")
            .map(|c| (c.red() as f64, c.green() as f64, c.blue() as f64))
            .unwrap_or((0.5, 0.5, 0.5));
        // Keep the pane header in sync with the newest sample so the current
        // values are always readable even when a low/flat line is hard to see.
        if let Some(last) = samples.last() {
            header.set_text(&readout(last, &cfg));
        }
        paint_usage_chart(cr, w as f64, h as f64, samples, &cfg, pane, text_rgba);
    });
    box_v.append(&drawing);

    (box_v, drawing)
}

/// Which panes the CPU graph row contains. The "CPU Freq & Temp" pane is dropped
/// on a host with no readable freq/temp source, where it would plot empty axes
/// all session. Pure, so the rule is unit-testable.
fn cpu_graph_row_panes(cpu_sensors_available: bool) -> Vec<(&'static str, ChartPane)> {
    let mut panes = vec![("CPU & Memory", ChartPane::CpuMem)];
    if cpu_sensors_available {
        panes.push(("CPU Freq & Temp", ChartPane::FreqTemp));
    }
    panes
}

/// The formatter rendering a pane's header readout, resolved once per pane at
/// build time so the draw func pays no per-frame `match`.
fn pane_readout(pane: ChartPane) -> fn(&Sample, &ChartConfig) -> String {
    match pane {
        ChartPane::CpuMem => {
            |s: &Sample, cfg| crate::usage_graph::cpu_mem_readout(s.cpu, s.mem, cfg.mem_max_mb)
        }
        ChartPane::FreqTemp => |s, _| crate::usage_graph::freq_temp_readout(s.freq, s.temp),
        ChartPane::GpuUseVram => {
            |s, _| crate::usage_graph::gpu_use_vram_readout(s.gpu_use, s.gpu_vram)
        }
        ChartPane::GpuTemp => |s, _| crate::usage_graph::gpu_temp_readout(s.gpu_temp),
        ChartPane::DiskThroughput => |s, _| crate::usage_graph::disk_throughput_readout(&s.disks),
        ChartPane::DiskUtil => |s, _| crate::usage_graph::disk_util_readout(&s.disks),
    }
}

/// GPU tab panes.
const GPU_PANES: [(&str, ChartPane); 2] = [
    ("GPU Use & VRAM", ChartPane::GpuUseVram),
    ("GPU Temp", ChartPane::GpuTemp),
];

/// Disk I/O tab panes.
const DISK_PANES: [(&str, ChartPane); 2] = [
    ("Disk Throughput", ChartPane::DiskThroughput),
    ("Disk Utilization", ChartPane::DiskUtil),
];

/// Build one horizontal graph tab: a pane per pair, redrawn in lockstep.
fn build_graph_row(
    state: &Rc<RefCell<State>>,
    panes: &[(&'static str, ChartPane)],
) -> (gtk4::Box, Vec<gtk4::DrawingArea>) {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    row.set_hexpand(true);

    let mut areas = Vec::new();
    for (i, &(title, pane)) in panes.iter().enumerate() {
        if i > 0 {
            row.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        }
        let (pane_w, drawing) = build_graph_pane(state, title, pane);
        row.append(&pane_w);
        areas.push(drawing);
    }

    (row, areas)
}

/// Add the GPU tab to an already-built window the first time a GPU becomes
/// readable: a card that was suspended, unbound, or passed through to a VM at
/// launch would otherwise leave the tab absent for the whole session. Idempotent
/// (`added`); returns whether this call added it.
pub fn ensure_gpu_tab(
    state: &Rc<RefCell<State>>,
    stack: &gtk4::Stack,
    graphs: &Rc<RefCell<Vec<gtk4::DrawingArea>>>,
    added: &Cell<bool>,
) -> bool {
    if added.get() {
        return false;
    }
    let available = state.borrow().gpu_available;
    if !available {
        return false;
    }
    added.set(true);
    let (gpu_row, gpu_areas) = build_graph_row(state, &GPU_PANES);
    stack.add_titled(&gpu_row, Some("gpu"), "GPU");
    graphs.borrow_mut().extend(gpu_areas);
    log::info!("GPU became readable: added the GPU tab to the open window");
    true
}

/// Build the `Settings` button and its popover.
fn build_settings_popover() -> SettingsWidgets {
    let settings_btn = gtk4::MenuButton::new();
    settings_btn.set_icon_name("open-menu-symbolic");
    settings_btn.add_css_class("settings-btn");

    let popover = gtk4::Popover::new();
    popover.set_has_arrow(true);
    popover.set_position(gtk4::PositionType::Bottom);
    let pop_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    pop_box.add_css_class("settings-popover");

    let show_all_check = gtk4::CheckButton::new();
    show_all_check.set_label(Some("Show all processes"));
    pop_box.append(&show_all_check);

    let refresh_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let refresh_lbl = gtk4::Label::new(Some("Refresh interval"));
    refresh_lbl.add_css_class("settings-label");
    refresh_row.append(&refresh_lbl);
    let refresh_list = gtk4::ListBox::new();
    refresh_list.add_css_class("settings-refresh");
    refresh_list.set_selection_mode(gtk4::SelectionMode::Single);
    let mut refresh_rows: Vec<gtk4::ListBoxRow> = Vec::new();
    for interval in RefreshInterval::ALL {
        let row = gtk4::ListBoxRow::new();
        let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        let row_lbl = gtk4::Label::new(Some(interval.label()));
        row_lbl.add_css_class("settings-refresh-row");
        row_lbl.set_xalign(0.0);
        row_box.append(&row_lbl);
        row.set_child(Some(&row_box));
        refresh_list.append(&row);
        refresh_rows.push(row);
    }
    refresh_row.append(&refresh_list);
    pop_box.append(&refresh_row);

    let reset_btn = gtk4::Button::new();
    reset_btn.set_label("Reset to defaults");
    reset_btn.add_css_class("settings-reset");
    pop_box.append(&reset_btn);

    popover.set_child(Some(&pop_box));
    settings_btn.set_popover(Some(&popover));

    SettingsWidgets {
        button: settings_btn,
        check: show_all_check,
        list: refresh_list,
        rows: refresh_rows,
        reset: reset_btn,
    }
}

/// Registry of the one main window. The app is a single-instance `GApplication`,
/// so a second launch re-fires `activate`; without this guard that would build a
/// second state, timer, and window.
#[derive(Clone)]
pub struct WindowRef {
    window: Rc<RefCell<Option<gtk4::ApplicationWindow>>>,
}

impl Default for WindowRef {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowRef {
    /// Empty handle; the window is registered by [`activate`](Self::activate).
    pub fn new() -> Self {
        Self {
            window: Rc::new(RefCell::new(None)),
        }
    }

    /// First launch: create state + window and show them; a duplicate launch
    /// presents the existing one. Returns whether a new window was created.
    pub fn activate(&self, app: &gtk4::Application) -> bool {
        if let Some(window) = self.window.borrow().clone() {
            log::info!("Second launch: presenting the existing window");
            window.present();
            return false;
        }
        let state = Rc::new(RefCell::new(State::new()));
        let (window, _settings) = build_window(app, &state);
        self.window.borrow_mut().replace(window.clone());
        window.set_visible(true);
        true
    }

    /// The main window, once created (main loop thread only).
    pub fn window(&self) -> Option<gtk4::ApplicationWindow> {
        self.window.borrow().clone()
    }
}

/// Build the main window and wire the refresh timer around `state` (the app's
/// single source of truth, created in `main`); also returns the settings widgets.
pub fn build_window(
    app: &gtk4::Application,
    state: &Rc<RefCell<State>>,
) -> (gtk4::ApplicationWindow, SettingsWidgets) {
    let window = gtk4::ApplicationWindow::new(app);
    window.set_title(Some("Simple Task Manager"));
    // Publish the icon by *name*: a per-window pixel icon is not portable over
    // Wayland, so the image must exist in the icon theme under this name.
    window.set_icon_name(Some(WINDOW_ICON_NAME));
    window.set_default_size(940, 600);
    window.add_css_class("app-root");

    load_css();

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    window.set_child(Some(&root));

    // A `Stack` holds every graph row (CPU / Mem, Disk I/O, and — when a GPU
    // is present — GPU) and a `StackSwitcher` above it is the tab bar the
    // user clicks to pick which one to show. The stack always starts on the
    // CPU / Mem row; we deliberately don't persist the user's choice, so a
    // restart always lands there. The GPU tab is added when a GPU was
    // detected (see `gpu_available`), and inserted into the live stack later
    // if a card only becomes readable mid-session (`ensure_gpu_tab`); the
    // other two are present on every host.
    let cpu_panes = cpu_graph_row_panes(state.borrow().cpu_sensors_available);
    let (cpu_row, mut graph_areas) = build_graph_row(state, &cpu_panes);
    let (disk_row, disk_areas) = build_graph_row(state, &DISK_PANES);
    graph_areas.extend(disk_areas);
    let gpu_available = state.borrow().gpu_available;

    let stack = gtk4::Stack::new();
    let switcher = gtk4::StackSwitcher::new();
    switcher.set_stack(Some(&stack));
    stack.add_titled(&cpu_row, Some("cpu"), "CPU / Mem");
    stack.add_titled(&disk_row, Some("disk"), "Disk I/O");
    stack.set_visible_child_name("cpu");
    if gpu_available {
        let (gpu_row, gpu_areas) = build_graph_row(state, &GPU_PANES);
        graph_areas.extend(gpu_areas);
        stack.add_titled(&gpu_row, Some("gpu"), "GPU");
    }
    // The tick's redraw list is shared with the refresh closure: when a GPU
    // appears mid-session its two panes are appended here (see
    // `ensure_gpu_tab`) and repaint from that tick on.
    let graph_areas = Rc::new(RefCell::new(graph_areas));
    // Whether the GPU tab exists in the stack: set here when it was built at
    // startup, set by `ensure_gpu_tab` when it is inserted later.
    let gpu_tab_added = Rc::new(Cell::new(gpu_available));
    root.append(&switcher);
    root.append(&stack);
    // ---- Body: the process list + detail pane, one self-contained widget ----
    // Sorting, selection, row recycling, and the detail pane are all owned by
    // the view (natively in GTK); the app drives it with one `update` per tick.
    let view = Rc::new(ProcessView::new());
    root.append(view.widget());

    let settings = build_settings_popover();

    // ---- Header bar (titlebar) with the trailing Settings control ---------------
    let header_bar = gtk4::HeaderBar::new();
    header_bar.pack_end(&settings.button);
    window.set_titlebar(Some(&header_bar));

    // ---- Refresh closure: one tick = state refresh + one view update -----------
    let rebuild: Rc<dyn Fn()> = {
        let state_u = state.clone();
        let view_u = view.clone();
        let stack_u = stack.clone();
        let graphs_u = graph_areas.clone();
        let gpu_tab_u = gpu_tab_added.clone();
        Rc::new(move || {
            state_u.borrow_mut().refresh();
            // A GPU that became readable on this tick (throttled re-probe,
            // see `State::refresh_gpu`) gets its tab in the open window.
            ensure_gpu_tab(&state_u, &stack_u, &graphs_u, &gpu_tab_u);
            // Clone the snapshot out *before* the GTK call and drop the borrow
            // first: `update` may fire the selection callback during its model
            // commit, and the callback below borrows `state` (spec B2).
            let procs = state_u.borrow().process_list.processes.clone();
            view_u.update(&procs);
        })
    };

    // ---- Selection -> app state -------------------------------------------------
    // The view owns the detail pane; the app keeps the selected PID (spec D4)
    // for the signal path.
    {
        let state_s = state.clone();
        view.connect_selection_changed(move |pid| {
            state_s.borrow_mut().selected_pid = pid;
        });
    }

    // ---- Escape deselects (spec D7) --------------------------------------------
    // Attached to the *window* in the CAPTURE phase. (Not BUBBLE: a measured
    // live run with focus on the header button showed the window's capture
    // controller fires while its bubble controller never does — the toplevel's
    // own bubble controllers are not visited when the event target is a
    // descendant.) An open full-value popover claims `Escape` (GTK closes it
    // first), so the popover guard proceeds for GTK's default handling.
    {
        let view_e = view.clone();
        let esc = gtk4::EventControllerKey::new();
        esc.set_propagation_phase(gtk4::PropagationPhase::Capture);
        esc.connect_key_pressed(move |_c, keyval, _keycode, _state| {
            use glib::translate::IntoGlib;
            if keyval.into_glib() == gtk4::gdk::Key::Escape.into_glib() {
                let d = view_e.detail_labels();
                let popover_open = d.name_popover.is_visible() || d.command_popover.is_visible();
                if !popover_open && view_e.selected_pid().is_some() {
                    view_e.deselect();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        window.add_controller(esc);
    }

    // ---- Signal buttons -> State::kill (spec D5) --------------------------------
    // The detail pane forwards its button clicks with the requested signal;
    // the app sends it to `selected_pid` and reports the outcome in the
    // pane's status line. On success, run one refresh so the doomed process
    // leaves the list without waiting for the next tick.
    {
        let state_s = state.clone();
        let view_s = view.clone();
        let view_in = view_s.clone(); // the closure's own handle (receiver borrows view_s)
        let rebuild_s = rebuild.clone();
        let window_in = window.clone();
        view_s.connect_signal_requested(move |sig| {
            let status = state_s.borrow_mut().kill(sig);
            let pid = state_s.borrow().selected_pid;
            match (pid, status) {
                (_, KillStatus::Sent) => {
                    if let Some(p) = pid {
                        view_in.set_status(&format!("{} sent to pid {p}", sig.name()));
                    }
                    rebuild_s();
                }
                // The buttons are visible only while a process is selected;
                // still handle the impossible case gracefully instead of
                // assuming.
                (_, KillStatus::NoSelection) => {}
                // The PID was reused: the selected process left and a new
                // occupant took the PID — the signal was intentionally NOT
                // sent. Report it as such (the target of the user's click is
                // simply gone).
                (_, KillStatus::Reused { signal, pid }) => {
                    view_in
                        .set_status(&format!("{} not sent: pid {pid} was reused", signal.name()));
                    let (title, detail) = describe_reused(signal, pid);
                    show_failure_popup(&window_in, &title, &detail);
                }
                // Delivery failed (EPERM on another user's process, ESRCH
                // when the process left in the meantime, …): report it in the
                // pane's status line *and* surface an error pop-up.
                (_, KillStatus::Failed { signal, pid, cause }) => {
                    view_in.set_status(&format!("{} failed: {cause}", signal.name()));
                    let (title, detail) = describe_failure(signal, pid, &cause);
                    show_failure_popup(&window_in, &title, &detail);
                }
            }
        });
    }

    // ---- Settings popover handlers ----------------------------------------------
    // Initialize the widgets from the loaded settings.
    let loaded = state.borrow().settings.clone();
    settings.check.set_active(loaded.show_all);
    // The User column only carries information when the list can span more
    // than one owner; hide it while the user-only filter is on.
    view.set_user_column_visible(loaded.show_all);
    let initial_idx = RefreshInterval::ALL
        .iter()
        .position(|i| *i == loaded.refresh)
        .unwrap_or(1);
    settings.list.select_row(Some(&settings.rows[initial_idx]));
    {
        let state_t = state.clone();
        let rebuild_t = rebuild.clone();
        let view_t = view.clone();
        settings.check.connect_toggled(move |chk| {
            let active = chk.is_active();
            state_t.borrow_mut().set_show_all(active);
            view_t.set_user_column_visible(active);
            // Rebuild now (one refresh) so the filter change takes effect
            // immediately rather than waiting up to the next refresh tick.
            rebuild_t();
        });
    }
    {
        let state_c = state.clone();
        let rows_c = settings.rows.clone();
        let rebuild_c = rebuild.clone();
        let graphs_c = graph_areas.clone();
        settings.list.connect_row_activated(move |_list, row| {
            if let Some(pos) = rows_c.iter().position(|r| *r == *row) {
                if let Some(interval) = RefreshInterval::ALL.get(pos) {
                    let changed = state_c.borrow_mut().set_refresh_interval(*interval);
                    if changed {
                        restart_timer(&state_c, &rebuild_c, &graphs_c);
                        // Apply immediately: one refresh + view update.
                        rebuild_c();
                    }
                }
            }
        });
    }
    {
        let state_r = state.clone();
        let rebuild_r = rebuild.clone();
        let graphs_r = graph_areas.clone();
        let check_w = settings.check.clone();
        let rows_w = settings.rows.clone();
        let list_w = settings.list.clone();
        settings.reset.connect_clicked(move |_| {
            // `reset_settings` reports whether the refresh interval changed;
            // only then is the running timer restarted.
            let changed = state_r.borrow_mut().reset_settings();
            if changed {
                restart_timer(&state_r, &rebuild_r, &graphs_r);
            }
            let rebuilt_by_sync = sync_settings_widgets(&state_r, &check_w, &list_w, &rows_w);
            // Exactly one rebuild per user action: when the sync flipped the
            // check, its `toggled` handler already rebuilt — skip the second,
            // stale pass.
            if !rebuilt_by_sync {
                rebuild_r();
            }
        });
    }

    // ---- Initial paint -----------------------------------------------------------
    // Populate the list from the state we already hold, then start at the top
    // of the list: GTK's layout pass re-scrolls on the first draw (a raw
    // `adjustment.set_value(0)` would be clobbered by it), so route through
    // the view's own `scroll_to` at the "just got mapped" point instead.
    rebuild();
    let view_map = view.clone();
    let win = window.clone();
    win.connect_map(move |_| {
        view_map.scroll_to_top();
        // Headless render check: with this env var set, pre-select the first
        // row so `tools/test_ui_render.sh` screenshots capture the detail
        // pane (which is hidden until a row is selected).
        if std::env::var_os("SIMPLETASKMGR_RENDER_SELECT_FIRST").is_some() {
            view_map.selection().set_selected(0);
        }
    });

    // ---- Refresh timer ------------------------------------------------------------
    restart_timer(state, &rebuild, &graph_areas);

    (window, settings)
}

/// Sync the settings-popover widgets to the state's settings. Returns `true` when
/// the "show all" check had to be flipped: that flip fires its `toggled` handler,
/// which already applied the change and rebuilt the view, so the caller must not
/// rebuild again. The `state` borrow is dropped before the flip because GTK emits
/// `toggled` synchronously and the handler takes `borrow_mut()`.
fn sync_settings_widgets(
    state: &Rc<RefCell<State>>,
    check: &gtk4::CheckButton,
    list: &gtk4::ListBox,
    rows: &[gtk4::ListBoxRow],
) -> bool {
    let s = state.borrow();
    let want_active = s.settings.show_all;
    let idx = RefreshInterval::ALL
        .iter()
        .position(|i| *i == s.settings.refresh)
        .unwrap_or(1);
    drop(s);

    let flipped = check.is_active() != want_active;
    if flipped {
        // Fires `toggled` (apply + rebuild) — see the function docs.
        check.set_active(want_active);
    }

    let already = list.selected_row().is_some_and(|r| r == rows[idx]);
    if !already {
        list.select_row(Some(&rows[idx]));
    }
    flipped
}

fn load_css() {
    let provider = gtk4::CssProvider::new();
    let data = glib::Bytes::from_static(CSS.as_bytes());
    provider.load_from_bytes(&data);
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(pid: i32) -> ProcessItem {
        crate::testutil::test_item(pid)
    }

    fn temp_settings_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "simpletaskmgr-ui-test-{}-{}-settings.toml",
            std::process::id(),
            tag
        ))
    }

    /// A `State` for a unit test: settings round-trip to a throwaway path
    /// (so tests never read or write the real `~/.config/simpletaskmgr`),
    /// the process list is **fixture data** (not a live `/proc` walk), and
    /// `metrics` starts empty (no live `/proc/stat` baseline read). This is
    /// the spawn-free, fd-light constructor, `State::with_processes` — the
    /// live-reading paths (`State::with_settings_path`, `refresh`) are
    /// exercised by the integration tests instead.
    fn test_state(tag: &str) -> State {
        let path = temp_settings_path(tag);
        let _ = std::fs::remove_file(&path);
        // A representative row so `find` / list-content tests have something
        // concrete to look up by pid.
        State::with_processes(path, vec![item(123)])
    }

    #[test]
    fn test_kill_no_selection() {
        let mut s = test_state("kill_none");
        assert!(matches!(s.kill(Signal::Sighup), KillStatus::NoSelection));
    }

    /// A signal to a pid that will not resolve to a live process reports
    /// `Failed` with the OS error (ESRCH) — never a panic and never a false
    /// `Sent`.
    #[test]
    fn test_kill_unknown_pid_reports_failure() {
        let mut s = test_state("kill_unknown");
        // A pid far beyond typical allocations that is not going to be live.
        s.selected_pid = Some(2_147_483_647);
        match s.kill(Signal::Sighup) {
            KillStatus::Failed { cause, .. } => {
                assert_eq!(
                    cause.raw_os_error(),
                    Some(libc::ESRCH),
                    "no such pid must surface ESRCH, got {cause:?}"
                );
            }
            other => panic!("signalling a dead pid must report Failed, got {other:?}"),
        }
    }

    /// The error pop-up text: EPERM (another user's process) is the user's
    /// real-world case and must be named as such; ESRCH and anything else
    /// fall back to the raw OS error.
    #[test]
    fn test_describe_failure_messages() {
        let eperm = std::io::Error::from_raw_os_error(libc::EPERM);
        let (title, detail) = describe_failure(Signal::Sigterm, 999, &eperm);
        assert!(title.contains("No permission"), "{title}");
        assert!(title.contains("SIGTERM"), "{title}");
        assert!(detail.to_lowercase().contains("another user"), "{detail}");

        let esrch = std::io::Error::from_raw_os_error(libc::ESRCH);
        let (t2, _d2) = describe_failure(Signal::Sigkill, 999, &esrch);
        assert!(t2.contains("no longer running"), "{t2}");

        let other = std::io::Error::other("boom");
        let (t3, d3) = describe_failure(Signal::Sigkill, 999, &other);
        assert!(t3.contains("SIGKILL") && t3.contains("pid 999"), "{t3}");
        assert_eq!(d3, "boom");
    }

    /// The reused-PID refusal (TOCTOU guard) is reported as a deliberate
    /// non-sending, naming the signal and the pid the user clicked.
    #[test]
    fn test_describe_reused_message() {
        let (title, detail) = describe_reused(Signal::Sigterm, 999);
        assert!(
            title.contains("SIGTERM") && title.contains("not sent"),
            "{title}"
        );
        assert!(detail.contains("PID 999"), "{detail}");
        assert!(detail.contains("not sent"), "{detail}");
    }

    /// The pop-up is a self-contained modal window parented to the main
    /// window, carrying the failure title/detail, and its OK button
    /// disposes the dialog. (GTK is initialized on this test's own thread,
    /// like any other unit test in the binary — no main loop is involved.)
    #[test]
    fn test_failure_popup_is_modal_and_ok_dismisses() {
        let _ = gtk4::init();
        let parent = gtk4::Window::default();
        let title = "No permission to send Terminate to pid 1";
        let detail = "The process is owned by another user.";
        let before = gtk4::Window::list_toplevels().len();

        show_failure_popup(&parent, title, detail);

        let toplevels = gtk4::Window::list_toplevels();
        assert_eq!(
            toplevels.len(),
            before + 1,
            "pop-up must add one top-level window"
        );
        let popup = toplevels
            .iter()
            .find_map(|w| {
                w.downcast_ref::<gtk4::Window>()
                    .filter(|win| win.title().map(|t| t.to_string()) == Some(title.to_string()))
            })
            .expect("the new toplevel is the pop-up")
            .clone();
        assert!(popup.is_modal(), "the pop-up is modal");
        assert!(
            popup
                .transient_for()
                .is_some_and(|t| std::ptr::eq(t.as_ptr(), parent.as_ptr())),
            "the pop-up is parented to the main window"
        );

        let vbox = popup
            .child()
            .expect("a single body widget")
            .downcast::<gtk4::Box>()
            .expect("the body is a vertical Box");
        let detail_label = vbox
            .first_child()
            .expect("first child (icon)")
            .next_sibling()
            .expect("detail label")
            .downcast::<gtk4::Label>()
            .expect("a detail label");
        assert_eq!(
            detail_label.label().as_str(),
            detail,
            "the detail text is shown verbatim"
        );
        assert!(detail_label.is_selectable(), "the error text is copyable");

        let ok = detail_label
            .next_sibling()
            .expect("OK button")
            .downcast::<gtk4::Button>()
            .expect("an OK button");
        assert_eq!(ok.label().map(|s| s.to_string()), Some("OK".to_string()));

        // Emits the same signal GTK's release path fires on a real pointer
        // click (the headless test env never realizes the window, so
        // `activate` alone cannot reach it).
        assert!(popup.is_visible(), "the pop-up is presented");
        ok.emit_by_name::<()>("clicked", &[] as &[&dyn gtk4::glib::value::ToValue]);
        assert!(!popup.is_visible(), "clicking OK disposes the pop-up");
        assert_eq!(
            gtk4::Window::list_toplevels().len(),
            before,
            "the disposed pop-up is gone from the toplevels"
        );
    }

    // ---- GPU availability re-probe (case: a GPU appears mid-session) ------

    fn gpu_sample() -> crate::gpu_status::GpuSample {
        crate::gpu_status::GpuSample {
            use_pct: 42.0,
            vram_pct: 77.0,
            temp_c: 61.0,
        }
    }

    /// The re-probe fires on the cadence only: never on tick 0 (the state is
    /// built before any tick), never between the cadence points.
    #[test]
    fn test_gpu_reprobe_due_cadence() {
        assert!(!gpu_reprobe_due(0), "no probe at construction");
        assert!(!gpu_reprobe_due(1), "the first tick must not probe");
        assert!(!gpu_reprobe_due(GPU_REPROBE_EVERY_TICKS - 1));
        assert!(gpu_reprobe_due(GPU_REPROBE_EVERY_TICKS));
        assert!(gpu_reprobe_due(GPU_REPROBE_EVERY_TICKS * 2));
    }

    /// A host that starts with no readable card probes **only** on the
    /// cadence ticks, and the tick on which a card answers flips
    /// `gpu_available` and yields that tick's sample (one probe, not two).
    #[test]
    fn test_refresh_gpu_probe_is_throttled_until_a_card_answers() {
        let mut s = test_state("gpu_reprobe");
        assert!(!s.gpu_available, "the fixture starts with no GPU");
        let calls = Rc::new(Cell::new(0u32));
        let probe = || {
            calls.set(calls.get() + 1);
            Some(gpu_sample())
        };
        for tick in 1..GPU_REPROBE_EVERY_TICKS {
            s.refresh_count = tick;
            assert_eq!(s.refresh_gpu(&probe), None, "tick {tick}: no sample");
        }
        assert_eq!(
            calls.get(),
            0,
            "no backend work before the first cadence point"
        );
        assert!(!s.gpu_available, "still no GPU before the cadence point");
        s.refresh_count = GPU_REPROBE_EVERY_TICKS;
        assert_eq!(
            s.refresh_gpu(&probe),
            Some(gpu_sample()),
            "the probing tick returns the reading it took"
        );
        assert!(s.gpu_available, "a card that answered turns sampling on");
        // From then on the sample is read every tick, unthrottled.
        s.refresh_count = GPU_REPROBE_EVERY_TICKS + 1;
        assert_eq!(s.refresh_gpu(&probe), Some(gpu_sample()));
        assert_eq!(
            calls.get(),
            2,
            "one probe on the cadence tick plus one on the next tick, and no \
             double read on the flip tick"
        );
        let _ = std::fs::remove_file(temp_settings_path("gpu_reprobe"));
    }

    /// A host with no AMD GPU at all pays one walk per cadence and stays
    /// `gpu_available == false` forever — the probe never wedges the state.
    #[test]
    fn test_refresh_gpu_probe_stays_disabled_without_a_gpu() {
        let mut s = test_state("gpu_absent");
        let calls = Rc::new(Cell::new(0u32));
        let probe = || {
            calls.set(calls.get() + 1);
            None
        };
        for tick in 1..=(GPU_REPROBE_EVERY_TICKS * 3) {
            s.refresh_count = tick;
            assert_eq!(s.refresh_gpu(&probe), None, "tick {tick}");
        }
        assert_eq!(
            calls.get(),
            3,
            "exactly the cadence ticks probe ({} x3)",
            GPU_REPROBE_EVERY_TICKS
        );
        assert!(!s.gpu_available, "a host with no GPU never enables it");
        let _ = std::fs::remove_file(temp_settings_path("gpu_absent"));
    }

    /// The steady-state GPU host is unchanged by the re-probe path: every
    /// tick reads, and a momentary failure does **not** turn GPU sampling off
    /// (the carry-over rule in `push_sample` covers the gap).
    #[test]
    fn test_refresh_gpu_reads_every_tick_once_available() {
        let mut s = test_state("gpu_present");
        s.gpu_available = true;
        let calls = Rc::new(Cell::new(0u32));
        let probe = || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                None
            } else {
                Some(gpu_sample())
            }
        };
        for tick in 1..=5 {
            s.refresh_count = tick;
            s.refresh_gpu(&probe);
        }
        assert_eq!(calls.get(), 5, "no throttling once a card is readable");
        assert!(s.gpu_available, "one failed read must not disable the GPU");
        let _ = std::fs::remove_file(temp_settings_path("gpu_present"));
    }

    #[test]
    fn test_set_show_all_persists() {
        let mut s = test_state("set_all");
        s.set_show_all(true);
        assert!(s.settings.show_all);
        assert!(s.process_list.show_all);
        let reloaded = UserSettings::load(&s.save_path);
        assert!(
            reloaded.show_all,
            "changing the toggle must persist immediately"
        );
        let _ = std::fs::remove_file(temp_settings_path("set_all"));
    }

    #[test]
    fn test_set_refresh_interval_persists() {
        let mut s = test_state("set_refresh");
        assert!(
            s.set_refresh_interval(RefreshInterval::Fast),
            "a different interval must report a change"
        );
        assert_eq!(s.settings.refresh, RefreshInterval::Fast);
        let reloaded = UserSettings::load(&s.save_path);
        assert_eq!(
            reloaded.refresh,
            RefreshInterval::Fast,
            "changing the interval must persist immediately"
        );
        let _ = std::fs::remove_file(temp_settings_path("set_refresh"));
    }

    #[test]
    fn test_set_refresh_interval_noop_when_unchanged() {
        let mut s = test_state("refresh_noop");
        assert!(
            !s.set_refresh_interval(RefreshInterval::default()),
            "setting the current interval must report no change"
        );
        assert_eq!(s.settings.refresh, RefreshInterval::Normal);
        let _ = std::fs::remove_file(temp_settings_path("refresh_noop"));
    }

    /// The timer id slot must round-trip: a caller can park a running
    /// `SourceId` and take it back out when swapping sources. This is the
    /// plumbing `restart_timer` relies on to avoid leaking a stale polling
    /// source. We never let the test timer fire (30s) since it would try to
    /// refresh and repaint widgets that only exist inside `build_window`.
    #[test]
    fn test_timer_id_slot_round_trip() {
        let s = test_state("timer_slot");
        assert!(s.take_timer_id().is_none(), "no timer at construction");
        let id = glib::timeout_add_local(std::time::Duration::from_secs(30), || {
            glib::ControlFlow::Break
        });
        s.timer_id.set(Some(id));
        let taken = s.take_timer_id();
        assert!(s.take_timer_id().is_none(), "take must clear the slot");
        let taken = taken.expect("stored id must come back out");
        taken.remove();
        let _ = std::fs::remove_file(temp_settings_path("timer_slot"));
    }

    #[test]
    fn test_reset_settings_restores_defaults_and_persists() {
        let mut s = test_state("reset");
        s.set_show_all(true);
        s.set_refresh_interval(RefreshInterval::Slow);
        assert!(
            s.reset_settings(),
            "reset must report an interval change after the user picked Slow"
        );
        assert!(!s.settings.show_all);
        assert_eq!(s.settings.refresh, RefreshInterval::Normal);
        assert!(
            !s.process_list.show_all,
            "reset must also re-apply the list filter"
        );
        let reloaded = UserSettings::load(&s.save_path);
        assert!(
            !reloaded.show_all && reloaded.refresh == RefreshInterval::Normal,
            "reset must persist defaults"
        );
        let _ = std::fs::remove_file(temp_settings_path("reset"));
    }

    /// The embedded 128×128 render of `icons/simpletaskmgr.svg` must decode
    /// to the advertised size: it is what the icon-theme install ships, so
    /// corrupt bytes would mean a broken icon for every user of the script.
    #[test]
    fn test_embedded_window_icon_decodes_at_advertised_size() {
        let (w, h) = window_icon_dimensions().expect("embedded window icon must decode");
        assert_eq!(
            (w, h),
            (128, 128),
            "the icon-theme install ships this render; it must be 128×128"
        );
    }

    /// Docks and taskbars attribute the running window to this entry and
    /// read its `Icon=` from there, so the entry must present the *exact*
    /// name the window publishes (`WINDOW_ICON_NAME`) — a drift there means
    /// a missing taskbar icon that unit tests of the code can't see.
    #[test]
    fn test_desktop_entry_presents_the_window_icon_name() {
        let entry = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/share/org.simpletaskmgr.simpletaskmgr.desktop"
        ));
        let text = std::fs::read_to_string(entry).expect("desktop entry must exist");
        assert!(
            text.lines().any(|line| line.trim() == "Type=Application"),
            "the entry must be an application"
        );
        // In a desktop file the first `Icon=` of the `[Desktop Entry]` group
        // wins, so validate the first occurrence.
        let icon = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("Icon="))
            .expect("the entry must declare Icon=");
        assert_eq!(
            icon, WINDOW_ICON_NAME,
            "entry's Icon= must match the window's published icon name"
        );
    }

    /// The "CPU Freq & Temp" pane is built only when at least one of its
    /// sensor sources is readable; a sensor-less host (VM, container) gets
    /// the "CPU & Memory" pane alone instead of a chart that plots nothing.
    #[test]
    fn test_cpu_graph_row_panes_hide_freq_temp_without_sensors() {
        let with = cpu_graph_row_panes(true);
        assert_eq!(
            with,
            vec![
                ("CPU & Memory", ChartPane::CpuMem),
                ("CPU Freq & Temp", ChartPane::FreqTemp)
            ],
            "a sensor host keeps the two-pane row"
        );

        let without = cpu_graph_row_panes(false);
        assert_eq!(
            without,
            vec![("CPU & Memory", ChartPane::CpuMem)],
            "no freq and no temp sensor: the Freq/Temp pane is dropped"
        );
    }
}
