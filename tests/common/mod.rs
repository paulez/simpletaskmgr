//! Harness shared by the GTK integration tests (`tests/*_gtk.rs`,
//! `tests/escape_e2e.rs`).
//!
//! GTK is not thread-safe: every test that touches widgets must run on one
//! dedicated thread with the toolkit initialised there. Each test binary
//! previously carried its own copy of that worker plumbing; they share the
//! one here instead.
#![allow(dead_code)] // each test binary compiles this module separately

use std::any::Any;
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;
use std::thread;

use gtk4::prelude::*;

type Job = (
    Box<dyn FnOnce() -> Result<Box<dyn Any + Send>, Box<dyn Any + Send>> + Send>,
    Sender<Result<Box<dyn Any + Send>, Box<dyn Any + Send>>>,
);

static WORKER: Mutex<Option<Sender<Job>>> = Mutex::new(None);

/// Run `f` on the test binary's dedicated GTK worker thread (the thread is
/// created on first call and lives for the whole binary) and return its
/// result. A panic inside `f` is re-thrown at the call site, so `#[should_panic]`
/// tests behave the same as they would on the main thread.
pub fn run_gtk<R>(f: impl FnOnce() -> R + Send + 'static) -> R
where
    R: Send + 'static,
{
    let worker_tx = {
        let mut guard = WORKER.lock().unwrap();
        match guard.as_ref() {
            Some(tx) => tx.clone(),
            None => {
                let (tx, rx) = mpsc::channel::<Job>();
                thread::Builder::new()
                    .name("gtk-test-worker".into())
                    .spawn(move || {
                        gtk4::init().expect("GTK available in the test env");
                        for (work, reply) in rx {
                            let _ = reply.send(work());
                        }
                    })
                    .expect("spawning the GTK worker thread");
                let _ = guard.insert(tx.clone());
                tx
            }
        }
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    worker_tx
        .send((
            Box::new(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                    .map(|r| Box::new(r) as Box<dyn Any + Send>)
                    .map_err(|payload| payload as Box<dyn Any + Send>)
            }),
            reply_tx,
        ))
        .expect("the GTK worker is alive");
    match reply_rx.recv() {
        Ok(Ok(r)) => *r.downcast::<R>().expect("the result type matches"),
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => panic!("the GTK worker died"),
    }
}

/// Depth-first collection of all descendants (incl. `w` itself) downcast to
/// `W` (gtk4-rs 0.11.x exposes children through `observe_children()`).
pub fn collect<W: IsA<gtk4::Widget>>(w: &gtk4::Widget) -> Vec<W> {
    let mut out = Vec::new();
    if let Some(t) = w.downcast_ref::<W>() {
        out.push(t.clone());
    }
    let children = w.observe_children();
    for i in 0..children.n_items() {
        if let Some(child) = children.item(i) {
            if let Ok(ow) = child.downcast::<gtk4::Widget>() {
                out.extend(collect(&ow));
            }
        }
    }
    out
}
