//! Binary entry point for Simple Task Manager.
use log::{info, LevelFilter};
use simplelog::*;

use gtk4::prelude::*;

/// Application id: the `GApplication` id **and** the desktop entry's file name in
/// `share/`. Shells attribute the window to the entry by exactly this name, so
/// `share/<APP_ID>.desktop` must be renamed if the id ever changes.
pub const APP_ID: &str = "org.simpletaskmgr.simpletaskmgr";

/// Resolve the log level: `-v` enables `debug`, otherwise `warn`.
fn log_level_for(args: &[String]) -> LevelFilter {
    if args.iter().any(|a| a == "-v") {
        LevelFilter::Debug
    } else {
        LevelFilter::Warn
    }
}

/// Return the arguments GTK should see, with our own flag (`-v`) removed so `GApplication` never tries to parse it. `argv[0]` is preserved.
fn gtk_args(args: &[String]) -> Vec<String> {
    args.iter().filter(|a| *a != "-v").cloned().collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    let log_config = ConfigBuilder::new()
        .add_filter_allow_str("simpletaskmgr")
        .build();
    let _ = SimpleLogger::init(log_level_for(&args), log_config);
    info!("Starting simpletaskmgr");

    let gtk_argv = gtk_args(&args);

    let app = gtk4::Application::builder().application_id(APP_ID).build();
    // Every `activate` call (initial launch *and* a second launch, which is
    // forwarded to this single-instance app) shares this one window registry:
    // a duplicate launch presents the existing window instead of building a
    // second state.
    let window_ref = simpletaskmgr::ui::WindowRef::new();
    let wr = window_ref.clone();
    app.connect_activate(move |a| {
        wr.activate(a);
    });
    let _ = app.run_with_args(&gtk_argv);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// `log_level_for` maps to Debug with `-v`, Warn otherwise (the default).
    #[rstest]
    #[case::default("simpletaskmgr", LevelFilter::Warn)]
    #[case::empty("", LevelFilter::Warn)]
    #[case::verbose("simpletaskmgr -v", LevelFilter::Debug)]
    fn test_log_level_for(#[case] args_str: &str, #[case] expected: LevelFilter) {
        let args: Vec<String> = args_str.split_whitespace().map(String::from).collect();
        assert_eq!(log_level_for(&args), expected);
    }

    /// `gtk_args` strips `-v` (kept for our own use) and passes every other
    /// argument through in order.
    #[rstest]
    #[case::strips_verbose("simpletaskmgr -v", "simpletaskmgr")]
    #[case::preserves_order("simpletaskmgr keepme -v also-keep", "simpletaskmgr keepme also-keep")]
    #[case::no_verbose("simpletaskmgr --version", "simpletaskmgr --version")]
    fn test_gtk_args(#[case] input: &str, #[case] expected: &str) {
        let args: Vec<String> = input.split_whitespace().map(String::from).collect();
        let out = gtk_args(&args);
        let expected_vec: Vec<String> = expected.split_whitespace().map(String::from).collect();
        assert_eq!(out, expected_vec);
    }

    /// A `GApplication` id needs two or more dot-separated non-empty components;
    /// GLib rejects a malformed one at runtime, so a test pins this constant.
    #[test]
    fn test_app_id_is_well_formed() {
        let components: Vec<&str> = APP_ID.split('.').collect();
        assert!(
            components.len() >= 2 && components.iter().all(|c| !c.is_empty()),
            "GApplication ids need two or more non-empty components; the id is '{}'",
            APP_ID
        );
    }

    /// The entry file is named after the application id; renaming the id means
    /// renaming the file.
    #[test]
    fn test_desktop_entry_named_after_app_id() {
        let entry = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/share/"))
            .join(format!("{}.desktop", APP_ID));
        assert!(
            entry.exists(),
            "share/{}.desktop must exist for dock attribution; if the app id was renamed, the entry file must move too",
            APP_ID
        );
    }
}
