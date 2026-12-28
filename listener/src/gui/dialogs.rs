//! The native dialogs the window opens: the profile pickers, the question
//! before starting over, and the recording destination pickers.
//!
//! A dialog is asked for with [`Dialogs::ask`] and its [`Answer`] arrives on a
//! later frame, so the window keeps running while one is open (ADR-124). It
//! belongs to the main window, which takes no input until it is answered.

use std::path::PathBuf;

use wiredata_ui::native_dialog::PendingDialog;

use crate::core::ChannelId;

use super::detail::RecTap;

/// A dialog to open.
#[derive(Debug, PartialEq)]
pub(super) enum Ask {
    /// Choose a profile to load, starting in the folder.
    Load(Option<PathBuf>),
    /// Choose where to save, starting in the folder with the name filled in.
    Save {
        folder: Option<PathBuf>,
        name: String,
    },
    /// Whether to remove all channels, losing unsaved changes.
    New,
    /// Choose where a channel records: a folder when it rotates, else a file.
    Destination {
        channel: ChannelId,
        tap: RecTap,
        rotating: bool,
    },
}

/// What the user chose. A dialog that was cancelled gives none.
#[derive(Debug, PartialEq)]
pub(super) enum Answer {
    Load(PathBuf),
    Save(PathBuf),
    New,
    Destination {
        channel: ChannelId,
        tap: RecTap,
        path: PathBuf,
    },
}

/// The one dialog that may be open or about to open.
#[derive(Default)]
pub(super) struct Dialogs {
    open: Option<PendingDialog<Option<Answer>>>,
    waiting: Option<Ask>,
}

impl Dialogs {
    /// Ask for a dialog; it opens at the end of this frame. Dropped while
    /// another is open or waiting, since its answer could be about a
    /// workspace that no longer exists.
    pub(super) fn ask(&mut self, ask: Ask) {
        if !self.busy() {
            self.waiting = Some(ask);
        }
    }

    /// Whether a dialog is open or about to be.
    pub(super) fn busy(&self) -> bool {
        self.open.is_some() || self.waiting.is_some()
    }

    /// Open the dialog asked for, and take the open one's answer.
    pub(super) fn tend(&mut self, ctx: &egui::Context, window: &eframe::Frame) -> Option<Answer> {
        if let Some(ask) = self.waiting.take() {
            self.open = Some(open(ask, window));
        }
        let answer = self.open.as_mut()?.poll(ctx)?;
        self.open = None;
        answer
    }
}

fn open(ask: Ask, window: &eframe::Frame) -> PendingDialog<Option<Answer>> {
    match ask {
        Ask::Load(folder) => {
            let picked = profile_picker(folder, window).pick_file();
            PendingDialog::new(async move { Some(Answer::Load(picked.await?.path().to_owned())) })
        }
        Ask::Save { folder, name } => {
            let picked = profile_picker(folder, window)
                .set_file_name(name)
                .save_file();
            PendingDialog::new(async move { Some(Answer::Save(picked.await?.path().to_owned())) })
        }
        Ask::New => {
            let answer = rfd::AsyncMessageDialog::new()
                .set_parent(window)
                .set_title("New Profile")
                .set_description(
                    "Remove all channels and start a new profile? Unsaved changes will be lost.",
                )
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();
            PendingDialog::new(async move {
                (answer.await == rfd::MessageDialogResult::Ok).then_some(Answer::New)
            })
        }
        Ask::Destination {
            channel,
            tap,
            rotating,
        } => {
            let dialog = rfd::AsyncFileDialog::new().set_parent(window);
            let chosen = move |path: &std::path::Path| Answer::Destination {
                channel,
                tap,
                path: path.to_owned(),
            };
            if rotating {
                let picked = dialog.pick_folder();
                return PendingDialog::new(async move { Some(chosen(picked.await?.path())) });
            }
            let (label, extension) = match tap {
                RecTap::Raw => ("Raw recording", "raw"),
                RecTap::Display => ("Display recording", "disp"),
            };
            // The first type is the default: on Windows the dialog adds its
            // extension to a name typed without one. "All files" lets a name
            // be saved without an extension.
            let picked = dialog
                .add_filter(label, &[extension])
                .add_filter("All files", &["*"])
                .save_file();
            PendingDialog::new(async move { Some(chosen(picked.await?.path())) })
        }
    }
}

fn profile_picker(folder: Option<PathBuf>, window: &eframe::Frame) -> rfd::AsyncFileDialog {
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(window)
        .add_filter("TOML profile", &["toml"]);
    match folder {
        Some(folder) => dialog.set_directory(folder),
        None => dialog,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One dialog at a time, whether the first is waiting or open.
    #[test]
    fn a_second_dialog_is_not_asked_for() {
        let mut dialogs = Dialogs::default();
        assert!(!dialogs.busy());
        dialogs.ask(Ask::New);
        dialogs.ask(Ask::Load(None));
        assert_eq!(dialogs.waiting, Some(Ask::New));

        let mut dialogs = Dialogs {
            open: Some(PendingDialog::new(std::future::pending())),
            waiting: None,
        };
        dialogs.ask(Ask::New);
        assert!(dialogs.busy());
        assert_eq!(dialogs.waiting, None);
    }
}
