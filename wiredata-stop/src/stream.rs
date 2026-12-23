//! One async stream of every stop request, for an application on Tokio
//! (listener).

use tokio::sync::mpsc;

use super::{on_session_end, StopHold, StopRequest};

/// The stream of stop requests. Dropping it, or calling
/// [`finish_until_exit`](Self::finish_until_exit), tells a held Windows stop
/// that the graceful stop is done.
pub struct StopRequests {
    requests: mpsc::UnboundedReceiver<StopRequest>,
    problems: Vec<String>,
    holds: Vec<StopHold>,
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

    /// Say the graceful stop has finished, so a Windows console close, logoff
    /// or shutdown waiting on it can go ahead, and ignore any request from now
    /// until the process ends (see [`StopHold::finish_until_exit`]). Call it
    /// last: Windows may end the process straight away.
    pub fn finish_until_exit(self) {
        for hold in self.holds {
            hold.finish_until_exit();
        }
    }
}

/// Start listening for every stop request: Ctrl-C everywhere, SIGHUP on terminal disconnect and SIGTERM on Unix
/// — what `systemctl stop` sends — and Ctrl-Break, console close, logoff and
/// shutdown on Windows. Each listener is registered before this returns, so a
/// request that arrives straight afterwards is not missed. Call it inside a
/// Tokio runtime.
///
/// On Windows nothing here depends on that runtime: requests are taken for as
/// long as the stream lives, through the runtime's shutdown and whatever the
/// application writes after it.
pub fn listen() -> StopRequests {
    let (tx, requests) = mpsc::unbounded_channel();
    let mut problems = Vec::new();

    // Each listener is made here, before `listen` returns, and its failure
    // goes to `problems`, so the others still work. Each passes on every
    // request for as long as it lives, not only the first of its kind (SH-1).
    #[cfg(unix)]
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
    // Tokio's console listeners end with the runtime, which hands the next
    // Ctrl-C to Windows' own handler, and that ends the process where it
    // stands: with its closing lines still to print.
    let mut holds = Vec::new();
    #[cfg(windows)]
    {
        let tx = tx.clone();
        match super::on_console_stop(move |request| {
            let _ = tx.send(request);
        }) {
            Ok(hold) => holds.push(hold),
            Err(error) => problems.push(format!(
                "cannot listen for Ctrl-C, Ctrl-Break and console close ({error})"
            )),
        }
    }
    match on_session_end(move |request| {
        let _ = tx.send(request);
    }) {
        Ok(hold) => holds.push(hold),
        Err(error) => problems.push(format!("cannot listen for logoff and shutdown ({error})")),
    }

    StopRequests {
        requests,
        problems,
        holds,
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

    // A console event targets every process attached to a console. Only
    // exercise a private child console and check its membership first.
    #[cfg(windows)]
    #[test]
    fn interrupts_survive_runtime_shutdown_until_reporting_finishes() {
        use std::os::windows::process::CommandExt;
        use std::process::{self, Command};
        use std::time::Duration;
        use windows_sys::Win32::System::Console::{
            GenerateConsoleCtrlEvent, GetConsoleProcessList, SetConsoleCtrlHandler,
            CTRL_BREAK_EVENT, CTRL_C_EVENT,
        };

        const CHILD: &str = "WIREDATA_STOP_PRIVATE_CONSOLE";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "stream::tests::interrupts_survive_runtime_shutdown_until_reporting_finishes",
                ])
                .env(CHILD, "1")
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW, private console
                .status()
                .unwrap();
            assert!(
                status.success(),
                "second interrupt ended the child: {status}"
            );
            return;
        }

        // A process inherits whether it ignores Ctrl-C, and some shells and
        // test runners start theirs ignoring it.
        // SAFETY: no handler is passed, only this process's own flag changes.
        assert_ne!(unsafe { SetConsoleCtrlHandler(None, 0) }, 0);
        let send = |event| {
            let mut ids = [0; 2];
            // SAFETY: ids has room for two process IDs. Group zero is safe
            // here only because this child alone owns the console.
            assert_eq!(unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) }, 1);
            assert_eq!(ids[0], process::id());
            assert_ne!(unsafe { GenerateConsoleCtrlEvent(event, 0) }, 0);
        };
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let rt = runtime();
        let mut stops = rt.block_on(async { listen() });
        assert!(stops.problems().is_empty(), "{:?}", stops.problems());
        send(CTRL_BREAK_EVENT);
        rt.block_on(async {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), stops.recv())
                    .await
                    .unwrap(),
                Some(StopRequest::Break)
            );
        });
        rt.shutdown_timeout(Duration::from_secs(1));

        // Listener is now flushing its log and printing the closing lines.
        // Send before starting any more tasks. A new runtime only observes
        // delivery, it must not have to reinstall the console receivers.
        send(CTRL_C_EVENT);
        runtime().block_on(async {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), stops.recv())
                    .await
                    .unwrap(),
                Some(StopRequest::Interrupt)
            );
            send(CTRL_BREAK_EVENT);
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), stops.recv())
                    .await
                    .unwrap(),
                Some(StopRequest::Break)
            );
        });
        stops.finish_until_exit();
    }
}
