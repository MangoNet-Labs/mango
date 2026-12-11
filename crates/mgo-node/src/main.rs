// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

use clap::{ArgGroup, Parser};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::sleep;
use tracing::{error, info};

use mango_common::sync::async_once_cell::AsyncOnceCell;
use mgo_config::node::RunWithRange;
use mgo_config::{Config, NodeConfig};
use mgo_core::runtime::MgoRuntimes;
use mgo_node::metrics;
use mgo_protocol_config::SupportedProtocolVersions;
use mgo_telemetry::send_telemetry_event;
use mgo_types::committee::EpochId;
use mgo_types::messages_checkpoint::CheckpointSequenceNumber;
use mgo_types::multiaddr::Multiaddr;

const GIT_REVISION: &str = {
    if let Some(revision) = option_env!("GIT_REVISION") {
        revision
    } else {
        let version = git_version::git_version!(
            args = ["--always", "--abbrev=12", "--dirty", "--exclude", "*"],
            fallback = "2.34.1"
        );

        if version.is_empty() {
            panic!("unable to query git revision");
        }
        version
    }
};
const VERSION: &str = const_str::concat!(env!("CARGO_PKG_VERSION"), "-", GIT_REVISION);

#[derive(Parser)]
#[clap(rename_all = "kebab-case")]
#[clap(name = env!("CARGO_BIN_NAME"))]
#[clap(version = VERSION)]
#[clap(group(ArgGroup::new("exclusive").required(false)))]
struct Args {
    #[clap(long)]
    pub config_path: PathBuf,

    #[clap(long, help = "Specify address to listen on")]
    listen_address: Option<Multiaddr>,

    #[clap(long, group = "exclusive")]
    run_with_range_epoch: Option<EpochId>,

    #[clap(long, group = "exclusive")]
    run_with_range_checkpoint: Option<CheckpointSequenceNumber>,

    #[cfg(all(feature = "mldsa65-poc", not(msim)))]
    #[clap(long, requires = "experimental_local_genesis")]
    experimental_local_pq: bool,

    #[cfg(all(feature = "mldsa65-poc", not(msim)))]
    #[clap(long, requires = "experimental_local_pq")]
    experimental_local_genesis: Option<String>,

    #[cfg(all(feature = "mldsa65-poc", not(msim)))]
    #[clap(long, requires = "experimental_local_pq", value_parser = clap::value_parser!(u64).range(3..=5))]
    experimental_local_max_protocol: Option<u64>,

    #[cfg(all(feature = "mldsa65-poc", not(msim)))]
    #[clap(long, requires = "experimental_local_pq")]
    experimental_local_guest_ip: Option<std::net::Ipv4Addr>,
}

#[cfg(all(feature = "mldsa65-poc", not(msim)))]
mod local_vm_lab;

