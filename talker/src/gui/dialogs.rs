//! The native dialogs the window opens: the profile pickers, the question
//! about unsaved changes, and the profile error messages.
//!
//! A dialog is asked for with [`Dialogs::ask`] and its [`Answer`] arrives on a
//! later frame, so the window keeps running while one is open (ADR-101). It
//! belongs to the main window, which takes no input until it is answered.

use std::collections::VecDeque;
use std::path::PathBuf;

use wiredata_ui::native_dialog::PendingDialog;

/// A dialog to open.
#[derive(Debug, PartialEq)]
pub(super) enum Ask {
    /// "Discard unsaved changes?", and what to do if so.
    Discard(AfterDiscard),
    /// Choose a profile to load, starting in the folder.
    Load(Option<PathBuf>),
    /// Choose where to save, starting in the folder with the name filled in.
    Save {
        folder: Option<PathBuf>,
        name: String,
    },
    /// Say that something failed.
    Failed { title: String, text: String },
}

/// What the unsaved changes would be discarded for.
#[derive(Debug, PartialEq)]
pub(super) enum AfterDiscard {
    New,
    ChooseProfile,
    Load(PathBuf),
}

/// What the user chose. A dialog that was cancelled, or a message that was
/// closed, gives none.
#[derive(Debug, PartialEq)]
pub(super) enum Answer {
    Discard(AfterDiscard),
    Load(PathBuf),
    Save(PathBuf),
}

/// The open dialog, and those waiting for it.
#[derive(Default)]
pub(super) struct Dialogs {
    open: Option<PendingDialog<Option<Answer>>>,
    waiting: VecDeque<Ask>,
}

impl Dialogs {
    /// Ask for a dialog; it opens at the end of this frame. A question is
    /// dropped while another dialog is open or another question waits, since
    /// its answer could be about a workspace that no longer exists. A failure
    /// is always shown, after the others.
    pub(super) fn ask(&mut self, ask: Ask) {
        let failure = |ask: &Ask| matches!(ask, Ask::Failed { .. });
        if failure(&ask) || (self.open.is_none() && self.waiting.iter().all(failure)) {
            self.waiting.push_back(ask);
        }
    }

    /// Whether a dialog is open or about to be.
    pub(super) fn busy(&self) -> bool {
        self.open.is_some() || !self.waiting.is_empty()
    }

    /// Open the next dialog if none is, and take the open one's answer.
    pub(super) fn tend(&mut self, ctx: &egui::Context, window: &eframe::Frame) -> Option<Answer> {
        if self.open.is_none() {
            self.open = self.waiting.pop_front().map(|ask| open(ask, window));
        }
        let answer = self.open.as_mut()?.poll(ctx)?;
        self.open = None;
        if self.busy() {
            ctx.request_repaint();
        }
        answer
    }
}

fn open(ask: Ask, window: &eframe::Frame) -> PendingDialog<Option<Answer>> {
    match ask {
        Ask::Discard(then) => {
            let answer = rfd::AsyncMessageDialog::new()
                .set_parent(window)
                .set_title("Unsaved Changes")
                .set_description("Discard unsaved changes?")
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();
            PendingDialog::new(async move {
                (answer.await == rfd::MessageDialogResult::Ok).then_some(Answer::Discard(then))
            })
        }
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
        Ask::Failed { title, text } => {
            let closed = rfd::AsyncMessageDialog::new()
                .set_parent(window)
                .set_level(rfd::MessageLevel::Error)
                .set_title(title)
                .set_description(text)
                .show();
            PendingDialog::new(async move {
                closed.await;
                None
            })
        }
    }
}

fn profile_picker(folder: Option<PathBuf>, window: &eframe::Frame) -> rfd::AsyncFileDialog {
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(window)
        .add_filter("TOML Profile", &["toml"]);
    match folder {
        Some(folder) => dialog.set_directory(folder),
        None => dialog,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(title: &str) -> Ask {
        Ask::Failed {
            title: title.into(),
            text: String::new(),
        }
    }

    /// One question at a time; a failure is never lost to an open dialog.
    #[test]
    fn a_question_waits_for_nothing_and_a_failure_is_kept() {
        let mut dialogs = Dialogs::default();
        assert!(!dialogs.busy());
        dialogs.ask(Ask::Load(None));
        assert!(dialogs.busy());
        dialogs.ask(Ask::Discard(AfterDiscard::New));
        dialogs.ask(failed("a"));
        dialogs.ask(failed("b"));
        assert_eq!(
            dialogs.waiting,
            [Ask::Load(None), failed("a"), failed("b")],
            "the second question is dropped"
        );
    }

    /// A failure waiting to be shown does not cost the user a question.
    #[test]
    fn a_question_follows_a_waiting_failure() {
        let mut dialogs = Dialogs::default();
        dialogs.ask(failed("a"));
        dialogs.ask(Ask::Load(None));
        assert_eq!(dialogs.waiting, [failed("a"), Ask::Load(None)]);
    }

    /// The same while a dialog is open rather than waiting.
    #[test]
    fn an_open_dialog_drops_a_question_and_keeps_a_failure() {
        let mut dialogs = Dialogs {
            open: Some(PendingDialog::new(std::future::pending())),
            ..Dialogs::default()
        };
        assert!(dialogs.busy());
        dialogs.ask(Ask::Load(None));
        dialogs.ask(failed("a"));
        assert_eq!(dialogs.waiting, [failed("a")]);
    }
}
