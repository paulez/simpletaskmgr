//! Process list view: columns, per-column sort, refresh ticks, click-to-details
//! (spec in `doc/PROCESS_LIST_VIEW_SPEC.md`).
//!
//! The widget chain is GTK-native end to end:
//! ```text
//! ListStore<ViewRow> -> SortListModel(view's ColumnViewSorter)
//!                    -> SingleSelection (autoselect off) -> ColumnView
//! ```
//! so sorting, selection, and row-widget recycling all belong to GTK. One
//! [`ProcessView::update`] is one refresh tick: rewrite surviving rows in place
//! (notify-only, no store signal), splice the membership change (GTK auto-resorts
//! those commits), kick the sorter once (a proven no-op when the order is
//! unchanged, spec T3), re-pin the selection *by PID*, and restore the scroll
//! offset on idle. No diff engine is needed: the no-op kick is free and a genuine
//! reorder commits in one `items-changed` signal that keeps every row widget.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use glib::prelude::*;
use glib::subclass::prelude::*;

use crate::cell_label;
use crate::process::{ProcessItem, TaskMgrProcess};
use crate::signal::Signal;
use crate::SortColumn;
use gtk4::gio::prelude::*;
use gtk4::prelude::*;

glib::wrapper! {
    /// One list item: a `glib::Object` holding one [`ProcessItem`] and one
    /// read-only string property per column. A process keeps its row object for
    /// its whole lifetime, so its identity survives every refresh (spec R2).
    pub struct ViewRow(ObjectSubclass<imp::ViewRow>);
}

impl ViewRow {
    fn imp(&self) -> &imp::ViewRow {
        imp::ViewRow::from_obj(self)
    }

    /// Create a fresh row object from a snapshot.
    pub fn from_item(item: &ProcessItem) -> Self {
        let r: Self = glib::Object::new::<ViewRow>();
        *r.imp().data.borrow_mut() = item.clone();
        r
    }

    /// The row's current data snapshot (clone).
    pub fn item(&self) -> ProcessItem {
        self.imp().data.borrow().clone()
    }

    /// The row's data snapshot, by reference — lets the comparator read live
    /// values without cloning. Keep the guard alive while using the value.
    pub fn item_ref(&self) -> std::cell::Ref<'_, ProcessItem> {
        self.imp().data.borrow()
    }

    /// The row's stable identity (PID).
    pub fn pid(&self) -> i32 {
        self.imp().data.borrow().pid
    }

    /// Whether the row's data equals `item` (no-clone refresh bookkeeping).
    pub fn has_value(&self, item: &ProcessItem) -> bool {
        *self.imp().data.borrow() == *item
    }

    /// Replace the row's data, re-emitting **only** the properties whose
    /// displayed text changed (spec R2).
    pub fn set_item(&self, item: &ProcessItem) {
        let imp = self.imp();
        let changed = {
            let o = imp.data.borrow();
            if *o == *item {
                return;
            }
            if o.pid != item.pid {
                log::warn!(
                    "set_item: PID {} -> {} on a live row — a live row must stay \
                     on the same process (data desync)",
                    o.pid,
                    item.pid
                );
            }
            [
                ("pid", o.pid != item.pid),
                ("name", o.value.name != item.value.name),
                (
                    "user",
                    o.value.owner_display() != item.value.owner_display(),
                ),
                (
                    "cpu",
                    o.value.cpu_percent_str() != item.value.cpu_percent_str(),
                ),
                (
                    "mem",
                    o.value.mem_percent_str() != item.value.mem_percent_str(),
                ),
                (
                    "disk-read",
                    o.value.disk_read_str() != item.value.disk_read_str(),
                ),
                (
                    "disk-write",
                    o.value.disk_write_str() != item.value.disk_write_str(),
                ),
            ]
            .into_iter()
            .filter(|(_, c)| *c)
            .map(|(n, _)| n)
            .collect::<Vec<_>>()
        };
        *imp.data.borrow_mut() = item.clone();
        for name in changed {
            self.notify(name);
        }
    }
}

mod imp {
    use glib::prelude::*;
    use glib::subclass::basic;
    use glib::subclass::prelude::*;
    use std::cell::RefCell;

    use crate::process::ProcessItem;

    pub struct ViewRow {
        pub data: RefCell<ProcessItem>,
    }