fn main() -> anyhow::Result<()> {
    // Ensure that a validator never calls get_for_min_version/get_for_max_version_UNSAFE.
    // TODO: re-enable after we figure out how to eliminate crashes in prod because of this.
    // ProtocolConfig::poison_get_for_min_version();

    move_vm_profiler::gas_profiler_feature_enabled! {
        panic!("Cannot run the mgo-node binary with gas-profiler feature enabled");
    }

    let args = Args::parse();
    let mut config = NodeConfig::load(&args.config_path).unwrap();
    assert!(
        config.supported_protocol_versions.is_none(),
        "supported_protocol_versions cannot be read from the config file"
    );
    config.supported_protocol_versions = Some(SupportedProtocolVersions::SYSTEM_DEFAULT);
    if let Some(listen_address) = &args.listen_address {
        config.network_address = listen_address.clone();
    }
    #[cfg(all(feature = "mldsa65-poc", not(msim)))]
    let local_pq = local_pq_lab::configure(&args, &mut config)?;
    #[cfg(not(all(feature = "mldsa65-poc", not(msim))))]
    let local_pq = false;

    // match run_with_range args
    // this means that we always modify the config used to start the node
    // for run_with_range. i.e if this is set in the config, it is ignored. only the cli args
    // enable/disable run_with_range
    match (args.run_with_range_epoch, args.run_with_range_checkpoint) {
        (None, Some(checkpoint)) => {
            config.run_with_range = Some(RunWithRange::Checkpoint(checkpoint))
        }
        (Some(epoch), None) => config.run_with_range = Some(RunWithRange::Epoch(epoch)),
        _ => config.run_with_range = None,
    };

    let runtimes = MgoRuntimes::new(&config);
    let metrics_rt = runtimes.metrics.enter();
    let registry_service = mango_metrics::start_prometheus_server(config.metrics_address);
    let prometheus_registry = registry_service.default_registry();

    // Initialize logging
    let telemetry_config = telemetry_subscribers::TelemetryConfig::new();
    let telemetry_config = if local_pq {
        telemetry_config.with_log_level("info")
    } else {
        telemetry_config.with_env()
    };
    let (_guard, filter_handle) = telemetry_config
        .with_prom_registry(&prometheus_registry)
        .init();

    drop(metrics_rt);

    info!("Mgo Node version: {VERSION}");
    info!(
        "Supported protocol versions: {:?}",
        config.supported_protocol_versions
    );

    info!(
        "Started Prometheus HTTP endpoint at {}",
        config.metrics_address
    );

    if !local_pq {
        let _enter = runtimes.metrics.enter();
        metrics::start_metrics_push_task(&config, registry_service.clone());
    }

    let is_validator = config.consensus_config().is_some();

    let admin_interface_port = config.admin_interface_port;

    // Run node in a separate runtime so that admin/monitoring functions continue to work
    // if it deadlocks.
    let node_once_cell = Arc::new(AsyncOnceCell::<Arc<mgo_node::MgoNode>>::new());
    let node_once_cell_clone = node_once_cell.clone();
    let rpc_runtime = runtimes.json_rpc.handle().clone();

    // let mgo-node signal main to shutdown runtimes
    let (runtime_shutdown_tx, runtime_shutdown_rx) = broadcast::channel::<()>(1);

    runtimes.mgo_node.spawn(async move {
        match mgo_node::MgoNode::start_async(&config, registry_service, Some(rpc_runtime)).await {
            Ok(mgo_node) => node_once_cell_clone
                .set(mgo_node)
                .expect("Failed to set node in AsyncOnceCell"),

            Err(e) => {
                error!("Failed to start node: {e:?}");
                std::process::exit(1);
            }
        }

        // get node, subscribe to shutdown channel
        let node = node_once_cell_clone.get().await;
        let mut shutdown_rx = node.subscribe_to_shutdown_channel();

        // when we get a shutdown signal from mgo-node, forward it on to the runtime_shutdown_channel here in
        // main to signal runtimes to all shutdown.
        tokio::select! {
           _ = shutdown_rx.recv() => {
                runtime_shutdown_tx.send(()).expect("failed to forward shutdown signal from mgo-node to mgo-node main");
            }
        }
        // TODO: Do we want to provide a way for the node to gracefully shutdown?
        loop {
            tokio::time::sleep(Duration::from_secs(1000)).await;
        }
    });

    let node_once_cell_clone = node_once_cell.clone();
    runtimes.metrics.spawn(async move {
        let node = node_once_cell_clone.get().await;
        let chain_identifier = match node.state().get_chain_identifier() {
            Some(chain_identifier) => chain_identifier.to_string(),
            None => "unknown".to_string(),
        };

        info!("Mgo chain identifier: {chain_identifier}");
        prometheus_registry
            .register(mango_metrics::uptime_metric(
                if is_validator {
                    "validator"
                } else {
                    "fullnode"
                },
                VERSION,
                chain_identifier.as_str(),
            ))
            .unwrap();

        mgo_node::admin::run_admin_server(node, admin_interface_port, filter_handle).await
    });

    if !local_pq {
        runtimes.metrics.spawn(async move {
            let node = node_once_cell.get().await;
            let state = node.state();
            loop {
                send_telemetry_event(state.clone(), is_validator).await;
                sleep(Duration::from_secs(3600)).await;
            }
        });
    }

    // wait for SIGINT on the main thread
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(wait_termination(runtime_shutdown_rx));

    // Drop and wait all runtimes on main thread
    drop(runtimes);
    Ok(())
}

