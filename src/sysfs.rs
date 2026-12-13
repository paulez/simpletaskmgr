//! Shared `sysfs` read primitives for the status collectors (`cpu_status`,
//! `gpu_status`): reading a decimal attribute file and listing the
//! `hwmonN`-style sensor directories. Both degrade to `None`/empty on hosts
//! without the driver — a normal, expected condition.

use std::path::{Path, PathBuf};

/// Read a single decimal value file into an `f64`; `None` when missing, unreadable
/// or malformed.
pub fn read_f64_file(path: &Path) -> Option<f64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
}

/// Subdirectories of `base` named `prefix*` (the `hwmonN` sensors), in
/// enumeration order. Uses `is_dir()` rather than `symlink_metadata().is_dir()`:
/// real `hwmon` entries are symlinks, which the latter reports as not-a-directory.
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
