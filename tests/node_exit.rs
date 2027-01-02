//! What the harness does when a node process ends by itself, tested with a fake node.

use freenet_test_network::{Backend, DockerNatConfig, FreenetBinary, NetworkBuilder, TestNetwork};
use std::path::Path;
use std::sync::Once;
use std::time::{Duration, Instant};

/// One gateway and two peers that run the fake node. Add `--fail` to a node's arguments to
/// make it exit at startup.
fn fake_network() -> NetworkBuilder {
    static BASE_DIR: Once = Once::new();
    BASE_DIR.call_once(|| {
        // Keep these runs away from the run directories of real networks.
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("node-exit");
        std::env::set_var("FREENET_TEST_NETWORK_BASE_DIR", dir);
    });
    let fake_node = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-node.sh");
    TestNetwork::builder()
        .gateways(1)
        .peers(2)
        .binary(FreenetBinary::Path(fake_node))
}

#[tokio::test]
async fn build_fails_at_once_and_shows_the_log_of_a_node_that_exited() {
    let start = Instant::now();
    let err = fake_network()
        .gateway_extra_args(0, ["--fail"])
        .connectivity_timeout(Duration::from_secs(20))
        .build()
        .await
        .err()
        .expect("a network without its gateway cannot be ready")
        .to_string();

    assert!(start.elapsed() < Duration::from_secs(10), "{err}");
    for part in [
        "1 of 3 nodes",
        "gw0",
        "exit status: 1",
        "Error: WebSocket port already in use",
    ] {
        assert!(err.contains(part), "{part:?} is missing in: {err}");
    }
    assert!(!err.contains("peer1"), "peer1 did not exit: {err}");
}

#[tokio::test]
async fn build_keeps_waiting_while_enough_nodes_are_left() {
    let timeout = Duration::from_secs(2);
    let start = Instant::now();
    let err = fake_network()
        .peer_extra_args(1, ["--fail"])
        .require_connectivity(0.6)
        .connectivity_timeout(timeout)
        .build()
        .await
        .err()
        .expect("fake nodes never connect")
        .to_string();

    assert!(start.elapsed() >= timeout, "{err}");
    assert!(err.contains("within 2s"), "{err}");
}

#[tokio::test]
async fn is_running_tells_an_exited_node_from_a_running_one() {
    let network = fake_network()
        .peer_extra_args(0, ["--fail"])
        .require_connectivity(0.0)
        .build()
        .await
        .expect("no connectivity is required");

    let start = Instant::now();
    while network.peer(0).is_running() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "an exited node still counts as running"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(network.gateway(0).is_running());
    assert!(network.peer(1).is_running());
}

/// Run with `cargo test --test node_exit -- --ignored`.
#[tokio::test]
#[ignore = "needs Docker"]
async fn docker_build_shows_the_log_of_a_node_that_exited() {
    let network = || fake_network().backend(Backend::DockerNat(DockerNatConfig::default()));
    for network in [
        network().gateway_extra_args(0, ["--fail"]),
        network().peer_extra_args(0, ["--fail"]),
    ] {
        let err = network.build().await.err().unwrap().to_string();
        assert!(err.contains("exit status: 1"), "{err}");
        assert!(err.contains("port already in use"), "{err}");
    }
}
