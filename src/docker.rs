//! Docker-based NAT simulation backend for testing Freenet in isolated networks.
//!
//! This module provides infrastructure to run Freenet peers in Docker containers
//! behind simulated NAT routers, allowing detection of bugs that only manifest
//! when peers are on different networks.

use crate::{
    logs::{exit_report, LogEntry},
    process::{PeerProcess, ProcessState},
    run_lock::Owner,
    Error, Result,
};
use bollard::{
    container::{
        Config, CreateContainerOptions, LogOutput, LogsOptions, RemoveContainerOptions,
        StartContainerOptions, StopContainerOptions, UploadToContainerOptions,
    },
    exec::{CreateExecOptions, StartExecResults},
    image::BuildImageOptions,
    network::CreateNetworkOptions,
    secret::{ContainerState, ContainerStateStatusEnum, HostConfig, Ipam, IpamConfig, PortBinding},
    Docker,
};
use futures::StreamExt;
use ipnetwork::Ipv4Network;
use rand::Rng;
use std::{
    collections::HashMap,
    future::Future,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};

/// Configuration for Docker NAT simulation
#[derive(Debug, Clone)]
pub struct DockerNatConfig {
    /// NAT topology configuration
    pub topology: NatTopology,
    /// Base subnet for public network (gateway network)
    pub public_subnet: Ipv4Network,
    /// Base for private network subnets (each NAT gets one)
    pub private_subnet_base: Ipv4Addr,
    /// Whether to remove containers on drop. If not, the next Docker NAT run on this host
    /// removes them.
    pub cleanup_on_drop: bool,
    /// Prefix for container and network names
    pub name_prefix: String,
    /// Network emulation settings (latency, jitter, packet loss)
    /// If None, no network emulation is applied
    pub network_emulation: Option<NetworkEmulation>,
}

/// Network emulation settings using Linux tc netem.
///
/// These settings simulate realistic network conditions like latency and packet loss.
/// Useful for testing congestion control behavior under real-world conditions.
///
/// # Example
///
/// ```
/// use freenet_test_network::docker::NetworkEmulation;
///
/// // Simulate intercontinental latency (100-150ms) with 1% packet loss
/// let emulation = NetworkEmulation {
///     delay_ms: 125,
///     jitter_ms: 25,
///     loss_percent: 1.0,
///     ..Default::default()
/// };
/// ```
#[derive(Debug, Clone)]
pub struct NetworkEmulation {
    /// Base latency in milliseconds
    pub delay_ms: u32,
    /// Latency jitter (+/- this value) in milliseconds
    pub jitter_ms: u32,
    /// Packet loss percentage (0.0 - 100.0)
    pub loss_percent: f64,
    /// Correlation percentage for loss (consecutive losses are correlated)
    pub loss_correlation: f64,
}

impl Default for NetworkEmulation {
    fn default() -> Self {
        Self {
            delay_ms: 0,
            jitter_ms: 0,
            loss_percent: 0.0,
            loss_correlation: 25.0, // 25% correlation is typical
        }
    }
}

impl NetworkEmulation {
    /// Create settings for LAN-like conditions (minimal latency)
    pub fn lan() -> Self {
        Self {
            delay_ms: 1,
            jitter_ms: 1,
            loss_percent: 0.0,
            ..Default::default()
        }
    }

    /// Create settings for regional network (US coast-to-coast)
    pub fn regional() -> Self {
        Self {
            delay_ms: 40,
            jitter_ms: 10,
            loss_percent: 0.1,
            ..Default::default()
        }
    }

    /// Create settings for intercontinental network (US to Europe)
    pub fn intercontinental() -> Self {
        Self {
            delay_ms: 125,
            jitter_ms: 25,
            loss_percent: 0.5,
            ..Default::default()
        }
    }

    /// Create settings for high-latency network (US to Asia-Pacific)
    /// This is the scenario that triggered the BBR timeout storm bug.
    pub fn high_latency() -> Self {
        Self {
            delay_ms: 200,
            jitter_ms: 30,
            loss_percent: 1.0,
            ..Default::default()
        }
    }

    /// Create settings for challenging network conditions
    pub fn challenging() -> Self {
        Self {
            delay_ms: 150,
            jitter_ms: 50,
            loss_percent: 3.0,
            loss_correlation: 50.0,
        }
    }
}

impl Default for DockerNatConfig {
    fn default() -> Self {
        // Generate timestamp-based prefix for easier identification of stale resources
        let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let random_id = rand::thread_rng().gen::<u16>();
        let name_prefix = format!("freenet-nat-{}-{}", timestamp, random_id);

        // Randomize the second octet (16-31) to avoid subnet overlap when running
        // multiple tests sequentially. Docker cannot create networks with overlapping
        // subnets, so each test run needs a unique subnet range.
        // Using 172.16.0.0/12 private range: 172.16-31.x.x
        // Use /16 subnet to allow peers in different /24s (different ring locations)
        let second_octet = rand::thread_rng().gen_range(16..=31);
        let public_subnet = format!("172.{}.0.0/16", second_octet).parse().unwrap();

        // Also randomize the private subnet base to avoid conflicts
        // Using 10.x.0.0 range with random first octet portion
        let private_first_octet = rand::thread_rng().gen_range(1..=250);

        // Check for network emulation environment variable
        let network_emulation = if let Ok(emulation) =
            std::env::var("FREENET_TEST_NETWORK_EMULATION")
        {
            match emulation.to_lowercase().as_str() {
                "lan" => Some(NetworkEmulation::lan()),
                "regional" => Some(NetworkEmulation::regional()),
                "intercontinental" => Some(NetworkEmulation::intercontinental()),
                "high_latency" => Some(NetworkEmulation::high_latency()),
                "challenging" => Some(NetworkEmulation::challenging()),
                other => {
                    tracing::warn!(
                            "Unknown FREENET_TEST_NETWORK_EMULATION value '{}', ignoring. \
                             Valid options: lan, regional, intercontinental, high_latency, challenging",
                            other
                        );
                    None
                }
            }
        } else {
            None
        };

        Self {
            topology: NatTopology::OnePerNat,
            public_subnet,
            private_subnet_base: Ipv4Addr::new(10, private_first_octet, 0, 0),
            cleanup_on_drop: true,
            name_prefix,
            network_emulation,
        }
    }
}

/// Router rule that silently drops UDP addressed to the router itself on its public
/// interface. A conntrack-only (restricted) NAT needs it: without it an unsolicited
/// packet from a peer that has not been punched toward yet reaches the router's own
/// INPUT chain, which answers ICMP port unreachable and leaves a conntrack entry
/// whose reply tuple collides with the peer's later outbound mapping, so hole
/// punching fails. A real NAT drops such packets silently. Packets of flows the peer
/// opened are forwarded, not delivered locally, so they are not affected.
const PUBLIC_UDP_INPUT_DROP: &str = "iptables -A INPUT -i $PUBLIC_IF -p udp -j DROP";

/// How peers are distributed across NAT networks
#[derive(Debug, Clone)]
pub enum NatTopology {
    /// Each peer (except gateways) gets its own NAT network
    OnePerNat,
    /// Specific assignment of peers to NAT networks
    Custom(Vec<NatNetwork>),
}

/// A NAT network containing one or more peers
#[derive(Debug, Clone)]
pub struct NatNetwork {
    pub name: String,
    pub peer_indices: Vec<usize>,
    pub nat_type: NatType,
}

/// Type of NAT simulation
#[derive(Debug, Clone, Default)]
pub enum NatType {
    /// Outbound MASQUERADE only - most common residential NAT
    #[default]
    RestrictedCone,
    /// MASQUERADE + port forwarding for specified ports
    FullCone { forwarded_ports: Option<Vec<u16>> },
}

/// Label on every container and network: the path of the lock file that the run which
/// made it holds while it is going (see `run_lock`).
const OWNER_LOCK_LABEL: &str = "org.freenet.test-network.owner-lock";

/// How often to try another subnet when Docker says that one is in use.
const MAX_SUBNET_RETRIES: usize = 10;

/// Whether a container or network may be removed: its run has ended, or cannot be
/// checked and it is old. `created` and `now` are Unix times in seconds.
fn is_abandoned(labels: Option<&HashMap<String, String>>, created: Option<i64>, now: i64) -> bool {
    let owner = labels
        .and_then(|labels| labels.get(OWNER_LOCK_LABEL))
        .map_or(Owner::Unknown, |path| Owner::of_lock_file(Path::new(path)));
    let age = created
        .and_then(|created| u64::try_from(now - created).ok())
        .map(Duration::from_secs);
    owner.allows_removal(age)
}

/// Prefix of the names of all containers and networks that are cleaned up.
const NAME_PREFIX: &str = "freenet-nat-";