#[cfg(not(unix))]
async fn wait_termination(mut shutdown_rx: tokio::sync::broadcast::Receiver<()>) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = shutdown_rx.recv() => {},
    }
}

#[cfg(unix)]
async fn wait_termination(mut shutdown_rx: tokio::sync::broadcast::Receiver<()>) {
    use futures::FutureExt;
    use tokio::signal::unix::*;

    let sigint = tokio::signal::ctrl_c().boxed();
    let mut sigterm = signal(SignalKind::terminate()).unwrap();
    let sigterm_recv = sigterm.recv().boxed();
    let shutdown_recv = shutdown_rx.recv().boxed();

    tokio::select! {
        _ = sigint => {},
        _ = sigterm_recv => {},
        _ = shutdown_recv => {},
    }
}

#[cfg(all(feature = "mldsa65-poc", not(msim)))]
mod local_pq_lab {
    use super::*;
    use anyhow::{ensure, Context};
    use fastcrypto::encoding::{Encoding, Hex};
    use mgo_protocol_config::{Chain, ProtocolVersion};
    use mgo_types::digests::ChainIdentifier;
    use mgo_types::mgo_system_state::MgoSystemStateTrait;
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::{Component, Path};

    pub(super) fn configure(args: &Args, config: &mut NodeConfig) -> anyhow::Result<bool> {
        if !args.experimental_local_pq {
            return Ok(false);
        }
        ensure!(
            std::env::var_os("MGO_PROTOCOL_CONFIG_CHAIN_OVERRIDE").is_none(),
            "local PQ mode does not permit a chain override"
        );
        if let Some(ip) = args.experimental_local_guest_ip {
            local_vm_lab::validate_namespace(ip)?;
            ensure!(
                (ip == local_vm_lab::FULLNODE_IP) == config.consensus_config.is_none(),
                "guest IP does not match the configured validator or fullnode role"
            );
        } else {
            validate_network_namespace()?;
        }
        let expected_digest = parse_digest(
            args.experimental_local_genesis
                .as_deref()
                .context("local PQ mode requires an explicit genesis digest")?,
        )?;
        let max = args
            .experimental_local_max_protocol
            .unwrap_or(ProtocolVersion::LOCAL_MLDSA65_V1.as_u64());
        ensure!((3..=5).contains(&max), "invalid local protocol maximum");
        let genesis = config.genesis()?;
        let checkpoint = genesis.checkpoint();
        let chain_id = ChainIdentifier::from(*checkpoint.digest());
        ensure!(
            chain_id.as_bytes() == &expected_digest,
            "local genesis digest does not match the explicit expected digest"
        );
        ensure!(
            chain_id.chain() == Chain::Unknown,
            "local PQ mode requires a synthetic chain"
        );
        let system_state = genesis.mgo_system_object();
        ensure!(
            checkpoint.epoch == 0 && checkpoint.sequence_number == 0 && system_state.epoch() == 0,
            "local PQ mode requires an epoch-zero genesis checkpoint"
        );
        ensure!(
            (3..=max).contains(&system_state.protocol_version()),
            "local genesis protocol is outside the explicit local range"
        );
        let validators = genesis.validator_set_for_tooling();
        ensure!(
            validators.len() == 4,
            "local PQ mode requires exactly four synthetic validators"
        );
        let mut genesis_ips = BTreeSet::new();
        for validator in validators {
            let metadata = validator.verified_metadata();
            let current = [
                (&metadata.net_address, Transport::Tcp),
                (&metadata.p2p_address, Transport::Udp),
                (&metadata.primary_address, Transport::Udp),
                (&metadata.worker_address, Transport::Udp),
            ];
            let next = [
                (metadata.next_epoch_net_address.as_ref(), Transport::Tcp),
                (metadata.next_epoch_p2p_address.as_ref(), Transport::Udp),
                (metadata.next_epoch_primary_address.as_ref(), Transport::Udp),
                (metadata.next_epoch_worker_address.as_ref(), Transport::Udp),
            ];
            if args.experimental_local_guest_ip.is_some() {
                let validator_ip = guest_peer_ip(&metadata.net_address, Transport::Tcp)?;
                ensure!(
                    validator_ip != local_vm_lab::FULLNODE_IP && genesis_ips.insert(validator_ip),
                    "genesis must assign distinct validator guest IPs"
                );
                for (address, transport) in
                    current.into_iter().chain(next.into_iter().filter_map(
                        |(address, transport)| address.map(|address| (address, transport)),
                    ))
                {
                    ensure!(
                        guest_peer_ip(address, transport)? == validator_ip,
                        "validator endpoints must stay on their assigned guest IP"
                    );
                }
            } else {
                for (address, _) in current {
                    validate_loopback_multiaddr(address, "genesis validator endpoint")?;
                }
                for (address, _) in next {
                    if let Some(address) = address {
                        validate_loopback_multiaddr(address, "next-epoch validator endpoint")?;
                    }
                }
            }
        }
        validate_config(config, args.experimental_local_guest_ip)?;
        bind_lab_databases(config, &expected_digest)?;
        config.zklogin_oauth_providers.clear();
        config.supported_protocol_versions = Some(SupportedProtocolVersions {
            min: ProtocolVersion::MIN,
            max: ProtocolVersion::new(max),
        });
        Ok(true)
    }

