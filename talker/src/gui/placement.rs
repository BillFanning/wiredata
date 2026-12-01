//! Where the window was when it closed, so the next launch opens it there
//! (talker ADR-084).
//!
//! eframe's own `persist_window` restores the geometry only after the window
//! is shown, which made it jump on every launch (ADR-016). Talker keeps the
//! placement in a small file of its own instead and passes it to the window
//! before it exists, so it opens where it was, once.

use std::path::PathBuf;

use egui::{Pos2, Vec2};

/// The file beside eframe's storage that holds the placement.
const FILE_NAME: &str = "window-placement.txt";

/// The window's normal placement in logical points, whether it was
/// maximized, and the scale it was measured at (to find it on a monitor).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Placement {
    pub position: Pos2,
    pub size: Vec2,
    pub maximized: bool,
    pub pixels_per_point: f32,
}

impl Placement {
    /// One line of text: `x y width height maximized pixels-per-point`.
    fn to_line(self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.position.x,
            self.position.y,
            self.size.x,
            self.size.y,
            self.maximized,
            self.pixels_per_point
        )
    }

    /// The placement in `line`, or `None` for anything else: a file from
    /// another version or a damaged one opens the window at its default.
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let mut number = || parts.next()?.parse::<f32>().ok().filter(|n| n.is_finite());
        let (x, y, width, height) = (number()?, number()?, number()?, number()?);
        let maximized = parts.next()?.parse::<bool>().ok()?;
        let pixels_per_point = parts.next()?.parse::<f32>().ok()?;
        (width > 0.0 && height > 0.0 && pixels_per_point > 0.0 && parts.next().is_none()).then(
            || Self {
                position: Pos2::new(x, y),
                size: Vec2::new(width, height),
                maximized,
                pixels_per_point,
            },
        )
    }
}

/// The placement as the window last showed it. The normal (not maximized,
/// not minimized) rectangle is kept while the window is maximized, so the
/// next launch can maximize it and still restore to where it was.
#[derive(Default)]
pub(super) struct PlacementWatch {
    seen: Option<Placement>,
}

impl PlacementWatch {
    /// Note where the window is this frame.
    pub fn observe(&mut self, ctx: &egui::Context) {
        let pixels_per_point = ctx.pixels_per_point();
        ctx.input(|input| {
            let viewport = input.viewport();
            if viewport.minimized == Some(true) {
                return;
            }
            let maximized = viewport.maximized == Some(true);
            if maximized {
                if let Some(seen) = self.seen.as_mut() {
                    seen.maximized = true;
                }
                return;
            }
            if let (Some(outer), Some(inner)) = (viewport.outer_rect, viewport.inner_rect) {
                self.seen = Some(Placement {
                    position: outer.min,
                    size: inner.size(),
                    maximized: false,
                    pixels_per_point,
                });
            }
        });
    }

    /// Write the placement for the next launch. Best effort: a launch with no
    /// saved placement opens at the default.
    pub fn save(&self) {
        let (Some(placement), Some(path)) = (self.seen, file_path()) else {
            return;
        };
        if let Err(error) = std::fs::write(&path, placement.to_line()) {
            tracing::debug!("the window's placement was not saved to {path:?}: {error}");
        }
    }
}

fn file_path() -> Option<PathBuf> {
    eframe::storage_dir(super::APP_ID).map(|dir| dir.join(FILE_NAME))
}

/// The placement the window had when it last closed, if any.
pub(super) fn load() -> Option<Placement> {
    let text = std::fs::read_to_string(file_path()?).ok()?;
    Placement::parse(text.trim())
}

/// `builder` with `placement` applied: its size and maximized state always,
/// its position only when that is still on a monitor. A monitor unplugged
/// since would otherwise open the window where it cannot be seen.
pub(super) fn apply(
    builder: egui::ViewportBuilder,
    placement: Option<Placement>,
) -> egui::ViewportBuilder {
    let Some(placement) = placement else {
        return builder;
    };
    let builder = builder
        .with_inner_size(placement.size)
        .with_maximized(placement.maximized);
    if on_a_monitor(placement) {
        builder.with_position(placement.position)
    } else {
        builder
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placement_reads_back_as_it_was_written() {
        let placement = Placement {
            position: Pos2::new(-1280.0, 37.5),
            size: Vec2::new(1100.0, 740.0),
            maximized: true,
            pixels_per_point: 1.5,
        };
        assert_eq!(Placement::parse(&placement.to_line()), Some(placement));
    }

    #[test]
    fn a_damaged_placement_is_ignored() {
        for line in [
            "",
            "10 20 300",
            "10 20 300 200 maybe 1",
            "10 20 0 200 false 1",
            "10 20 300 200 false 0",
            "10 20 NaN 200 false 1",
            "10 20 300 200 false 1 extra",
        ] {
            assert_eq!(Placement::parse(line), None, "{line:?}");
        }
    }
}
