//! Process list view (clean-room): columns, per-column sort, 1.5 s refresh,
//! click-to-details.
//!
//! Implements the spec in `doc/PROCESS_LIST_VIEW_SPEC.md`.
//! The widget chain is GTK-native end to end:
//! ```text
//! ListStore<ViewRow> -> SortListModel(view's ColumnViewSorter)
//!                    -> SingleSelection (autoselect off) -> ColumnView
//! ```
//! so sorting, selection, and row-widget recycling all belong to GTK. One
//! [`ProcessView::update`] is one refresh tick:
//!
//! 1. update surviving rows **in place** — their seven display properties are
//!    `notify`-only on change (no store signal at all for value changes),
//! 2. splice/remove + append rows for the membership change (GTK
//!    auto-resorts on those commits),
//! 3. one re-sort "kick" — proven to commit *nothing* when the visible
//!    order did not change (spec T3 evidence in `doc/PROCESS_LIST_VIEW_SPEC.md`),
//! 4. re-pin the single selection *by PID*, not by index (it survived the
//!    reorder as a position and may now point at another row),
//! 5. restore the scroll offset on idle (GTK clamps the adjustment during
//!    the layout pass that runs after this call returns).
//!
//! A separate diff/splice engine is unnecessary: the no-op kick is free,
//! and a genuine reorder commit is one `items-changed` signal that GTK can
//! pair with the re-additions to keep all row widgets (spec R2).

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
    /// One list item. A `glib::Object` subclass holding one [`ProcessItem`],
    /// exposing one read-only string property per displayed column so each
    /// cell is a `Label` bound to one. A process keeps its one row object
    /// for its whole lifetime: refreshes rewrite it in place
    /// ([`ViewRow::set_item`]) and cells re-render via property notify —
    /// the row's object identity survives every refresh (spec R2).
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

    /// The row's current data snapshot **by reference** — used by the sort
    /// comparator so it compares live values without a deep clone of the
    /// row's `name`/`cmdline` `String`s on every comparison (B2). The caller
    /// must keep the returned guard alive for as long as it uses the
    /// referenced value.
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

    /// Replace the row's data and re-emit **only** the properties whose
    /// displayed text changed (spec R2: unchanged cells do not repaint; an
    /// old value is a notify, not a widget teardown).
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

/// Style one cell label so a list cell stays bounded regardless of its text.
///
/// A `GtkLabel` requests as much width as its full text, so an unstyled
/// cell under the expandable Name column (a multi-hundred-character
/// `argv[0]`, e.g. a Slack sandbox process) stretches the column — and
/// hence the whole window — to the longest name in the list. Ellipsize
/// truncates the text to the column's width, and `max-width-chars` caps
/// the *natural* request so the window's minimum stays reasonable. The
/// column remains resizable (`GtkColumnViewColumn` drag) and the detail
/// pane shows the full command line (wrapped, selectable), so the full
/// name is still reachable by the user.
#[doc(hidden)]
pub fn style_cell_label(label: &gtk4::Label) {
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_max_width_chars(24);
}

/// Shared `SignalListItemFactory` for one text column: a single `Label` bound
/// to the row's string property `prop`.
///
/// GTK does not own a `glib::Binding`: dropping the Rust handle does *not*
/// dispose the binding. The factory therefore
/// parks the live binding in the label (via [`cell_label::park`]) and
/// disposes it on recycle (`[`cell_label::take_and_unbind`]`) — in
/// `connect_unbind` on the happy path and as a defensive tripwire in
/// `connect_bind` (spec B1).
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
        // binding to its previous row. `take_and_unbind` already calls
        // `Binding::unbind` (cell_label.rs) — a second `unbind` here would
        // not add anything but fire the binding's `unbind` notification again.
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
        // Defensive tripwire: a healthy factory always retires the previous
        // binding in `connect_unbind`, so a parking still alive here means
        // the previous unbind for this recycled slot did not run — the
        // stale source's binding could still `notify` into and overwrite
        // the new one. Retire it (the desync source) and `warn!` the event
        // (spec B1). A fresh label has no parking here.
        if cell_label::take_and_unbind(key).is_some() {
            log::warn!(
                "cell recycling: a stale binding to a previous row (property: {prop_name}) \n                 was still parked on this label — the previous unbind did not run; \n                 retired the stale source before binding a new row",
            );
        }
        // `g_object_bind_property` auto-drops the binding when either the row
        // object or the cell widget is destroyed — but GTK keeps the binding
        // C-side by itself, so park the handle to
        // let `connect_unbind` retire it by reference. `sync_create` copies
        // the current value into the label immediately (setup and bind may
        // run in either order).
        let binding = row
            .bind_property(prop_name, &label, "label")
            .sync_create()
            .build();
        cell_label::park(key, binding);
    });
    f
}

