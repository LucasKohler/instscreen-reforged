//! Portable capture types and pure helpers (frame limiter, monitor selection...).

#[cfg(any(windows, target_os = "linux", test))]
use std::sync::atomic::{AtomicI64, Ordering};

/// Platform window identifier: the `HWND` value on Windows (JSON: a number, unchanged).
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct WindowId(pub isize);

/// Platform window identifier: the Hyprland window address (e.g. "0x5612abcd") on Linux.
/// JSON: a string; a plain number (as sent by the web UI's `Number(...)`) is read as an address.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WindowId(pub String);

#[cfg(target_os = "linux")]
impl serde::Serialize for WindowId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

#[cfg(target_os = "linux")]
impl<'de> serde::Deserialize<'de> for WindowId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Text(String),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Num(n) => WindowId(format!("0x{n:x}")),
            Raw::Text(s) => WindowId(s),
        })
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Monitor {
        index: usize,
        name: String,
        w: u32,
        h: u32,
    },
    Window {
        id: WindowId,
        title: String,
    },
    /// `link` = Media Foundation symbolic link (stable id of the device).
    Webcam {
        name: String,
        link: String,
    },
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Monitor { index, name, w, h } => monitor_label(*index, name, *w, *h),
            Source::Window { title, .. } => title.clone(),
            Source::Webcam { name, .. } => name.clone(),
        }
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Computes thumbnail height from `(w, h, tw)` using 64-bit arithmetic (never overflows `u32` or divides by 0).
pub(crate) fn thumb_height(w: u32, h: u32, tw: u32) -> Option<u32> {
    if w == 0 || h == 0 || tw == 0 {
        return None;
    }
    Some(((tw as u64 * h as u64) / w as u64).max(1) as u32)
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Selects a monitor index from a list of device names, matching by non-empty name first
/// (survives display hot-plug reordering) and falling back to `fallback_index`.
pub(crate) fn select_monitor_index(
    names: &[&str],
    wanted_name: &str,
    fallback_index: usize,
) -> Option<usize> {
    if !wanted_name.is_empty()
        && let Some(idx) = names.iter().position(|&n| n == wanted_name)
    {
        return Some(idx);
    }
    (fallback_index < names.len()).then_some(fallback_index)
}

/// Windows: "Monitor 2 · 1920×1080". Linux: the connector ("DP-3 · 1920×1080"), or the portal
/// placeholder whose screen is chosen in the system picker.
fn monitor_label(index: usize, name: &str, w: u32, h: u32) -> String {
    #[cfg(target_os = "linux")]
    {
        if w == 0 || h == 0 {
            return "Monitor (escolher no portal)".into();
        }
        if !name.is_empty() {
            return format!("{name} · {w}×{h}");
        }
    }
    let _ = name;
    format!("Monitor {} · {w}×{h}", index + 1)
}

#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux capture backends (and tests)
/// Frame limiter with an accumulator: `due` advances by exactly one interval per accepted frame,
/// so jittery sources average the target rate instead of snapping to coarser multiples.
pub(crate) fn limiter_accept(due: &AtomicI64, t: i64, interval: i64) -> bool {
    let tolerance = interval / 8;
    let d = due.load(Ordering::Relaxed);
    if t + tolerance < d {
        return false;
    }
    // Fell far behind (static screen, pause): restart the schedule from now.
    let next = if t - d > interval {
        t + interval
    } else {
        d + interval
    };
    due.store(next, Ordering::Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limiter_60_from_200hz() {
        let due = AtomicI64::new(0);
        let interval = 10_000_000 / 60;
        let accepted = (0..2000)
            .filter(|i| limiter_accept(&due, i * 50_000, interval))
            .count(); // 10 s at 200 Hz
        assert!((595..=605).contains(&accepted), "{accepted}");
    }
    #[test]
    fn limiter_passes_60hz() {
        let due = AtomicI64::new(0);
        let interval = 10_000_000 / 60;
        let accepted = (0..600)
            .filter(|i| limiter_accept(&due, i * interval + (i % 3) * 5_000, interval))
            .count();
        assert!(accepted >= 598, "{accepted}");
    }
}