    impl Default for ViewRow {
        fn default() -> Self {
            Self {
                data: RefCell::new(Default::default()),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ViewRow {
        const NAME: &'static str = "SimpleTaskMgrViewRow";
        type Type = super::ViewRow;
        type ParentType = glib::Object;
        type Instance = basic::InstanceStruct<Self>;
        type Class = basic::ClassStruct<Self>;
    }

    fn property_specs() -> &'static [glib::ParamSpec] {
        static PROPS: std::sync::OnceLock<Vec<glib::ParamSpec>> = std::sync::OnceLock::new();
        PROPS.get_or_init(|| {
            vec![
                glib::ParamSpecString::builder("pid")
                    .nick("PID")
                    .blurb("PID as text")
                    .build(),
                glib::ParamSpecString::builder("name")
                    .nick("Name")
                    .blurb("Process name")
                    .build(),
                glib::ParamSpecString::builder("user")
                    .nick("User")
                    .blurb("Owning user")
                    .build(),
                glib::ParamSpecString::builder("cpu")
                    .nick("CPU %")
                    .blurb("CPU percent")
                    .build(),
                glib::ParamSpecString::builder("mem")
                    .nick("MEM %")
                    .blurb("MEM percent")
                    .build(),
                glib::ParamSpecString::builder("disk-read")
                    .nick("Disk read")
                    .blurb("Disk read speed")
                    .build(),
                glib::ParamSpecString::builder("disk-write")
                    .nick("Disk write")
                    .blurb("Disk write speed")
                    .build(),
            ]
        })
    }

    impl ObjectImpl for ViewRow {
        fn properties() -> &'static [glib::ParamSpec] {
            property_specs()
        }

        fn set_property(&self, _id: usize, _v: &glib::Value, _pspec: &glib::ParamSpec) {
            // Read-only: the data changes only through ViewRow::set_item.
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let item = self.data.borrow();
            match pspec.name() {
                "pid" => glib::Value::from(item.pid.to_string()),
                "name" => glib::Value::from(item.value.name.clone()),
                "user" => glib::Value::from(item.value.owner_display()),
                "cpu" => glib::Value::from(item.value.cpu_percent_str()),
                "mem" => glib::Value::from(item.value.mem_percent_str()),
                "disk-read" => glib::Value::from(item.value.disk_read_str()),
                "disk-write" => glib::Value::from(item.value.disk_write_str()),
                _ => unreachable!("unhandled property {}", pspec.name()),
            }
        }
    }
}

/// Style one cell label so a cell stays bounded regardless of its text.
///
/// A `GtkLabel` requests its full text width, so an unstyled cell under the
/// expandable Name column (a multi-hundred-character `argv[0]`) stretches the
/// column and the whole window. Ellipsize + a `max_width_chars` cap keep the
/// window's minimum sane; the full value is reachable through the detail pane.
#[doc(hidden)]
pub fn style_cell_label(label: &gtk4::Label) {
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_max_width_chars(24);
}

/// Shared `SignalListItemFactory` for one text column: a `Label` bound to the
/// row's string property `prop`.
///
/// GTK does not own a `glib::Binding`: dropping the Rust handle does *not*
/// dispose it, so the factory parks the live binding on the label and retires it
/// on recycle (spec B1).
fn cell_factory(prop_name: &'static str) -> gtk4::SignalListItemFactory {
    let f = gtk4::SignalListItemFactory::new();
    f.connect_setup(move |_f, li| {
        let li = li.downcast_ref::<gtk4::ListItem>().expect("a list item");
        let label = gtk4::Label::new(None);
        label.set_xalign(0.0);
        style_cell_label(&label);
        li.set_child(Some(&label));
    });
    f.connect_unbind(move |_f, li| {
        let li = li.downcast_ref::<gtk4::ListItem>().expect("a list item");
        let Some(child) = li.child() else {
            return;
        };
        let Ok(label) = child.downcast::<gtk4::Label>() else {
            return;
        };
        // Happy path: retire the parking so the recycled label holds no live
        // binding to its previous row.
        let _ = cell_label::take_and_unbind(label.as_ptr() as usize);
    });
    f.connect_bind(move |_f, li| {
        let li = li.downcast_ref::<gtk4::ListItem>().expect("a list item");
        let label = li
            .child()
            .expect("this row has a child")
            .downcast::<gtk4::Label>()
            .expect("this row's child is a label");
        let row = li
            .item()
            .expect("a row object")
            .downcast::<ViewRow>()
            .expect("a ViewRow");
        let key = label.as_ptr() as usize;
        // Defensive tripwire: a healthy factory retires the previous binding in
        // `connect_unbind`, so a parking still alive here means that unbind did
        // not run and a stale source could overwrite the new binding.
        if cell_label::take_and_unbind(key).is_some() {
            log::warn!(
                "cell recycling: a stale binding to a previous row (property: {prop_name}) \n                 was still parked on this label — the previous unbind did not run; \n                 retired the stale source before binding a new row",
            );
        }
        // Park the handle so `connect_unbind` can retire it by reference.
        // `sync_create` copies the current value into the label immediately.
        let binding = row
            .bind_property(prop_name, &label, "label")
            .sync_create()
            .build();
        cell_label::park(key, binding);
    });
    f
}

/// Per-column `Sorter` driving the native header; every column shares
/// [`compare_values`]. Closes over the live sort order so `None` values pin to
/// the bottom in either direction (spec S3).
fn column_sorter(
    sort_col: SortColumn,
    column: &gtk4::ColumnViewColumn,
    view_sorter: &gtk4::Sorter,
) -> gtk4::CustomSorter {
    let column_ptr = column.as_ptr() as usize;
    let view_sorter = view_sorter.clone();
    gtk4::CustomSorter::new(move |a: &glib::Object, b: &glib::Object| {
        let ra = a.downcast_ref::<ViewRow>().expect("a ViewRow");
        let rb = b.downcast_ref::<ViewRow>().expect("a ViewRow");
        // Borrow, don't clone (B2): guards keep the row data readable for the
        // comparison instead of deep-copying every `name`/`cmdline`.
        let ia = ra.item_ref();
        let ib = rb.item_ref();
        // True only when *this* column is the active descending primary sort.
        let descending = view_sorter
            .downcast_ref::<gtk4::ColumnViewSorter>()
            .and_then(|cs| {
                let pc = cs.primary_sort_column()?;
                (pc.as_ptr() as usize == column_ptr).then_some(cs)
            })
            .map(|cs| cs.primary_sort_order() == gtk4::SortType::Descending)
            .unwrap_or(false);
        compare_values(&ia, &ib, sort_col, descending).into()
    })
}

/// Compares two rows by `column`, ascending; `f64` via `total_cmp` so `NaN`
/// cannot panic the sort (spec S5 total order). `descending` is true only for
/// the active descending column, where it keeps missing values at the bottom.
fn compare_values(
    a: &ProcessItem,
    b: &ProcessItem,
    column: SortColumn,
    descending: bool,
) -> std::cmp::Ordering {
    match column {
        SortColumn::Pid => a.pid.cmp(&b.pid),
        SortColumn::CpuPercent => {
            // `top`-style ordering: compare the integer tick delta of the latest
            // sample (coarse, so rows displaying the same value tie) and break
            // ties on `pid` for a deterministic order across refreshes.
            a.value
                .cpu_ticks
                .cmp(&b.value.cpu_ticks)
                .then(a.pid.cmp(&b.pid))
        }
        SortColumn::MemPercent => {
            rank_optional(a.value.mem_percent, b.value.mem_percent, descending)
        }
        SortColumn::Name => a.value.name.cmp(&b.value.name),
        // Owner names sort like `Name` (plain string order, case-sensitive);
        // unknown owners fall back to their numeric uid, so they sort among
        // the names starting with that digit.
        SortColumn::User => a.value.owner_display().cmp(&b.value.owner_display()),
        // A missing rate is pinned to the bottom however the column points.
        SortColumn::DiskRead => {
            rank_optional(a.value.disk_read_speed, b.value.disk_read_speed, descending)
        }
        SortColumn::DiskWrite => rank_optional(
            a.value.disk_write_speed,
            b.value.disk_write_speed,
            descending,
        ),
    }
}

/// Orders two optional values, always settling the `None` side at the *bottom*
/// of the visible list, whichever direction the column points.
///
/// GTK4 negates the whole comparator result for a descending column, so a
/// comparator returning a fixed `None` ranking would flip it to the top: the
/// two `None`/`Some` arms therefore return *opposite* orderings per direction.
fn rank_optional(a: Option<f64>, b: Option<f64>, descending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (None, None) => std::cmp::Ordering::Equal,
        // `a` is the missing side: rank it last in either direction.
        (None, Some(_)) => {
            if descending {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        // Mirror of the arm above for `b` missing.
        (Some(_), None) => {
            if descending {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
    }
}

/// Style a detail-pane value label so a long value (`Name`, `Command`) stays a
/// single bounded line: a Chromium/Slack command line carries single tokens
/// hundreds of characters long, which an unstyled label would stretch the
/// toplevel by. The full value is reachable via the click-revealed popover.
fn style_detail_value(label: &gtk4::Label) {
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_max_width_chars(48);
}

/// The detail-pane widgets: the labels holding the current selection's fields,
/// the signal buttons, the status line, and the full-value popovers.
#[derive(Clone)]
pub struct DetailLabels {
    /// The pane container; hidden when no process is selected
    pub pane: gtk4::ScrolledWindow,
    /// Process name row (click reveals the full value)
    pub name: gtk4::Label,
    /// Full command line row (click reveals the full value)
    pub command: gtk4::Label,
    /// Process state row (Running, Sleeping, …)
    pub state: gtk4::Label,
    /// Thread count row
    pub threads: gtk4::Label,
    /// Nice value row
    pub nice: gtk4::Label,
    /// Resident memory row (RSS in a human unit)
    pub rss: gtk4::Label,
    /// Absolute start-time row
    pub started: gtk4::Label,
    /// Running uptime row (grows while selected)
    pub uptime: gtk4::Label,
    /// `Terminate` button (SIGTERM) — spec D5.
    pub terminate: gtk4::Button,
    /// `Kill` button (SIGKILL) — spec D5.
    pub kill: gtk4::Button,
    /// One-line feedback row (kill outcome); empty when current.
    pub status: gtk4::Label,
    /// Popover with the selected process' name, toggled by clicking `name`.
    pub name_popover: gtk4::Popover,
    /// Its selectable (hence copyable) text, repopulated on every reveal.
    pub name_full: gtk4::TextView,
    /// The PID the name popover was revealed for, so a refresh re-applying the
    /// *same* selection keeps the popover open and a different one closes it.
    pub name_popover_pid: Rc<Cell<Option<i32>>>,
    /// Popover with the selected process' full command line, toggled by
    /// clicking `command`.
    pub command_popover: gtk4::Popover,
    /// The popover's text (selectable, hence copyable). Repopulated on
    /// Its selectable (hence copyable) text, repopulated on every reveal.
    pub command_full: gtk4::TextView,
    /// The PID it was revealed for (same keep-open-on-same-selection rule as
    /// the name popover).
    pub command_popover_pid: Rc<Cell<Option<i32>>>,
}

/// Build the right-hand detail pane: one titled row per field, initially hidden.
fn build_detail_pane() -> DetailLabels {
    let box_v = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    box_v.add_css_class("detail-pane");

    let title = gtk4::Label::new(Some("Process Details"));
    title.add_css_class("detail-title");
    box_v.append(&title);

    fn mk_row(initial: &str) -> gtk4::Label {
        let l = gtk4::Label::new(Some(initial));
        l.add_css_class("detail-row");
        l.set_xalign(0.0);
        l
    }
    // `Name` and `Command` can each be arbitrarily long (a Slack sandbox
    // name, a Chromium command line): ellipsize both to a single bounded
    // line (see `style_detail_value`).
    let d_name = mk_row("Name: —");
    style_detail_value(&d_name);
    let d_command = mk_row("Command: —");
    style_detail_value(&d_command);
    // Deliberately NOT `set_selectable` on the Name/Command rows: a selectable
    // GtkLabel installs its own *exclusive* click gesture that would suppress
    // the click-to-reveal gesture. Copying happens in the popover instead.
    let d_state = mk_row("State: —");
    let d_threads = mk_row("Threads: —");
    let d_nice = mk_row("Nice: —");
    let d_rss = mk_row("Memory: —");
    let d_started = mk_row("Started: —");
    let d_uptime = mk_row("Uptime: —");
    for row in [
        &d_name, &d_command, &d_state, &d_threads, &d_nice, &d_rss, &d_started, &d_uptime,
    ] {
        box_v.append(row);
    }

    // Each ellipsized row carries a full-value popover, toggled by a click on
    // that row; the click wiring lives in `ProcessView::new` (it needs the
    // selection), the toggle in `toggle_reveal`.
    let (name_popover, name_full) = build_reveal_popover(&d_name);
    let (command_popover, command_full) = build_reveal_popover(&d_command);

    // Signal actions + feedback (spec D5): inside the pane, so they show only
    // while a process is selected. The view only reports the requested signal;
    // the app performs the `kill(2)` and sets the status line.
    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let terminate = gtk4::Button::with_label("Terminate");
    terminate.add_css_class("signal-btn");
    terminate.add_css_class("suggested-action");
    let kill = gtk4::Button::with_label("Kill");
    kill.add_css_class("signal-btn");
    kill.add_css_class("destructive-action");
    buttons.append(&terminate);
    buttons.append(&kill);
    box_v.append(&buttons);

    let status = gtk4::Label::new(Some(""));
    status.add_css_class("detail-status");
    status.set_wrap(true);
    box_v.append(&status);

    // Horizontal `Automatic` lets the pane pan a long single-line value instead
    // of the label stretching the window wide.
    let pane = gtk4::ScrolledWindow::new();
    pane.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
    pane.set_child(Some(&box_v));
    pane.set_hexpand(true);
    pane.set_vexpand(true);
    pane.set_visible(false); // nothing selected at startup

    DetailLabels {
        pane,
        name: d_name,
        command: d_command,
        state: d_state,
        threads: d_threads,
        nice: d_nice,
        rss: d_rss,
        started: d_started,
        uptime: d_uptime,
        terminate,
        kill,
        status,
        name_popover,
        name_full,
        name_popover_pid: Rc::new(Cell::new(None)),
        command_popover,
        command_full,
        command_popover_pid: Rc::new(Cell::new(None)),
    }
}

/// Which ellipsized detail row a full-value popover belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RevealField {
    /// The `Name` row: full process name
    Name,
    /// The `Command` row: full command line
    Command,
}

/// The popover, its text view, and the revealed-PID recorder for `field`.
fn reveal_targets(
    d: &DetailLabels,
    field: RevealField,
) -> (&gtk4::Popover, &gtk4::TextView, &Rc<Cell<Option<i32>>>) {
    match field {
        RevealField::Name => (&d.name_popover, &d.name_full, &d.name_popover_pid),
        RevealField::Command => (&d.command_popover, &d.command_full, &d.command_popover_pid),
    }
}

/// Popover content padding: the text view's own margins.
const REVEAL_PAD_X: i32 = 16;
const REVEAL_PAD_Y: i32 = 12;

/// Floor on the popover content size, so a very short value cannot collapse it.
const REVEAL_MIN_W: i32 = 100;
const REVEAL_MIN_H: i32 = 50;

/// Content bounds (width, height) for `field`'s popover: short values are fitted
/// to their text, long ones hit this cap and scroll inside. Public for tests.
pub fn reveal_bounds(field: RevealField) -> (i32, i32) {
    match field {
        RevealField::Name => (320, 100),
        RevealField::Command => (480, 240),
    }
}

/// Size the popover content for `text`, measured in the popover's font context:
/// the text's exact extent when small, capped at [`reveal_bounds`] when large.
/// Public so tests can exercise it without displaying a popover.
pub fn reveal_content_size(
    text: &str,
    field: RevealField,
    ctx: &gtk4::pango::Context,
) -> (i32, i32) {
    let (max_w, max_h) = reveal_bounds(field);
    // Wrap at the cap, not at cap − padding: the padding stays inside the cap.
    let layout = gtk4::pango::Layout::new(ctx);
    layout.set_text(text);
    layout.set_wrap(gtk4::pango::WrapMode::WordChar);
    layout.set_width(max_w * gtk4::pango::SCALE);
    let (w, h) = layout.pixel_size();
    (
        (w + REVEAL_PAD_X).min(max_w).max(REVEAL_MIN_W),
        (h + REVEAL_PAD_Y).min(max_h).max(REVEAL_MIN_H),
    )
}

/// The currently-selected row, if any.
fn selected_row(selection: &gtk4::SingleSelection) -> Option<ViewRow> {
    selection
        .selected_item()
        .and_then(|o| o.downcast::<ViewRow>().ok())
}

/// The selected process' full command line (`""` when nothing is selected).
fn selected_full_command(selection: &gtk4::SingleSelection) -> String {
    selected_row(selection)
        .map(|r| r.item().value.cmdline_str())
        .unwrap_or_default()
}

/// The selected process' name (`""` when nothing is selected).
fn selected_name(selection: &gtk4::SingleSelection) -> String {
    selected_row(selection)
        .map(|r| r.item().value.name.clone())
        .unwrap_or_default()
}

/// Build the full-value popover for a bounded row: a scrolled, read-only but
/// selectable text view wrapping long tokens mid-word, anchored to `anchor`.
fn build_reveal_popover(anchor: &gtk4::Label) -> (gtk4::Popover, gtk4::TextView) {
    let full = gtk4::TextView::new();
    full.set_editable(false);
    full.set_cursor_visible(false);
    full.set_wrap_mode(gtk4::WrapMode::WordChar);
    full.set_left_margin(8);
    full.set_right_margin(8);
    full.set_top_margin(6);
    full.set_bottom_margin(6);
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
    scroll.set_child(Some(&full));
    let popover = gtk4::Popover::new();
    popover.set_parent(anchor);
    popover.set_child(Some(&scroll));
    (popover, full)
}

/// Toggle `field`'s full-value popover: open it with the selected process' full
/// value, or close it when it is up. The revealed PID is recorded so a refresh
/// of the same process keeps the popover open.
fn toggle_reveal(d: &DetailLabels, field: RevealField, selection: &gtk4::SingleSelection) {
    let (popover, text_view, pid_cell) = reveal_targets(d, field);
    if popover.is_visible() {
        popover.popdown();
        pid_cell.set(None);
        return;
    }
    let Some(row) = selected_row(selection) else {
        return; // nothing selected: nothing to reveal
    };
    let text = match field {
        RevealField::Name => row.item().value.name.clone(),
        RevealField::Command => row.item().value.cmdline_str(),
    };
    text_view.buffer().set_text(&text);
    // Fit the popover to the revealed text; long values hit the bounds and scroll.
    let (w, h) = reveal_content_size(&text, field, &popover.pango_context());
    if let Some(scroll) = text_view
        .parent()
        .and_then(|p| p.downcast::<gtk4::ScrolledWindow>().ok())
    {
        scroll.set_min_content_width(w);
        scroll.set_min_content_height(h);
    }
    pid_cell.set(Some(row.pid()));
    popover.popup();
}

/// Close `field`'s popover once the selection has moved away from the revealed
/// process.
fn close_stale_reveal(d: &DetailLabels, field: RevealField, item: Option<&ProcessItem>) {
    let (popover, _text_view, pid_cell) = reveal_targets(d, field);
    if popover.is_visible() && pid_cell.get() != item.map(|it| it.pid) {
        popover.popdown();
        pid_cell.set(None);
    }
}

/// `"—"` for an empty field, so an unknown value never reads as a zero.
fn dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

/// Nice value with an explicit sign on non-zero values (`+5`, `-2`); zero is `0`.
fn nice_str(nice: i64) -> String {
    if nice > 0 {
        format!("+{nice}")
    } else {
        nice.to_string()
    }
}

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn apply_detail(d: &DetailLabels, item: Option<&ProcessItem>) {
    // Each full-value popover is pinned to its revealed process: a refresh
    // re-applies the row while the selection is unchanged, so the popover stays
    // open and closes only when the selection moves or clears.
    for field in [RevealField::Name, RevealField::Command] {
        close_stale_reveal(d, field, item);
    }
    if item.is_none() {
        d.pane.set_visible(false);
        for l in [
            &d.name, &d.command, &d.state, &d.threads, &d.nice, &d.rss, &d.started, &d.uptime,
        ] {
            l.set_label("");
        }
        d.status.set_label("");
        return;
    }
    let p: &TaskMgrProcess = &item.expect("checked above").value;
    d.pane.set_visible(true);
    d.status.set_label("");
    let now = now_epoch_secs();
    // `Name` and `Command` are ellipsize-bounded; the full value is revealed by
    // clicking the row.
    d.name.set_label(&format!("Name: {}", p.name));
    let command = dash(&p.cmdline_str());
    d.command.set_label(&format!("Command: {}", command));
    d.state.set_label(&format!("State: {}", p.state_str()));
    d.threads.set_label(&format!("Threads: {}", p.threads));
    d.nice.set_label(&format!("Nice: {}", nice_str(p.nice)));
    d.rss.set_label(&format!("Memory: {}", dash(&p.rss_str())));
    d.started
        .set_label(&format!("Started: {}", dash(&p.started_str())));
    d.uptime
        .set_label(&format!("Uptime: {}", dash(&p.elapsed_str(now))));
}

/// The single-selection callback (last registered wins — spec D4). Shared by
/// `Rc` so the GTK notify closure and the public setter reach one slot.
type SelectionCallback = Rc<RefCell<Option<Rc<dyn Fn(Option<i32>)>>>>;

/// The detail-pane signal-button callback (same last-one-wins shape).
type SignalCallback = Rc<RefCell<Option<Rc<dyn Fn(Signal)>>>>;

/// Queue the scroll-to-top on the *next* main-loop idle. GTK settles a header
/// click through the sorter's `primary-sort-*` notifies first and commits the
/// re-sort *after*, and `ListBase` pins its anchor from the current order: a
/// scroll before the commit anchors the old top row and the viewport lands
/// wherever that row moved to.
fn scroll_view_to_top_later(
    column_view: &gtk4::ColumnView,
    rows: &gtk4::SortListModel,
    scrolled: &Rc<Cell<u32>>,
) {
    let cv = column_view.clone();
    let rows = rows.clone();
    let scrolled = scrolled.clone();
    glib::idle_add_local(move || {
        if rows.n_items() > 0 {
            scroll_column_view_to_top(&cv);
            scrolled.set(scrolled.get() + 1);
        }
        glib::ControlFlow::Break
    });
}

/// Scroll the column view so the top row is at the very top. The empty-list guard
/// lives in the deferral layer: `scroll_to(0)` asserts on an empty list.
fn scroll_column_view_to_top(column_view: &gtk4::ColumnView) {
    column_view.scroll_to(
        0,
        Option::<&gtk4::ColumnViewColumn>::None,
        gtk4::ListScrollFlags::NONE,
        None,
    );
}

/// The process list view: column view, store, sort model, selection, and detail
/// pane. Owns no app `State`: the app feeds snapshots via [`ProcessView::update`]
/// and learns the selection through the callback.
pub struct ProcessView {
    root: gtk4::Box,
    column_view: gtk4::ColumnView,
    store: gtk4::gio::ListStore,
    sort_model: gtk4::SortListModel,
    selection: gtk4::SingleSelection,
    sorter: gtk4::Sorter,
    /// Genuine sort-state changes (column or direction flipped) — diagnostic hook
    /// for the scroll-to-top; a refresh tick must not increment it.
    sort_changes: Rc<Cell<u32>>,
    /// Executed scroll-tops — diagnostic hook for the idle deferral.
    scrolls_done: Rc<Cell<u32>>,
    list_scroll: gtk4::ScrolledWindow,
    detail: DetailLabels,
    /// Last registered selection callback. May fire *during* `update`, so it must
    /// be re-entrancy safe.
    callback: SelectionCallback,
    /// Last registered signal-button callback.
    signal_callback: SignalCallback,
}

impl ProcessView {
    /// (title, row property, fixed width, stretch, sort column) per view column.
    /// Name expands; the percent columns carry a fixed width so `top`-like numbers
    /// never wobble; PID/User/Disk columns size to their content.
    const COLUMNS: [(&str, &str, i32, bool, SortColumn); 7] = [
        ("PID", "pid", -1, false, SortColumn::Pid),
        ("Name", "name", -1, true, SortColumn::Name),
        ("User", "user", -1, false, SortColumn::User),
        ("CPU%", "cpu", 70, false, SortColumn::CpuPercent),
        ("MEM%", "mem", 70, false, SortColumn::MemPercent),
        ("Disk R", "disk-read", -1, false, SortColumn::DiskRead),
        ("Disk W", "disk-write", -1, false, SortColumn::DiskWrite),
    ];

    /// Build the full view subtree. Call once on the GTK main thread (at
    /// window construction, GTK is already initialised by the app).
    pub fn new() -> Self {
        let store = gtk4::gio::ListStore::new::<ViewRow>();
        let column_view = gtk4::ColumnView::builder().build();

        // Interactive headers: every column gets a Sorter and the SortListModel
        // gets the view's own ColumnViewSorter.
        let sorter = column_view.sorter().expect("ColumnView exposes its sorter");
        let sort_model = gtk4::SortListModel::new(Some(store.clone()), Some(sorter.clone()));
        // Every header click settles the sort through these two properties, and
        // only header clicks do (an update-tick kick fires neither) — so scrolling
        // to the top on them never fights a refresh.
        let sort_changes = Rc::new(Cell::new(0u32));
        let scrolls_done = Rc::new(Cell::new(0u32));
        {
            let view_sorter = sorter
                .downcast_ref::<gtk4::ColumnViewSorter>()
                .expect("ColumnView's sorter is a GTK 4.10+ ColumnViewSorter");
            let cv = column_view.clone();
            let sm = sort_model.clone();
            let count = sort_changes.clone();
            let done = scrolls_done.clone();
            view_sorter.connect_primary_sort_column_notify(move |_| {
                count.set(count.get() + 1);
                scroll_view_to_top_later(&cv, &sm, &done);
            });
            let cv = column_view.clone();
            let sm = sort_model.clone();
            let count = sort_changes.clone();
            let done = scrolls_done.clone();
            view_sorter.connect_primary_sort_order_notify(move |_| {
                count.set(count.get() + 1);
                scroll_view_to_top_later(&cv, &sm, &done);
            });
        }
        let selection = gtk4::SingleSelection::new(Some(sort_model.clone()));
        selection.set_autoselect(false); // nothing selected at startup
        selection.set_can_unselect(true); // allow the NO_SELECTION sentinel

        for &(title, prop, width, stretch, sort_col) in Self::COLUMNS.iter() {
            let col = gtk4::ColumnViewColumn::new(Some(title), Some(cell_factory(prop)));
            if stretch {
                col.set_expand(true);
            } else if width >= 0 {
                col.set_fixed_width(width);
            }
            col.set_resizable(true);
            col.set_sorter(Some(&column_sorter(sort_col, &col, &sorter)));
            column_view.append_column(&col);
        }
        column_view.set_model(Some(&selection));

        // The list opens sorted by CPU%, highest-first (`top`-style).
        let cpu_title = Self::COLUMNS
            .iter()
            .find(|c| c.4 == SortColumn::CpuPercent)
            .expect("CPU% is in COLUMNS")
            .0;
        let cols = column_view.columns();
        let cpu_col = (0..cols.n_items())
            .filter_map(|i| {
                cols.item(i)
                    .and_then(|o| o.downcast::<gtk4::ColumnViewColumn>().ok())
                    .filter(|c| c.title().as_deref() == Some(cpu_title))
            })
            .next()
            .expect("the CPU% column was appended above");
        column_view.sort_by_column(Some(&cpu_col), gtk4::SortType::Descending);
        column_view.add_css_class("process-list");

        let list_scroll = gtk4::ScrolledWindow::new();
        list_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        list_scroll.set_child(Some(&column_view));
        list_scroll.set_hexpand(true);
        list_scroll.set_vexpand(true);

        let detail = build_detail_pane();

        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        root.add_css_class("body");
        root.append(&list_scroll);
        root.append(&detail.pane);

        // Selection -> detail pane + app callback; `update` reenters this path
        // through the notify its own model change raises.
        let d = detail.clone();
        let sel = selection.clone();
        let sel2 = sel.clone();
        let callback = Rc::new(RefCell::new(None::<Rc<dyn Fn(Option<i32>)>>));
        let cb = callback.clone();
        sel.connect_selected_notify(move |_| {
            let row = sel2
                .selected_item()
                .as_ref()
                .and_then(|o| o.downcast_ref::<ViewRow>())
                .cloned();
            let pid = row.as_ref().map(|r| r.pid());
            let item = row.as_ref().map(|r| r.item());
            apply_detail(&d, item.as_ref());
            let f = cb.borrow().clone();
            if let Some(f) = f {
                f(pid);
            }
        });

        // Signal buttons -> app callback. The view sends no signal itself.
        let signal_callback = Rc::new(RefCell::new(None::<Rc<dyn Fn(Signal)>>));
        let scb = signal_callback.clone();
        let term = detail.terminate.clone();
        term.connect_clicked(move |_| {
            if let Some(f) = scb.borrow().clone() {
                f(Signal::Sigterm);
            }
        });
        let scb2 = signal_callback.clone();
        detail.kill.connect_clicked(move |_| {
            if let Some(f) = scb2.borrow().clone() {
                f(Signal::Sigkill);
            }
        });

        // A click on a `Name:` / `Command:` row toggles its full-value popover.
        // The rows are deliberately *not* selectable: a selectable GtkLabel
        // installs its own exclusive click gesture that would suppress this one.
        for field in [RevealField::Name, RevealField::Command] {
            let label = match field {
                RevealField::Name => &detail.name,
                RevealField::Command => &detail.command,
            };
            let d = detail.clone();
            let sel = selection.clone();
            let gesture = gtk4::GestureClick::new();
            gesture.set_button(1); // GDK_BUTTON1
            let f = field;
            gesture.connect_released(move |_g, n_press, _x, _y| {
                if n_press == 1 {
                    toggle_reveal(&d, f, &sel);
                }
            });
            label.add_controller(gesture.clone());
        }

        // `Escape` deselects; the handler is wired on the *window* in `ui.rs`
        // because the rows are not keyboard-focusable.
        Self {
            root,
            column_view,
            store,
            sort_model,
            selection,
            sorter,
            sort_changes,
            scrolls_done,
            list_scroll,
            detail,
            callback,
            signal_callback,
        }
    }

    /// The list + detail subtree to embed in the window.
    pub fn widget(&self) -> &gtk4::Box {
        &self.root
    }

    /// The right-hand detail pane.
    pub fn detail_pane(&self) -> &gtk4::ScrolledWindow {
        &self.detail.pane
    }

    /// The detail pane's named labels (for tests and app-level inspection).
    #[doc(hidden)]
    pub fn detail_labels(&self) -> &DetailLabels {
        &self.detail
    }

    /// The PID of the currently selected process (`None` if none / not a row).
    pub fn selected_pid(&self) -> Option<i32> {
        self.selection
            .selected_item()
            .as_ref()
            .map(|o| o.downcast_ref::<ViewRow>().expect("a ViewRow").pid())
    }

    /// The selected process' full command line (`""` when none or none selected).
    pub fn selected_command_line(&self) -> String {
        selected_full_command(&self.selection)
    }

    /// The selected process' name (`""` when none selected).
    pub fn selected_name(&self) -> String {
        selected_name(&self.selection)
    }

    /// Fire on selection change, with the new PID (`None` = deselected).
    pub fn connect_selection_changed(&self, f: impl Fn(Option<i32>) + 'static) {
        *self.callback.borrow_mut() = Some(Rc::new(f));
    }

    /// Fire when a `Terminate`/`Kill` button is pressed. The view performs no
    /// `kill(2)` itself; the app reports the outcome via [`ProcessView::set_status`].
    pub fn connect_signal_requested(&self, f: impl Fn(Signal) + 'static) {
        *self.signal_callback.borrow_mut() = Some(Rc::new(f));
    }

    /// Set the detail pane's status line (empty string clears it).
    pub fn set_status(&self, text: &str) {
        self.detail.status.set_label(text);
    }

    /// Toggle the selected process' name popover (what a click on the row does).
    pub fn toggle_full_name(&self) {
        toggle_reveal(&self.detail, RevealField::Name, &self.selection)
    }

    /// Toggle the selected process' command popover (what a click on the row does).
    pub fn toggle_full_command(&self) {
        toggle_reveal(&self.detail, RevealField::Command, &self.selection)
    }

    /// Clear the selection: hides the detail pane and fires the callback with
    /// `None` (the action `Escape` performs).
    #[doc(hidden)]
    pub fn deselect(&self) {
        if self.selection.selected_item().is_some() {
            self.selection.set_selected(u32::MAX); // clear (=NO_SELECTION)
        }
    }

    /// Start the first paint at the top of the list; safe on an empty list.
    pub fn scroll_to_top(&self) {
        if self.sort_model.n_items() > 0 {
            scroll_column_view_to_top(&self.column_view);
        }
    }

    /// Number of genuine sort changes (test hook for the scroll-to-top invariant).
    pub fn sort_change_count(&self) -> u32 {
        self.sort_changes.get()
    }

    /// Number of executed scroll-tops (the deferred half of `sort_change_count`).
    pub fn scroll_done_count(&self) -> u32 {
        self.scrolls_done.get()
    }

    /// One refresh tick: update survivors in place, apply the membership change,
    /// kick the re-sort, re-pin the selection by PID, restore the scroll offset.
    pub fn update(&self, procs: &[ProcessItem]) {
        let prev_pid = self.selected_pid();
        let stored_row = |store: &gtk4::gio::ListStore, pos: u32| -> ViewRow {
            store
                .item(pos)
                .expect("a row")
                .downcast::<ViewRow>()
                .expect("a ViewRow")
        };

        // Index current rows by PID before anything mutates the model.
        let old_n = self.store.n_items();
        let mut rows: HashMap<i32, ViewRow> = HashMap::with_capacity(old_n as usize);
        let mut order: Vec<i32> = Vec::with_capacity(old_n as usize);
        for i in 0..old_n {
            let row = stored_row(&self.store, i);
            order.push(row.pid());
            rows.insert(row.pid(), row);
        }
        let want: std::collections::HashSet<i32> = procs.iter().map(|p| p.pid).collect();

        // 1) Survivors: rewrite the value in place — no store signal.
        for item in procs {
            if let Some(row) = rows.get(&item.pid) {
                if !row.has_value(item) {
                    row.set_item(item);
                }
            }
        }

        // 2) Membership: splice out departed rows back-to-front (so earlier
        //    positions stay valid) and append the rest in snapshot order.
        let mut removed: Vec<u32> = order
            .iter()
            .enumerate()
            .filter(|(_, p)| !want.contains(*p))
            .map(|(i, _)| i as u32)
            .collect();
        removed.sort_unstable();
        let mut runs = Vec::new();
        let mut i = 0;
        while i < removed.len() {
            let mut end = removed[i];
            let mut j = i + 1;
            while j < removed.len() && removed[j] == end + 1 {
                end = removed[j];
                j += 1;
            }
            runs.push((removed[i], end - removed[i] + 1));
            i = j;
        }
        for (pos, len) in runs.iter().rev() {
            self.store.splice(*pos, *len, &[] as &[ViewRow]);
        }
        order.retain(|p| want.contains(p));
        // New rows go in as ONE splice commit, not one `append` per row: after the
        // "Show all processes" toggle a whole system list arrives at once.
        let known: std::collections::HashSet<i32> = order.iter().copied().collect();
        let new_rows: Vec<ViewRow> = procs
            .iter()
            .filter(|item| !known.contains(&item.pid))
            .map(ViewRow::from_item)
            .collect();
        if !new_rows.is_empty() {
            self.store.splice(order.len() as u32, 0, &new_rows);
        }

        // 3) Order: kick the re-sort — a no-op when the order is unchanged.
        self.sorter.changed(gtk4::SorterChange::Different);

        // 4) Re-pin the selection by PID: GTK kept a *position*, which after the
        //    reorder may point at another row. Leave it alone when it is already
        //    right — an extra `set_selected` would scroll the row into view.
        if let Some(pid) = prev_pid {
            if self.selected_pid() != Some(pid) {
                match (0..self.sort_model.n_items()).find(|i| {
                    self.sort_model
                        .item(*i)
                        .and_then(|o| o.downcast::<ViewRow>().ok())
                        .is_some_and(|r| r.pid() == pid)
                }) {
                    Some(i) => self.selection.set_selected(i),
                    None => self.selection.set_selected(u32::MAX), // clear
                }
            }
        }

        // 5) Scroll restore: the resize clamps the adjustment in the layout pass
        //    after this call, so put the offset back next loop turn.
        let adj = self.list_scroll.vadjustment();
        let saved = adj.value();
        glib::idle_add_local(move || {
            if (adj.value() - saved).abs() > 0.5 {
                adj.set_value(saved);
            }
            glib::ControlFlow::Break
        });
    }
}

impl Default for ProcessView {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessView {
    /// The underlying list store (rows in snapshot order; not display order).
    pub fn store(&self) -> &gtk4::gio::ListStore {
        &self.store
    }
    /// The `SortListModel` wrapping the store (drives the visible order).
    pub fn sort_model(&self) -> &gtk4::SortListModel {
        &self.sort_model
    }
    /// The single-selection model.
    pub fn selection(&self) -> &gtk4::SingleSelection {
        &self.selection
    }
    /// Activate a column sort, as a header click would.
    pub fn sort_like_click(&self, col: SortColumn, order: gtk4::SortType) {
        let title = Self::COLUMNS
            .iter()
            .find(|c| c.4 == col)
            .expect("a view column")
            .0;
        let col = self
            .column_by_title(title)
            .unwrap_or_else(|| panic!("column {} not found", title));
        self.column_view.sort_by_column(Some(&col), order);
    }
    /// Show or hide the `User` column: it carries no information in
    /// user-only mode, where every row would show the same name.
    pub fn set_user_column_visible(&self, visible: bool) {
        if let Some(col) = self.column_by_title("User") {
            col.set_visible(visible);
        }
    }
    /// Whether the `User` column is currently visible.
    pub fn user_column_visible(&self) -> bool {
        self.column_by_title("User")
            .map(|c| c.is_visible())
            .unwrap_or(false)
    }
    /// The view column with the given header title, if present.
    fn column_by_title(&self, title: &str) -> Option<gtk4::ColumnViewColumn> {
        let cols = self.column_view.columns();
        (0..cols.n_items()).find_map(|i| {
            let c: gtk4::ColumnViewColumn = cols.item(i).expect("a column").downcast().ok()?;
            (c.title().as_deref() == Some(title)).then_some(c)
        })
    }
    /// PIDs in the sort model, in display order.
    pub fn display_order(&self) -> Vec<i32> {
        (0..self.sort_model.n_items())
            .map(|i| {
                self.sort_model
                    .item(i)
                    .expect("a row")
                    .downcast::<ViewRow>()
                    .expect("a ViewRow")
                    .pid()
            })
            .collect()
    }
    /// The row object holding `pid`, wherever it sits in the store.
    pub fn row_of(&self, pid: i32) -> Option<ViewRow> {
        (0..self.store.n_items()).find_map(|i| {
            let r: ViewRow = self
                .store
                .item(i)
                .expect("a row")
                .downcast()
                .expect("a ViewRow");
            (r.pid() == pid).then_some(r)
        })
    }
}
