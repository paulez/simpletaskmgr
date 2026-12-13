//! GPU status readouts: utilization, VRAM, and temperature.
//!
//! The metrics for the representative (lowest-numbered AMD) card come from
//! the `amdgpu` sysfs interface (`/sys/class/drm/cardN/device`) — plain
//! stat files and a hwmon temperature probe, no subprocess at all.
//! Consistent with core 0 being the representative CPU.
//!
//! Every read degrades gracefully to `None` on a host without a readable
//! AMD GPU, so the UI can hide its tab and the sampler can carry the
//! previous reading forward.

use std::path::{Path, PathBuf};

/// A single GPU card's status reading. `use_pct` and `vram_pct` are 0–100
/// percentages; `temp_c` is the edge-sensor temperature in °C.
///
/// Fields map to sysfs sources: `use_pct` ↔ `gpu_busy_percent`; `vram_pct`
/// ↔ `mem_info_vram_used` ÷ `mem_info_vram_total`; `temp_c` ↔ hwmon
/// `temp1_input`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuSample {
    /// GPU utilization percent (0–100).
    pub use_pct: f64,
    /// VRAM allocation percent (0–100).
    pub vram_pct: f64,
    /// GPU edge temperature in °C.
    pub temp_c: f64,
}

/// Reads GPU status from the `amdgpu` `sysfs` interface (no subprocess):
/// `gpu_busy_percent` for utilization, the `mem_info_vram_used/total` pair
/// for VRAM, and a hwmon `temp*_input` probe for the edge temperature.
///
/// Unlike a single-card probe, this walks `/sys/class/drm` in card-number
/// order and reports the *first* card with a complete `amdgpu` reading — so
/// on a hybrid system where the iGPU is `card0`, the discrete AMD card
/// (`card1`/`card2`/…) is found and reported. Returns `None` when the `drm`
/// class is unavailable or no card reads completely (see `read_sysfs_card`
/// for the all-or-nothing policy).
pub fn read_gpu_card() -> Option<GpuSample> {
    read_sysfs_drm(Path::new("/sys/class/drm"))
}

/// Scans a `drm` class directory (normally `/sys/class/drm`) in card-number
/// order for the first `cardN` with a complete reading. Non-card entries
/// (`card0-DP-1`, `renderD128`, …) and cards that do not expose the `amdgpu`
/// reading files (e.g. an Intel iGPU without `gpu_busy_percent`) are skipped.
fn read_sysfs_drm(drm_root: &Path) -> Option<GpuSample> {
    let mut cards: Vec<(u32, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(drm_root).ok()?.filter_map(Result::ok) {
        let file_name = entry.file_name();
        let name = match file_name.to_str() {
            Some(n) => n,
            None => continue,
        };
        let num = match name
            .strip_prefix("card")
            .and_then(|s| s.parse::<u32>().ok())
        {
            Some(n) => n,
            None => continue,
        };
        cards.push((num, entry.path().join("device")));
    }
    cards.sort_by_key(|(n, _)| *n);
    for (_, device) in cards {
        if let Some(sample) = read_sysfs_card(&device) {
            return Some(sample);
        }
    }
    None
}

/// Reads one complete sample from a single `cardN/device` directory.
///
/// All three metrics are required: a failed read must not be confused with
/// a real `0%` reading, so a card missing any one of the values yields
/// `None` rather than a partial sample.
fn read_sysfs_card(device: &Path) -> Option<GpuSample> {
    let use_pct = read_sysfs_value(device, "gpu_busy_percent")?;
    let vram_used = read_sysfs_value(device, "mem_info_vram_used")?;
    let vram_total = read_sysfs_value(device, "mem_info_vram_total")?;
    if vram_total <= 0.0 {
        // A zero/absent total would make the ratio meaningless (or a div-by-0).
        return None;
    }
    let temp_c = read_card_temp(device)?;
    Some(GpuSample {
        use_pct,
        vram_pct: (vram_used / vram_total) * 100.0,
        temp_c,
    })
}

/// Reads one decimal value file from a directory (a typical sysfs attribute).
fn read_sysfs_value(dir: &Path, file: &str) -> Option<f64> {
    std::fs::read_to_string(dir.join(file))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The `amdgpu` edge sensor is exposed via a hwmon attribute under the
/// device directory: `device/hwmon/hwmonN/` on recent kernels and
/// `device/hwmonN/` on older ones. Tries each hwmon directory in order and
/// returns the first one with a usable temperature.
fn read_card_temp(device: &Path) -> Option<f64> {
    let nested = device.join("hwmon");
    let roots = if nested.is_dir() {
        hwmon_subdirs(&nested)
    } else {
        hwmon_subdirs(device)
    };
    roots.into_iter().find_map(|dir| read_temp_input(&dir))
}

/// The direct subdirectories of `dir` whose names start with `hwmon`.
fn hwmon_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("hwmon"))
        })
        .map(|e| e.path())
        .collect()
}

