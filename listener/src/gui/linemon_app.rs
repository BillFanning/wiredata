//! Linemon as a program of its own (listener ADR-070, spec §50.3).
//!
//! The program holds only Linemon's window. It starts the same runtime and
//! driver Listener does, with no Channels of its own, so Linemon's hidden
//! Channel works as it does anywhere. It keeps its settings in its own eframe
//! storage, apart from Listener's, and writes no event log.

use std::sync::Arc;

use anyhow::anyhow;
use wiredata_ui::repaint::RepaintCoalescer;

use super::bind_scope::LocalAddresses;
use super::bridge::{self, BridgeHandle, UiCommand, UiUpdate};
use super::linemon_window::{Linemon, DEFAULT_SIZE, LINEMON_KEY, MIN_SIZE};

/// Launch Linemon. Owns the eframe event loop on the calling (main) thread;
/// the runtime runs on its own thread, as Listener's does.
pub fn run() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        // Opens where it was when it closed, as Listener does (ADR-091).
        viewport: super::placement::restore(
            APP_ID,
            egui::ViewportBuilder::default()
                .with_title(format!("Linemon v{}", env!("CARGO_PKG_VERSION")))
                .with_icon(super::icon::linemon())
                .with_inner_size(DEFAULT_SIZE)
                .with_min_inner_size(MIN_SIZE),
        ),
        // As Listener: eframe's own restore comes after the window shows,
        // which makes it jump; `placement` restores it before.
        persist_window: false,
        ..Default::default()
    };
    let result = eframe::run_native(
        // eframe keys the storage location on this name, so Linemon's settings
        // are kept apart from Listener's.
        APP_ID,
        options,
        Box::new(|cc| {
            super::apply_style(&cc.egui_ctx);
            let repaint = RepaintCoalescer::for_ctx(cc.egui_ctx.clone());
            let notify = Arc::clone(&repaint);
            let bridge = bridge::spawn(move || notify.notify()).map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> {
                    format!("failed to start the runtime: {e}").into()
                },
            )?;
            Ok(Box::new(LinemonApp::new(bridge, repaint, cc.storage)))
        }),
    )
    .map_err(|e| anyhow!("{e}"));
    if let Err(error) = &result {
        super::report_startup_failure("Linemon", error, None);
    }
    result
}

/// The program's state: the runtime handle and the window.
/// The name eframe keys Linemon's storage on.
const APP_ID: &str = "Linemon";

struct LinemonApp {
    bridge: BridgeHandle,
    /// Where the window is, saved with Linemon's settings (ADR-091).
    placement: wiredata_ui::placement::PlacementWatch,
    repaint: Arc<RepaintCoalescer>,
    linemon: Linemon,
    /// This computer's addresses, for the UDP binding choice.
    local_addresses: LocalAddresses,
}

impl LinemonApp {
    fn new(
        bridge: BridgeHandle,
        repaint: Arc<RepaintCoalescer>,
        storage: Option<&dyn eframe::Storage>,
    ) -> Self {
        let mut linemon = Linemon::new(storage.and_then(|s| s.get_string(LINEMON_KEY)).as_deref());
        {
            let repaint = Arc::clone(&repaint);
            linemon.set_port_list_notify(Arc::new(move || repaint.notify()));
        }
        linemon.start_up();
        let mut app = Self {
            bridge,
            repaint,
            linemon,
            local_addresses: LocalAddresses::default(),
            placement: wiredata_ui::placement::PlacementWatch::default(),
        };
        app.send(UiCommand::ListLocalAddresses);
        app
    }

    /// Send a command to the driver. Non-blocking: a full command channel drops
    /// it rather than stalling the window. Linemon answers a dropped one as
    /// what it was: an open is said on the status line and Start sends it
    /// again, a close is sent again, and a line click is said as such.
    fn send(&mut self, command: UiCommand) {
        if let Err(refused) = self.bridge.commands.try_send(command) {
            self.linemon.request_not_delivered(&refused.into_inner());
        }
    }

    /// Fold what the runtime has sent. Only Linemon's updates and the address
    /// list concern this program.
    fn drain_updates(&mut self) {
        while let Ok(update) = self.bridge.updates.try_recv() {
            match update {
                UiUpdate::Linemon(request, update) => self.linemon.receive(request, update),
                UiUpdate::LocalAddresses(Ok(listed)) => {
                    self.local_addresses = LocalAddresses::Listed(listed);
                }
                UiUpdate::LocalAddresses(Err(why)) => {
                    self.local_addresses = LocalAddresses::Failed(why);
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for LinemonApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(LINEMON_KEY, self.linemon.to_stored());
        super::placement::save(APP_ID, &self.placement);
    }

    /// Closing Linemon closes its port: the driver stops its hidden Channel on
    /// the way out.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.bridge.shutdown_and_join();
    }

    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Re-arm the coalescer before draining, as Listener does.
        self.repaint.frame_started();
        self.drain_updates();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.placement.observe(ui.ctx());
        let mut commands = Vec::new();
        self.linemon.show(ui, &self.local_addresses, &mut commands);
        for command in commands {
            self.send(command);
        }
    }
}
