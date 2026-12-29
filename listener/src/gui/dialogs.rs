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
    /// An answer about a workspace that has been replaced since the dialog
    /// opened. It must not be acted on.
    Outdated,
}

/// The one dialog that may be open or about to open.
#[derive(Default)]
pub(super) struct Dialogs {
    open: Option<PendingDialog<Option<Answer>>>,
    waiting: Option<Ask>,
    /// The workspace was replaced after the open dialog was asked for.
    outdated: bool,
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

    /// Another profile, or an empty workspace, has taken the place of the one
    /// an open dialog asks about. A resume on launch can do this while a
    /// dialog is open. The dialog cannot be closed from here, so its answer
    /// comes back as [`Answer::Outdated`].
    pub(super) fn workspace_replaced(&mut self) {
        self.waiting = None;
        self.outdated = self.open.is_some();
    }

    /// Open the dialog asked for, and take the open one's answer.
    pub(super) fn tend(&mut self, ctx: &egui::Context, window: &eframe::Frame) -> Option<Answer> {
        if let Some(ask) = self.waiting.take() {
            self.open = Some(open(ask, window));
        }
        self.answer(ctx)
    }

    /// The open dialog's answer, once it has one.
    pub(super) fn answer(&mut self, ctx: &egui::Context) -> Option<Answer> {
        let answer = self.open.as_mut()?.poll(ctx)?;
        self.open = None;
        let outdated = std::mem::take(&mut self.outdated);
        // A cancelled dialog asks for nothing, so there is nothing to refuse.
        answer.map(|answer| if outdated { Answer::Outdated } else { answer })
    }

    /// Stand in for an open native dialog that the user will answer this way.
    #[cfg(test)]
    pub(super) fn open_with(&mut self, answer: Option<Answer>) {
        self.open = Some(PendingDialog::new(std::future::ready(answer)));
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
            ..Dialogs::default()
        };
        dialogs.ask(Ask::New);
        assert!(dialogs.busy());
        assert_eq!(dialogs.waiting, None);
    }

    /// Only the dialog that was open is outdated, not the next one, and a
    /// cancelled dialog says nothing.
    #[test]
    fn only_the_open_dialog_is_outdated() {
        let ctx = egui::Context::default();
        let mut dialogs = Dialogs::default();
        dialogs.workspace_replaced();
        dialogs.open_with(Some(Answer::New));
        assert_eq!(dialogs.answer(&ctx), Some(Answer::New));

        dialogs.open_with(Some(Answer::New));
        dialogs.workspace_replaced();
        assert_eq!(dialogs.answer(&ctx), Some(Answer::Outdated));

        dialogs.open_with(None);
        dialogs.workspace_replaced();
        assert_eq!(dialogs.answer(&ctx), None);
        dialogs.open_with(Some(Answer::New));
        assert_eq!(dialogs.answer(&ctx), Some(Answer::New));
    }
}
