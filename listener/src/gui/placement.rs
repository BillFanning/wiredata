//! Listener's side of opening the window where it was (ADR-091): where the
//! placement file lives, and whether a saved place is still on a monitor.
//! The record and the watching are shared (`wiredata_ui::placement`).

use std::path::PathBuf;

use wiredata_ui::placement::{Placement, PlacementWatch};

/// The file beside eframe's storage that holds the placement.
const FILE_NAME: &str = "window-placement.txt";

fn file_path() -> Option<PathBuf> {
    eframe::storage_dir(super::APP_ID).map(|dir| dir.join(FILE_NAME))
}

/// Write the placement for the next launch. Best effort: a launch with no
/// saved placement opens at the default.
pub(super) fn save(watch: &PlacementWatch) {
    let (Some(placement), Some(path)) = (watch.placement(), file_path()) else {
        return;
    };
    if let Err(error) = std::fs::write(&path, placement.to_line()) {
        tracing::debug!("the window's placement was not saved to {path:?}: {error}");
    }
}

/// `builder` opened where the window last closed, if that was recorded.
pub(super) fn restore(builder: egui::ViewportBuilder) -> egui::ViewportBuilder {
    let saved = file_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| Placement::parse(text.trim()));
    match saved {
        Some(placement) => placement.apply(builder, on_a_monitor(placement)),
        None => builder,
    }
}

/// Whether the window's saved rectangle lies at least partly on a monitor
/// now attached.
#[cfg(windows)]
fn on_a_monitor(placement: Placement) -> bool {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONULL};
    let scale = placement.pixels_per_point;
    let pixels = |points: f32| (points * scale).round() as i32;
    let rect = RECT {
        left: pixels(placement.position.x),
        top: pixels(placement.position.y),
        right: pixels(placement.position.x + placement.size.x),
        bottom: pixels(placement.position.y + placement.size.y),
    };
    // SAFETY: `rect` is a valid RECT for the duration of the call, which
    // only reads it.
    !unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_null()
}

/// Off Windows the window manager keeps a window on screen.
#[cfg(not(windows))]
fn on_a_monitor(_placement: Placement) -> bool {
    true
}