/// Reads the first usable temperature from a hwmon directory: prefers
/// `temp1_input` (for `amdgpu`, sensor `temp1` is the GPU edge) and falls
/// back to the first `temp*_input` it finds. Values are millidegrees; the
/// result is degrees Celsius.
fn read_temp_input(hwmon: &Path) -> Option<f64> {
    let to_c = |milli: f64| milli / 1000.0;
    if let Some(milli) = read_sysfs_value(hwmon, "temp1_input") {
        return Some(to_c(milli));
    }
    let Ok(rd) = std::fs::read_dir(hwmon) else {
        return None;
    };
    rd.filter_map(Result::ok).find_map(|e| {
        // `to_string_lossy` keeps a non-UTF-8 directory entry from
        // panicking; a mangled name simply won't match the pattern.
        let file_name = e.file_name();
        let name = file_name.to_string_lossy();
        if !(name.starts_with("temp") && name.ends_with("_input")) {
            return None;
        }
        read_sysfs_value(hwmon, &name).map(to_c)
    })
}

/// Whether a GPU is available *for us to sample* — i.e. the `amdgpu` sysfs
/// interface reports a readable card. Called exactly once at startup by the
/// UI: when `false` the UI hides the GPU tab and the sampler skips the
/// per-tick reads entirely.
///
/// This is the same read path as [`read_gpu_card`]; the name is what the UI
/// reads, the helper is what the sampler reads — both mean "the read we need
/// will succeed at least sometimes."
pub fn gpu_available() -> bool {
    read_gpu_card().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- sysfs backend --------------------------------------------------

    /// Builds a `card<name>/device` directory inside a fake `drm` root,
    /// seeded with the given attribute files. Returns the device path.
    fn make_sysfs_card(drm_root: &Path, card: &str, attrs: &[(&str, &str)]) -> PathBuf {
        let device = drm_root.join(card).join("device");
        std::fs::create_dir_all(&device).unwrap();
        for (name, value) in attrs {
            std::fs::write(device.join(name), *value).unwrap();
        }
        device
    }

    /// Seeds a hwmon directory under a device path: either the recent nested
    /// form (`device/hwmon/hwmonN/`) or the older flat form
    /// (`device/hwmonN/`), with an `amdgpu`-style `temp1_input`.
    fn make_hwmon(device: &Path, layout: &str, temp1_mili: &str) {
        let dir = match layout {
            "nested" => device.join("hwmon").join("hwmon2"),
            _ => device.join("hwmon0"),
        };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("name"), "amdgpu").unwrap();
        std::fs::write(dir.join("temp1_input"), temp1_mili).unwrap();
    }

    fn full_amdgpu_attrs() -> [(&'static str, &'static str); 3] {
        [
            ("gpu_busy_percent", "60\n"),
            ("mem_info_vram_used", "50000000\n"),
            ("mem_info_vram_total", "250000000\n"),
        ]
    }

    /// A complete card (nested hwmon layout) parses to the expected triple;
    /// the temperature comes back in degrees (millidegrees ÷ 1000).
    #[test]
    fn test_sysfs_full_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let device = make_sysfs_card(tmp.path(), "card0", &full_amdgpu_attrs());
        make_hwmon(&device, "nested", "61000\n");
        let s = read_sysfs_drm(tmp.path()).expect("a complete card must read");
        assert_eq!(
            s,
            GpuSample {
                use_pct: 60.0,
                vram_pct: 20.0,
                temp_c: 61.0,
            }
        );
    }

    /// The older flat hwmon layout (`device/hwmonN/`) is read the same way.
    #[test]
    fn test_sysfs_flat_hwmon_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let device = make_sysfs_card(tmp.path(), "card0", &full_amdgpu_attrs());
        make_hwmon(&device, "flat", "55500\n");
        let s = read_sysfs_drm(tmp.path()).expect("a complete card must read");
        assert_eq!(s.temp_c, 55.5);
    }

    /// A card without the `amdgpu` reading files (e.g. an Intel iGPU at
    /// `card0`) is skipped in favour of the discrete AMD card — the whole
    /// reason for scanning `cardN` instead of hardcoding `card0`.
    #[test]
    fn test_sysfs_skips_non_amd_cards() {
        let tmp = tempfile::tempdir().unwrap();
        make_sysfs_card(
            tmp.path(),
            "card0",
            &[("vendor", "0x8086\n"), ("subsystem", "0x0\n")],
        );
        let device = make_sysfs_card(tmp.path(), "card1", &full_amdgpu_attrs());
        make_hwmon(&device, "nested", "61000\n");
        let s = read_sysfs_drm(tmp.path()).expect("the amdgpu card must be found");
        assert_eq!(s.use_pct, 60.0);
    }

    /// Non-card `drm` entries (`card0-DP-1`, `renderD128`, …) must be
    /// ignored even when sitting among valid cards.
    #[test]
    fn test_sysfs_ignores_non_card_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = tmp.path().join("card0-DP-1");
        std::fs::create_dir_all(&conn).unwrap();
        std::fs::write(conn.join("device"), "junk").unwrap();
        let device = make_sysfs_card(tmp.path(), "card0", &full_amdgpu_attrs());
        make_hwmon(&device, "nested", "61000\n");
        assert!(read_sysfs_drm(tmp.path()).is_some());
    }

    /// A card missing the hwmon temperature is a partial card → `None`, not a
    /// sample with a faked temperature (all-or-nothing policy).
    #[test]
    fn test_sysfs_missing_temp_rejects_sample() {
        let tmp = tempfile::tempdir().unwrap();
        make_sysfs_card(tmp.path(), "card0", &full_amdgpu_attrs());
        assert_eq!(read_sysfs_drm(tmp.path()), None);
    }

    /// A card missing the VRAM files → `None` (a real reading must never be
    /// assembled partly; `use` alone is not a sample).
    #[test]
    fn test_sysfs_missing_vram_rejects_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let device = make_sysfs_card(tmp.path(), "card0", &[("gpu_busy_percent", "60\n")]);
        make_hwmon(&device, "nested", "61000\n");
        assert_eq!(read_sysfs_drm(tmp.path()), None);
    }

    /// A zero VRAM total is meaningless → `None`, no division by zero.
    #[test]
    fn test_sysfs_zero_vram_total_rejects_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let device = make_sysfs_card(
            tmp.path(),
            "card0",
            &[
                ("gpu_busy_percent", "60\n"),
                ("mem_info_vram_used", "50000000\n"),
                ("mem_info_vram_total", "0\n"),
            ],
        );
        make_hwmon(&device, "nested", "61000\n");
        assert_eq!(read_sysfs_drm(tmp.path()), None);
    }

    /// An empty `drm` class (or no `drm` class at all) → `None`.
    #[test]
    fn test_sysfs_empty_or_missing_drm() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_sysfs_drm(tmp.path()), None);
        let missing = tmp.path().join("does-not-exist");
        assert_eq!(read_sysfs_drm(&missing), None);
    }
}