/// Per-column `Sorter` driving the native header. All columns share
/// [`compare_values`] as the sole order source (total order —
/// spec S5: equal rows keep their order under stable sort, so no two
/// "equal" rows can ever swap). Each closes over the **live** sort order so
/// `None` values are pinned to the bottom in *either* direction (spec S3).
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
        // Borrow, don't clone (B2): a deep copy of both rows' `name` and
        // `cmdline` `String`s used to be taken for *every* comparison in
        // every refresh's re-sort; the guards keep the data readable while
        // the comparison runs.
        let ia = ra.item_ref();
        let ib = rb.item_ref();
        // `true` only when this very column is the active, descending primary
        // sort; `false` otherwise — so the optional-value columns keep a
        // missing value pinned to the list bottom in either direction
        // (spec S3).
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

/// Compares two rows' values by the given column, in ascending order.
///
/// `f64` is compared with `total_cmp` so `NaN` values sort without
/// panicking (unlike `partial_cmp().unwrap()`). This is the single
/// source of truth for row ordering: every native `GtkColumnView`
/// header sorter wraps it. The comparator is a **total** order (spec S5):
/// equal rows compare `Equal`, so a stable sort never swaps two
/// "equal" rows.
///
/// `descending` reports whether the column is currently sorted
/// descending (most-first). The always-present columns (`Pid`,
/// `CpuPercent`, `Name`, `User`) ignore it; the columns that may be
/// empty (`MemPercent`, `DiskRead`, `DiskWrite`) use it to pin a missing
/// value to the bottom of the visible list in either direction (see
/// [`rank_optional`]).
fn compare_values(
    a: &ProcessItem,
    b: &ProcessItem,
    column: SortColumn,
    descending: bool,
) -> std::cmp::Ordering {
    match column {
        SortColumn::Pid => a.pid.cmp(&b.pid),
        SortColumn::CpuPercent => {
            // `top`-style stable ordering: compare the integer tick delta
            // of the latest sample (coarse — quantized to the sampling
            // window — so rows that display the same value are tied), and
            // tie-break on `pid` so tied rows keep a deterministic position
            // across refreshes instead of swapping. The displayed `f64`
            // percent is deliberately never compared here, so a `NaN`
            // value can't disturb the order either.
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
        // A missing (`None`) rate is pinned to the bottom of the visible
        // list however the column points, so rows without I/O data never
        // float up ahead of rows with a real rate (see [`rank_optional`]).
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

/// Orders an optional numeric value (CPU-free: MEM% / disk r/w) against
/// another, always settling the missing (`None`) one at the *bottom* of the
/// visible list — whichever direction the column is pointed.
///
/// GTK4 applies the header's direction itself: for the descending (most-first)
/// direction it *negates* this comparator's whole result (see
/// `gtkcolumnviewsorter.c`). So a comparator that put `None` at the bottom in
/// ascending order would be flipped to the top in descending order. The two
/// `None`/`Some` cases must therefore return opposite orderings per direction:
///
/// * ascending (no negation): report `None` as *greater* ⇒ it lands last;
/// * descending (negated):    report `None` as *less* ⇒ negation lands it last.
///
/// `Some`/`Some` still orders by value (`total_cmp`, `NaN` safe) and `None`/`None`
/// is `Equal`, in both directions. This replaces the old `unwrap_or(0.0)`
/// shortcut, which tied a missing rate with a real zero and let it surface at
/// the top of a data-first (descending) sort — the "empty rows first" bug.
fn rank_optional(a: Option<f64>, b: Option<f64>, descending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (None, None) => std::cmp::Ordering::Equal,
        // `a` is the missing side: rank it last (greater when ascending,
        // least-then-negated-to-last when descending).
        (None, Some(_)) => {
            if descending {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        // Mirror of the arm above for the case where `b` is the missing side.
        (Some(_), None) => {
            if descending {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
    }
}

/// Style a detail-pane value label so a long value (`Name`, `Command`) shows
/// as a single, bounded line instead of stretching the pane — and hence the
/// window — wide, or wrapping into many lines.
///
/// A command line like Slack/Chromium's carries single *tokens* hundreds of
/// characters long (e.g. `--enable-features=…`). An unstyled label requests
/// as much width as its longest such token, and the detail pane's
/// `ScrolledWindow` would then stretch the whole toplevel past any screen.
/// Ellipsize truncates the text to the pane's width, and `max_width_chars`
/// caps the *natural* request so the window's minimum stays reasonable (the
/// same approach as the process-list cells). The full value stays
/// reachable: a single click on the row opens a popover with the whole
/// value, selectable & copyable (spec D6).
fn style_detail_value(label: &gtk4::Label) {
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_max_width_chars(48);
}

/// `DetailLabels` keeps the detail-pane labels addressable, and the pane
/// itself can be hidden (spec D3).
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
    /// Popover with the selected process' name, anchored to the `name` row;
    /// a single click on that row toggles it (spec D6).
    pub name_popover: gtk4::Popover,
    /// The popover's text (selectable, hence copyable). Repopulated on
    /// every reveal so it always carries the current selection's name.
    pub name_full: gtk4::TextView,
    /// The PID the name popover was revealed for (spec D6): a refresh
    /// re-applying the *same* selection keeps the popover open, while a
    /// different one closes it. Shared across `DetailLabels` clones
    /// via `Rc`.
    pub name_popover_pid: Rc<Cell<Option<i32>>>,
    /// Popover with the selected process' full command line, anchored to
    /// the `command` row; a single click on that row toggles it (spec D6).
    pub command_popover: gtk4::Popover,
    /// The popover's text (selectable, hence copyable). Repopulated on
    /// every reveal so it always carries the current selection's command.
    pub command_full: gtk4::TextView,
    /// The PID the full-command popover was revealed for (spec D6): a
    /// refresh re-applying the *same* selection keeps the popover open,
    /// while a different one closes it. Shared across `DetailLabels`
    /// clones via `Rc`.
    pub command_popover_pid: Rc<Cell<Option<i32>>>,
}

/// Build the right-hand detail pane: one titled row per displayed field,
/// initially hidden (spec D1/D3).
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
    // Deliberately NOT `set_selectable` on either: a selectable GtkLabel
    // installs its own *exclusive* click gesture (GTK4 gtklabel.c) that
    // claims every press and suppresses the click-to-reveal gesture below
    // (spec D6). Copying the full value happens in the popover's selectable
    // text instead.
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

    // D6: each elipsize-bound row carries a full-value popover, toggled by
    // a single click on that row — selectable and copyable there, without
    // stretching the pane or the window. The click wiring happens in
    // `ProcessView::new` (it needs the selection); the toggle lives in
    // `toggle_reveal` so the gesture and tests share one path.
    let (name_popover, name_full) = build_reveal_popover(&d_name);
    let (command_popover, command_full) = build_reveal_popover(&d_command);

    // Signal actions + feedback row (spec D5). They live inside the pane,
    // so they are visible exactly while a process is selected (the pane is
    // hidden otherwise — spec D3). The view only carries the click and the
    // requested signal; the app performs the `kill(2)` and reports the
    // outcome through `ProcessView::set_status`.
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

    // Horizontal `Automatic` (instead of `Never`) lets the pane pan a long
    // single-line value (the ellipsized `Command` row) with a scrollbar
    // rather than the label stretching the whole window wide; vertical
    // content (the rows above/below) still scrolls as before.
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

/// Which elipsize-bound detail row a full-value popover belongs to (spec
/// D6): the `Name` row (full process name) or the `Command` row (full
/// command line).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RevealField {
    /// The `Name` row: full process name
    Name,
    /// The `Command` row: full command line
    Command,
}

/// The popover, its text view, and the revealed-PID recorder for `field`
/// (spec D6) — the three per-row pieces the reveal toggle and the stale-
/// close share.
fn reveal_targets(
    d: &DetailLabels,
    field: RevealField,
) -> (&gtk4::Popover, &gtk4::TextView, &Rc<Cell<Option<i32>>>) {
    match field {
        RevealField::Name => (&d.name_popover, &d.name_full, &d.name_popover_pid),
        RevealField::Command => (&d.command_popover, &d.command_full, &d.command_popover_pid),
    }
}

/// The popover content's padding (spec D6): the text view's own margins
/// (8 px left/right, 6 px top/bottom in `build_reveal_popover`).
const REVEAL_PAD_X: i32 = 16;
const REVEAL_PAD_Y: i32 = 12;

/// Floor on the popover content size (spec D6) so an extremely short
/// value cannot collapse the popover to a sliver: the chrome (arrow and
/// margins) still needs its room.
const REVEAL_MIN_W: i32 = 100;
const REVEAL_MIN_H: i32 = 50;

/// The content bounds (width, height) for `field`'s popover (spec D6):
/// the size short values are fitted against, which long ones hit and then
/// scroll inside instead of stretching the popover further. Public so the
/// widget tests can assert the fit/cap contract (`reveal_content_size`).
pub fn reveal_bounds(field: RevealField) -> (i32, i32) {
    match field {
        RevealField::Name => (320, 100),
        RevealField::Command => (480, 240),
    }
}

/// Size the popover content for the revealed `text`, measured in the
/// popover's own font context (spec D6): the text's exact extent when it
/// is small — short commands must not get a big popover — capped at
/// `field`'s bounds when it is large, where the text view scrolls. The
/// returned (width, height) already includes the text view's margins.
/// Public so the widget tests can exercise it without displaying the
/// popover (which needs a toplevel window).
pub fn reveal_content_size(
    text: &str,
    field: RevealField,
    ctx: &gtk4::pango::Context,
) -> (i32, i32) {
    let (max_w, max_h) = reveal_bounds(field);
    // Wrap at the cap (not at cap − padding): a value that needs exactly
    // the capped width may then be a hair wider than it is at its fitted
    // width — it still fits, because the padding stays inside the cap.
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

/// The currently-selected row (if any): the one source both the popover
/// content and the revealed-PID tracking read from (spec D6). Owned: the
/// selection hands out an owned `Object`, so the row is downcast rather
/// than borrowed.
fn selected_row(selection: &gtk4::SingleSelection) -> Option<ViewRow> {
    selection
        .selected_item()
        .and_then(|o| o.downcast::<ViewRow>().ok())
}

/// The currently-selected process' full command line (empty when there is
/// no selection, or none is set) — the content the `Command` row's
/// popover shows. Tested without displaying the popover, which needs a
/// toplevel window.
fn selected_full_command(selection: &gtk4::SingleSelection) -> String {
    selected_row(selection)
        .map(|r| r.item().value.cmdline_str())
        .unwrap_or_default()
}

/// The currently-selected process' name — the content the `Name` row's
/// popover shows (empty when nothing is selected).
fn selected_name(selection: &gtk4::SingleSelection) -> String {
    selected_row(selection)
        .map(|r| r.item().value.name.clone())
        .unwrap_or_default()
}

/// Build the full-value popover for a bounded row (spec D6): a bounded
/// (scrolled) text view with the value, read-only but selectable (hence
/// copyable), wrapping very long tokens mid-word so nothing can stretch
/// the window; anchored to `anchor`. The content size is left unset here;
/// `toggle_reveal` fits it to the revealed text just before popping up.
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

/// Toggle `field`'s full-value popover (spec D6): open it — showing the
/// currently-selected process' full name or command line — when it is
/// down, close it when it is up. The revealed process' PID is recorded in
/// the row's recorder, so a refresh re-applying the same row keeps the
/// popover open while a different one closes it (see [`apply_detail`]).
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
    // Fit the popover to the revealed text: short values get a small
    // popover, long ones hit `field`'s bounds and scroll (spec D6).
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

/// Close `field`'s popover (spec D6) when the selection has moved away
/// from the revealed process — a refresh re-applying the *same* row keeps
/// it open (it still shows the right value).
fn close_stale_reveal(d: &DetailLabels, field: RevealField, item: Option<&ProcessItem>) {
    let (popover, _text_view, pid_cell) = reveal_targets(d, field);
    if popover.is_visible() && pid_cell.get() != item.map(|it| it.pid) {
        popover.popdown();
        pid_cell.set(None);
    }
}

/// Fill the pane fields from `item`; clear and hide when `None` (spec D2/D3),
/// showing `"—"` for unknown values (spec V4). Uptime is computed against the
/// current wall clock so the displayed age grows with real time even if the
/// snapshot is a moment stale.
fn dash(s: &str) -> String {
    if s.is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

/// Nice value with an explicit sign on non-zero values (`+5`, `-2`), like
/// `top`/`ps` show; zero stays `0`.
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
    // D6: each full-value popover is pinned to its revealed process. A
    // refresh re-applies the row while the selection is unchanged, so the
    // popover stays open (it still shows the right value); it closes only
    // when the selection moves to a different process or is cleared.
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
    // `Name` and `Command` are ellipsize-bounded (see `style_detail_value`);
    // the full value is revealed by clicking the row (spec D6) — no hover
    // tooltip duplicates it.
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

/// The list + detail view subtree to embed in the window, one process per
/// [`ViewRow`], with the refresh algorithm of the module docs. Owns no
/// `State`: the app feeds snapshot data via [`ProcessView::update`] and
/// learns the selection via the callback (spec D4/B2).
/// The single-selection callback (last registered wins — spec D4). Shared by
/// `Rc` so the GTK notify closure and `connect_selection_changed` both reach
/// the same slot (a plain `RefCell::clone()` would be a copy, not a share).
type SelectionCallback = Rc<RefCell<Option<Rc<dyn Fn(Option<i32>)>>>>;

/// The detail-pane signal-button callback (spec D5; same last-one-wins shape
/// as the selection callback).
type SignalCallback = Rc<RefCell<Option<Rc<dyn Fn(Signal)>>>>;

/// Queue the S8 scroll-to-top so it runs on the *next* main-loop idle.
/// GTK settles a header click through the ColumnViewSorter `primary-sort-*`
/// properties first and commits the re-sort *after* (`gtk_sorter_changed`);
/// ListBase pins its per-item anchor from the *current* model order, so a
/// scroll made before the commit anchors the old top row's identity and the
/// viewport lands wherever that row moved to. An idle runs after the
/// commit, when row 0 is already the new top row. `scrolled` counts the
/// executions (a test/diagnostic hook; a refresh tick must never schedule
/// one — R3).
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

/// Scroll the column view so the top row is at the very top (S8). The
/// empty-list guard lives in the deferral layer; `scroll_to(0)` asserts on
/// an empty list in release GTK builds too, so we never call it bare.
fn scroll_column_view_to_top(column_view: &gtk4::ColumnView) {
    column_view.scroll_to(
        0,
        Option::<&gtk4::ColumnViewColumn>::None,
        gtk4::ListScrollFlags::NONE,
        None,
    );
}

/// The process list widget: column view, store, sort model, selection, and
/// the detail pane wired to refresh and sort behaviour (spec D1–D8).
pub struct ProcessView {
    root: gtk4::Box,
    column_view: gtk4::ColumnView,
    store: gtk4::gio::ListStore,
    sort_model: gtk4::SortListModel,
    selection: gtk4::SingleSelection,
    sorter: gtk4::Sorter,
    /// Count of genuine sort-state changes (primary column or direction
    /// flipped) — the trigger for the S8 scroll-to-top. Diagnostic/test
    /// hook: an update-tick invalidation must **not** count as one (R3).
    sort_changes: Rc<Cell<u32>>,
    /// Executed S8 scroll-tops (the deferred idle ran with a non-empty
    /// list). Diagnostic/test hook for the deferral itself.
    scrolls_done: Rc<Cell<u32>>,
    list_scroll: gtk4::ScrolledWindow,
    detail: DetailLabels,
    /// One app callback at a time (last registered wins — spec D4). May fire
    /// *during* `update` (spec B2: the single-selection notify fires inside
    /// the model-change FFI) — registered closures must be re-entrancy safe.
    callback: SelectionCallback,
    /// One app callback at a time (last registered wins, like the selection
    /// callback). Fired when a detail-pane signal button is pressed (spec
    /// D5), carrying the requested signal.
    signal_callback: SignalCallback,
}

impl ProcessView {
    /// (title, row property, fixed width, stretch, sort column) for each view
    /// column — PID, Name, User, CPU%, MEM%, Disk R/W (spec V1). Name absorbs
    /// the remaining width; PID, User, and Disk R/W carry a negative width so
    /// GTK sizes them to their content (7-digit PIDs and long usernames / disk
    /// rates no longer ellipsize under a fixed width); the percent columns stay
    /// fixed so `top`-like numbers never wobble. The User
    /// column is hidden while the list shows only the current user's
    /// processes (every row would carry the same name) — see
    /// [`ProcessView::set_user_column_visible`].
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

        // Interactive headers: every column gets a Sorter and the
        // SortListModel gets the view's own ColumnViewSorter.
        let sorter = column_view.sorter().expect("ColumnView exposes its sorter");
        let sort_model = gtk4::SortListModel::new(Some(store.clone()), Some(sorter.clone()));
        // S8: every header click settles the sort through these two
        // properties (new primary column, direction flip, or even a
        // redundant re-click) — and only header clicks do: an update-tick
        // invalidation kick (`Sorter::changed`) fires neither. Scrolling to
        // the top on them brings the new first row into view immediately,
        // without ever fighting a refresh (R3).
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
        selection.set_autoselect(false); // nothing selected at startup (spec D1)
        selection.set_can_unselect(true); // allow the NO_SELECTION sentinel (spec D2)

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

        // S7: the list opens sorted by CPU%, highest-first (`top`-style).
        // `sort_by_column` *sets* the state (no toggle), then ordinary
        // header clicks work as documented (spec S2).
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

        // Selection -> detail pane + app callback. This is the path a real
        // click takes; `update` reenters it through the single-selection
        // notify raised by its own model change (spec B2).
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

        // Signal buttons -> app callback (spec D5). The view sends no
        // signal itself: it forwards the button's signal and waits for the
        // app's outcome via `ProcessView::set_status`.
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

        // D6: a single click on an elipsize-bound row (`Name:` / `Command:`)
        // toggles that row's full-value popover. The gesture fires only
        // when the release landed on the press spot (an actual click, not
        // a drag). The rows are *not* themselves selectable — a selectable
        // GtkLabel installs its own exclusive click gesture that would
        // suppress this one; selection & copy happen on the popover's text
        // view (spec D6).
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

        // D7: `Escape` deselects — wired on the *window* (see `ui.rs`),
        // since the rows are not keyboard-focusable and key events target
        // the window in the no-focus state.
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

    /// The right-hand detail pane (the app may re-size, scroll, or toggle
    /// it); its row labels are reachable through [`ProcessView::detail_labels`]
    /// in tests and for app-level inspection.
    pub fn detail_pane(&self) -> &gtk4::ScrolledWindow {
        &self.detail.pane
    }

    /// The detail pane's named labels (filled by GTK's own machinery on the
    /// current selection; the handle exists for inspection and so the app
    /// can decorate the pane, e.g. re-attach signal buttons).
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

    /// The currently-selected process' full command line — the whole value
    /// the detail pane's `Command` row ellipsizes, and the content its
    /// click-revealed popover (spec D6) shows. Empty when nothing is
    /// selected or the process has no command line (kernel thread / zombie).
    pub fn selected_command_line(&self) -> String {
        selected_full_command(&self.selection)
    }

    /// The currently-selected process' name — the whole value the detail
    /// pane's `Name` row ellipsizes, and the content its click-revealed
    /// popover (spec D6) shows. Empty when nothing is selected.
    pub fn selected_name(&self) -> String {
        selected_name(&self.selection)
    }

    /// Fire on selection change, with the new PID (`None` = deselected).
    pub fn connect_selection_changed(&self, f: impl Fn(Option<i32>) + 'static) {
        *self.callback.borrow_mut() = Some(Rc::new(f));
    }

    /// Fire when the detail pane's `Terminate`/`Kill` button is pressed,
    /// with the requested signal (spec D5). The view performs no `kill(2)`
    /// itself: the app sends the signal to its selected PID (spec D4) and
    /// reports the outcome back through [`ProcessView::set_status`].
    pub fn connect_signal_requested(&self, f: impl Fn(Signal) + 'static) {
        *self.signal_callback.borrow_mut() = Some(Rc::new(f));
    }

    /// Set the detail pane's status line (an empty string clears it). The
    /// app uses this to report the signal outcome in the pane.
    pub fn set_status(&self, text: &str) {
        self.detail.status.set_label(text);
    }

    /// Toggle the selected process' name popover (spec D6) — the same
    /// action a single click on the ellipsize-bound `Name` row performs.
    pub fn toggle_full_name(&self) {
        toggle_reveal(&self.detail, RevealField::Name, &self.selection)
    }

    /// Toggle the selected process' full-command popover (spec D6) — the
    /// same action a single click on the ellipsize-bound `Command` row
    /// performs.
    pub fn toggle_full_command(&self) {
        toggle_reveal(&self.detail, RevealField::Command, &self.selection)
    }

    /// Clear the selection (spec D7) — hides the detail pane and fires
    /// the selection callback with `None`. A no-op when nothing is
    /// selected (test hook for the same action `Escape` performs; the
    /// key itself cannot be driven headlessly).
    #[doc(hidden)]
    pub fn deselect(&self) {
        if self.selection.selected_item().is_some() {
            self.selection.set_selected(u32::MAX); // clear (=NO_SELECTION)
        }
    }

    /// Start the first paint at the top of the list (spec R3 initial state).
    /// Safe on an empty list (the initial map can precede the first
    /// snapshot).
    pub fn scroll_to_top(&self) {
        if self.sort_model.n_items() > 0 {
            scroll_column_view_to_top(&self.column_view);
        }
    }

    /// Number of genuine sort changes (primary column or direction flipped;
    /// S8 schedules a scroll to the top on each). Test hook for that
    /// invariant.
    pub fn sort_change_count(&self) -> u32 {
        self.sort_changes.get()
    }

    /// Number of executed S8 scroll-tops (the deferred idle ran with a
    /// non-empty list) — the *deferred* half of `sort_change_count`.
    pub fn scroll_done_count(&self) -> u32 {
        self.scrolls_done.get()
    }

    /// One refresh tick (spec R): update survivors in place, apply the
    /// membership change, kick the re-sort (a free no-op when the order did
    /// not change — spec T3), re-pin the selection by PID (spec R4), and
    /// restore the scroll offset (spec R3).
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

        // 1) Survivors: rewrite the value in place — no store signal,
        //    cells re-render via property notify (spec R2).
        for item in procs {
            if let Some(row) = rows.get(&item.pid) {
                if !row.has_value(item) {
                    row.set_item(item);
                }
            }
        }

        // 2) Membership: remove departed (single splice per contiguous run,
        //    back-to-front to keep earlier positions valid) and append the
        //    rest in snapshot order.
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
        // New rows go in at the tail in snapshot order — as ONE splice commit,
        // not one `append` per row: after the `Show all processes` toggle a
        // full system list of rows arrives at once, and a commit per row is
        // a signal storm (and the `Vec::contains` membership test below used
        // to re-scan the order per candidate).
        let known: std::collections::HashSet<i32> = order.iter().copied().collect();
        let new_rows: Vec<ViewRow> = procs
            .iter()
            .filter(|item| !known.contains(&item.pid))
            .map(ViewRow::from_item)
            .collect();
        if !new_rows.is_empty() {
            self.store.splice(order.len() as u32, 0, &new_rows);
        }

        // 3) Order: kick the re-sort. GTK commits nothing if the visible
        //    order is unchanged, so the common tick is free (spec T3).
        self.sorter.changed(gtk4::SorterChange::Different);

        // 4) Re-pin the selection by PID (spec R4): GTK kept a *position*;
        //    after the re-sort/replace it may point at another row (or no
        //    row). Resolve by process, not slot. If it is still on the right
        //    row, leave it alone — an extra `set_selected` would make
        //    ColumnView scroll the row back into view and the list jumps.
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

        // 5) Scroll restore (spec R3): the resize clamps the adjustment in
        //    the layout pass that ran *after* this call returned, so put the
        //    offset back next loop turn.
        let adj = self.list_scroll.vadjustment();
        let saved = adj.value();
        let save = saved;
        glib::idle_add_local(move || {
            if (adj.value() - save).abs() > 0.5 {
                adj.set_value(save);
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
    /// The single-selection model (spec D2/D4, R4).
    pub fn selection(&self) -> &gtk4::SingleSelection {
        &self.selection
    }
    /// Activate a column sort like a header click (spec S/T).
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
    /// Shows or hides the `User` column.
    ///
    /// The owning user is only informative when the list spans more than one
    /// user (the "Show all processes" setting): in user-only mode every row
    /// would carry the same name, so the app hides the column there.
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