/// Unix time of a creation date as Docker reports it for a network.
fn unix_time(created: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(created)
        .ok()
        .map(|created| created.timestamp())
}

/// Whether Docker refused a network because its subnet is already in use.
fn is_subnet_conflict(error: &bollard::errors::Error) -> bool {
    error.to_string().contains("Pool overlaps")
}

/// The subnet to try first for the private network of a peer.
fn default_private_subnet(base: Ipv4Addr, peer_index: usize) -> Ipv4Network {
    let [a, b, c, _] = base.octets();
    let index = peer_index as u8;
    if a == 10 {
        subnet_24(a, b.wrapping_add(index), 0)
    } else {
        // Outside 10.0.0.0/8, another second octet may be a public address.
        subnet_24(a, b, c.wrapping_add(index))
    }
}

/// Another private subnet, for when `taken` is in use.
fn other_private_subnet(taken: Ipv4Network) -> Ipv4Network {
    let [a, b, _, _] = taken.ip().octets();
    let mut rng = rand::thread_rng();
    loop {
        let b = if a == 10 { rng.gen() } else { b };
        let other = subnet_24(a, b, rng.gen());
        if other != taken {
            return other;
        }
    }
}

fn subnet_24(a: u8, b: u8, c: u8) -> Ipv4Network {
    Ipv4Network::new(Ipv4Addr::new(a, b, c, 0), 24).expect("24 is a valid prefix length")
}

/// Shell command that prints the name of the interface with this address.
fn interface_with(address: Ipv4Addr) -> String {
    format!("ip -o addr show | grep -F ' {address}/' | awk '{{print $2}}'")
}

/// Address of a host in a /24 subnet.
fn host_in(subnet: Ipv4Network, host: u8) -> Ipv4Addr {
    let [a, b, c, _] = subnet.ip().octets();
    Ipv4Addr::new(a, b, c, host)
}

/// Manages Docker resources for NAT simulation
pub struct DockerNatBackend {
    docker: Docker,
    config: DockerNatConfig,
    /// Network IDs created by this backend
    networks: Vec<String>,
    /// Container IDs created by this backend (NAT routers + peers)
    containers: Vec<String>,
    /// Mapping from peer index to container info
    peer_containers: HashMap<usize, DockerPeerInfo>,
    /// ID of the public network
    public_network_id: Option<String>,
    /// Subnet of each peer's private network, by peer index
    private_subnets: HashMap<usize, Ipv4Network>,
    /// Labels for everything this backend creates
    labels: HashMap<String, String>,
}

/// Per-container additions to the default Docker node configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerOptions {
    /// CLI arguments appended after the harness-generated `freenet network` arguments.
    pub extra_args: Vec<String>,
    /// `/etc/hosts` entries in Docker's `host:ip` form.
    pub extra_hosts: Vec<String>,
}

impl ContainerOptions {
    /// Value for `HostConfig::extra_hosts`; `None` when there are no entries.
    fn host_config_extra_hosts(&self) -> Option<Vec<String>> {
        if self.extra_hosts.is_empty() {
            None
        } else {
            Some(self.extra_hosts.clone())
        }
    }
}

/// Command line for a gateway container: the harness arguments, then the
/// node's extra arguments.
fn gateway_cmd(
    ws_port: u16,
    network_port: u16,
    public_ip: Ipv4Addr,
    options: &ContainerOptions,
) -> Vec<String> {
    let mut cmd: Vec<String> = [
        "/app/freenet",
        "network",
        "--data-dir",
        "/data",
        "--config-dir",
        "/config",
        "--ws-api-address",
        "0.0.0.0",
        "--ws-api-port",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    cmd.push(ws_port.to_string());
    cmd.push("--network-address".to_string());
    cmd.push("0.0.0.0".to_string());
    cmd.push("--network-port".to_string());
    cmd.push(network_port.to_string());
    cmd.push("--public-network-address".to_string());
    cmd.push(public_ip.to_string());
    cmd.push("--public-network-port".to_string());
    cmd.push(network_port.to_string());
    cmd.push("--is-gateway".to_string());
    cmd.push("--skip-load-from-network".to_string());
    cmd.push("--transport-keypair".to_string());
    cmd.push("/config/keypair.pem".to_string());
    cmd.extend(options.extra_args.iter().cloned());
    cmd
}

/// Command line for a peer container: the harness arguments, then the
/// node's extra arguments. The peer discovers its public address via the gateway.
fn peer_cmd(ws_port: u16, network_port: u16, options: &ContainerOptions) -> Vec<String> {
    let mut cmd: Vec<String> = [
        "/app/freenet",
        "network",
        "--data-dir",
        "/data",
        "--config-dir",
        "/config",
        "--ws-api-address",
        "0.0.0.0",
        "--ws-api-port",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    cmd.push(ws_port.to_string());
    cmd.push("--network-address".to_string());
    cmd.push("0.0.0.0".to_string());
    cmd.push("--network-port".to_string());
    cmd.push(network_port.to_string());
    cmd.push("--skip-load-from-network".to_string());
    cmd.push("--transport-keypair".to_string());
    cmd.push("/config/keypair.pem".to_string());
    cmd.extend(options.extra_args.iter().cloned());
    cmd
}

/// Docker host config shared by gateway and peer containers.
fn container_host_config(ws_port: u16, options: &ContainerOptions) -> HostConfig {
    HostConfig {
        port_bindings: Some(HashMap::from([(
            format!("{}/tcp", ws_port),
            Some(vec![PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: None, // Let Docker auto-allocate to avoid port conflicts
            }]),
        )])),
        cap_add: Some(vec!["NET_ADMIN".to_string()]),
        extra_hosts: options.host_config_extra_hosts(),
        ..Default::default()
    }
}

/// Information about a peer running in a Docker container
#[derive(Debug, Clone)]
pub struct DockerPeerInfo {
    pub container_id: String,
    pub container_name: String,
    /// IP address on private network (behind NAT)
    pub private_ip: Ipv4Addr,
    /// IP address on public network (for gateways) or NAT router's public IP (for peers)
    pub public_ip: Ipv4Addr,
    /// Port mapped to host for WebSocket API access
    pub host_ws_port: u16,
    /// Network port inside container
    pub network_port: u16,
    /// Whether this is a gateway (not behind NAT)
    pub is_gateway: bool,
    /// NAT router container ID (None for gateways)
    pub nat_router_id: Option<String>,
}

/// A peer process running in a Docker container
pub struct DockerProcess {
    docker: Docker,
    container_id: String,
    container_name: String,
    local_log_cache: PathBuf,
}

/// The state of the node that is the main process of a container in this state.
fn process_state(container: ContainerState) -> ProcessState {
    use ContainerStateStatusEnum::{DEAD, EXITED, RUNNING};
    match (container.status, container.exit_code) {
        (Some(RUNNING), _) => ProcessState::Running,
        (Some(EXITED | DEAD), Some(code)) => ProcessState::Exited(format!("exit status: {code}")),
        (Some(EXITED | DEAD), None) => ProcessState::Exited("exit status not known".to_string()),
        (Some(other), _) => ProcessState::Unknown(format!("container is {other}")),
        (None, _) => ProcessState::Unknown("Docker did not say".to_string()),
    }
}

/// Wait for Docker in code that is not async, on any kind of tokio runtime or on none.
fn wait_for<T: Send>(work: impl Future<Output = T> + Send) -> T {
    use tokio::runtime::{Handle, Runtime, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(work))
        }
        // A current_thread runtime, as in a plain `#[tokio::test]`, cannot wait for work of its
        // own here, so the work gets a thread with another runtime.
        _ => std::thread::scope(|scope| {
            let thread = scope.spawn(|| Runtime::new().expect("no runtime").block_on(work));
            thread.join().expect("waiting for Docker failed")
        }),
    }
}

impl PeerProcess for DockerProcess {
    fn state(&self) -> ProcessState {
        let docker = self.docker.clone();
        let id = self.container_id.clone();

        wait_for(async {
            match docker.inspect_container(&id, None).await {
                Ok(info) => process_state(info.state.unwrap_or_default()),
                Err(err) => ProcessState::Unknown(err.to_string()),
            }
        })
    }

    fn kill(&mut self) -> Result<()> {
        let docker = self.docker.clone();
        let id = self.container_id.clone();

        wait_for(async {
            // Stop container with timeout
            let _ = docker
                .stop_container(&id, Some(StopContainerOptions { t: 5 }))
                .await;
            Ok(())
        })
    }

    fn log_path(&self) -> PathBuf {
        self.local_log_cache.clone()
    }

