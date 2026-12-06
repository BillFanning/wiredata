//! Step 4: every `Listener` in a process shares one work pool, of units and
//! claims. Built without `cfg(test)`, so this is the pool production uses,
//! not the private pool each unit test gets.
//!
//! One test in this file on purpose: the pool is process-wide, and a second
//! test in the same binary could hold claims of its own meanwhile.

use listener::config::{check_channel, templates, DefaultConfig, InterfaceConfig};
use listener::core::ChannelName;
use listener::runtime::{Listener, OrchestratorError};

/// A UDP channel bound to a fixed loopback port, not shared.
fn fixed_port_channel(name: &str, port: u16) -> listener::config::CheckedChannel {
    let mut config = templates::udp_template();
    config.name = ChannelName::new(name);
    let InterfaceConfig::Udp(udp) = &mut config.interface else {
        unreachable!("the UDP template is a UDP channel");
    };
    udp.bind_address = "127.0.0.1".to_owned();
    udp.port = port;
    udp.shared_port = false;
    check_channel(config, &DefaultConfig::default()).unwrap()
}

#[tokio::test]
async fn two_listeners_share_one_claim_on_a_port() {
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut first = Listener::with_default_capacities();
    let _first_events = first.take_events();
    let mut second = Listener::with_default_capacities();
    let _second_events = second.take_events();
    let a = first.add_channel(fixed_port_channel("First", port));
    let b = second.add_channel(fixed_port_channel("Second", port));

    // The first open's result is held, unread: its claim on the port with it.
    let held = first.begin_start(a).unwrap();
    assert!(
        matches!(second.begin_start(b), Err(OrchestratorError::StillHeld(_))),
        "a second coordinator admitted an open of a port the first still claims"
    );

    // Both coordinators count the same units: the first's run, as one pool.
    let units = listener::runtime::lifecycle::UDP_RUN_UNITS as usize;
    assert_eq!(first.blocked_work(), units);
    assert_eq!(
        second.blocked_work(),
        units,
        "the second sees the first's run"
    );

    // A landed run keeps its claim while it runs, so the second is still
    // refused, by the claim rather than by the OS bind.
    first.finish_start(held.open().await).unwrap();
    assert!(
        matches!(second.begin_start(b), Err(OrchestratorError::StillHeld(_))),
        "a running channel's port was admitted to another coordinator"
    );

    // Once the first has stopped and its work has ended, both are free.
    first.stop(a).await.unwrap();
    let start = std::time::Instant::now();
    while second.blocked_work() != 0 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "the run let go"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let admitted = second.begin_start(b).expect("the claim was released");
    second.finish_start(admitted.open().await).unwrap();
    assert_eq!(
        first.blocked_work(),
        units,
        "the first sees the second's run"
    );
    second.stop(b).await.unwrap();
}
