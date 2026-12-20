//! Library warnings that say nothing is wrong, kept out of every log sink
//! (ADR-109; talker ADR-094 is the same decision for Talker).
//!
//! eframe first asks for a desktop OpenGL context, which glutin makes an
//! OpenGL 3.3 core request. Graphics that offer less, such as a Raspberry
//! Pi's, refuse it; eframe warns, then asks for OpenGL ES, which works. If
//! that also fails, eframe returns an error and the GUI says it cannot start,
//! so dropping the warning loses nothing.

use std::fmt;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// Each harmless warning: the target that writes it and how its text begins.
const HARMLESS: &[(&str, &str)] = &[(
    "eframe::native::glow_integration",
    "Failed to create context using default context attributes",
)];

/// A layer that turns off every event in [`HARMLESS`] for the whole
/// subscriber, so no sink sees it.
pub struct DropHarmless;

impl<S: Subscriber> Layer<S> for DropHarmless {
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        !is_harmless(event)
    }
}

fn is_harmless(event: &Event<'_>) -> bool {
    // Only warnings are listed, so other events cost one comparison.
    if *event.metadata().level() != Level::WARN {
        return false;
    }
    let mut seen = Seen::default();
    event.record(&mut seen);
    // An event from the `log` crate carries its real target in a field.
    let target = seen
        .log_target
        .as_deref()
        .unwrap_or_else(|| event.metadata().target());
    HARMLESS
        .iter()
        .any(|(from, text)| target == *from && seen.message.starts_with(text))
}

#[derive(Default)]
struct Seen {
    message: String,
    log_target: Option<String>,
}

impl Visit for Seen {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_owned(),
            "log.target" => self.log_target = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_opengl_fallback_warning_is_dropped_and_other_warnings_are_kept() {
        let lines = Lines::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || writer.clone()),
            )
            .with(DropHarmless);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                target: "eframe::native::glow_integration",
                "Failed to create context using default context attributes {{ .. }} \
                 due to error: [3009] arguments are inconsistent"
            );
            tracing::warn!(
                target: "eframe::native::glow_integration",
                "Failed to set swap interval due to error: none"
            );
            tracing::warn!(
                target: "elsewhere",
                "Failed to create context using default context attributes"
            );
            tracing::info!(target: "eframe::native::glow_integration", "kept too");
        });
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("[3009]"), "{text}");
        assert!(text.contains("swap interval"), "{text}");
        assert!(text.contains("elsewhere"), "{text}");
        assert!(text.contains("kept too"), "{text}");
    }
}
