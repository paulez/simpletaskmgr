//! Shared `sysfs` read primitives for the status collectors (`cpu_status`,
//! `gpu_status`): reading a decimal attribute file and listing the
//! `hwmonN`-style sensor directories. Both degrade to `None`/empty on hosts
//! without the driver — a normal, expected condition.

use std::path::{Path, PathBuf};

/// Reads a single decimal value file (e.g. a `sysfs` attribute such as
/// `temp1_input`, in millidegrees) into an `f64`. Returns `None` when the
/// file is missing, unreadable, or malformed.
pub fn read_f64_file(path: &Path) -> Option<f64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
}

/// The subdirectories of `base` whose names start with `prefix` (e.g. the
/// `hwmonN` sensors under `/sys/class/hwmon` or a device directory), in
/// enumeration order.
///
/// Uses `is_dir()` — which follows the link — rather than
/// `symlink_metadata().is_dir()`. Real `hwmon` entries are symlinks to the
/// device, and `symlink_metadata().is_dir()` is `false` for a symlink, so it
/// dropped every sensor and discovery always returned `None`.
pub fn list_subdirs(base: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(prefix))
        })
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}
