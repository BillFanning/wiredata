//! Waiting for a native dialog's answer without holding up the window.
//!
//! A dialog opened and waited for inside a frame can lock the program up on
//! Windows: one repaint request that arrives while it is open keeps the
//! window's message queue busy, and Windows then never shows a box the dialog
//! opens in turn, such as "Replace this file?" (talker ADR-101 / listener
//! ADR-124). So each app starts the dialog, keeps drawing, and asks here each
//! frame whether it has been answered.
//!
//! The dialogs themselves come from the apps, so this crate needs no dialog
//! library.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

/// A native dialog that is open, and will give a `T` once the user answers.
pub struct PendingDialog<T>(Pin<Box<dyn Future<Output = T>>>);

impl<T> PendingDialog<T> {
    /// Wait for `answer`. Some platforms open the dialog only at the first
    /// [`poll`](Self::poll), so call that in the same frame.
    pub fn new(answer: impl Future<Output = T> + 'static) -> Self {
        Self(Box::pin(answer))
    }

    /// The answer, once there is one. Never waits: the window is repainted
    /// when the answer arrives. Do not call it again after an answer.
    pub fn poll(&mut self, ctx: &egui::Context) -> Option<T> {
        let waker = Waker::from(Arc::new(RepaintOnWake(ctx.clone())));
        match self.0.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(answer) => Some(answer),
            Poll::Pending => None,
        }
    }
}

struct RepaintOnWake(egui::Context);

impl Wake for RepaintOnWake {
    fn wake(self: Arc<Self>) {
        self.0.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Shared {
        answer: Option<u8>,
        waker: Option<Waker>,
    }

    struct Answer(Arc<Mutex<Shared>>);

    impl Future for Answer {
        type Output = u8;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u8> {
            let mut shared = self.0.lock().unwrap();
            shared.waker = Some(cx.waker().clone());
            shared.answer.take().map_or(Poll::Pending, Poll::Ready)
        }
    }

    /// An unanswered dialog gives nothing and does not wait; the answer
    /// repaints the window, whose next poll gets it.
    #[test]
    fn an_answer_repaints_the_window() {
        let ctx = egui::Context::default();
        let repaints = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_| *seen.lock().unwrap() += 1);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut dialog = PendingDialog::new(Answer(Arc::clone(&shared)));

        assert_eq!(dialog.poll(&ctx), None);
        assert_eq!(*repaints.lock().unwrap(), 0, "waiting asks for no repaint");

        let waker = {
            let mut shared = shared.lock().unwrap();
            shared.answer = Some(7);
            shared.waker.take().unwrap()
        };
        waker.wake();

        assert!(*repaints.lock().unwrap() > 0);
        assert_eq!(dialog.poll(&ctx), Some(7));
    }
}
