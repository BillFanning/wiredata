//! Where a window was when it closed, so the next launch opens it there
//! (talker ADR-084, listener ADR-091).
//!
//! eframe's own `persist_window` restores the geometry only after the window
//! is shown, which made it jump on every launch (talker ADR-016). Each app
//! keeps the placement in a small file of its own instead and passes it to the
//! window before it exists. This module is the part both apps share: the
//! record, its one-line form, and watching the window. Where the file lives,
//! and whether a place is still on a monitor, stay in the apps, which own
//! their storage and platform calls.

use egui::{Pos2, Vec2};

/// The window's normal placement in logical points, whether it was
/// maximized, and the scale it was measured at (to find it on a monitor).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub position: Pos2,
    pub size: Vec2,
    pub maximized: bool,
    pub pixels_per_point: f32,
}

impl Placement {
    /// One line of text: `x y width height maximized pixels-per-point`.
    pub fn to_line(self) -> String {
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
    pub fn parse(line: &str) -> Option<Self> {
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

    /// `builder` with this placement applied: its size and maximized state
    /// always, its position only when `on_screen`. A monitor unplugged since
    /// would otherwise open the window where it cannot be seen.
    pub fn apply(self, builder: egui::ViewportBuilder, on_screen: bool) -> egui::ViewportBuilder {
        let builder = builder
            .with_inner_size(self.size)
            .with_maximized(self.maximized);
        if on_screen {
            builder.with_position(self.position)
        } else {
            builder
        }
    }
}

/// The placement as the window last showed it. The normal (not maximized,
/// not minimized) rectangle is kept while the window is maximized, so the
/// next launch can maximize it and still restore to where it was.
#[derive(Default)]
pub struct PlacementWatch {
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
            if viewport.maximized == Some(true) {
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

    /// The placement to save, once the window has been seen.
    pub fn placement(&self) -> Option<Placement> {
        self.seen
    }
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