    fn parse_digest(value: &str) -> anyhow::Result<[u8; 32]> {
        ensure!(
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "local genesis digest must contain exactly 64 hexadecimal characters"
        );
        Hex::decode(value)
            .map_err(|_| anyhow::anyhow!("invalid local genesis digest"))?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid local genesis digest length"))
    }

    fn validate_config(config: &NodeConfig, guest_ip: Option<Ipv4Addr>) -> anyhow::Result<()> {
        let listener = |address, label| validate_listener(address, label, guest_ip);
        let multiaddr_listener = |address: &Multiaddr, label, expected| {
            let (socket, transport) = parse_numeric_multiaddr(address, label)?;
            ensure!(
                guest_ip.is_none() || transport == expected,
                "{label} uses the wrong transport for the guest endpoint"
            );
            listener(socket, label)
        };
        multiaddr_listener(
            &config.network_address,
            "validator network endpoint",
            Transport::Tcp,
        )?;
        listener(config.json_rpc_address, "JSON-RPC endpoint")?;
        listener(config.metrics_address, "metrics endpoint")?;
        ensure!(
            config.admin_interface_port != 0,
            "local admin port must be nonzero"
        );
        listener(config.p2p_config.listen_address, "P2P listener")?;
        if let Some(address) = &config.p2p_config.external_address {
            if let Some(ip) = guest_ip {
                ensure!(
                    guest_peer_ip(address, Transport::Udp)? == ip,
                    "P2P advertised endpoint must use this guest's assigned IP"
                );
            } else {
                validate_loopback_multiaddr(address, "P2P advertised endpoint")?;
            }
        }
        let peer_endpoint = |address: &Multiaddr, label| {
            if guest_ip.is_some() {
                guest_peer_ip(address, Transport::Udp).map(|_| ())
            } else {
                validate_loopback_multiaddr(address, label)
            }
        };
        for peer in &config.p2p_config.seed_peers {
            peer_endpoint(&peer.address, "P2P seed endpoint")?;
        }
        if let Some(discovery) = &config.p2p_config.discovery {
            for peer in &discovery.allowlisted_peers {
                if let Some(address) = &peer.address {
                    peer_endpoint(address, "P2P allowlisted endpoint")?;
                }
            }
        }
        if let Some(consensus) = &config.consensus_config {
            multiaddr_listener(&consensus.address, "consensus endpoint", Transport::Tcp)?;
            if let Some(address) = &consensus.internal_worker_address {
                multiaddr_listener(address, "internal worker endpoint", Transport::Udp)?;
            }
            multiaddr_listener(
                &consensus.narwhal_config.prometheus_metrics.socket_addr,
                "Narwhal metrics endpoint",
                Transport::Tcp,
            )?;
            let admin = &consensus.narwhal_config.network_admin_server;
            ensure!(
                admin.primary_network_admin_server_port != 0
                    && admin.worker_network_admin_server_base_port != 0,
                "local Narwhal admin ports must be nonzero"
            );
        }
        ensure!(
            config
                .metrics
                .as_ref()
                .and_then(|metrics| metrics.push_url.as_ref())
                .is_none(),
            "local PQ mode does not permit metrics push"
        );
        ensure!(
            config
                .state_archive_write_config
                .object_store_config
                .is_none()
                && config
                    .state_archive_read_config
                    .iter()
                    .all(|archive| archive.object_store_config.is_none())
                && config
                    .state_snapshot_write_config
                    .object_store_config
                    .is_none()
                && config.db_checkpoint_config.object_store_config.is_none(),
            "local PQ mode does not permit archive, snapshot, or checkpoint object stores"
        );
        ensure!(
            config.transaction_kv_store_read_config.base_url.is_empty()
                && config.transaction_kv_store_write_config.is_none(),
            "local PQ mode does not permit remote transaction stores"
        );
        Ok(())
    }

