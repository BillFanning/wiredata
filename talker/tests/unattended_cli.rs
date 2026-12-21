//! The unattended CLI contract end to end (ADR-060): start what can start, say
//! what is down, and exit with a code that says how the run ended.
//!
//! Unix only: the run is stopped with SIGTERM, as `systemctl stop` does.
#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // a test starts and joins threads freely

use std::io::{BufRead, BufReader, Read};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn profile(channels: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "talker-unattended-{}-{}.toml",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("version = 3\n{channels}")).unwrap();
    path
}

/// A channel that opens and sends to `sink`.
fn sending_to(sink: &UdpSocket) -> String {
    let destination = sink.local_addr().unwrap();
    format!(
        r#"
[[channels]]
name = "Sends"
[channels.interface]
type = "udp"
[channels.interface.mode]
type = "unicast"
destination = "{destination}"
[[channels.messages]]
interval_ms = 100
[channels.messages.payload]
type = "raw_hex"
data = "41"
"#
    )
}

/// A channel that never opens, standing in for a device that is not plugged
/// in: a UDP channel whose local port `holder` holds for the whole run.
fn never_opens(holder: &UdpSocket) -> String {
    let port = holder.local_addr().unwrap().port();
    format!(
        r#"
[[channels]]
name = "Missing"
[channels.interface]
type = "udp"
local_port = {port}
[channels.interface.mode]
type = "unicast"
destination = "127.0.0.1:9"
[[channels.messages]]
interval_ms = 100
[channels.messages.payload]
type = "raw_hex"
data = "41"
"#
    )
}

/// Run the profile for two seconds once its channels start, stop it with
/// SIGTERM, and return the exit code and what it wrote to stderr.
fn run_then_stop(profile: &Path) -> (Option<i32>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_talker"))
        .arg("--profile-path")
        .arg(profile)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("talker starts");
    // Talker logs this line once its stop handler is in place; a signal
    // before then ends it at once, with no summary.
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (started_tx, started_rx) = mpsc::channel();
    let drain = std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if line.contains("channel(s) starting") {
                let _ = started_tx.send(());
            }
        }
    });
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("talker starts its channels");
    std::thread::sleep(Duration::from_secs(2));
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "talker did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    drain.join().unwrap();
    let _ = std::fs::remove_file(profile);
    (status.code(), stderr)
}

#[test]
fn a_channel_that_never_opens_degrades_the_run_while_the_others_send() {
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let holder = UdpSocket::bind("0.0.0.0:0").unwrap();
    let path = profile(&format!("{}{}", sending_to(&sink), never_opens(&holder)));
    let (code, stderr) = run_then_stop(&path);
    assert!(
        stderr.contains("WARNING: [Missing] did not start"),
        "{stderr}"
    );
    assert!(stderr.contains("[Missing] never started"), "{stderr}");
    assert!(stderr.contains("[Sends] ran throughout; sent"), "{stderr}");
    assert_eq!(code, Some(3), "{stderr}");
}

#[test]
fn a_run_where_every_channel_sends_exits_0() {
    let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
    let path = profile(&sending_to(&sink));
    let (code, stderr) = run_then_stop(&path);
    assert!(stderr.contains("[Sends] ran throughout; sent"), "{stderr}");
    assert_eq!(code, Some(0), "{stderr}");
}

#[test]
fn each_unix_signal_names_the_reason_while_sending() {
    for (signal, expected) in [("-INT", "Ctrl-C"), ("-TERM", "SIGTERM"), ("-HUP", "SIGHUP")] {
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        sink.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let path = profile(&sending_to(&sink));
        let mut child = Command::new(env!("CARGO_BIN_EXE_talker"))
            .arg("--profile-path")
            .arg(&path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut byte = [0];
        let received = sink.recv_from(&mut byte);
        let signalled = received.is_ok()
            && Command::new("kill")
                .args([signal, &child.id().to_string()])
                .status()
                .is_ok_and(|s| s.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        while signalled && child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if child.try_wait().unwrap().is_none() {
            let _ = child.kill();
        }
        let output = child.wait_with_output().unwrap();
        let _ = std::fs::remove_file(path);
        assert_eq!(received.unwrap().0, 1);
        assert_eq!(byte, [0x41]);
        let log = String::from_utf8_lossy(&output.stdout);
        let summary = String::from_utf8_lossy(&output.stderr);
        assert!(
            signalled && output.status.success(),
            "{signal}: {log} {summary}"
        );
        assert!(log.contains(&format!("stopping ({expected})")), "{log}");
        assert!(
            summary.contains("[Sends] ran throughout; sent"),
            "{summary}"
        );
    }
}