    fn read_logs(&self) -> Result<Vec<LogEntry>> {
        let docker = self.docker.clone();
        let id = self.container_id.clone();
        let cache_path = self.local_log_cache.clone();

        wait_for(async {
            // Fetch logs from container
            let options = LogsOptions::<String> {
                stdout: true,
                stderr: true,
                // Freenet writes its own. With Docker's in front, each line of a
                // backtrace would count as an entry.
                timestamps: false,
                ..Default::default()
            };

            let mut logs = docker.logs(&id, Some(options));
            let mut log_content = String::new();

            while let Some(log_result) = logs.next().await {
                match log_result {
                    Ok(LogOutput::StdOut { message }) | Ok(LogOutput::StdErr { message }) => {
                        log_content.push_str(&String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }

            // Write to cache file
            if let Some(parent) = cache_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&cache_path, &log_content)?;

            // Parse logs
            crate::logs::read_log_file(&cache_path)
        })
    }
}

impl Drop for DockerProcess {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

impl DockerNatBackend {
    /// Create a new Docker NAT backend
    ///
    /// Other test runs on this host cannot tell when a backend made this way is done, so
    /// they remove its containers and networks once those are an hour old. Networks built
    /// with [`NetworkBuilder`](crate::NetworkBuilder) have no such limit.
    pub async fn new(config: DockerNatConfig) -> Result<Self> {
        Self::with_labels(config, HashMap::new()).await
    }

    /// Create a backend for the run that holds the lock file at `owner_lock`.
    pub(crate) async fn new_for_run(config: DockerNatConfig, owner_lock: &Path) -> Result<Self> {
        let labels = HashMap::from([(
            OWNER_LOCK_LABEL.to_string(),
            owner_lock.display().to_string(),
        )]);
        Self::with_labels(config, labels).await
    }

    async fn with_labels(config: DockerNatConfig, labels: HashMap<String, String>) -> Result<Self> {
        let docker = Docker::connect_with_local_defaults()
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to connect to Docker: {}", e)))?;

        // Verify Docker is accessible
        docker
            .ping()
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Docker ping failed: {}", e)))?;

        // Remove what ended runs left behind, so that their subnets are free again.
        Self::cleanup_stale_resources(&docker).await;

        Ok(Self {
            docker,
            config,
            networks: Vec::new(),
            containers: Vec::new(),
            peer_containers: HashMap::new(),
            public_network_id: None,
            private_subnets: HashMap::new(),
            labels,
        })
    }

    /// Remove "freenet-nat-" containers and networks whose run has ended (see [`is_abandoned`]).
    async fn cleanup_stale_resources(docker: &Docker) {
        use bollard::container::ListContainersOptions;
        use bollard::network::ListNetworksOptions;

        let now = chrono::Utc::now().timestamp();
        let filters = HashMap::from([("name".to_string(), vec![NAME_PREFIX.to_string()])]);

        let options = ListContainersOptions {
            all: true,
            filters: filters.clone(),
            ..Default::default()
        };
        match docker.list_containers(Some(options)).await {
            Ok(containers) => {
                for container in containers {
                    // The filter matches the prefix anywhere in the name.
                    let named_by_us = container
                        .names
                        .iter()
                        .flatten()
                        .any(|name| name.trim_start_matches('/').starts_with(NAME_PREFIX));
                    if !named_by_us
                        || !is_abandoned(container.labels.as_ref(), container.created, now)
                    {
                        continue;
                    }
                    let Some(id) = container.id else { continue };
                    tracing::info!("Removing stale container: {:?}", container.names);
                    let _ = docker
                        .stop_container(&id, Some(StopContainerOptions { t: 2 }))
                        .await;
                    let _ = docker
                        .remove_container(
                            &id,
                            Some(RemoveContainerOptions {
                                force: true,
                                ..Default::default()
                            }),
                        )
                        .await;
                }
            }
            Err(e) => {
                tracing::warn!("Failed to list containers for cleanup: {}", e);
            }
        }

        match docker
            .list_networks(Some(ListNetworksOptions { filters }))
            .await
        {
            Ok(networks) => {
                for network in networks {
                    let (Some(name), Some(id)) = (network.name, network.id) else {
                        continue;
                    };
                    let created = network.created.as_deref().and_then(unix_time);
                    if !name.starts_with(NAME_PREFIX)
                        || !is_abandoned(network.labels.as_ref(), created, now)
                    {
                        continue;
                    }
                    tracing::info!("Removing stale network: {}", name);
                    let _ = docker.remove_network(&id).await;
                }
            }
            Err(e) => {
                tracing::warn!("Failed to list networks for cleanup: {}", e);
            }
        }
    }

    /// Create the public network where gateways live
    ///
    /// If the initially chosen subnet conflicts with an existing Docker network,
    /// this will retry with a different random subnet up to MAX_SUBNET_RETRIES times.
    pub async fn create_public_network(&mut self) -> Result<String> {
        for attempt in 0..MAX_SUBNET_RETRIES {
            let network_name = format!("{}-public", self.config.name_prefix);

            let options = CreateNetworkOptions {
                name: network_name.clone(),
                driver: "bridge".to_string(),
                ipam: Ipam {
                    config: Some(vec![IpamConfig {
                        subnet: Some(self.config.public_subnet.to_string()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                labels: self.labels.clone(),
                ..Default::default()
            };

            match self.docker.create_network(options).await {
                Ok(response) => {
                    let network_id = response.id;
                    self.networks.push(network_id.clone());
                    self.public_network_id = Some(network_id.clone());
                    tracing::info!(
                        "Created public network: {} ({}) with subnet {}",
                        network_name,
                        network_id,
                        self.config.public_subnet
                    );
                    return Ok(network_id);
                }
                Err(e) => {
                    if is_subnet_conflict(&e) {
                        // Subnet conflict - pick a new random subnet and retry
                        let old_subnet = self.config.public_subnet;
                        let new_second_octet = rand::thread_rng().gen_range(16..=31);
                        self.config.public_subnet =
                            format!("172.{}.0.0/16", new_second_octet).parse().unwrap();
                        tracing::warn!(
                            "Subnet {} conflicts with existing network, retrying with {} (attempt {}/{})",
                            old_subnet,
                            self.config.public_subnet,
                            attempt + 1,
                            MAX_SUBNET_RETRIES
                        );
                        continue;
                    }
                    return Err(Error::Other(anyhow::anyhow!(
                        "Failed to create public network: {}",
                        e
                    )));
                }
            }
        }

        Err(Error::Other(anyhow::anyhow!(
            "Failed to create public network after {} attempts due to subnet conflicts. \
             This may indicate stale Docker networks. If no other test network is running, try: \
             docker network ls | grep freenet-nat | awk '{{print $1}}' | xargs -r docker network rm",
            MAX_SUBNET_RETRIES
        )))
    }

    /// Create the private network of a peer and record its subnet in `private_subnets`.
    ///
    /// Tries other subnets if the first one is in use, for example by another test run.
    async fn create_private_network(
        &mut self,
        network_name: &str,
        peer_index: usize,
    ) -> Result<(String, Ipv4Network)> {
        let mut subnet = default_private_subnet(self.config.private_subnet_base, peer_index);

        for attempt in 1..=MAX_SUBNET_RETRIES {
            let options = CreateNetworkOptions {
                name: network_name.to_string(),
                driver: "bridge".to_string(),
                internal: true, // No direct external access
                ipam: Ipam {
                    config: Some(vec![IpamConfig {
                        subnet: Some(subnet.to_string()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                labels: self.labels.clone(),
                ..Default::default()
            };

            match self.docker.create_network(options).await {
                Ok(response) => {
                    self.networks.push(response.id.clone());
                    self.private_subnets.insert(peer_index, subnet);
                    return Ok((response.id, subnet));
                }
                Err(e) if is_subnet_conflict(&e) => {
                    let taken = subnet;
                    subnet = other_private_subnet(taken);
                    tracing::warn!(
                        "Subnet {} conflicts with existing network, retrying with {} (attempt {}/{})",
                        taken,
                        subnet,
                        attempt,
                        MAX_SUBNET_RETRIES
                    );
                }
                Err(e) => {
                    return Err(Error::Other(anyhow::anyhow!(
                        "Failed to create NAT network: {}",
                        e
                    )));
                }
            }
        }

        Err(Error::Other(anyhow::anyhow!(
            "Failed to create NAT network after {} attempts due to subnet conflicts",
            MAX_SUBNET_RETRIES
        )))
    }

    /// Create a private network behind NAT for a peer
    pub async fn create_nat_network(
        &mut self,
        peer_index: usize,
    ) -> Result<(String, String, Ipv4Addr)> {
        // Each peer gets its own /24 subnet.
        let network_name = format!("{}-nat-{}", self.config.name_prefix, peer_index);
        let (network_id, private_subnet) = self
            .create_private_network(&network_name, peer_index)
            .await?;

        // Create NAT router container
        let router_name = format!("{}-router-{}", self.config.name_prefix, peer_index);
        let public_network_id = self
            .public_network_id
            .as_ref()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Public network not created yet")))?;

        // NAT router IP addresses
        // Each peer gets an IP in a different /24 subnet to ensure different ring locations
        // E.g., peer 0 -> 172.X.0.100, peer 1 -> 172.X.1.100, peer 2 -> 172.X.2.100
        // This way, Location::from_address (which masks last byte) gives each peer a different location
        let router_public_ip = Ipv4Addr::new(
            self.config.public_subnet.ip().octets()[0],
            self.config.public_subnet.ip().octets()[1],
            peer_index as u8, // Different /24 per peer for unique ring locations
            100,              // Fixed host part within each /24
        );
        // Use .254 for router to avoid conflict with Docker's default gateway at .1
        let router_private_ip = host_in(private_subnet, 254);

        // Create router container with iptables NAT rules
        // Create without network first, then connect to both networks before starting
        // Calculate peer's private IP (matches what create_peer will use)
        let peer_private_ip = host_in(private_subnet, 2);

        // Build iptables rules based on NAT type
        //
        // NAT Types (from most permissive to most restrictive):
        // 1. Full Cone: Any external host can send to mapped port (like port forwarding)
        // 2. Address-Restricted Cone: Only hosts the peer has contacted can send back
        // 3. Port-Restricted Cone: Only host:port pairs the peer has contacted can send back
        // 4. Symmetric: Different mapping for each destination (breaks hole punching)
        //
        // Default: Port-Restricted Cone NAT - the most common residential NAT type
        // This requires proper UDP hole-punching: peer must send packet to remote's public
        // IP:port first, which creates a NAT mapping that allows return traffic.
        //
        // The key insight: Linux conntrack already provides port-restricted cone behavior
        // by default with MASQUERADE - it allows return traffic from the exact IP:port
        // that received outbound traffic. We just need to NOT add blanket DNAT rules.
        // Both the default and the symmetric mode also add an INPUT DROP for UDP on the
        // public interface, so unsolicited packets die silently instead of drawing an
        // ICMP port unreachable from the router and leaving a colliding conntrack entry.
        let dnat_rules = if std::env::var("FREENET_TEST_FULL_CONE_NAT").is_ok() {
            // Full Cone NAT: Add DNAT rules to forward all traffic on port 31337 to peer
            // This simulates port forwarding / UPnP - unrealistic for testing hole punching
            format!(
                "iptables -t nat -A PREROUTING -i $PUBLIC_IF -p udp --dport 31337 -j DNAT --to-destination {}:31337 && \
                 echo 'Full Cone NAT: DNAT rule added for port 31337 -> {}:31337' && ",
                peer_private_ip, peer_private_ip
            )
        } else if std::env::var("FREENET_TEST_SYMMETRIC_NAT").is_ok() {
            // Symmetric NAT: Use random source ports for each destination
            // This breaks UDP hole punching entirely
            format!(
                "iptables -t nat -A POSTROUTING -o $PUBLIC_IF -p udp -j MASQUERADE --random && \
                 {PUBLIC_UDP_INPUT_DROP} && \
                 echo 'Symmetric NAT: Random port mapping enabled (hole punching will fail)' && "
            )
        } else {
            // Port-Restricted Cone NAT (default): Realistic residential NAT
            //
            // Residential NATs typically have two properties (RFC 4787):
            // 1. Endpoint-Independent Mapping (EIM): Same internal IP:port maps to same
            //    external port regardless of destination
            // 2. Port-Restricted Cone Filtering: Only allow inbound from IP:port pairs
            //    that we've previously sent to (handled by conntrack)
            //
            // Implementation:
            // - SNAT: Preserve port 31337 on outbound (EIM behavior)
            // - NO DNAT. A DNAT of every inbound UDP/31337 forwards packets from ANY
            //   source to the peer, which is full-cone filtering, not port-restricted.
            //   Reply traffic for a flow the peer opened is translated back by conntrack
            //   alone, so hole punching still works.
            // - Unsolicited inbound UDP is dropped (see `PUBLIC_UDP_INPUT_DROP`).
            format!(
                "echo 'Port-Restricted Cone NAT: EIM + port-restricted filtering' && \
                 {PUBLIC_UDP_INPUT_DROP} && \
                 iptables -t nat -A POSTROUTING -o $PUBLIC_IF -p udp --sport 31337 -j SNAT --to-source $PUBLIC_IP:31337 && "
            )
        };

        let router_config = Config {
            labels: Some(self.labels.clone()),
            image: Some("alpine:latest".to_string()),
            hostname: Some(router_name.clone()),
            cmd: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                // Set up NAT (IP forwarding enabled via sysctl in host_config)
                // Find interfaces dynamically by IP address since Docker doesn't guarantee interface order
                format!(
                    "apk add --no-cache iptables iproute2 > /dev/null 2>&1 && \
                     PUBLIC_IF=$({}) && \
                     PRIVATE_IF=$({}) && \
                     PUBLIC_IP=$(ip -o addr show dev $PUBLIC_IF | awk '/inet / {{split($4,a,\"/\"); print a[1]}}') && \
                     echo \"Public interface: $PUBLIC_IF ($PUBLIC_IP), Private interface: $PRIVATE_IF\" && \
                     {}iptables -t nat -A POSTROUTING -o $PUBLIC_IF -j MASQUERADE && \
                     iptables -A FORWARD -i $PRIVATE_IF -o $PUBLIC_IF -j ACCEPT && \
                     iptables -A FORWARD -i $PUBLIC_IF -o $PRIVATE_IF -j ACCEPT && \
                     echo 'NAT router ready' && \
                     tail -f /dev/null",
                    interface_with(router_public_ip),
                    interface_with(router_private_ip),
                    dnat_rules
                ),
            ]),
            host_config: Some(HostConfig {
                cap_add: Some(vec!["NET_ADMIN".to_string()]),
                sysctls: Some(HashMap::from([
                    ("net.ipv4.ip_forward".to_string(), "1".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };

        let router_id = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: router_name.clone(),
                    ..Default::default()
                }),
                router_config,
            )
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to create NAT router: {}", e)))?
            .id;

        self.containers.push(router_id.clone());

        // Disconnect from default bridge network
        let _ = self
            .docker
            .disconnect_network(
                "bridge",
                bollard::network::DisconnectNetworkOptions {
                    container: router_id.clone(),
                    force: true,
                },
            )
            .await;

        // Connect router to public network (becomes eth0 after starting)
        self.docker
            .connect_network(
                public_network_id,
                bollard::network::ConnectNetworkOptions {
                    container: router_id.clone(),
                    endpoint_config: bollard::secret::EndpointSettings {
                        ipam_config: Some(bollard::secret::EndpointIpamConfig {
                            ipv4_address: Some(router_public_ip.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                },
            )
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!(
                    "Failed to connect router to public network: {}",
                    e
                ))
            })?;

        // Connect router to private network (becomes eth1 after starting)
        self.docker
            .connect_network(
                &network_id,
                bollard::network::ConnectNetworkOptions {
                    container: router_id.clone(),
                    endpoint_config: bollard::secret::EndpointSettings {
                        ipam_config: Some(bollard::secret::EndpointIpamConfig {
                            ipv4_address: Some(router_private_ip.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                },
            )
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!(
                    "Failed to connect router to private network: {}",
                    e
                ))
            })?;

        // Start the router
        self.docker
            .start_container(&router_id, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to start NAT router: {}", e)))?;

        // Wait for router to be ready
        tokio::time::sleep(Duration::from_secs(2)).await;

        tracing::info!(
            "Created NAT network {} with router {} (public: {}, private: {})",
            network_name,
            router_name,
            router_public_ip,
            router_private_ip
        );

        Ok((network_id, router_id, router_public_ip))
    }

    /// Build the base Freenet peer Docker image
    pub async fn ensure_base_image(&self) -> Result<String> {
        let image_name = "freenet-test-peer:latest";

        // Check if image already exists
        if self.docker.inspect_image(image_name).await.is_ok() {
            tracing::debug!("Base image {} already exists", image_name);
            return Ok(image_name.to_string());
        }

        tracing::info!("Building base image {}...", image_name);

        // Create a minimal Dockerfile - use Ubuntu 24.04 to match host glibc version
        let dockerfile = r#"
FROM ubuntu:24.04
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        libssl3 \
        ca-certificates \
        iproute2 \
        && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /data /config
WORKDIR /app
"#;

        // Create tar archive with Dockerfile
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path("Dockerfile")?;
        header.set_size(dockerfile.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder.append(&header, dockerfile.as_bytes())?;
        let tar_data = tar_builder.into_inner()?;

        // Build image
        let options = BuildImageOptions {
            dockerfile: "Dockerfile",
            t: image_name,
            rm: true,
            ..Default::default()
        };

        let mut build_stream = self
            .docker
            .build_image(options, None, Some(tar_data.into()));

        while let Some(result) = build_stream.next().await {
            match result {
                Ok(info) => {
                    if let Some(stream) = info.stream {
                        tracing::debug!("Build: {}", stream.trim());
                    }
                    if let Some(error) = info.error {
                        return Err(Error::Other(anyhow::anyhow!(
                            "Image build error: {}",
                            error
                        )));
                    }
                }
                Err(e) => {
                    return Err(Error::Other(anyhow::anyhow!("Image build failed: {}", e)));
                }
            }
        }

        tracing::info!("Built base image {}", image_name);
        Ok(image_name.to_string())
    }

    /// Copy binary into a container
    pub async fn copy_binary_to_container(
        &self,
        container_id: &str,
        binary_path: &Path,
    ) -> Result<()> {
        // Read binary
        let binary_data = std::fs::read(binary_path)?;

        // Create tar archive with the binary
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path("freenet")?;
        header.set_size(binary_data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar_builder.append(&header, binary_data.as_slice())?;
        let tar_data = tar_builder.into_inner()?;

        // Upload to container
        self.docker
            .upload_to_container(
                container_id,
                Some(UploadToContainerOptions {
                    path: "/app",
                    ..Default::default()
                }),
                tar_data.into(),
            )
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to copy binary: {}", e)))?;

        Ok(())
    }

    /// Create a gateway container (on public network, no NAT)
    #[allow(clippy::too_many_arguments)]
    pub async fn create_gateway(
        &mut self,
        index: usize,
        binary_path: &Path,
        keypair_path: &Path,
        public_key_path: &Path,
        ws_port: u16,
        network_port: u16,
        run_root: &Path,
    ) -> Result<(DockerPeerInfo, DockerProcess)> {
        self.create_gateway_with_options(
            index,
            binary_path,
            keypair_path,
            public_key_path,
            ws_port,
            network_port,
            run_root,
            &ContainerOptions::default(),
        )
        .await
    }

    /// Like [`create_gateway`](Self::create_gateway), with per-container extra
    /// CLI arguments and `/etc/hosts` entries.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_gateway_with_options(
        &mut self,
        index: usize,
        binary_path: &Path,
        keypair_path: &Path,
        public_key_path: &Path,
        ws_port: u16,
        network_port: u16,
        run_root: &Path,
        options: &ContainerOptions,
    ) -> Result<(DockerPeerInfo, DockerProcess)> {
        let container_name = format!("{}-gw-{}", self.config.name_prefix, index);
        let image = self.ensure_base_image().await?;

        let public_network_id = self
            .public_network_id
            .as_ref()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Public network not created yet")))?;

        // Gateway IP on public network
        let gateway_ip = Ipv4Addr::new(
            self.config.public_subnet.ip().octets()[0],
            self.config.public_subnet.ip().octets()[1],
            0,
            10 + index as u8,
        );

        // Create container - let Docker auto-allocate host port to avoid TOCTOU race
        let config = Config {
            image: Some(image),
            labels: Some(self.labels.clone()),
            hostname: Some(container_name.clone()),
            exposed_ports: Some(HashMap::from([(
                format!("{}/tcp", ws_port),
                HashMap::new(),
            )])),
            host_config: Some(container_host_config(ws_port, options)),
            env: Some(vec![
                format!(
                    "RUST_LOG={}",
                    std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string())
                ),
                "RUST_BACKTRACE=1".to_string(),
                // Freenet defaults telemetry-enabled=true and reports to the
                // production collector (nova.locut.us:4318) unless told
                // otherwise. Docker NAT test peers are synthetic and must
                // never phone home to it (see Backend::Local's equivalent
                // FREENET_TELEMETRY_ENABLED=false in builder.rs, which this
                // container path was missing).
                "FREENET_TELEMETRY_ENABLED=false".to_string(),
            ]),
            cmd: Some(gateway_cmd(ws_port, network_port, gateway_ip, options)),
            ..Default::default()
        };

        let container_id = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: container_name.clone(),
                    ..Default::default()
                }),
                config,
            )
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!("Failed to create gateway container: {}", e))
            })?
            .id;

        self.containers.push(container_id.clone());

        // Connect to public network with specific IP
        self.docker
            .connect_network(
                public_network_id,
                bollard::network::ConnectNetworkOptions {
                    container: container_id.clone(),
                    endpoint_config: bollard::secret::EndpointSettings {
                        ipam_config: Some(bollard::secret::EndpointIpamConfig {
                            ipv4_address: Some(gateway_ip.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                },
            )
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!(
                    "Failed to connect gateway to network: {}",
                    e
                ))
            })?;

        // Copy binary and keys into container
        self.copy_binary_to_container(&container_id, binary_path)
            .await?;
        self.copy_file_to_container(&container_id, keypair_path, "/config/keypair.pem")
            .await?;
        self.copy_file_to_container(&container_id, public_key_path, "/config/public_key.pem")
            .await?;

        // Start container
        self.docker
            .start_container(&container_id, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to start gateway: {}", e)))?;

        let process = self.process(
            &container_id,
            &container_name,
            run_root.join(format!("gw{}", index)),
        );
        let host_ws_port = self.finish_start(&process, ws_port, None).await?;

        let info = DockerPeerInfo {
            container_id: container_id.clone(),
            container_name: container_name.clone(),
            private_ip: gateway_ip, // Gateways don't have private IP
            public_ip: gateway_ip,
            host_ws_port,
            network_port,
            is_gateway: true,
            nat_router_id: None,
        };

        self.peer_containers.insert(index, info.clone());

        tracing::info!(
            "Created gateway {} at {} (ws: localhost:{})",
            container_name,
            gateway_ip,
            host_ws_port
        );

        Ok((info, process))
    }

    /// The node in a container that has been started. Its log is saved in `data_dir`.
    fn process(&self, id: &str, name: &str, data_dir: PathBuf) -> DockerProcess {
        DockerProcess {
            docker: self.docker.clone(),
            container_id: id.to_string(),
            container_name: name.to_string(),
            local_log_cache: data_dir.join("peer.log"),
        }
    }

    /// Do what can only be done in a running container, and return the host port of the
    /// WebSocket API. If the node has exited by then, the error shows its log.
    async fn finish_start(
        &self,
        process: &DockerProcess,
        ws_port: u16,
        shell_command: Option<&str>,
    ) -> Result<u16> {
        let id = &process.container_id;
        let steps = async {
            self.apply_network_emulation(id, &process.container_name)
                .await?;
            // Docker chose the port when it started the container
            let host_ws_port = self.get_container_host_port(id, ws_port).await?;
            if let Some(command) = shell_command {
                self.exec_in_container(id, &["sh", "-c", command]).await?;
            }
            Ok(host_ws_port)
        };
        steps.await.map_err(|err| match process.state() {
            state @ ProcessState::Exited(_) => Error::PeerStartupFailed(exit_report(
                &process.container_name,
                &state,
                process.read_logs(),
            )),
            ProcessState::Running | ProcessState::Unknown(_) => err,
        })
    }

    /// Create a peer container behind NAT
    #[allow(clippy::too_many_arguments)]
    pub async fn create_peer(
        &mut self,
        index: usize,
        binary_path: &Path,
        keypair_path: &Path,
        public_key_path: &Path,
        gateways_toml_path: &Path,
        gateway_public_key_path: Option<&Path>,
        ws_port: u16,
        network_port: u16,
        run_root: &Path,
    ) -> Result<(DockerPeerInfo, DockerProcess)> {
        self.create_peer_with_options(
            index,
            binary_path,
            keypair_path,
            public_key_path,
            gateways_toml_path,
            gateway_public_key_path,
            ws_port,
            network_port,
            run_root,
            &ContainerOptions::default(),
        )
        .await
    }

    /// Like [`create_peer`](Self::create_peer), with per-container extra CLI
    /// arguments and `/etc/hosts` entries.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_peer_with_options(
        &mut self,
        index: usize,
        binary_path: &Path,
        keypair_path: &Path,
        public_key_path: &Path,
        gateways_toml_path: &Path,
        gateway_public_key_path: Option<&Path>,
        ws_port: u16,
        network_port: u16,
        run_root: &Path,
        options: &ContainerOptions,
    ) -> Result<(DockerPeerInfo, DockerProcess)> {
        let container_name = format!("{}-peer-{}", self.config.name_prefix, index);
        let image = self.ensure_base_image().await?;

        // Create NAT network for this peer
        let (nat_network_id, router_id, router_public_ip) = self.create_nat_network(index).await?;

        // Peer's private IP (behind NAT), in the subnet that create_nat_network settled on
        let private_subnet = self.private_subnets[&index];
        let private_ip = host_in(private_subnet, 2);

        // Create container - let Docker auto-allocate host port to avoid TOCTOU race
        let config = Config {
            image: Some(image),
            labels: Some(self.labels.clone()),
            hostname: Some(container_name.clone()),
            exposed_ports: Some(HashMap::from([(
                format!("{}/tcp", ws_port),
                HashMap::new(),
            )])),
            host_config: Some(container_host_config(ws_port, options)),
            env: Some(vec![
                format!(
                    "RUST_LOG={}",
                    std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string())
                ),
                "RUST_BACKTRACE=1".to_string(),
                // Freenet defaults telemetry-enabled=true and reports to the
                // production collector (nova.locut.us:4318) unless told
                // otherwise. Docker NAT test peers are synthetic and must
                // never phone home to it (see Backend::Local's equivalent
                // FREENET_TELEMETRY_ENABLED=false in builder.rs, which this
                // container path was missing).
                "FREENET_TELEMETRY_ENABLED=false".to_string(),
            ]),
            cmd: Some(peer_cmd(ws_port, network_port, options)),
            ..Default::default()
        };

        let container_id = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: container_name.clone(),
                    ..Default::default()
                }),
                config,
            )
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to create peer container: {}", e)))?
            .id;

        self.containers.push(container_id.clone());

        // Keep bridge network connected for Docker port forwarding to work (WebSocket access from host)
        // Connect to NAT private network for Freenet traffic
        self.docker
            .connect_network(
                &nat_network_id,
                bollard::network::ConnectNetworkOptions {
                    container: container_id.clone(),
                    endpoint_config: bollard::secret::EndpointSettings {
                        ipam_config: Some(bollard::secret::EndpointIpamConfig {
                            ipv4_address: Some(private_ip.to_string()),
                            ..Default::default()
                        }),
                        gateway: Some(host_in(private_subnet, 1).to_string()),
                        ..Default::default()
                    },
                },
            )
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!(
                    "Failed to connect peer to NAT network: {}",
                    e
                ))
            })?;

        // Copy binary and keys into container
        self.copy_binary_to_container(&container_id, binary_path)
            .await?;
        self.copy_file_to_container(&container_id, keypair_path, "/config/keypair.pem")
            .await?;
        self.copy_file_to_container(&container_id, public_key_path, "/config/public_key.pem")
            .await?;
        self.copy_file_to_container(&container_id, gateways_toml_path, "/config/gateways.toml")
            .await?;

        // Copy gateway public key if provided
        if let Some(gw_pubkey_path) = gateway_public_key_path {
            self.copy_file_to_container(&container_id, gw_pubkey_path, "/config/gw_public_key.pem")
                .await?;
        }

        // Start container
        self.docker
            .start_container(&container_id, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to start peer: {}", e)))?;

        let process = self.process(
            &container_id,
            &container_name,
            run_root.join(format!("peer{}", index)),
        );
        // Configure routing: traffic to public network goes through NAT router
        // Keep default route via bridge for Docker port forwarding (WebSocket access from host)
        let router_gateway = host_in(private_subnet, 254);
        let public_subnet = self.config.public_subnet;
        let add_route = format!("ip route add {} via {}", public_subnet, router_gateway);
        let host_ws_port = self
            .finish_start(&process, ws_port, Some(&add_route))
            .await?;

        let info = DockerPeerInfo {
            container_id: container_id.clone(),
            container_name: container_name.clone(),
            private_ip,
            public_ip: router_public_ip,
            host_ws_port,
            network_port,
            is_gateway: false,
            nat_router_id: Some(router_id),
        };

        self.peer_containers.insert(index, info.clone());

        tracing::info!(
            "Created peer {} at {} behind NAT {} (ws: localhost:{})",
            container_name,
            private_ip,
            router_public_ip,
            host_ws_port
        );

        Ok((info, process))
    }

    /// Copy a file into a container (public version)
    pub async fn copy_file_to_container_pub(
        &self,
        container_id: &str,
        local_path: &Path,
        container_path: &str,
    ) -> Result<()> {
        self.copy_file_to_container(container_id, local_path, container_path)
            .await
    }

    /// Copy a file into a container
    async fn copy_file_to_container(
        &self,
        container_id: &str,
        local_path: &Path,
        container_path: &str,
    ) -> Result<()> {
        let file_data = std::fs::read(local_path)?;
        let file_name = Path::new(container_path)
            .file_name()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Invalid container path")))?
            .to_str()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Invalid file name")))?;

        let dir_path = Path::new(container_path)
            .parent()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Invalid container path")))?
            .to_str()
            .ok_or_else(|| Error::Other(anyhow::anyhow!("Invalid directory path")))?;

        // Create tar archive
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path(file_name)?;
        header.set_size(file_data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder.append(&header, file_data.as_slice())?;
        let tar_data = tar_builder.into_inner()?;

        self.docker
            .upload_to_container(
                container_id,
                Some(UploadToContainerOptions {
                    path: dir_path,
                    ..Default::default()
                }),
                tar_data.into(),
            )
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to copy file: {}", e)))?;

        Ok(())
    }

    /// Execute a command in a container
    async fn exec_in_container(&self, container_id: &str, cmd: &[&str]) -> Result<String> {
        let exec = self
            .docker
            .create_exec(
                container_id,
                CreateExecOptions {
                    cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to create exec: {}", e)))?;

        let output = self
            .docker
            .start_exec(&exec.id, None)
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("Failed to start exec: {}", e)))?;

        let mut result = String::new();
        if let StartExecResults::Attached { mut output, .. } = output {
            while let Some(Ok(msg)) = output.next().await {
                match msg {
                    LogOutput::StdOut { message } | LogOutput::StdErr { message } => {
                        result.push_str(&String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }
        }

        Ok(result)
    }

    /// Apply network emulation (latency, jitter, packet loss) to a container using tc netem.
    ///
    /// This requires NET_ADMIN capability and iproute2 installed in the container.
    /// The emulation is applied to the eth0 interface (primary network interface).
    async fn apply_network_emulation(
        &self,
        container_id: &str,
        container_name: &str,
    ) -> Result<()> {
        let Some(ref emulation) = self.config.network_emulation else {
            return Ok(());
        };

        // Skip if no emulation configured
        if emulation.delay_ms == 0 && emulation.loss_percent == 0.0 {
            return Ok(());
        }

        // Build tc netem command
        // tc qdisc add dev eth0 root netem delay 100ms 20ms loss 1% 25%
        let mut tc_args = vec!["tc", "qdisc", "add", "dev", "eth0", "root", "netem"];

        let delay_str;
        let jitter_str;
        let loss_str;
        let correlation_str;

        // Add delay if configured
        if emulation.delay_ms > 0 {
            delay_str = format!("{}ms", emulation.delay_ms);
            tc_args.push("delay");
            tc_args.push(&delay_str);

            if emulation.jitter_ms > 0 {
                jitter_str = format!("{}ms", emulation.jitter_ms);
                tc_args.push(&jitter_str);
            }
        }

        // Add packet loss if configured
        if emulation.loss_percent > 0.0 {
            loss_str = format!("{:.2}%", emulation.loss_percent);
            tc_args.push("loss");
            tc_args.push(&loss_str);

            if emulation.loss_correlation > 0.0 {
                correlation_str = format!("{:.0}%", emulation.loss_correlation);
                tc_args.push(&correlation_str);
            }
        }

        tracing::info!(
            "Applying network emulation to {}: delay={}ms±{}ms, loss={:.2}%",
            container_name,
            emulation.delay_ms,
            emulation.jitter_ms,
            emulation.loss_percent
        );

        let output = self.exec_in_container(container_id, &tc_args).await?;

        if !output.is_empty() && output.contains("Error") {
            tracing::warn!(
                "Network emulation may have failed for {}: {}",
                container_name,
                output.trim()
            );
        } else {
            tracing::debug!(
                "Network emulation applied to {}: {:?}",
                container_name,
                tc_args
            );
        }

        Ok(())
    }

    /// Clean up all Docker resources created by this backend
    pub async fn cleanup(&mut self) -> Result<()> {
        tracing::info!("Cleaning up Docker NAT resources...");

        // Stop and remove containers
        for container_id in self.containers.drain(..) {
            let _ = self
                .docker
                .stop_container(&container_id, Some(StopContainerOptions { t: 2 }))
                .await;
            let _ = self
                .docker
                .remove_container(
                    &container_id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
        }

        // Remove networks
        for network_id in self.networks.drain(..) {
            let _ = self.docker.remove_network(&network_id).await;
        }

        self.peer_containers.clear();
        self.private_subnets.clear();
        self.public_network_id = None;

        Ok(())
    }

    /// Get peer info by index
    pub fn get_peer_info(&self, index: usize) -> Option<&DockerPeerInfo> {
        self.peer_containers.get(&index)
    }

    /// Dump iptables NAT rules and packet counters from all NAT routers
    ///
    /// Returns a map of peer_index -> iptables output showing:
    /// - NAT table rules with packet/byte counters
    /// - FORWARD chain counters
    pub async fn dump_iptables_counters(&self) -> Result<std::collections::HashMap<usize, String>> {
        let mut results = std::collections::HashMap::new();

        for (&peer_index, peer_info) in &self.peer_containers {
            if let Some(router_id) = &peer_info.nat_router_id {
                let mut output = String::new();

                // Get NAT table with counters
                output.push_str("=== NAT table ===\n");
                match self
                    .exec_in_container(router_id, &["iptables", "-t", "nat", "-nvL"])
                    .await
                {
                    Ok(s) => output.push_str(&s),
                    Err(e) => output.push_str(&format!("Error: {}\n", e)),
                }

                // Get FORWARD chain with counters
                output.push_str("\n=== FORWARD chain ===\n");
                match self
                    .exec_in_container(router_id, &["iptables", "-nvL", "FORWARD"])
                    .await
                {
                    Ok(s) => output.push_str(&s),
                    Err(e) => output.push_str(&format!("Error: {}\n", e)),
                }

                results.insert(peer_index, output);
            }
        }

        Ok(results)
    }

    /// Dump conntrack table from all NAT routers
    ///
    /// Shows active NAT connection tracking entries for UDP traffic.
    /// Note: Installs conntrack-tools if not present (adds ~2s per router first time).
    pub async fn dump_conntrack_table(&self) -> Result<std::collections::HashMap<usize, String>> {
        let mut results = std::collections::HashMap::new();

        for (&peer_index, peer_info) in &self.peer_containers {
            if let Some(router_id) = &peer_info.nat_router_id {
                // Install conntrack-tools if needed
                let _ = self
                    .exec_in_container(router_id, &["apk", "add", "--no-cache", "conntrack-tools"])
                    .await;

                // Get conntrack entries for UDP
                match self
                    .exec_in_container(router_id, &["conntrack", "-L", "-p", "udp"])
                    .await
                {
                    Ok(s) if s.trim().is_empty() => {
                        results.insert(peer_index, "(no UDP conntrack entries)".to_string());
                    }
                    Ok(s) => {
                        results.insert(peer_index, s);
                    }
                    Err(e) => {
                        results.insert(peer_index, format!("Error: {}", e));
                    }
                }
            }
        }

        Ok(results)
    }

    /// Dump routing tables from all peer containers
    ///
    /// Shows the ip route table for each peer, useful for debugging NAT connectivity.
    pub async fn dump_peer_routes(&self) -> Result<std::collections::HashMap<usize, String>> {
        let mut results = std::collections::HashMap::new();

        for (&peer_index, peer_info) in &self.peer_containers {
            if peer_info.nat_router_id.is_some() {
                // Get route table from the peer container
                match self
                    .exec_in_container(&peer_info.container_id, &["ip", "route"])
                    .await
                {
                    Ok(s) => {
                        results.insert(peer_index, s);
                    }
                    Err(e) => {
                        results.insert(peer_index, format!("Error: {}", e));
                    }
                }
            }
        }

        Ok(results)
    }

    /// Get the host port allocated by Docker for a container's exposed port.
    ///
    /// This is used after starting a container to discover which host port Docker
    /// auto-allocated when we specified `host_port: None` in the port binding.
    /// This approach avoids TOCTOU race conditions that can occur when pre-allocating
    /// ports on the host and then trying to bind them in Docker.
    async fn get_container_host_port(
        &self,
        container_id: &str,
        container_port: u16,
    ) -> Result<u16> {
        let info = self
            .docker
            .inspect_container(container_id, None)
            .await
            .map_err(|e| {
                Error::Other(anyhow::anyhow!(
                    "Failed to inspect container for port allocation: {}",
                    e
                ))
            })?;

        let port_key = format!("{}/tcp", container_port);

        let host_port = info
            .network_settings
            .and_then(|ns| ns.ports)
            .and_then(|ports| ports.get(&port_key).cloned())
            .flatten()
            .and_then(|bindings| bindings.first().cloned())
            .and_then(|binding| binding.host_port)
            .and_then(|port_str| port_str.parse::<u16>().ok())
            .ok_or_else(|| {
                Error::Other(anyhow::anyhow!(
                    "Failed to get allocated host port for container {} port {}",
                    container_id,
                    container_port
                ))
            })?;

        Ok(host_port)
    }
}

impl Drop for DockerNatBackend {
    fn drop(&mut self) {
        if self.config.cleanup_on_drop {
            tracing::info!("Cleaning up Docker NAT backend resources...");

            // Use blocking approach to ensure cleanup completes before drop finishes
            let docker = self.docker.clone();
            let containers = std::mem::take(&mut self.containers);
            let networks = std::mem::take(&mut self.networks);

            // Block until cleanup completes - important for ensuring resources are freed
            // even on panic or ctrl-c.
            let cleanup = async {
                // Stop and remove containers in parallel for faster cleanup
                let container_futures = containers.into_iter().map(|container_id| {
                    let docker = docker.clone();
                    async move {
                        if let Err(e) = docker
                            .stop_container(&container_id, Some(StopContainerOptions { t: 2 }))
                            .await
                        {
                            tracing::debug!("Failed to stop container {}: {}", container_id, e);
                        }
                        if let Err(e) = docker
                            .remove_container(
                                &container_id,
                                Some(RemoveContainerOptions {
                                    force: true,
                                    ..Default::default()
                                }),
                            )
                            .await
                        {
                            tracing::debug!("Failed to remove container {}: {}", container_id, e);
                        }
                    }
                });

                // Wait for all containers to be cleaned up
                futures::future::join_all(container_futures).await;

                // Then remove networks (must happen after containers are disconnected)
                for network_id in networks {
                    if let Err(e) = docker.remove_network(&network_id).await {
                        tracing::debug!("Failed to remove network {}: {}", network_id, e);
                    }
                }

                tracing::info!("Docker NAT backend cleanup complete");
            };

            wait_for(cleanup);
        }
    }
}

#[cfg(test)]
mod container_options_tests {
    use super::*;

    fn opts(args: &[&str], hosts: &[&str]) -> ContainerOptions {
        ContainerOptions {
            extra_args: args.iter().map(|s| s.to_string()).collect(),
            extra_hosts: hosts.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn gateway_cmd_appends_extra_args_last() {
        let cmd = gateway_cmd(
            9000,
            31337,
            Ipv4Addr::new(172, 20, 0, 10),
            &opts(&["--x", "1"], &[]),
        );
        assert!(cmd.contains(&"--is-gateway".to_string()));
        assert_eq!(&cmd[cmd.len() - 2..], ["--x", "1"]);
    }

    #[test]
    fn peer_cmd_appends_extra_args_last() {
        let cmd = peer_cmd(9000, 31337, &opts(&["--y"], &[]));
        assert!(!cmd.contains(&"--is-gateway".to_string()));
        assert_eq!(cmd.last().map(String::as_str), Some("--y"));
    }

    #[test]
    fn cmds_match_golden_vectors_without_options() {
        let gw = gateway_cmd(9000, 31337, Ipv4Addr::new(172, 20, 0, 10), &opts(&[], &[]));
        assert_eq!(
            gw,
            [
                "/app/freenet",
                "network",
                "--data-dir",
                "/data",
                "--config-dir",
                "/config",
                "--ws-api-address",
                "0.0.0.0",
                "--ws-api-port",
                "9000",
                "--network-address",
                "0.0.0.0",
                "--network-port",
                "31337",
                "--public-network-address",
                "172.20.0.10",
                "--public-network-port",
                "31337",
                "--is-gateway",
                "--skip-load-from-network",
                "--transport-keypair",
                "/config/keypair.pem",
            ]
        );
        let peer = peer_cmd(9000, 31337, &opts(&[], &[]));
        assert_eq!(
            peer,
            [
                "/app/freenet",
                "network",
                "--data-dir",
                "/data",
                "--config-dir",
                "/config",
                "--ws-api-address",
                "0.0.0.0",
                "--ws-api-port",
                "9000",
                "--network-address",
                "0.0.0.0",
                "--network-port",
                "31337",
                "--skip-load-from-network",
                "--transport-keypair",
                "/config/keypair.pem",
            ]
        );
    }

    #[test]
    fn host_config_carries_extra_hosts_and_ports() {
        let hc = container_host_config(9000, &opts(&[], &["github.com:127.0.0.1"]));
        assert_eq!(
            hc.extra_hosts,
            Some(vec!["github.com:127.0.0.1".to_string()])
        );
        assert!(hc.port_bindings.unwrap().contains_key("9000/tcp"));
        assert_eq!(hc.cap_add, Some(vec!["NET_ADMIN".to_string()]));
        assert_eq!(
            container_host_config(9000, &opts(&[], &[])).extra_hosts,
            None
        );
    }

    #[test]
    fn extra_hosts_none_when_empty() {
        assert_eq!(ContainerOptions::default().host_config_extra_hosts(), None);
    }

    #[test]
    fn extra_hosts_passed_through() {
        let opts = ContainerOptions {
            extra_args: vec![],
            extra_hosts: vec!["github.com:127.0.0.1".into()],
        };
        assert_eq!(
            opts.host_config_extra_hosts(),
            Some(vec!["github.com:127.0.0.1".to_string()])
        );
    }
}

#[cfg(test)]
mod shared_host_tests {
    use super::*;
    use crate::run_lock::RunLock;

    const NOW: i64 = 1_800_000_000;
    const MINUTE_AGO: Option<i64> = Some(NOW - 60);
    const DAY_AGO: Option<i64> = Some(NOW - 24 * 60 * 60);

    /// A run directory that is removed at the end of the test.
    struct RunDir(PathBuf);

    impl RunDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ftn-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            RunDir(dir)
        }
    }

    impl Drop for RunDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn labels(lock_path: &Path) -> HashMap<String, String> {
        HashMap::from([(
            OWNER_LOCK_LABEL.to_string(),
            lock_path.display().to_string(),
        )])
    }

    #[test]
    fn resources_of_a_live_run_are_kept_and_those_of_an_ended_run_are_not() {
        let dir = RunDir::new("abandoned");
        let lock = RunLock::acquire(&dir.0).unwrap();
        let labels = labels(lock.path());
        assert!(!is_abandoned(Some(&labels), MINUTE_AGO, NOW));
        assert!(!is_abandoned(Some(&labels), DAY_AGO, NOW));
        drop(lock);
        assert!(is_abandoned(Some(&labels), MINUTE_AGO, NOW));
        assert!(is_abandoned(Some(&labels), None, NOW));
    }

    #[test]
    fn resources_without_a_readable_lock_are_kept_until_they_are_old() {
        let gone = labels(Path::new("/nonexistent/owner.lock"));
        for labels in [None, Some(&HashMap::new()), Some(&gone)] {
            assert!(!is_abandoned(labels, MINUTE_AGO, NOW));
            assert!(is_abandoned(labels, DAY_AGO, NOW));
            assert!(!is_abandoned(labels, None, NOW));
            assert!(!is_abandoned(labels, Some(NOW + 60), NOW));
        }
    }

    #[test]
    fn network_creation_time_is_understood() {
        assert_eq!(unix_time("2027-01-15T02:00:00.123456789-06:00"), Some(NOW));
        assert_eq!(unix_time(""), None);
    }

    #[test]
    fn private_subnets_stay_in_private_ranges() {
        let ten = default_private_subnet(Ipv4Addr::new(10, 250, 0, 0), 7);
        assert_eq!(ten.to_string(), "10.1.0.0/24");
        assert_eq!(host_in(ten, 254), Ipv4Addr::new(10, 1, 0, 254));
        let home = default_private_subnet(Ipv4Addr::new(192, 168, 0, 0), 7);
        assert_eq!(home.to_string(), "192.168.7.0/24");
        for _ in 0..2000 {
            let other = other_private_subnet(ten);
            assert_eq!((other.ip().octets()[0], other.prefix()), (10, 24));
            let other = other_private_subnet(home);
            assert_ne!(other, home);
            assert_eq!(other.ip().octets()[..2], [192, 168]);
        }
    }

    #[test]
    fn only_an_ended_container_counts_as_exited() {
        let state = |status, exit_code| {
            process_state(ContainerState {
                status,
                exit_code,
                ..Default::default()
            })
        };
        // Docker reports exit code 0 for a container that has not ended.
        assert_eq!(
            state(Some(ContainerStateStatusEnum::RUNNING), Some(0)),
            ProcessState::Running
        );
        assert_eq!(
            state(Some(ContainerStateStatusEnum::EXITED), Some(42)),
            ProcessState::Exited("exit status: 42".to_string())
        );
        for status in [Some(ContainerStateStatusEnum::PAUSED), None] {
            assert!(matches!(state(status, Some(0)), ProcessState::Unknown(_)));
        }
    }

    /// How many containers and networks carry the label of this lock file.
    async fn count_labelled(docker: &Docker, lock_path: &Path) -> (usize, usize) {
        let label = format!("{OWNER_LOCK_LABEL}={}", lock_path.display());
        let filters = HashMap::from([("label".to_string(), vec![label])]);
        let containers = docker
            .list_containers(Some(bollard::container::ListContainersOptions {
                all: true,
                filters: filters.clone(),
                ..Default::default()
            }))
            .await
            .unwrap();
        let networks = docker
            .list_networks(Some(bollard::network::ListNetworksOptions { filters }))
            .await
            .unwrap();
        (containers.len(), networks.len())
    }

    /// Start a peer that runs a script instead of freenet, and return its address.
    async fn start_fake_peer(backend: &mut DockerNatBackend, dir: &Path) -> DockerPeerInfo {
        let file = dir.join("fake-freenet");
        std::fs::write(&file, "#!/bin/sh\nexec sleep 600\n").unwrap();
        let (info, process) = backend
            .create_peer(3, &file, &file, &file, &file, None, 9000, 31337, dir)
            .await
            .unwrap();
        // Dropping the process would stop the container.
        std::mem::forget(process);
        info
    }

    /// Run with `cargo test --lib -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs Docker"]
    async fn peer_works_on_another_subnet_when_the_first_is_in_use() {
        let dir = RunDir::new("subnet");
        let first_config = DockerNatConfig::default();
        let second_config = DockerNatConfig {
            name_prefix: format!("{}-second", first_config.name_prefix),
            ..first_config.clone()
        };
        let mut first = DockerNatBackend::new(first_config).await.unwrap();
        let mut second = DockerNatBackend::new(second_config).await.unwrap();
        let name = format!("{}-nat-3", first.config.name_prefix);
        let (_, taken) = first.create_private_network(&name, 3).await.unwrap();

        second.create_public_network().await.unwrap();
        let peer = start_fake_peer(&mut second, &dir.0).await;

        let subnet = second.private_subnets[&3];
        assert_ne!(subnet, taken);
        assert_eq!(peer.private_ip, host_in(subnet, 2));
        let routes = second.dump_peer_routes().await.unwrap();
        let route = format!("via {}", host_in(subnet, 254));
        assert!(routes[&3].contains(&route), "{route} not in {routes:?}");
        let router = second.dump_iptables_counters().await.unwrap();
        assert!(router[&3].contains("SNAT"), "{router:?}");
    }

    /// Run with `cargo test --lib -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs Docker"]
    async fn starting_a_run_removes_only_what_ended_runs_left() {
        let dir = RunDir::new("docker-cleanup");
        let lock = RunLock::acquire(&dir.0).unwrap();
        let path = lock.path().to_path_buf();
        let mut run = DockerNatBackend::new_for_run(DockerNatConfig::default(), &path)
            .await
            .unwrap();
        run.create_public_network().await.unwrap();
        start_fake_peer(&mut run, &dir.0).await;
        let file = dir.0.join("fake-freenet");
        let (_, mut gateway) = run
            .create_gateway(0, &file, &file, &file, 9000, 31337, &dir.0)
            .await
            .unwrap();
        assert_eq!(gateway.state(), ProcessState::Running);
        gateway.kill().unwrap();
        // `sleep` ignores the request to stop, so Docker kills it with signal 9.
        let killed = ProcessState::Exited("exit status: 137".to_string());
        assert_eq!(gateway.state(), killed);
        std::mem::forget(gateway);
        // Gateway, router and peer; public and private network.
        assert_eq!(count_labelled(&run.docker, &path).await, (3, 2));

        DockerNatBackend::new(DockerNatConfig::default())
            .await
            .unwrap();
        assert_eq!(count_labelled(&run.docker, &path).await, (3, 2));

        drop(lock);
        DockerNatBackend::new(DockerNatConfig::default())
            .await
            .unwrap();
        assert_eq!(count_labelled(&run.docker, &path).await, (0, 0));
    }
}