    const GENESIS_MARKER: &str = ".mldsa65-local-genesis";

    fn bind_lab_databases(config: &NodeConfig, digest: &[u8; 32]) -> anyhow::Result<()> {
        let marker = format!("mldsa65-local-genesis-v1\n{}\n", Hex::encode(digest));
        let mut paths = vec![config.db_path.as_path()];
        if let Some(consensus) = &config.consensus_config {
            ensure!(
                consensus.db_path != config.db_path,
                "local state and consensus databases must have distinct paths"
            );
            paths.push(consensus.db_path.as_path());
        }
        let needs_marker = paths
            .iter()
            .map(|path| inspect_database(path, &marker))
            .collect::<anyhow::Result<Vec<_>>>()?;
        for (path, needs_marker) in paths.into_iter().zip(needs_marker) {
            if needs_marker {
                initialize_database_binding(path, &marker)?;
            }
        }
        Ok(())
    }

    fn inspect_database(path: &Path, marker: &str) -> anyhow::Result<bool> {
        ensure!(
            path.is_absolute()
                && path.components().all(|component| matches!(
                    component,
                    Component::RootDir | Component::Normal(_)
                )),
            "local database paths must be absolute and must not contain traversal components"
        );
        for ancestor in path.ancestors() {
            match std::fs::symlink_metadata(ancestor) {
                Ok(metadata) => ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "local database paths must not traverse symlinks or files"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("cannot inspect local database path"),
            }
        }
        let marker_path = path.join(GENESIS_MARKER);
        match std::fs::symlink_metadata(&marker_path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "local genesis marker must be a regular file"
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    ensure!(
                        metadata.nlink() == 1,
                        "local genesis marker must not have multiple hard links"
                    );
                }
                ensure!(
                    std::fs::read_to_string(&marker_path)
                        .context("cannot read local genesis marker")?
                        == marker,
                    "local database genesis binding does not match"
                );
                Ok(false)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if path.exists() {
                    ensure!(
                        std::fs::read_dir(path)
                            .context("cannot inspect local database directory")?
                            .next()
                            .is_none(),
                        "nonempty local database requires an existing genesis binding"
                    );
                }
                Ok(true)
            }
            Err(error) => Err(error).context("cannot inspect local genesis marker"),
        }
    }

    fn initialize_database_binding(path: &Path, marker: &str) -> anyhow::Result<()> {
        std::fs::create_dir_all(path).context("cannot create local database directory")?;
        ensure!(
            inspect_database(path, marker)?,
            "local database binding changed during preparation"
        );
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path.join(GENESIS_MARKER))
            .context("cannot create local genesis marker")?;
        file.write_all(marker.as_bytes())
            .context("cannot write local genesis marker")?;
        file.sync_all()
            .context("cannot persist local genesis marker")?;
        Ok(())
    }

    fn validate_listener(
        address: SocketAddr,
        label: &str,
        guest_ip: Option<Ipv4Addr>,
    ) -> anyhow::Result<()> {
        if let Some(ip) = guest_ip {
            ensure!(
                address.port() != 0
                    && (address.ip().is_loopback() || address.ip() == IpAddr::V4(ip)),
                "{label} must use a nonzero port on the assigned guest IP or loopback"
            );
            return Ok(());
        }
        ensure!(
            address.ip().is_loopback() && address.port() != 0,
            "{label} must use a nonzero loopback port"
        );
        Ok(())
    }

    fn validate_loopback_multiaddr(address: &Multiaddr, label: &str) -> anyhow::Result<()> {
        validate_listener(parse_numeric_multiaddr(address, label)?.0, label, None)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Transport {
        Tcp,
        Udp,
    }

    fn guest_peer_ip(address: &Multiaddr, expected: Transport) -> anyhow::Result<Ipv4Addr> {
        let (socket, transport) = parse_numeric_multiaddr(address, "guest peer endpoint")?;
        let IpAddr::V4(ip) = socket.ip() else {
            anyhow::bail!("guest peer endpoint must use IPv4");
        };
        ensure!(
            transport == expected && socket.port() != 0 && local_vm_lab::is_guest_ip(ip),
            "guest peer endpoint must use its numeric lab IPv4 address, nonzero port and assigned transport"
        );
        Ok(ip)
    }

    fn parse_numeric_multiaddr(
        address: &Multiaddr,
        label: &str,
    ) -> anyhow::Result<(SocketAddr, Transport)> {
        let address = address.to_string();
        let components: Vec<_> = address.split('/').collect();
        let transport = match components.as_slice() {
            ["", "ip4" | "ip6", _, "tcp", _] | ["", "ip4" | "ip6", _, "tcp", _, "http"] => {
                Transport::Tcp
            }
            ["", "ip4" | "ip6", _, "udp", _] => Transport::Udp,
            _ => anyhow::bail!("{label} must be a numeric TCP or UDP address"),
        };
        let ip: IpAddr = components[2]
            .parse()
            .context("invalid local endpoint IP address")?;
        let port: u16 = components[4]
            .parse()
            .context("invalid local endpoint port")?;
        Ok((SocketAddr::new(ip, port), transport))
    }

    fn validate_interfaces(interfaces: &[(String, String)]) -> anyhow::Result<()> {
        ensure!(
            matches!(interfaces, [(name, kind)] if name == "lo" && kind.trim() == "772"),
            "local PQ mode requires an isolated network namespace containing only the loopback interface"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn validate_network_namespace() -> anyhow::Result<()> {
        let mut interfaces = Vec::new();
        for entry in
            std::fs::read_dir("/sys/class/net").context("cannot inspect local network namespace")?
        {
            let entry = entry.context("cannot inspect local network interface")?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid network interface name"))?;
            let kind = std::fs::read_to_string(entry.path().join("type"))
                .context("cannot inspect network interface type")?;
            interfaces.push((name, kind));
        }
        validate_interfaces(&interfaces)
    }

    #[cfg(not(target_os = "linux"))]
    fn validate_network_namespace() -> anyhow::Result<()> {
        anyhow::bail!("local PQ mode requires a Linux network namespace with loopback only")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn local_pq_flags_require_explicit_genesis_and_opt_in() {
            let digest = "07".repeat(32);
            for extra in [
                vec!["--experimental-local-pq"],
                vec!["--experimental-local-genesis", digest.as_str()],
                vec!["--experimental-local-max-protocol", "5"],
                vec![
                    "--experimental-local-pq",
                    "--experimental-local-genesis",
                    digest.as_str(),
                    "--experimental-local-max-protocol",
                    "6",
                ],
            ] {
                assert!(Args::try_parse_from(
                    ["mgo-node", "--config-path", "node.yaml"]
                        .into_iter()
                        .chain(extra)
                )
                .is_err());
            }
            let args = Args::try_parse_from([
                "mgo-node",
                "--config-path",
                "node.yaml",
                "--experimental-local-pq",
                "--experimental-local-genesis",
                digest.as_str(),
                "--experimental-local-max-protocol",
                "4",
            ])
            .unwrap();
            assert!(args.experimental_local_pq);
            assert_eq!(args.experimental_local_max_protocol, Some(4));
        }

        #[test]
        fn local_pq_digest_requires_full_unambiguous_bytes() {
            assert_eq!(parse_digest(&"07".repeat(32)).unwrap(), [7; 32]);
            assert!(parse_digest("07070707").is_err());
            assert!(parse_digest(&format!("0x{}", "07".repeat(32))).is_err());
            assert!(parse_digest(&"gg".repeat(32)).is_err());
        }

        #[test]
        fn local_pq_rejects_external_unspecified_dns_and_zero_port_endpoints() {
            for address in [
                "/ip4/127.0.0.1/tcp/9000",
                "/ip6/::1/tcp/9000/http",
                "/ip4/127.0.0.2/udp/9000",
            ] {
                validate_loopback_multiaddr(&address.parse().unwrap(), "test").unwrap();
            }
            for address in [
                "/ip4/0.0.0.0/tcp/9000",
                "/ip6/::/udp/9000",
                "/ip4/192.0.2.1/tcp/9000",
                "/dns/localhost/tcp/9000",
                "/ip4/127.0.0.1/tcp/0",
                "/ip4/127.0.0.1/tcp/9000/https",
            ] {
                assert!(
                    validate_loopback_multiaddr(&address.parse().unwrap(), "test").is_err(),
                    "{address}"
                );
            }
            assert!(validate_listener("0.0.0.0:9000".parse().unwrap(), "test", None).is_err());
            assert!(validate_listener("127.0.0.1:0".parse().unwrap(), "test", None).is_err());
        }

        #[test]
        fn local_pq_database_binding_rejects_unrelated_state_and_changed_genesis() {
            let root = std::env::temp_dir().join(format!(
                "mgo-local-pq-binding-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            ));
            std::fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let path = root.join("fresh");
            let marker = "mldsa65-local-genesis-v1\npublic-test-digest\n";
            assert!(inspect_database(&path, marker).unwrap());
            initialize_database_binding(&path, marker).unwrap();
            assert!(!inspect_database(&path, marker).unwrap());
            std::fs::write(path.join("state"), b"lab state").unwrap();
            assert!(!inspect_database(&path, marker).unwrap());
            assert!(inspect_database(&path, "different genesis").is_err());
            assert_eq!(
                std::fs::read_to_string(path.join(GENESIS_MARKER)).unwrap(),
                marker
            );
            let unrelated = root.join("unrelated");
            std::fs::create_dir(&unrelated).unwrap();
            std::fs::write(unrelated.join("state"), b"unrelated state").unwrap();
            assert!(inspect_database(&unrelated, marker).is_err());
            assert!(!unrelated.join(GENESIS_MARKER).exists());
            assert!(inspect_database(Path::new("relative/database"), marker).is_err());
            #[cfg(unix)]
            {
                let linked = root.join("linked");
                std::os::unix::fs::symlink(&path, &linked).unwrap();
                assert!(inspect_database(&linked, marker).is_err());
                let bad_marker = root.join("bad-marker");
                std::fs::create_dir(&bad_marker).unwrap();
                std::os::unix::fs::symlink(
                    path.join(GENESIS_MARKER),
                    bad_marker.join(GENESIS_MARKER),
                )
                .unwrap();
                assert!(inspect_database(&bad_marker, marker).is_err());
                let hard_link = root.join("hard-link");
                std::fs::create_dir(&hard_link).unwrap();
                std::fs::hard_link(path.join(GENESIS_MARKER), hard_link.join(GENESIS_MARKER))
                    .unwrap();
                assert!(inspect_database(&hard_link, marker).is_err());
            }
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn local_pq_requires_only_a_real_loopback_interface() {
            validate_interfaces(&[("lo".into(), "772\n".into())]).unwrap();
            for interfaces in [
                vec![],
                vec![("lo".into(), "1".into())],
                vec![("eth0".into(), "772".into())],
                vec![("lo".into(), "772".into()), ("eth0".into(), "1".into())],
            ] {
                assert!(validate_interfaces(&interfaces).is_err());
            }
        }
    }
}

#[cfg(all(test, not(all(feature = "mldsa65-poc", not(msim)))))]
mod default_cli_tests {
    use super::*;

    #[test]
    fn default_cli_does_not_expose_local_pq_mode() {
        assert!(Args::try_parse_from([
            "mgo-node",
            "--config-path",
            "node.yaml",
            "--experimental-local-pq",
        ])
        .is_err());
    }
}
