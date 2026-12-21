//! One async stream of every stop request, for an application on Tokio
//! (listener).

use tokio::sync::mpsc;

use super::{on_session_end, StopHold, StopRequest};

/// The stream of stop requests. Dropping it, or calling
/// [`finish`](Self::finish), tells a held Windows stop that the graceful stop
/// is done.
pub struct StopRequests {
    requests: mpsc::UnboundedReceiver<StopRequest>,
    problems: Vec<String>,
    hold: Option<StopHold>,
}

impl StopRequests {
    /// The next request; `None` only if every listener has ended.
    pub async fn recv(&mut self) -> Option<StopRequest> {
        self.requests.recv().await
    }

    /// The requests that could not be listened for, in words. The others
    /// still work; the application decides how to say so.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Say the graceful stop has finished, so a Windows logoff or shutdown
    /// waiting on it can go ahead. Call it as late as possible — after the
    /// last file is flushed — since Windows may end the process straight away.
    pub fn finish(&self) {
        if let Some(hold) = &self.hold {
            hold.finish();
        }
    }
}

/// Start listening for every stop request: Ctrl-C everywhere, SIGHUP on terminal disconnect and SIGTERM on Unix
/// — what `systemctl stop` sends — and Ctrl-Break, console close, logoff and
/// shutdown on Windows. Each listener is registered before this returns, so a
/// request that arrives straight afterwards is not missed. Call it inside a
/// Tokio runtime.
///
/// Tokio's console-close handler does not return, so Windows waits on a
/// console close until the process exits or its own time limit passes.
pub fn listen() -> StopRequests {
    let (tx, requests) = mpsc::unbounded_channel();
    let mut problems = Vec::new();

    // Each listener is made here, before `listen` returns, and its failure
    // goes to `problems`. Each forwards every request it gets for as long as
    // the stream lives (SH-1): Ctrl-C was registered only when its task first
    // ran, after `listen` had returned, and its failure was dropped; and each
    // forwarder ended after one request, which on Windows left a second
    // Ctrl-C to the default handler, ending the process mid-stop.
    macro_rules! forward {
        ($request:expr, $listener:expr) => {
            match $listener {
                Ok(mut listener) => {
                    let tx = tx.clone();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "the stream owns it: it ends when the stream is dropped, and only forwards"
                    )]
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = tx.closed() => break,
                                signal = listener.recv() => {
                                    if signal.is_none() || tx.send($request).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
                Err(error) => problems.push(format!("cannot listen for {} ({error})", $request)),
            }
        };
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        forward!(StopRequest::Interrupt, signal(SignalKind::interrupt()));
        forward!(StopRequest::Hangup, signal(SignalKind::hangup()));
        forward!(StopRequest::Terminate, signal(SignalKind::terminate()));
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        forward!(StopRequest::Interrupt, windows::ctrl_c());
        forward!(StopRequest::Break, windows::ctrl_break());
        forward!(StopRequest::ConsoleClose, windows::ctrl_close());
    }

    let session_tx = tx.clone();
    let hold = match on_session_end(move |request| {
        let _ = session_tx.send(request);
    }) {
        Ok(hold) => Some(hold),
        Err(error) => {
            problems.push(format!("cannot listen for logoff and shutdown ({error})"));
            None
        }
    };

    StopRequests {
        requests,
        problems,
        hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A signal goes to the whole test process, so every stream listening
    /// in a test running at the same time receives it too. The tests that
    /// send one take turns.
    #[cfg(unix)]
    static SIGNALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `test` on a runtime of its own while no other signal test runs.
    /// The lock is held around the runtime, never across an await.
    #[cfg(unix)]
    fn in_turn(test: impl std::future::Future<Output = ()>) {
        let _turn = SIGNALS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(test);
    }

    /// Send `signal` to this process, and return the request it became.
    #[cfg(unix)]
    async fn request_for(requests: &mut StopRequests, signal: &str) -> Option<StopRequest> {
        let status = std::process::Command::new("kill")
            .args([signal, &std::process::id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success());
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await
            .expect("the request arrives")
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_is_a_stop_request() {
        in_turn(async {
            // `systemctl stop` sends SIGTERM, which must reach the application
            // as a request, not end the process where it stands.
            let mut requests = listen();
            assert!(requests.problems().is_empty(), "{:?}", requests.problems());
            assert_eq!(
                request_for(&mut requests, "-TERM").await,
                Some(StopRequest::Terminate)
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn terminal_hangups_are_repeatable_stop_requests() {
        in_turn(async {
            let mut requests = listen();
            assert!(requests.problems().is_empty());
            for signal in ["-HUP", "-HUP", "-TERM"] {
                let expected = if signal == "-TERM" {
                    StopRequest::Terminate
                } else {
                    StopRequest::Hangup
                };
                assert_eq!(request_for(&mut requests, signal).await, Some(expected));
            }
        });
    }

    /// SH-1: every request reaches the stream, not only the first of its
    /// kind, so a second Ctrl-C during a slow stop is a request and not the
    /// end of the process.
    #[cfg(unix)]
    #[test]
    fn every_interrupt_is_a_stop_request() {
        in_turn(async {
            let mut requests = listen();
            assert!(requests.problems().is_empty(), "{:?}", requests.problems());
            for _ in 0..2 {
                assert_eq!(
                    request_for(&mut requests, "-INT").await,
                    Some(StopRequest::Interrupt)
                );
            }
        });
    }

    #[tokio::test]
    async fn the_stream_registers_without_problems() {
        let requests = listen();
        assert!(requests.problems().is_empty(), "{:?}", requests.problems());
    }
}
