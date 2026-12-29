#![recursion_limit = "256"]

//! honk-core: eBPF-based transparent proxy engine. Uses TC redirects and
//! `sk_lookup` BPF with an isolated `daens` network namespace — no iptables
//! TPROXY rules needed. The process (all threads) always stays in the host
//! netns; daens is entered only through scoped `with_daens_netns` switches
//! (dae0peer/sk_lookup attach, TPROXY listener bind, DNS/UDP reply socket
//! creation), mirroring Go dae's `DaeNetns.WithRequired` ("listen and serve
//! in dae netns"). Trait-based backends (real aya + mock) for testing
//! without kernel eBPF support.

#[cfg(any(test, feature = "native-api", feature = "clash-api"))]
pub(crate) mod api;
#[cfg_attr(not(feature = "dns-syslog"), path = "audit/inert.rs")]
mod audit;
#[cfg(all(test, not(feature = "dns-syslog")))]
#[path = "audit/inert_tests.rs"]
mod audit_feature_tests;
#[cfg(feature = "clash-api")]
pub mod clash_api;
pub mod config_diagnostics;
pub(crate) mod configuration;
pub mod connection_tracker;
pub mod control;
#[cfg(any(feature = "legacy-tc", test))]
mod dae0_addresses;
#[cfg(feature = "legacy-tc")]
pub mod daens;
pub(crate) mod degradations;
pub mod dns;
pub(crate) mod download_route;
pub mod ebpf;
#[cfg(all(feature = "embedded", packet_datapath))]
pub mod embed;
pub(crate) mod fs_guard;
mod json;
mod logging;
#[cfg(any(test, feature = "native-api"))]
pub(crate) mod management;
mod marked_http;
pub mod mode;
#[cfg(feature = "native-api")]
pub mod native_api;
// Headless recorder tests exercise the same wire projection without compiling the HTTP server.
#[cfg(all(test, not(feature = "native-api")))]
#[path = "native_api/flows.rs"]
mod native_flow_projection;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) mod netlink;
pub(crate) mod observe;
pub mod pool;
pub mod relay;
pub mod routing;
pub mod sniffing;
pub mod state;
pub mod stats;
pub mod subscription;
mod sysctl;
#[cfg(packet_datapath)]
pub(crate) mod tun;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) mod xdp;

#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) static AUTONOMOUS_TURNS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    pub(crate) fn autonomous_turn() {
        AUTONOMOUS_TURNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn counting_waker() -> (
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::task::Waker,
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct CountingWaker(Arc<AtomicUsize>);
        impl std::task::Wake for CountingWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let waker = std::task::Waker::from(Arc::new(CountingWaker(Arc::clone(&count))));
        (count, waker)
    }

    pub(crate) const VALID_ECH_CONFIG_B64: &str =
        "AD7+DQA6AQAgACBCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQgAEAAEAAUALZXhhbXBsZS5jb20AAA==";
    #[global_allocator]
    static GLOBAL: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        feature = "packet-ebpf"
    ))]
    pub(crate) mod netns;

    pub(crate) mod routed_udp;
    #[cfg(feature = "socket-protect")]
    pub(crate) mod socket_protect;

    pub(crate) fn run_exact_in_child(env: &str, name: &str) -> bool {
        if std::env::var(env).as_deref() == Ok(name) {
            return false;
        }
        let executable = std::env::current_exe().unwrap();
        let listed = std::process::Command::new(&executable)
            .args(["--exact", name, "--list", "--format", "terse"])
            .output()
            .unwrap();
        assert!(listed.status.success());
        assert_eq!(
            String::from_utf8(listed.stdout).unwrap().trim(),
            format!("{name}: test")
        );
        assert!(
            std::process::Command::new(executable)
                .args(["--exact", name, "--test-threads=1", "--nocapture"])
                .env(env, name)
                .status()
                .unwrap()
                .success()
        );
        true
    }

    /// A no-auth SOCKS5 server that relays IPv4 CONNECT requests over real
    /// sockets and records each requested target.
    pub(crate) struct Socks5Relay {
        pub(crate) addr: std::net::SocketAddr,
        pub(crate) requests: std::sync::Arc<parking_lot::Mutex<Vec<std::net::SocketAddr>>>,
    }

    pub(crate) async fn socks5_relay() -> Socks5Relay {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: std::sync::Arc<parking_lot::Mutex<Vec<_>>> = std::sync::Arc::default();
        let log = std::sync::Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let log = std::sync::Arc::clone(&log);
                tokio::spawn(async move {
                    let mut greeting = [0u8; 2];
                    client.read_exact(&mut greeting).await.unwrap();
                    let mut methods = vec![0u8; greeting[1] as usize];
                    client.read_exact(&mut methods).await.unwrap();
                    client.write_all(&[5, 0]).await.unwrap();
                    let mut request = [0u8; 10];
                    client.read_exact(&mut request).await.unwrap();
                    assert_eq!(request[..4], [5, 1, 0, 1], "IPv4 CONNECT");
                    let target = std::net::SocketAddr::from((
                        [request[4], request[5], request[6], request[7]],
                        u16::from_be_bytes([request[8], request[9]]),
                    ));
                    log.lock().push(target);
                    let mut upstream = tokio::net::TcpStream::connect(target).await.unwrap();
                    client
                        .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        Socks5Relay { addr, requests }
    }

    /// A chain `via` from a SOCKS5 `front` to a SOCKS5 `land`, then its hops.
    pub(crate) fn socks5_chain(
        front: &Socks5Relay,
        land: &Socks5Relay,
    ) -> [honk_config::node::Node; 3] {
        use honk_config::node::{Node, OutboundConfig};

        let socks5 = |name: &str, relay: &Socks5Relay| {
            let mut node = Node {
                name: name.into(),
                address: relay.addr.to_string(),
                port: relay.addr.port(),
                outbound: OutboundConfig::Socks5(Default::default()),
                ..Default::default()
            };
            node.id = node.derive_id();
            node
        };
        let front = socks5("front", front);
        let land = socks5("land", land);
        let via = Node::chain_from_nodes("via", &[&front, &land]).unwrap();
        [via, front, land]
    }
}

pub use honk_outbound::alive as outbound;
pub use honk_outbound::group;
pub use honk_outbound::proxy;

/// Build-time release tag or Git description; package version without Git metadata.
pub const VERSION: &str = env!("HONK_VERSION");
/// The commit this binary was built from; empty when the build had no Git checkout.
pub const REVISION: &str = env!("HONK_REVISION");
/// The target triple this binary was built for.
pub const TARGET: &str = env!("HONK_TARGET");

static STARTUP_ARGS: std::sync::OnceLock<Vec<std::ffi::OsString>> = std::sync::OnceLock::new();

/// Records CLI arguments passed at process entry so a self-update restart can re-exec cleanly.
pub fn record_startup_args(args: Vec<std::ffi::OsString>) {
    let _ = STARTUP_ARGS.set(args);
}

#[cfg(feature = "native-api")]
pub(crate) fn startup_args() -> Option<&'static [std::ffi::OsString]> {
    STARTUP_ARGS.get().map(Vec::as_slice)
}

use clap::Parser;
use honk_config::Config;
use honk_config::diagnostic::{
    DetailedDiagnostic, DiagnosticSources, SettingPath, finish_attempt, report_detailed_diagnostics,
};
use honk_config::error::{DetailedConfigError, ErrorCategory};
use logging::{
    LOG_FILE_LIMIT, LocalTime, QUIET_LOG_TARGETS, RotatingLogFile, console_ansi, console_log_layer,
    resolved_log_file_path,
};
use state::startup::{claim_state, open_state_db};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{error, info, warn};

/// Raise the soft descriptor limit toward the hard maximum, then return the
/// one startup snapshot used to size every control-plane descriptor owner.
fn raise_nofile_rlimit() -> anyhow::Result<usize> {
    use nix::sys::resource::{RLIM_INFINITY, Resource, getrlimit, setrlimit};

    let (original_soft, hard) = getrlimit(Resource::RLIMIT_NOFILE)
        .map_err(|error| anyhow::anyhow!("getrlimit(RLIMIT_NOFILE): {error}"))?;
    let desired_soft = if hard == RLIM_INFINITY {
        1_048_576
    } else {
        hard
    };
    let active_soft = if original_soft < desired_soft {
        match setrlimit(Resource::RLIMIT_NOFILE, desired_soft, hard) {
            Ok(()) => {
                info!("Raised NOFILE rlimit to {} (hard={})", desired_soft, hard);
                desired_soft
            }
            Err(error) => {
                warn!(
                    "Failed to raise NOFILE rlimit to {}: {}; using soft limit {}",
                    desired_soft, error, original_soft
                );
                original_soft
            }
        }
    } else {
        info!(
            "NOFILE rlimit already {} (soft) / {} (hard)",
            original_soft, hard
        );
        original_soft
    };

    Ok(usize::try_from(active_soft)
        .unwrap_or(control::MAX_EFFECTIVE_NOFILE)
        .min(control::MAX_EFFECTIVE_NOFILE))
}

/// Detect the interface used by the IPv4 default route.
#[cfg(feature = "legacy-tc")]
///
/// Parses `/proc/net/route` and returns the interface with destination
/// `00000000` and mask `00000000` and the lowest metric.
fn detect_default_interface() -> Option<String> {
    honk_config::config::default_route_interface()
}

/// Default eBPF object file embedded into the binary.
/// Built-in eBPF object embedded at compile time by build.rs.
/// `--bpf-object` CLI flag overrides this at runtime.
#[cfg(feature = "legacy-tc")]
const DEFAULT_BPF_OBJECT: &[u8] = include_bytes!(env!("HONK_EBPF_OBJECT"));

/// Linux 5.4 / 5.10 / 5.15+ compatibility eBPF object (tail-call routing,
/// spin-locked compat event ring, zero SOCKMAP/RINGBUF/freplace/kernel-BTF).
#[cfg(feature = "legacy-tc")]
const DEFAULT_COMPAT_BPF_OBJECT: &[u8] = include_bytes!(env!("HONK_EBPF_COMPAT_OBJECT"));

#[derive(clap::Subcommand, Debug)]
pub enum ClashCommand {
    /// Set clash mode (rule / global / direct)
    Mode {
        /// Mode value: rule, global, or direct
        mode: String,
    },
    /// Set selector group proxy choice
    Proxy {
        /// Selector group name
        group: String,
        /// Node name to select
        node: String,
    },
    /// Test per-node TCP connect latency
    Delay {
        /// Node name to test
        node: String,
        /// Optional target URL (defaults to node address:port)
        #[arg(short, long)]
        url: Option<String>,
    },
    /// Ask the running instance to reload its configured file
    Reload,
    /// Read the configuration db
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    /// Manage the password-mode administrator
    Admin {
        #[command(subcommand)]
        action: AdminCommand,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum AdminCommand {
    /// Delete the administrator record so that setup opens again; refused while honk-core runs
    Reset,
}

#[derive(clap::Subcommand, Debug)]
pub enum ConfigCommand {
    /// Write the active revision as one dae file, listener secrets included
    Export {
        /// New file to write; an existing one is refused
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
        /// Leave the listener secrets out
        #[arg(long)]
        without_secrets: bool,
    },
}

#[derive(Parser, Debug)]
#[command(author, version = VERSION, about, long_about = None, disable_version_flag = true)]
#[command(arg(clap::Arg::new("version")
    .short('v')
    .long("version")
    .action(clap::ArgAction::Version)
    .help("Print version")))]
pub struct Cli {
    /// Subcommand (reload, mode, proxy, delay)
    #[command(subcommand)]
    pub command: Option<ClashCommand>,

    /// Path to configuration file (`-f` is accepted as an alias for BoxProxy / mihomo compatibility)
    #[arg(short, long, short_alias = 'f', default_value = "/etc/honk/config.dae")]
    pub config: PathBuf,

    /// [honk-android] Config checks (`-t`) exit 0 after validating `-c`/`-f` (BoxProxy compatibility)
    #[arg(short = 't', long = "test", hide = true)]
    pub test_config: bool,

    /// Append operational logs to this path, overriding `global.log_file`
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,

    /// Path to an external eBPF object file (for real eBPF backend).
    /// If omitted, the built-in object file is used.
    #[arg(short = 'b', long)]
    pub bpf_object: Option<PathBuf>,

    /// BPF pin root directory
    #[arg(long, default_value = "/sys/fs/bpf")]
    pub bpf_pin_root: PathBuf,

    /// Run in debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// Omit timestamps from console log lines, for journald or another
    /// logger that stamps them itself. The log file keeps its timestamps.
    #[arg(long)]
    pub disable_timestamp: bool,

    /// Use mock eBPF backend (for testing without kernel support)
    #[arg(long)]
    pub mock_ebpf: bool,

    /// Permit fully bound candidate polling parameters for a preregistered lab experiment
    #[arg(long)]
    pub busy_poll_calibration_experiment: bool,

    /// Where the administered configuration lives: the `-c` file tree, or the
    /// revisions in `<data-dir>/state/honk.db`
    #[arg(long, value_enum, default_value = "file")]
    pub store: ConfigStore,

    /// Runtime data directory holding the state db (`-d` is accepted for BoxProxy compatibility)
    #[arg(short = 'd', long, value_name = "PATH", default_value = honk_config::paths::DEFAULT_DATA_DIR, global = true)]
    pub data_dir: PathBuf,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigStore {
    File,
    Db,
}

fn config_path_str(path: &Path) -> anyhow::Result<&str> {
    path.to_str().ok_or_else(|| {
        anyhow::anyhow!("configuration path is not valid UTF-8: {}", path.display())
    })
}

pub async fn handle_clash_command(cli: &Cli) -> anyhow::Result<()> {
    cli.validate_object_option()?;
    use std::time::Duration;

    let cmd = cli
        .command
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("subcommand required"))?;
    let read_config = || -> anyhow::Result<Config> {
        match cli.store {
            ConfigStore::File => Ok(Config::from_file(config_path_str(&cli.config)?)?),
            #[cfg(feature = "native-api")]
            ConfigStore::Db => {
                let text = native_api::store::db::export(&cli.data_dir, true)
                    .map_err(|error| anyhow::anyhow!("configuration db: {error}"))?;
                Ok(honk_config::parser::parse_dae_config(&text)?)
            }
            #[cfg(not(feature = "native-api"))]
            ConfigStore::Db => anyhow::bail!("--store db needs the native-api feature"),
        }
    };
    match cmd {
        #[cfg(feature = "native-api")]
        ClashCommand::Config {
            action:
                ConfigCommand::Export {
                    out,
                    without_secrets,
                },
        } => {
            native_api::store::db::export_to(&cli.data_dir, out, !without_secrets)?;
            println!(
                "Exported the active configuration revision to {}",
                out.display()
            );
        }
        #[cfg(not(feature = "native-api"))]
        ClashCommand::Config { .. } => anyhow::bail!("config export needs the native-api feature"),
        ClashCommand::Admin {
            action: AdminCommand::Reset,
        } => {
            let deleted = state::reset_admin(&cli.data_dir)
                .map_err(|error| anyhow::anyhow!("admin reset: {error}"))?;
            if deleted {
                println!("Deleted the administrator; setup is open again");
            } else {
                println!("No administrator was set up");
            }
        }
        ClashCommand::Reload => {
            let pid = request_reload(&instance_lock_path())?;
            println!("Reload requested for honk-core process {pid}");
        }
        ClashCommand::Mode { mode } => {
            anyhow::ensure!(
                cli.store == ConfigStore::File,
                "mode edits the -c file; with --store db, change default_mode through the native API"
            );
            let valid_modes = ["rule", "global", "direct"];
            if !valid_modes.contains(&mode.as_str()) {
                anyhow::bail!(
                    "Invalid mode '{}'. Valid modes: {}",
                    mode,
                    valid_modes.join(", ")
                );
            }
            let path = config_path_str(&cli.config)?;
            let mut config = Config::from_file(path)?;
            config.experimental.clash_api.default_mode.clone_from(mode);
            config.validate()?;
            config.to_file(path)?;
            println!("Mode set to {}", mode);
        }
        ClashCommand::Proxy { group, node } => {
            let config = read_config()?;
            let group_exists = config.groups.iter().any(|g| g.name == *group);
            if !group_exists {
                anyhow::bail!("Group '{}' not found in configuration", group);
            }
            let node_exists = config.nodes.iter().any(|n| n.name == *node);
            if !node_exists {
                anyhow::bail!("Node '{}' not found in configuration", node);
            }
            println!("Proxy group '{}' set to '{}'", group, node);
        }
        ClashCommand::Delay { node, url } => {
            let config = read_config()?;
            config.validate()?;
            honk_outbound::util::init_dae_socket_mark(
                config.global.effective_so_mark(),
                config.required_socket_mark().is_some(),
            )?;
            honk_outbound::bootstrap::set_global(
                honk_outbound::bootstrap::BootstrapResolver::parse(
                    &config.global.bootstrap_resolver,
                ),
            );
            honk_outbound::bootstrap::set_global_fallback(
                honk_outbound::bootstrap::BootstrapResolver::parse(
                    &config.global.fallback_resolver,
                ),
            );
            let target_node = config
                .nodes
                .iter()
                .find(|n| n.name == *node)
                .ok_or_else(|| anyhow::anyhow!("Node '{}' not found in configuration", node))?;

            let target;
            let addr = if let Some(url) = url {
                url.as_str()
            } else if target_node.chain_hops().is_some() {
                anyhow::bail!(
                    "Node '{}' is a proxy chain with no address of its own; pass a URL",
                    node
                );
            } else {
                target = format!("{}:{}", target_node.host(), target_node.port);
                &target
            };

            let start = std::time::Instant::now();
            let timeout = Duration::from_secs(5);
            match honk_outbound::util::connect_outbound(addr, timeout).await {
                Ok(stream) => {
                    let elapsed = start.elapsed();
                    drop(stream);
                    println!("{}: {}ms", node, elapsed.as_millis());
                }
                Err(e) => {
                    anyhow::bail!("Failed to connect to {} ({}): {}", node, addr, e);
                }
            }
        }
    }
    Ok(())
}

fn instance_lock_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("HONK_RUN_DIR") {
        return PathBuf::from(dir).join("honk-core.lock");
    }
    ["/run", "/data/local/tmp", "/dev"]
        .into_iter()
        .map(Path::new)
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| Path::new("/run"))
        .join("honk-core.lock")
}

/// [honk-android] 当进程处于根 cgroup（Android 常见）时，自动开启 memory 子树控制并迁入独立叶子 cgroup，
/// 避免与其余系统/代理进程混用根 cgroup 导致 Native API 内存遥测全部缺失。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn ensure_dedicated_cgroup() {
    match ensure_dedicated_cgroup_in(std::path::Path::new("/proc/self"), std::process::id()) {
        Ok(Some(path)) => tracing::debug!(cgroup = %path.display(), "migrated honk to dedicated cgroup"),
        Ok(None) => {}
        Err(error) => tracing::debug!(%error, "dedicated cgroup setup skipped"),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn ensure_dedicated_cgroup() {}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn unescape_proc_mount_path(value: &str) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut iter = value.as_bytes().iter().copied();
    while let Some(byte) = iter.next() {
        if byte == b'\\' {
            let decoded = match [iter.next()?, iter.next()?, iter.next()?] {
                [b'0', b'4', b'0'] => b' ',
                [b'0', b'1', b'1'] => b'\t',
                [b'0', b'1', b'2'] => b'\n',
                [b'1', b'3', b'4'] => b'\\',
                _ => return None,
            };
            bytes.push(decoded);
        } else {
            bytes.push(byte);
        }
    }
    use std::os::unix::ffi::OsStringExt as _;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn find_root_mount_in_mountinfo(
    mountinfo: &str,
    fstype: &str,
    required_option: Option<&str>,
) -> Option<PathBuf> {
    mountinfo.lines().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let mut right_fields = right.split_whitespace();
        if right_fields.next()? != fstype {
            return None;
        }
        if let Some(opt) = required_option {
            let has_opt = right_fields
                .skip(1)
                .chain(left.split_whitespace().nth(5))
                .any(|opts| opts.split(',').any(|item| item == opt));
            if !has_opt {
                return None;
            }
        }
        let mut left_fields = left.split_whitespace();
        if left_fields.nth(3)? != "/" {
            return None;
        }
        unescape_proc_mount_path(left_fields.next()?)
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn prepare_leaf_cgroup(dir: &Path, pid: u32) -> std::io::Result<bool> {
    match std::fs::create_dir(dir) {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(dir)? {
        if entry?.file_type()?.is_dir() {
            return Ok(false);
        }
    }
    let procs = std::fs::read_to_string(dir.join("cgroup.procs"))?;
    let pid_text = pid.to_string();
    Ok(procs.split_whitespace().all(|member| member == pid_text))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn prune_empty_honk_sibling_cgroups(root: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .and_then(|name| name.strip_prefix("honk-"))
            .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let dir = entry.path();
        let procs = std::fs::read_to_string(dir.join("cgroup.procs"))?;
        if procs.trim().is_empty() {
            std::fs::remove_dir(dir)?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn assign_leaf_cgroup(mount: &Path, pid: u32) -> anyhow::Result<PathBuf> {
    if let Err(error) = prune_empty_honk_sibling_cgroups(mount) {
        tracing::debug!(%error, "could not prune unused honk cgroups");
    }
    let mut target = mount.join("honk");
    if !prepare_leaf_cgroup(&target, pid)? {
        target = mount.join(format!("honk-{pid}"));
        anyhow::ensure!(
            prepare_leaf_cgroup(&target, pid)?,
            "dedicated cgroup {} is occupied",
            target.display()
        );
    }
    std::fs::write(target.join("cgroup.procs"), format!("{pid}\n"))?;
    Ok(target)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn ensure_dedicated_cgroup_in(proc_self: &Path, pid: u32) -> anyhow::Result<Option<PathBuf>> {
    let membership = std::fs::read_to_string(proc_self.join("cgroup"))?;
    let v2_member = membership.lines().find_map(|line| line.strip_prefix("0::"));
    if v2_member.is_some_and(|member| member != "/") {
        return Ok(None);
    }
    let v1_memory_root = membership.lines().any(|line| {
        let Some((id, rest)) = line.split_once(':') else {
            return false;
        };
        id != "0"
            && rest.split_once(':').is_some_and(|(controllers, member)| {
                member == "/" && controllers.split(',').any(|name| name == "memory")
            })
    });
    if v2_member.is_none() && !v1_memory_root {
        return Ok(None);
    }

    let mountinfo = std::fs::read_to_string(proc_self.join("mountinfo"))?;
    if v2_member.is_some()
        && let Some(mount) = find_root_mount_in_mountinfo(&mountinfo, "cgroup2", None)
    {
        match std::fs::read_to_string(mount.join("cgroup.controllers")) {
            Ok(controllers) if controllers.split_whitespace().any(|name| name == "memory") => {
                let subtree = mount.join("cgroup.subtree_control");
                let enabled = std::fs::read_to_string(&subtree)?;
                if !enabled.split_whitespace().any(|name| name == "memory") {
                    std::fs::write(subtree, "+memory\n")?;
                }
                return assign_leaf_cgroup(&mount, pid).map(Some);
            }
            Ok(_) => {}
            Err(error) if v1_memory_root => {
                tracing::debug!(%error, "cannot read cgroup v2 controllers; checking v1 memory");
            }
            Err(error) => return Err(error.into()),
        }
    }
    if v1_memory_root
        && let Some(mount) = find_root_mount_in_mountinfo(&mountinfo, "cgroup", Some("memory"))
    {
        return assign_leaf_cgroup(&mount, pid).map(Some);
    }

    Ok(None)
}

fn publish_instance_pid(file: &mut std::fs::File) -> anyhow::Result<()> {
    use std::io::Write;

    file.set_len(0)
        .map_err(|error| anyhow::anyhow!("truncate instance lock: {error}"))?;
    writeln!(file, "{}", std::process::id())
        .map_err(|error| anyhow::anyhow!("write instance PID: {error}"))
}

fn running_instance_pid(path: &std::path::Path) -> anyhow::Result<libc::pid_t> {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "no running honk-core instance; {} does not exist",
                path.display()
            )
        } else {
            anyhow::anyhow!("open instance lock {}: {error}", path.display())
        }
    })?;
    let mut file = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(_) => anyhow::bail!("no running honk-core instance holds {}", path.display()),
        Err((file, error)) if error == nix::errno::Errno::EWOULDBLOCK => file,
        Err((_, error)) => {
            anyhow::bail!("inspect instance lock {}: {error}", path.display())
        }
    };
    let mut value = String::new();
    file.read_to_string(&mut value)
        .map_err(|error| anyhow::anyhow!("read instance lock {}: {error}", path.display()))?;
    let value = value.trim();
    if value.is_empty() {
        anyhow::bail!(
            "running honk-core instance has no PID in {}; restart it with this binary",
            path.display()
        );
    }
    let pid = value
        .parse::<libc::pid_t>()
        .map_err(|error| anyhow::anyhow!("invalid instance PID in {}: {error}", path.display()))?;
    if pid <= 0 {
        anyhow::bail!("invalid instance PID {pid} in {}", path.display());
    }
    Ok(pid)
}

fn request_reload(path: &std::path::Path) -> anyhow::Result<libc::pid_t> {
    let pid = running_instance_pid(path)?;
    // SAFETY: libc::kill has no pointer or lifetime requirements.
    if unsafe { libc::kill(pid, libc::SIGHUP) } == -1 {
        anyhow::bail!(
            "send SIGHUP to honk-core process {pid}: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(pid)
}

/// Take the process-wide instance lock: the datapath uses fixed names
/// (dae0, daens, TC hooks) and a stopping instance's cleanup destroys
/// them, so a second instance must never start while the first is still
/// draining (its late cleanup would rip the fresh datapath out from
/// under it — the restart race that hung the lab for a day). Waits up
/// to 240s for the previous instance to exit (busy gateways can take
/// well over 90s to drain), then fails loudly.
///
/// It is taken before the configuration or the state db is opened, so a
/// successor that fails to take it leaves nothing behind.
fn acquire_instance_lock(
    path: &std::path::Path,
    wait: std::time::Duration,
) -> anyhow::Result<nix::fcntl::Flock<std::fs::File>> {
    use nix::fcntl::{Flock, FlockArg};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| anyhow::anyhow!("open instance lock {}: {}", path.display(), e))?;
    let metadata = file
        .metadata()
        .map_err(|e| anyhow::anyhow!("inspect instance lock {}: {}", path.display(), e))?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_file() || metadata.uid() != euid {
        anyhow::bail!(
            "refusing unsafe instance lock {} (mode {:o}, uid {}, expected regular file owned by {})",
            path.display(),
            metadata.mode(),
            metadata.uid(),
            euid
        );
    }
    let deadline = std::time::Instant::now() + wait;
    let holder =
        || running_instance_pid(path).map_or_else(|_| String::new(), |pid| format!(" (PID {pid})"));
    let mut logged = false;
    loop {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(mut flock) => {
                publish_instance_pid(&mut flock)?;
                return Ok(flock);
            }
            Err((f, _)) if std::time::Instant::now() < deadline => {
                file = f; // the failed lock hands the file back for the retry
                if !logged {
                    // Logging is not set up yet.
                    eprintln!(
                        "honk-core: another honk-core instance{} is shutting down; \
                         waiting up to {}s for the datapath lock at {}",
                        holder(),
                        wait.as_secs(),
                        path.display()
                    );
                    logged = true;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err((_, e)) => {
                anyhow::bail!(
                    "another honk-core instance{} did not release {} within {}s ({}); \
                     refusing to start",
                    holder(),
                    path.display(),
                    wait.as_secs(),
                    e
                )
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_INSTANCE_LOCK: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Only the real datapath owns fixed dae0/daens/TC resources. Mock mode must
/// remain usable without access to the process-global /run lock.
fn instance_lock(mock_mode: bool) -> anyhow::Result<Option<nix::fcntl::Flock<std::fs::File>>> {
    #[cfg(test)]
    if let Some(path) = TEST_INSTANCE_LOCK.with(|path| path.borrow().clone()) {
        return acquire_instance_lock(&path, std::time::Duration::ZERO).map(Some);
    }
    if mock_mode {
        return Ok(None);
    }
    // /run, not the bpffs pin root, which rejects regular files.
    let path = instance_lock_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| {
            anyhow::anyhow!("create instance lock directory {}: {error}", dir.display())
        })?;
    }
    acquire_instance_lock(&path, std::time::Duration::from_secs(240)).map(Some)
}

/// Returns whether NFQUEUE was requested but disabled because it is unavailable.
fn prepare_nfqueue_startup(config: &mut Config, mock_mode: bool) -> bool {
    if !config.global.nfqueue_enable {
        return false;
    }

    let reason = if mock_mode {
        Some("the mock eBPF backend was selected".to_string())
    } else {
        #[cfg(not(feature = "legacy-tc"))]
        {
            Some("honk-core was built without the ebpf feature".to_string())
        }
        #[cfg(feature = "legacy-tc")]
        {
            honk_nfqueue::preflight()
                .err()
                .map(|error| error.to_string())
        }
    };

    if let Some(reason) = reason {
        warn!(
            requested = true,
            %reason,
            "NFQUEUE is unavailable at startup; continuing with NFQUEUE staging disabled"
        );
        config.global.nfqueue_enable = false;
        return true;
    }
    false
}

fn probe_runtime_data_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::create_dir_all(path)?;

    let probe = path.join(format!(
        ".honk-write-probe-{}",
        uuid::Uuid::new_v4().as_simple()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&probe)?;
    drop(file);
    std::fs::remove_file(probe)
}

fn prepare_runtime_data_dir_with_fallback(
    requested: &std::path::Path,
    fallback: impl FnOnce() -> std::io::Result<PathBuf>,
) -> anyhow::Result<(PathBuf, Option<std::io::Error>)> {
    let requested_error = match probe_runtime_data_dir(requested) {
        Ok(()) => return Ok((requested.to_path_buf(), None)),
        Err(error) => error,
    };
    let fallback = fallback().map_err(|fallback_error| {
        anyhow::anyhow!(
            "runtime data directory {} is unusable: {requested_error}; determine fallback working directory: {fallback_error}",
            requested.display()
        )
    })?;
    probe_runtime_data_dir(&fallback).map_err(|fallback_error| {
        anyhow::anyhow!(
            "runtime data directory {} is unusable: {requested_error}; fallback {} is unusable: {fallback_error}",
            requested.display(),
            fallback.display()
        )
    })?;
    Ok((fallback, Some(requested_error)))
}

fn prepare_runtime_data_dir(
    requested: &std::path::Path,
) -> anyhow::Result<(PathBuf, Option<std::io::Error>)> {
    prepare_runtime_data_dir_with_fallback(requested, std::env::current_dir)
}

/// A valid cached Clash mode, else `default_mode`, else `Rule`.
#[cfg(feature = "clash-api")]
fn startup_clash_mode(mode_db: Option<&state::cache::CacheDb>, default_mode: &str) -> String {
    mode_db
        .and_then(|db| db.load_clash_mode())
        .and_then(|mode| mode::ModeState::normalize(&mode))
        .or_else(|| mode::ModeState::normalize(default_mode))
        .unwrap_or_else(|| "Rule".to_owned())
}

fn load_operator_config(
    path: &str,
    diagnostics: &mut Vec<DetailedDiagnostic>,
) -> Result<Config, DetailedConfigError> {
    let start = diagnostics.len();
    // The file loader already owns parse failures; only validation finishes here.
    let config = Config::from_file_with_detailed_diagnostics(path, diagnostics)?;
    let source = diagnostics.get(start).map_or_else(
        || DiagnosticSources::new(Some(path.into())).root(),
        |diagnostic| diagnostic.source.sources().root(),
    );
    admit_operator_config(config, source, diagnostics)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DatapathProfile {
    Daemon,
    #[cfg(all(feature = "embedded", packet_datapath))]
    EmbeddedBareTun,
}

pub(crate) enum DatapathProfileError {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Xdp(anyhow::Error),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Tun(anyhow::Error),
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    TunRequiresLinux,
    #[cfg(all(feature = "embedded", packet_datapath))]
    Embedded(DetailedConfigError),
}

impl DatapathProfile {
    pub(crate) fn for_capture(_reversible: bool) -> Self {
        #[cfg(all(feature = "embedded", packet_datapath))]
        if _reversible {
            return Self::EmbeddedBareTun;
        }
        Self::Daemon
    }

    pub(crate) fn validate(
        self,
        config: &Config,
        _source: impl FnOnce() -> honk_config::diagnostic::SourceRef,
    ) -> Result<(), DatapathProfileError> {
        #[cfg(all(feature = "embedded", packet_datapath))]
        if self == Self::EmbeddedBareTun {
            return crate::tun::admission::validate_embedded_tun_config(config, &_source())
                .map_err(DatapathProfileError::Embedded);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            crate::xdp::validate_config(config).map_err(DatapathProfileError::Xdp)?;
            crate::tun::validate_config(config).map_err(DatapathProfileError::Tun)?;
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        if matches!(
            config.datapath,
            Some(honk_config::datapath::DatapathConfig::Tun(_))
        ) {
            return Err(DatapathProfileError::TunRequiresLinux);
        }
        Ok(())
    }
}
const PACKET_ONLY: bool = cfg!(all(feature = "packet-ebpf", not(feature = "legacy-tc")));
const TC_BUILD_ERROR: &str = "TC backend is unavailable in this packet-only build; select xdp or tun, or rebuild with --features ebpf";
const XDP_NFQUEUE_ERROR: &str =
    "XDP requires global.nfqueue_enable: false; NFQUEUE is not an XDP fallback";
const TUN_NFQUEUE_ERROR: &str = "TUN requires global.nfqueue_enable: false";

fn validate_packet_build(
    config: &Config,
    source: &honk_config::diagnostic::SourceRef,
) -> Result<(), DetailedConfigError> {
    use honk_config::datapath::DatapathConfig;
    if !PACKET_ONLY {
        return Ok(());
    }
    let (setting, message) = match config.datapath.as_ref() {
        None | Some(DatapathConfig::Tc(_)) => (SettingPath::new("datapath"), TC_BUILD_ERROR),
        Some(DatapathConfig::Xdp(_)) if config.global.nfqueue_enable => (
            SettingPath::new("global").field("nfqueue_enable"),
            XDP_NFQUEUE_ERROR,
        ),
        Some(DatapathConfig::Tun(_)) if config.global.nfqueue_enable => (
            SettingPath::new("global").field("nfqueue_enable"),
            TUN_NFQUEUE_ERROR,
        ),
        _ => return Ok(()),
    };
    Err(DetailedConfigError::new(
        ErrorCategory::Validation,
        "invalid-datapath-config",
        source.clone(),
        setting,
        message,
    ))
}

impl Cli {
    /// Validate the operator file for `-t` without starting a runtime or opening daemon state.
    pub fn check_config(&self) -> anyhow::Result<()> {
        self.validate_object_option()?;
        load_operator_config(config_path_str(&self.config)?, &mut Vec::new())?;
        println!(
            "configuration file {} test is successful",
            self.config.display()
        );
        Ok(())
    }

    fn validate_object_option(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !PACKET_ONLY || self.bpf_object.is_none(),
            "--bpf-object requires legacy-tc support"
        );
        Ok(())
    }
}

async fn build_policy_plane(
    mut config: Config,
    ebpf_backend: Box<dyn ebpf::PolicyBackend>,
    resource_budget: control::ResourceBudget,
    degradations: Arc<degradations::Degradations>,
    report_pname: bool,
    host: control::PlaneHost,
) -> anyhow::Result<(control::ControlPlane, Arc<dns::upstream_pool::UpstreamPool>)> {
    let dns_socket_budget = dns::transport::DnsSocketBudget::new(resource_budget.dns_sockets);
    let prefixes = dns::ecs_probe::resolve_client_subnet(&mut config.dns).await;

    let traffic_geo = routing::GeoRequirements::for_traffic(&config.routing.rules);
    let dns_geo = routing::GeoRequirements::for_dns(&config.dns);
    let geo_sources = routing::GeoSourceSet::load(&traffic_geo.union(&dns_geo));
    let mut shared = routing::SharedMatchers::default();
    let router = routing::Router::from_config_sharing(
        &config.routing,
        &geo_sources,
        &mut shared,
        DatapathProfile::for_capture(host.embedded()),
    )?;
    info!("Router ready with {} compiled routes", router.route_count());
    if report_pname {
        ebpf::record_pname_routing(&router, ebpf_backend.as_ref(), &degradations);
    }

    let proxy_registry = std::sync::Arc::new(proxy::ProxyRegistry::default_resolver()?);
    info!(
        "Proxy registry ready ({} handlers)",
        proxy_registry.handler_count()
    );

    let dns_upstream_pool = std::sync::Arc::new(
        dns::upstream_pool::UpstreamPool::new_with_proxy_and_bootstrap(
            &config.dns.upstream,
            Some(proxy_registry.clone()),
            config.nodes.clone(),
            config.groups.clone(),
            honk_outbound::bootstrap::BootstrapResolver::parse(&config.global.bootstrap_resolver),
            config.dns.strategy,
        )?
        .with_socket_budget(dns_socket_budget.clone())
        .with_timeouts(
            std::time::Duration::from_millis(config.global.dns_resolve_timeout_ms),
            std::time::Duration::from_millis(
                config
                    .global
                    .connect_timeout_ms
                    .saturating_mul(2)
                    .max(6_000),
            ),
        ),
    );
    for u in &config.dns.upstream {
        info!(
            "DNS upstream config: name={} addr={} proto={:?} outbound={:?}",
            u.name, u.address, u.protocol, u.outbound
        );
    }
    let resources = dns::DnsResources::build(
        &config,
        dns_upstream_pool.clone(),
        &geo_sources,
        &mut shared,
        prefixes,
        None,
    )?;
    info!("DNS pipeline ready");

    let control_plane = control::ControlPlane::new_with_upstream_pool_and_budget(
        config,
        ebpf_backend,
        router,
        proxy_registry,
        resources,
        resource_budget,
        degradations,
        host,
    )?;
    Ok((control_plane, dns_upstream_pool))
}

fn admit_operator_config(
    config: Config,
    source: honk_config::diagnostic::SourceRef,
    diagnostics: &mut Vec<DetailedDiagnostic>,
) -> Result<Config, DetailedConfigError> {
    admit_operator_with(config, source, diagnostics, validate_packet_build)
}

fn admit_operator_with(
    config: Config,
    source: honk_config::diagnostic::SourceRef,
    diagnostics: &mut Vec<DetailedDiagnostic>,
    check: impl FnOnce(&Config, &honk_config::diagnostic::SourceRef) -> Result<(), DetailedConfigError>,
) -> Result<Config, DetailedConfigError> {
    config.append_diagnostics(source.clone(), diagnostics);
    let result = config.validate_detailed().and_then(|()| {
        check(&config, &source)?;
        subscription::validate_subscription_ids(&config.subscriptions).map_err(|_| {
            DetailedConfigError::new(
                ErrorCategory::Validation,
                "invalid-subscription-id",
                source.clone(),
                SettingPath::new("subscriptions").field("id"),
                "subscription IDs must be non-nil and unique",
            )
        })
    });
    let result = result.map_err(|mut error| {
        if error.diagnostic.span.is_none() {
            error.diagnostic.source = source;
        }
        error
    });
    finish_attempt(result.map(|()| config), diagnostics)
}

fn report_startup_failure(diagnostics: &[DetailedDiagnostic]) {
    for diagnostic in diagnostics.iter().filter(|diagnostic| !diagnostic.terminal) {
        eprintln!(
            "{:?} code={} setting={} value={}: {}",
            diagnostic.severity,
            diagnostic.code,
            diagnostic.setting,
            diagnostic.value,
            diagnostic.message,
        );
    }
}

/// Render one runtime admission rejection at the process reporting boundary.
pub(crate) fn report_runtime_admission_error(error: &DetailedConfigError) {
    let diagnostic = error.diagnostic.as_ref();
    tracing::warn!(
        code = diagnostic.code,
        setting = %diagnostic.setting,
        value = %diagnostic.value,
        "runtime configuration rejected: {}",
        diagnostic.message
    );
}

/// Startup failed after the backend, watcher and maintenance owners went live;
/// the singleton lock must outlive their joined cleanup.
async fn abort_startup(
    control_plane: &mut control::ControlPlane,
    subscriptions: subscription::SubscriptionSupervisor,
    error: anyhow::Error,
) -> anyhow::Error {
    let error = control_plane.abort_startup(error).await;
    if let Err(shutdown) = subscriptions.shutdown().await {
        warn!(%shutdown, "subscription startup state failed to stop");
    }
    error
}

fn validate_runtime_backend(config: &Config, cli: &Cli) -> anyhow::Result<()> {
    use honk_config::datapath::DatapathConfig;
    match &config.datapath {
        None | Some(DatapathConfig::Tc(_)) => {}
        Some(DatapathConfig::Xdp(_)) => {
            anyhow::ensure!(!cli.mock_ebpf, "XDP cannot be selected with --mock-ebpf");
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            anyhow::bail!("XDP requires Linux");
            #[cfg(any(target_os = "linux", target_os = "android"))]
            xdp::validate_config(config)?;
        }
        Some(DatapathConfig::Tun(_)) => {
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            anyhow::bail!("TUN requires Linux");
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                tun::validate_runtime(config, cli.mock_ebpf)?;
            }
        }
    }
    anyhow::ensure!(
        !cli.busy_poll_calibration_experiment
            || matches!(config.datapath, Some(DatapathConfig::Xdp(_))),
        "--busy-poll-calibration-experiment requires the explicit XDP backend"
    );
    Ok(())
}

// The daemon owns publication order; an installed management surface owns its store and listener.
#[async_trait::async_trait]
trait DaemonManagement: Send {
    fn database(&self) -> Option<(Arc<state::StateDb>, &std::path::Path)>;
    fn record_database(&mut self) -> anyhow::Result<()>;
    async fn observation(
        &mut self,
        plane: &control::ControlPlane,
    ) -> (Arc<observe::Observation>, Arc<dyn observe::Owner>);
    fn attach_provider(&self, auto_update: Arc<std::sync::atomic::AtomicBool>);
    async fn start(&mut self, plane: &mut control::ControlPlane) -> anyhow::Result<()>;
    async fn configuration(
        &mut self,
        plane: &mut control::ControlPlane,
        entry: &std::path::Path,
        commands: tokio::sync::mpsc::Sender<control::ControlCommand>,
        subscriptions: subscription::SubscriptionSupervisorHandle,
        caches: bool,
    ) -> Box<dyn Fn() -> bool + Send>;
    async fn shutdown(&mut self, failed: Option<&control::ControlPlane>);
}

#[cfg(feature = "native-api")]
const BOXPROXY_CONFIG_WRITE_OVERRIDE: &str =
    "experimental {\n    native_api {\n        config_write: false\n    }\n}";

/// Resolve the user-authored `.dae` file when official BoxProxy (`boxctl`)
/// launches `honk` via a generated `run/state/config/startup-config.dae` copy
/// with an appended `config_write: false` override block.
#[cfg(feature = "native-api")]
fn resolve_boxproxy_source_config(startup_config: &Path, data_dir: &Path) -> Option<PathBuf> {
    if startup_config.file_name()? != "startup-config.dae" {
        return None;
    }
    let startup_text = std::fs::read_to_string(startup_config).ok()?;
    let body = startup_text
        .trim_end()
        .strip_suffix(BOXPROXY_CONFIG_WRITE_OVERRIDE)?
        .trim_end();
    let data_override = format!("global {{\n    data_dir: '{}'\n}}", data_dir.to_str()?);
    let without_data_override = body.strip_suffix(&data_override).map(str::trim_end);
    let matches_source = |path: &Path| {
        path.is_file()
            && std::fs::read_to_string(path).is_ok_and(|source| {
                let source = source.trim_end();
                !source.is_empty() && (body == source || without_data_override == Some(source))
            })
    };
    let honk_dir = data_dir.parent()?;
    let default_cfg = honk_dir.join("config.dae");
    if matches_source(&default_cfg) {
        return Some(default_cfg);
    }
    let mut others: Vec<_> = std::fs::read_dir(honk_dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path != &default_cfg
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dae"))
        })
        .collect();
    others.sort_unstable();
    others.into_iter().find(|path| matches_source(path))
}

/// On Android, auto-promote `--store file` to `--store db` when the user's
/// config explicitly enables authorized `native_api.config_write: true`,
/// including when launched through official BoxProxy's generated
/// `startup-config.dae` wrapper.
#[cfg(feature = "native-api")]
fn maybe_upgrade_android_store(cli: &mut Cli) {
    if cli.store != ConfigStore::File {
        return;
    }
    let boxproxy_source = resolve_boxproxy_source_config(&cli.config, &cli.data_dir);
    let candidate = boxproxy_source.as_deref().unwrap_or(&cli.config);
    let Ok(path) = config_path_str(candidate) else {
        return;
    };
    let peek = match load_operator_config(path, &mut Vec::new()) {
        Ok(config) => config,
        Err(error) => {
            tracing::debug!(%error, "skipping automatic configuration store upgrade");
            return;
        }
    };
    let native = &peek.experimental.native_api;
    if !native.enabled || !native.config_write || !native.admin_authorized() {
        return;
    }
    let default_data_dir = Path::new(honk_config::paths::DEFAULT_DATA_DIR);
    let declared = Path::new(&peek.global.data_dir);
    if cli.data_dir == default_data_dir {
        cli.data_dir = peek.global.data_dir.into();
    } else if declared != default_data_dir && declared != cli.data_dir {
        return;
    }
    if let Some(source) = boxproxy_source {
        cli.config = source;
    }
    cli.store = ConfigStore::Db;
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    if cli.test_config {
        return cli.check_config();
    }
    cli.validate_object_option()?;
    let mut diagnostics = Vec::new();
    let has_var_lib = !cfg!(target_os = "android") && Path::new("/var/lib").is_dir();
    #[cfg(feature = "native-api")]
    let cli = {
        let mut cli = cli;
        if !has_var_lib {
            maybe_upgrade_android_store(&mut cli);
        }
        cli
    };
    #[cfg(feature = "native-api")]
    let load = {
        let source = native_api::store::startup::DaemonSource::new();
        move |cli: &Cli,
              diagnostics: &mut Vec<DetailedDiagnostic>,
              claim: &mut dyn FnMut(&Config) -> anyhow::Result<()>| {
            let (config, source) = source.load(cli, diagnostics, claim)?;
            Ok::<_, anyhow::Error>((config, move |registry, console, file, filter| {
                Some(native_api::DaemonSurface::install(
                    source, registry, console, file, filter,
                ))
            }))
        }
    };
    #[cfg(not(feature = "native-api"))]
    let load = {
        anyhow::ensure!(
            cli.store == ConfigStore::File,
            "--store db needs the native-api feature"
        );
        |cli: &Cli,
         diagnostics: &mut Vec<DetailedDiagnostic>,
         _: &mut dyn FnMut(&Config) -> anyhow::Result<()>|
         -> anyhow::Result<_> {
            let config = load_operator_config(config_path_str(&cli.config)?, diagnostics)?;
            anyhow::ensure!(
                !config.experimental.native_api.enabled,
                "native-api feature is required"
            );
            Ok((config, |registry, _, _, _| {
                tracing_subscriber::util::SubscriberInitExt::init(registry);
                None::<Box<dyn DaemonManagement>>
            }))
        }
    };
    let mock_mode = cli.mock_ebpf || cfg!(not(feature = "legacy-tc"));
    // Everything else in `run` drops before it.
    let mut _instance_lock = if PACKET_ONLY {
        None
    } else {
        instance_lock(mock_mode)?
    };
    if !mock_mode {
        ensure_dedicated_cgroup();
    }
    let mut claim_packet = |config: &Config| -> anyhow::Result<()> {
        if PACKET_ONLY {
            validate_runtime_backend(config, &cli)?;
            if _instance_lock.is_none() {
                _instance_lock = instance_lock(false)?;
            }
        }
        Ok(())
    };
    let startup = (|| -> anyhow::Result<_> {
        let (mut config, configure_logs) = load(&cli, &mut diagnostics, &mut claim_packet)?;
        #[cfg(not(feature = "dns-syslog"))]
        audit::validate_config(&config.global)?;
        claim_packet(&config)?;
        let requested_data_dir = if config.global.data_dir != honk_config::paths::DEFAULT_DATA_DIR {
            PathBuf::from(&config.global.data_dir)
        } else if cli.data_dir != Path::new(honk_config::paths::DEFAULT_DATA_DIR) || has_var_lib {
            cli.data_dir.clone()
        } else {
            cli.config
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(|parent| parent.join("data"))
                .unwrap_or_else(|| PathBuf::from(&config.global.data_dir))
        };
        let (runtime_data_dir, data_dir_creation_error) =
            prepare_runtime_data_dir(&requested_data_dir)?;
        anyhow::ensure!(
            cli.store == ConfigStore::File || runtime_data_dir == requested_data_dir,
            "the configuration db needs its data directory {}; refusing to fall back to {}",
            requested_data_dir.display(),
            runtime_data_dir.display()
        );
        anyhow::ensure!(
            !(config.experimental.native_api.enabled
                && config.experimental.native_api.password_auth
                && runtime_data_dir != requested_data_dir),
            "native API password login needs its configured data directory {}; refusing to fall back to {}",
            requested_data_dir.display(),
            runtime_data_dir.display()
        );
        honk_config::paths::set_data_dir(runtime_data_dir).map_err(|requested| {
            anyhow::anyhow!(
                "runtime data directory is already {}; cannot switch to {}",
                honk_config::paths::data_dir().display(),
                requested.display()
            )
        })?;
        // Make `direct`/`block` usable as group members without declaring them
        // in the config (Direct/Block protocols → DirectHandler/BlockHandler).
        config.ensure_builtin_nodes();

        // Effective log level: --debug flag > RUST_LOG env > config log_level >
        // "info".
        let config_level = match config.global.log_level.trim() {
            "" => "info",
            other => other,
        };
        let default_level = if cli.debug { "debug" } else { config_level };
        let env_filter =
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new(format!("{default_level},{QUIET_LOG_TARGETS}"))
            });

        let log_file_path = resolved_log_file_path(&config, cli.log_file.as_deref());
        let (log_file_layer, log_file_level) = if let Some(path) = log_file_path.as_ref() {
            let file = RotatingLogFile::open(path, LOG_FILE_LIMIT)?;
            let (filter, level) = tracing_subscriber::reload::Layer::new(env_filter.clone());
            (
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_timer(LocalTime)
                        .with_ansi(false)
                        .with_writer(std::sync::Mutex::new(file))
                        .with_filter(filter),
                ),
                Some(level),
            )
        } else {
            (None, None)
        };
        Ok((
            config,
            configure_logs,
            requested_data_dir,
            data_dir_creation_error,
            log_file_path,
            log_file_layer,
            log_file_level,
            env_filter,
        ))
    })();
    let (
        mut config,
        configure_logs,
        requested_data_dir,
        data_dir_creation_error,
        log_file_path,
        log_file_layer,
        log_file_level,
        env_filter,
    ) = match startup {
        Ok(startup) => startup,
        Err(error) => {
            report_startup_failure(&diagnostics);
            return Err(error);
        }
    };
    use honk_config::datapath::DatapathConfig;
    let (packet_mode, xdp_mode, backend_name) = match &config.datapath {
        None | Some(DatapathConfig::Tc(_)) => (false, false, "tc"),
        Some(DatapathConfig::Xdp(_)) => (true, true, "xdp"),
        Some(DatapathConfig::Tun(_)) => (true, false, "tun"),
    };
    if !PACKET_ONLY {
        validate_runtime_backend(&config, &cli)?;
    }
    let tc_mode = !packet_mode && !mock_mode;
    let _packet_instance_lock = if !PACKET_ONLY && packet_mode && mock_mode {
        instance_lock(false)?
    } else {
        None
    };
    let packet_admission = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pname_support = Arc::new(parking_lot::RwLock::new(ebpf::PnameSupport::Unavailable));

    // Console, optional file, and Clash API output use independent layers.
    // With no `/logs` subscription, the API layer contributes no callsite interest.
    #[cfg(feature = "clash-api")]
    let (clash_log_layer, clash_log_handle) = clash_api::logs::layer();

    use tracing_subscriber::prelude::*;
    let (console_filter, console_level) =
        tracing_subscriber::reload::Layer::new(env_filter.clone());
    let registry = tracing_subscriber::registry()
        .with(console_log_layer(
            cli.disable_timestamp,
            console_ansi(
                std::io::IsTerminal::is_terminal(&std::io::stdout()),
                std::env::var_os("NO_COLOR").as_deref(),
            ),
            std::io::stdout,
            console_filter,
        ))
        .with(log_file_layer);
    #[cfg(feature = "clash-api")]
    let registry = registry.with(clash_log_layer);
    let mut management = configure_logs(registry, console_level, log_file_level, env_filter);

    info!("honk-core {} starting", VERSION);
    info!("Config: {}", cli.config.display());
    if let Some(error) = data_dir_creation_error {
        warn!(
            requested = %requested_data_dir.display(),
            fallback = %honk_config::paths::data_dir().display(),
            %error,
            "Runtime data directory is unusable; using process working directory"
        );
    }
    report_detailed_diagnostics(&diagnostics);
    info!(directory = %honk_config::paths::data_dir().display(), "Runtime data directory configured");
    let degradations = Arc::new(degradations::Degradations::default());
    let (state_db, state_reset) =
        open_state_db(&cli, &config, honk_config::paths::data_dir(), &degradations)?;
    let (state_db, config_dir) = match management.as_ref().and_then(|surface| surface.database()) {
        Some((db, entry)) => (Some(db), entry.parent()),
        None => (state_db, cli.config.parent()),
    };
    let legacy_cache = {
        let (path, cache_id) = config.experimental.cache_file.legacy_cache_file();
        state::import::LegacyCache::locate(path, cache_id, config_dir)
    };
    if let Some(path) = log_file_path.as_ref() {
        info!(path = %path.display(), "File logging enabled");
    }

    let effective_nofile = match raise_nofile_rlimit() {
        Ok(limit) => limit,
        Err(error) => {
            warn!(%error, "Failed to read NOFILE rlimit; using conservative budget");
            1_024
        }
    };
    let mut resource_budget = control::ResourceBudget::for_nofile(effective_nofile);
    match control::resource_budget::effective_memory(std::path::Path::new("/proc")) {
        Some((bytes, source)) => resource_budget = resource_budget.with_memory(bytes, source),
        None => warn!("Effective memory unavailable; using default memory budgets"),
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let process_polling = if xdp_mode {
        Some(control::ProcessPollBudget::initialize_process(
            cli.busy_poll_calibration_experiment,
        )?)
    } else {
        None
    };
    let tcp_flow_max = resource_budget.active_tcp_flows.saturating_mul(2);
    if tcp_flow_max < 256 {
        warn!(
            nofile = resource_budget.effective_nofile,
            tcp_floor = resource_budget.active_tcp_flows,
            tcp_max = tcp_flow_max,
            "Low TCP flow admission ceiling; raise RLIMIT_NOFILE in the service limits to avoid gateway-wide backpressure"
        );
    }

    honk_outbound::util::init_dae_socket_mark(
        config.global.effective_so_mark(),
        config.required_socket_mark().is_some(),
    )?;
    honk_outbound::proxy::wireguard::init_memory_share(resource_budget.wireguard_memory)?;

    // Install the bootstrap resolver for proxy-server hostname lookups so
    // node dials never depend on the (potentially self-intercepted) regular
    // DNS path — without it a restart can deadlock: nodes are unreachable
    // because their hostnames do not resolve, and the hostnames do not
    // resolve because no node is reachable yet.
    honk_outbound::bootstrap::set_global(honk_outbound::bootstrap::BootstrapResolver::parse(
        &config.global.bootstrap_resolver,
    ));
    honk_outbound::bootstrap::set_global_fallback(
        honk_outbound::bootstrap::BootstrapResolver::parse(&config.global.fallback_resolver),
    );
    if !config.global.bootstrap_resolver.is_empty() {
        info!("Bootstrap resolver: {}", config.global.bootstrap_resolver);
    }
    if !config.global.fallback_resolver.is_empty() {
        info!(
            "Fallback bootstrap resolver: {}",
            config.global.fallback_resolver
        );
    }

    if let Some(surface) = management.as_mut() {
        surface.record_database()?;
    }
    let claimed = claim_state(
        state_db,
        state_reset,
        &config,
        honk_config::paths::data_dir(),
        subscription::legacy_store_roots(),
        &degradations,
    );
    let state_db = claimed.state_db;
    let auto_update = subscription::SubscriptionSettings::load(state_db.clone()).await?;

    // A valid stored body makes network refresh non-blocking for startup.
    // Missing subscriptions still get the bounded first-fetch grace period;
    // every fetch continues in the background after the control plane starts.
    let mut subscription_supervisor =
        subscription::SubscriptionSupervisor::prepare_with_auto_update(
            &mut config,
            claimed.subscriptions,
            diagnostics,
            auto_update.clone(),
        )
        .await?;
    let startup_diagnostics = subscription_supervisor.take_startup_diagnostics();

    config = config
        .assemble(honk_config::parser::resolve_group_filters)
        .map_err(|error| anyhow::anyhow!("invalid assembled configuration: {error}"))?;
    for group in &config.groups {
        info!(
            "Group '{}' resolved {} node(s)",
            group.name,
            group.nodes.len()
        );
    }

    info!(
        "Loaded {} nodes, {} groups, {} routing rules",
        config.nodes.len(),
        config.groups.len(),
        config.routing.rules.len()
    );

    // The old instance owns queue 320 until this lock is released. Check
    // NFQUEUE only after the handoff so a transient busy result cannot turn
    // a healthy restart into a permanently degraded process.
    let nfqueue_unavailable = !packet_mode && prepare_nfqueue_startup(&mut config, mock_mode);

    if tc_mode {
        // QUIC socket headroom: the default 208 KiB rmem/wmem caps a
        // ~1ms-RTT QUIC path at ~2 Gbps (setsockopt is clamped to 2×max).
        // Raise the ceiling so the 8 MiB SO_RCVBUF/SO_SNDBUF requests in
        // honk-outbound's marked_udp_socket actually land. Best-effort —
        // caps, not allocations.
        for (key, val) in [
            ("net.core.rmem_max", "16777216"),
            ("net.core.wmem_max", "16777216"),
        ] {
            if let Err(e) = sysctl::set_sysctl(key, val) {
                warn!("failed to set {}={}: {}", key, val, e);
            }
        }
    }

    let started = ebpf::start_backend(
        &cli,
        &config,
        &degradations,
        &packet_admission,
        &pname_support,
    )
    .await?;
    #[cfg(feature = "legacy-tc")]
    let (_dae0_guard, interface_handoff) = started.interfaces.unzip();

    let native_enabled = config.experimental.native_api.enabled;
    let (mut control_plane, dns_upstream_pool) = build_policy_plane(
        config,
        started.policy,
        resource_budget,
        Arc::clone(&degradations),
        !packet_mode,
        control::PlaneHost::Daemon,
    )
    .await?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(publisher) = process_polling {
        control_plane =
            control_plane.with_process_polling(control::PollBudgetBinding::Publisher(publisher))?;
    }
    honk_outbound::bootstrap::set_node_host_resolver(Some(dns::node_host::resolver(
        &control_plane.dns_service(),
    )));
    if nfqueue_unavailable {
        control_plane
            .startup_downgrades()
            .record_nfqueue_unavailable();
    }
    if native_enabled && let Some(surface) = management.as_mut() {
        let (core, owner) = surface.observation(&control_plane).await;
        control_plane.attach_observation(core, Some(owner)).await;
        surface.attach_provider(auto_update);
    }
    control_plane
        .install_startup_diagnostics(startup_diagnostics)
        .await;
    control_plane.set_log_file_override(cli.log_file, log_file_path);
    #[cfg(feature = "legacy-tc")]
    control_plane.set_iface_watcher(interface_handoff.map(|handoff| {
        ebpf::real::IfaceWatcher::spawn(
            control_plane.policy_backend_handle(),
            control_plane.published(),
            control_plane.command_sender(),
            Arc::clone(&degradations),
            handoff,
        )
    }));

    dns_upstream_pool.set_published(control_plane.published().downgrade());
    // The initial runtime owns the pool now; keeping this handle would pin the
    // startup traffic router snapshot after that runtime retires.
    drop(dns_upstream_pool);

    // Runtime state (selector choices, clash mode): with
    // `experimental.cache_file` enabled, imports a legacy cache.db, restores
    // Selector choices, and wires change persistence into the group manager.
    control_plane
        .init_cache_db(state_db, Some(legacy_cache))
        .await;

    #[cfg(feature = "clash-api")]
    let clash_cfg = control_plane
        .published()
        .load()
        .config
        .experimental
        .clash_api
        .clone();
    let mode_value = if native_enabled {
        mode::ModeState::native()
    } else {
        #[cfg(feature = "clash-api")]
        {
            let db = control_plane.mode_db();
            let mode = startup_clash_mode(db.as_deref(), &clash_cfg.default_mode);
            let cached = db.as_ref().and_then(|db| db.load_clash_global());
            let config = control_plane.published().load().config.clone();
            let names = config
                .groups
                .iter()
                .map(|g| &g.name)
                .chain(config.nodes.iter().map(|n| &n.name));
            let selected = cached
                .filter(|name| names.clone().any(|candidate| candidate == name))
                .or_else(|| names.into_iter().next().cloned())
                .unwrap_or_default();
            mode::ModeState::new(&mode, selected)
        }
        #[cfg(not(feature = "clash-api"))]
        {
            mode::ModeState::new("Rule", "")
        }
    };
    let mode_state: mode::SharedModeState =
        std::sync::Arc::new(parking_lot::RwLock::new(mode_value));
    control_plane.set_mode_state(mode_state.clone());
    if let Err(error) = control_plane.start_datapath_flags_coordinator() {
        return Err(abort_startup(&mut control_plane, subscription_supervisor, error).await);
    }

    if native_enabled
        && let Some(surface) = management.as_mut()
        && let Err(error) = surface.start(&mut control_plane).await
    {
        return Err(abort_startup(&mut control_plane, subscription_supervisor, error).await);
    }

    // Starts only when external_controller is configured; bind/parse
    // failures are logged and never abort startup.
    #[cfg(feature = "clash-api")]
    if !clash_cfg.external_controller.is_empty() {
        let external_ui = if clash_cfg.external_ui.is_empty() {
            String::new()
        } else {
            honk_config::paths::resolve_dependency_path(&clash_cfg.external_ui)
                .to_string_lossy()
                .into_owned()
        };
        // A bare ":port" listens on all IPv4 interfaces.
        let listen_str = if clash_cfg.external_controller.starts_with(':') {
            format!("0.0.0.0{}", clash_cfg.external_controller)
        } else {
            clash_cfg.external_controller.clone()
        };
        match listen_str.parse::<std::net::SocketAddr>() {
            Ok(listen) => {
                let stream_samplers = std::sync::Arc::new(clash_api::StreamSamplers::new());
                let connection_tracker = control_plane.connection_tracker();
                let state = std::sync::Arc::new(clash_api::ClashState {
                    published: control_plane.published(),
                    stats: control_plane.stats_handle(),
                    alive_set: control_plane.alive_set(),

                    cache_db: control_plane.cache_db(),
                    connection_tracker,
                    proxy_registry: control_plane.proxy_registry(),

                    mode_state,
                    datapath_flags: control_plane
                        .datapath_flags_handle()
                        .expect("datapath flags writer started above"),
                    control: Some(control_plane.control_client()),
                    ui_download: control_plane.ui_download_handle(),
                    secret: clash_cfg.secret,
                    connection_pool: control_plane.connection_pool(),
                    external_ui,

                    log_handle: clash_log_handle,
                    dns_service: control_plane.dns_service(),
                    stream_samplers,
                });
                tokio::spawn(clash_api::serve(state, listen));
            }
            Err(error) => {
                warn!(
                    "invalid clash_api external_controller '{}': {}",
                    clash_cfg.external_controller, error
                );
            }
        }
    }

    info!(backend = backend_name, "Starting selected datapath owner");

    let cmd_tx = control_plane.command_sender();

    subscription_supervisor.route_through(download_route::SharedOutbounds {
        published: control_plane.published(),
        proxy_registry: control_plane.proxy_registry(),
    });
    let provider_cache = subscription_supervisor.start(cmd_tx.clone());
    control_plane.attach_subscriptions(subscription_supervisor.handle());
    let reload_subscription_supervisor = subscription_supervisor.handle();
    let request_sighup = match management.as_mut().filter(|_| native_enabled) {
        Some(surface) => Some(
            surface
                .configuration(
                    &mut control_plane,
                    &cli.config,
                    cmd_tx.clone(),
                    reload_subscription_supervisor.clone(),
                    provider_cache,
                )
                .await,
        ),
        None => None,
    };

    // SIGHUP handler: reload configuration from disk and push it to the
    // control plane without interrupting established connections.
    let config_path = cli.config;
    let reload_tx = cmd_tx.clone();
    let mut activation =
        configuration::Activation::new(reload_tx.clone(), reload_subscription_supervisor);
    let sighup_handle = tokio::spawn(async move {
        let mut sighup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        {
            Ok(s) => s,
            Err(e) => {
                warn!("failed to register SIGHUP handler: {}", e);
                return;
            }
        };
        let mut request_id = 0u64;
        loop {
            sighup.recv().await;
            request_id = request_id.wrapping_add(1).max(1);
            info!("SIGHUP reload request {request_id} received");
            if let Some(request) = &request_sighup {
                if !request() {
                    warn!("SIGHUP reload coordinator is unavailable or busy");
                }
                continue;
            }
            let mut diagnostics = Vec::new();
            let result = config_path_str(&config_path).and_then(|path| {
                load_operator_config(path, &mut diagnostics).map_err(anyhow::Error::from)
            });
            report_detailed_diagnostics(&diagnostics);
            match result {
                Ok(mut new_config) => {
                    new_config.ensure_builtin_nodes();
                    match activation
                        .activate(configuration::ActivationRequest {
                            candidate: new_config,
                            diagnostics,
                            sources: None,
                            expected_group_revision: None,
                            deferred_provider: None,
                        })
                        .await
                    {
                        Ok(_) | Err(configuration::ActivationFailure::Rejected) => {}
                        Err(configuration::ActivationFailure::Degraded(generation)) => {
                            warn!(generation, "SIGHUP reload committed with degraded datapath");
                        }
                        Err(configuration::ActivationFailure::Reconciliation(generation)) => {
                            error!(generation, "SIGHUP reload worker reconciliation failed");
                            break;
                        }
                        Err(failure) => {
                            error!(?failure, "SIGHUP reload request {request_id} failed");
                            let _ = reload_tx.send(control::ControlCommand::Shutdown).await;
                            break;
                        }
                    }
                }
                Err(error) => {
                    warn!("SIGHUP reload request {request_id} rejected: {error}")
                }
            }
        }
    });

    let shutdown_intent = control_plane.shutdown_intent();
    let sig_handle = tokio::spawn(async move {
        // The shell may start us with SIGINT/SIGTERM ignored (e.g. background
        // job). Reset them to the default disposition so tokio can install its
        // own handlers.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
        }

        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("failed to register SIGINT handler");
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to register SIGTERM handler");

        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT, shutting down...");
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, shutting down...");
            }
        }
        shutdown_intent.request();
        let _ = cmd_tx.send(control::ControlCommand::Shutdown).await;
    });

    // Under a service manager nobody is at a terminal to press it.
    if std::io::IsTerminal::is_terminal(&std::io::stdin())
        || std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        info!("honk-core is running. Press Ctrl+C to stop.");
    } else {
        info!("honk-core is running.");
    }
    let (control_plane, control_result) = match (packet_mode, xdp_mode) {
        #[cfg(all(feature = "packet-ebpf", not(feature = "legacy-tc")))]
        (false, _) => anyhow::bail!(TC_BUILD_ERROR),
        #[cfg(any(feature = "legacy-tc", not(feature = "packet-ebpf")))]
        (false, _) => {
            let result = control_plane.run().await;
            (Some(control_plane), result)
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        (true, true) => xdp::run(control_plane, packet_admission, pname_support).await,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        (true, false) => {
            tun::run(
                control_plane,
                &cli.bpf_pin_root,
                packet_admission,
                pname_support,
            )
            .await
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        (true, _) => unreachable!("packet device admission requires Linux"),
    };
    finish_daemon_run(
        backend_name,
        control_plane,
        control_result,
        async |failed| match management.as_mut().filter(|_| native_enabled) {
            Some(surface) => surface.shutdown(failed).await,
            None => publish_failure(failed).await,
        },
        [sig_handle, sighup_handle],
        subscription_supervisor.shutdown(),
    )
    .await
}

async fn publish_failure(failed: Option<&control::ControlPlane>) {
    if let Some(plane) = failed {
        plane.publish_phase(control::EnginePhase::Failed);
    }
}

async fn finish_daemon_run(
    backend_name: &str,
    mut control_plane: Option<control::ControlPlane>,
    control_result: anyhow::Result<()>,
    shutdown_management: impl AsyncFnOnce(Option<&control::ControlPlane>),
    signals: [tokio::task::JoinHandle<()>; 2],
    subscription_shutdown: impl Future<Output = anyhow::Result<usize>>,
) -> anyhow::Result<()> {
    if let Err(error) = &control_result {
        error!(backend = backend_name, error = %format_args!("{error:#}"), "Datapath exited with error; stopping services");
    }
    // No command loop took this receiver. Drop its replies before joining their waiters.
    let unstarted_control = match &mut control_plane {
        Some(plane) => plane.close_unstarted_commands().await,
        None => false,
    };
    shutdown_management(control_plane.as_ref().filter(|_| control_result.is_err())).await;

    // Signal systemd that we're stopping (Type=notify)
    #[cfg(target_os = "linux")]
    let _ = libsystemd::daemon::notify(false, &[libsystemd::daemon::NotifyState::Stopping]);

    for signal in &signals {
        signal.abort();
    }
    for signal in signals {
        let _ = signal.await;
    }
    let subscription_result = subscription_shutdown.await;
    if unstarted_control
        && let Some(plane) = control_plane.as_mut()
        && let Err(error) = plane.finalize_userspace_shutdown().await
    {
        warn!(%error, "Failed to finalize unstarted control plane shutdown");
    }
    drop(control_plane);
    info!("honk-core stopped");

    control_result?;
    anyhow::ensure!(
        subscription_result? == 0,
        "subscription tasks remained after shutdown"
    );
    Ok(())
}

#[cfg(test)]
mod startup_lifecycle_tests {
    use super::{
        ClashCommand, Cli, RotatingLogFile, acquire_instance_lock, load_operator_config,
        prepare_nfqueue_startup, prepare_runtime_data_dir, prepare_runtime_data_dir_with_fallback,
        publish_instance_pid, running_instance_pid,
    };
    use crate::logging::open_log_file;
    use clap::Parser;

    #[test]
    fn included_dns_pipeline_is_admitted_for_execution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("entry.dae");
        std::fs::write(&root, "include { policy.dae }").unwrap();
        std::fs::write(
            dir.path().join("policy.dae"),
            "dns {\n resolver { fixed: reply(192.0.2.55) }\n routing { fallback: fixed }\n}",
        )
        .unwrap();
        let cfg = load_operator_config(root.to_str().unwrap(), &mut Vec::new()).unwrap();
        assert!(
            crate::dns::DnsResources::for_config(&cfg.dns)
                .unwrap()
                .compiled()
                .resolve_cache_id("fixed")
                .is_some()
        );
    }

    #[test]
    fn a_reset_that_cannot_run_leaves_honk_running_without_persistence() {
        let directory = tempfile::tempdir().unwrap();
        drop(crate::state::StateDb::open(directory.path()).unwrap());
        let held = crate::state::StateDb::open(directory.path()).unwrap();
        let degradations = crate::degradations::Degradations::default();
        assert!(crate::state::startup::reset_non_strict(directory.path(), &degradations).is_none());
        let issue = degradations
            .get(crate::degradations::Component::Persistence)
            .expect("the failed reset is reported");
        // The reset's own failure is the cause, not the corruption.
        assert_eq!(issue.reason, "in_use");
        drop(held);
    }

    #[test]
    fn a_failed_reopen_bounds_the_log_to_twice_the_limit() {
        use std::io::Write as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("honk.log");
        let mut log = RotatingLogFile::open(&path, 100).unwrap();
        log.fail_reopen = true;
        for _ in 0..20 {
            log.write_all(format!("{}\n", "x".repeat(59)).as_bytes())
                .unwrap();
        }
        let rotated = std::fs::metadata(directory.path().join("honk.log.1")).unwrap();
        assert!(
            rotated.len() <= 200,
            "{} bytes after a failed reopen",
            rotated.len()
        );
        assert!(!path.exists());
    }

    #[test]
    fn two_writers_sharing_the_log_rotate_it_once() {
        use std::io::Write as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("honk.log");
        let mut first = RotatingLogFile::open(&path, 100).unwrap();
        let mut second = RotatingLogFile::open(&path, 100).unwrap();
        let line = |text: &str| format!("{}\n", text.repeat(59));
        first.write_all(line("a").as_bytes()).unwrap();
        second.write_all(line("b").as_bytes()).unwrap();
        first.write_all(line("c").as_bytes()).unwrap();
        second.write_all(line("d").as_bytes()).unwrap();
        let rotated = std::fs::read_to_string(directory.path().join("honk.log.1")).unwrap();
        assert_eq!(rotated, format!("{}\n{}\n", "a".repeat(59), "b".repeat(59)));
        let current = std::fs::read_to_string(&path).unwrap();
        assert_eq!(current, format!("{}\n{}\n", "c".repeat(59), "d".repeat(59)));
    }

    #[test]
    fn the_log_file_rotates_into_one_private_copy() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("honk.log");
        let rotated = directory.path().join("honk.log.1");
        let mut log = RotatingLogFile::open(&path, 100).unwrap();
        for line in ["a", "b", "c", "d"] {
            log.write_all(line.repeat(59).as_bytes()).unwrap();
            log.write_all(b"\n").unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "d".repeat(59) + "\n"
        );
        assert_eq!(
            std::fs::read_to_string(&rotated).unwrap(),
            "c".repeat(59) + "\n"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
        for file in [&path, &rotated] {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_non_strict_state_db_that_cannot_be_used_leaves_honk_running() {
        use std::os::unix::fs::PermissionsExt as _;

        let cli = Cli::parse_from(["honk-core"]);
        let mut config = honk_config::Config::default();
        config.experimental.cache_file.enabled = Some(true);

        let unsafe_dir = tempfile::tempdir().unwrap();
        let state = unsafe_dir.path().join(crate::state::STATE_DIR);
        std::fs::create_dir(&state).unwrap();
        // Only a writable directory is still refused; readable ones are tightened.
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o775)).unwrap();
        let reason = |degradations: &crate::degradations::Degradations| {
            degradations
                .get(crate::degradations::Component::Persistence)
                .map(|issue| issue.reason)
        };
        let degradations = crate::degradations::Degradations::default();
        let (db, reset) =
            super::open_state_db(&cli, &config, unsafe_dir.path(), &degradations).unwrap();
        assert!(db.is_none() && !reset);
        assert_eq!(reason(&degradations), Some("unsafe"));
        let entry = degradations.snapshot().pop().unwrap();
        assert_eq!(entry.rule, Some("group_or_other_bits"));

        let locked_dir = tempfile::tempdir().unwrap();
        drop(crate::state::StateDb::open(locked_dir.path()).unwrap());
        let held = nix::fcntl::Flock::lock(
            std::fs::File::open(locked_dir.path().join(crate::state::STATE_DIR)).unwrap(),
            nix::fcntl::FlockArg::LockExclusiveNonblock,
        )
        .unwrap();
        let degradations = crate::degradations::Degradations::default();
        let (db, reset) =
            super::open_state_db(&cli, &config, locked_dir.path(), &degradations).unwrap();
        assert!(db.is_none() && !reset);
        assert_eq!(reason(&degradations), Some("locked"));
        drop(held);

        // Password mode makes the db strict: the same unsafe directory refuses startup.
        config.experimental.native_api.password_auth = true;
        assert!(
            super::open_state_db(&cli, &config, unsafe_dir.path(), &Default::default()).is_err()
        );

        // A newer schema refuses startup either way.
        config.experimental.native_api.password_auth = false;
        let newer_dir = tempfile::tempdir().unwrap();
        drop(crate::state::StateDb::open(newer_dir.path()).unwrap());
        rusqlite::Connection::open(
            newer_dir
                .path()
                .join(crate::state::STATE_DIR)
                .join(crate::state::DB_FILE),
        )
        .unwrap()
        .execute_batch(&format!(
            "PRAGMA user_version = {}",
            crate::state::SCHEMA_VERSION + 1
        ))
        .unwrap();
        assert!(
            super::open_state_db(&cli, &config, newer_dir.path(), &Default::default()).is_err()
        );
    }

    #[test]
    fn nfqueue_requested_with_mock_backend_falls_back_to_disabled() {
        let mut config = honk_config::Config::default();
        config.global.nfqueue_enable = true;
        assert!(prepare_nfqueue_startup(&mut config, true));
        assert!(!config.global.nfqueue_enable);
    }

    #[cfg(not(feature = "legacy-tc"))]
    #[test]
    fn nfqueue_requested_without_ebpf_falls_back_to_disabled() {
        let mut config = honk_config::Config::default();
        config.global.nfqueue_enable = true;
        assert!(prepare_nfqueue_startup(&mut config, false));
        assert!(!config.global.nfqueue_enable);
    }

    #[test]
    fn config_reserved_mark_mask_matches_datapath_abi() {
        assert_eq!(
            honk_config::routing::DATAPATH_RESERVED_MARK_MASK,
            honk_ebpf_common::SKB_MARK_RESERVED_MASK,
        );
    }

    #[test]
    fn missing_runtime_data_directory_is_created() {
        let root = tempfile::tempdir().expect("create temporary directory");
        let data_dir = root.path().join("nested/data");
        assert!(!data_dir.exists());

        let (effective, error) =
            prepare_runtime_data_dir(&data_dir).expect("prepare runtime data directory");

        assert_eq!(effective, data_dir);
        assert!(error.is_none());
        assert!(effective.is_dir());
        assert_eq!(std::fs::read_dir(&effective).unwrap().count(), 0);
    }

    #[test]
    fn runtime_data_directory_symlink_remains_usable() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("create temporary directory");
        let target = root.path().join("data");
        let link = root.path().join("data-link");
        std::fs::create_dir(&target).expect("create data directory");
        symlink(&target, &link).expect("create data directory symlink");

        let (effective, error) = prepare_runtime_data_dir_with_fallback(&link, || {
            Ok(root.path().join("unused-fallback"))
        })
        .expect("prepare symlinked runtime data directory");
        assert_eq!(effective, link);
        assert!(error.is_none());
    }

    #[test]
    fn existing_read_only_data_directory_uses_writable_fallback() {
        let fallback = tempfile::tempdir().expect("create fallback directory");

        let (effective, error) =
            prepare_runtime_data_dir_with_fallback(std::path::Path::new("/proc"), || {
                Ok(fallback.path().to_path_buf())
            })
            .expect("prepare fallback data directory");

        assert_eq!(effective, fallback.path());
        assert!(error.is_some());
    }

    #[test]
    fn unusable_data_directory_and_fallback_preserve_both_errors() {
        let root = tempfile::tempdir().expect("create temporary directory");
        let invalid = root.path().join("not-a-directory");
        std::fs::write(&invalid, "file").expect("create blocking file");

        let error = prepare_runtime_data_dir_with_fallback(&invalid, || {
            Ok(std::path::PathBuf::from("/proc"))
        })
        .expect_err("reject unusable fallback");
        let message = error.to_string();
        assert!(message.contains(&invalid.display().to_string()));
        assert!(message.contains("/proc"));
        assert!(message.contains("fallback"));
    }

    #[test]
    fn new_log_file_is_private_regular_and_existing_mode_is_preserved() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().expect("create temporary directory");
        let path = root.path().join("logs/honk.log");
        drop(open_log_file(&path).expect("create log file"));
        let metadata = std::fs::metadata(&path).expect("read log metadata");
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
            .expect("set existing log permissions");
        drop(open_log_file(&path).expect("reopen existing log file"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn log_symlink_is_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("create temporary directory");
        let target = root.path().join("target.log");
        let link = root.path().join("honk.log");
        std::fs::write(&target, "unchanged").expect("create target");
        symlink(&target, &link).expect("create log symlink");

        assert!(open_log_file(&link).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "unchanged");
    }

    #[test]
    fn non_regular_log_destination_is_rejected() {
        assert!(open_log_file(std::path::Path::new("/dev/null")).is_err());
    }

    #[test]
    fn log_file_option_parses() {
        let cli =
            Cli::try_parse_from(["honk-core", "--log-file", "/var/log/honk/cli.log", "reload"])
                .expect("parse log file option");
        assert_eq!(
            cli.log_file.as_deref(),
            Some(std::path::Path::new("/var/log/honk/cli.log"))
        );
    }

    #[test]
    fn reload_command_targets_only_a_locked_instance() {
        let cli = Cli::try_parse_from(["honk-core", "reload"]).expect("parse reload command");
        assert!(matches!(cli.command, Some(ClashCommand::Reload)));

        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("honk-core.lock");
        let file = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .expect("open instance lock");
        let mut lock = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .expect("acquire instance lock");
        publish_instance_pid(&mut lock).expect("publish instance PID");

        assert_eq!(
            running_instance_pid(&path).expect("read locked instance PID"),
            std::process::id() as libc::pid_t
        );
        drop(lock);
        assert!(running_instance_pid(&path).is_err());
    }

    #[test]
    fn a_refused_instance_lock_names_the_holder_and_the_wait() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path = directory.path().join("honk-core.lock");
        let wait = std::time::Duration::ZERO;
        let _held = acquire_instance_lock(&path, wait).expect("take instance lock");
        let error = acquire_instance_lock(&path, wait).unwrap_err().to_string();
        assert!(
            error.contains(&format!("PID {}", std::process::id())),
            "{error}"
        );
        assert!(error.contains("within 0s"), "{error}");
    }

    #[cfg(all(feature = "packet-ebpf", not(feature = "legacy-tc")))]
    #[tokio::test]
    async fn packet_only_rejection_precedes_lock_and_directory_creation() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("config.dae");
        let data = temp.path().join("uncreated");
        let lock = temp.path().join("instance.lock");
        std::fs::write(
            &entry,
            format!("global {{ data_dir: '{}' }}\n", data.display()),
        )
        .unwrap();
        super::TEST_INSTANCE_LOCK.with(|slot| slot.replace(Some(lock.clone())));
        for extra in [
            vec![],
            vec!["--mock-ebpf"],
            vec!["--bpf-object", "/missing-object"],
        ] {
            let mut args = vec!["honk-core", "--config", entry.to_str().unwrap()];
            args.extend(&extra);
            let error = super::run(Cli::try_parse_from(args).unwrap())
                .await
                .unwrap_err();
            let expected = if extra.first() == Some(&"--bpf-object") {
                "--bpf-object requires legacy-tc support"
            } else {
                super::TC_BUILD_ERROR
            };
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!data.exists() && !lock.exists());
        }
        super::TEST_INSTANCE_LOCK.with(|slot| slot.replace(None));
    }

    #[test]
    fn startup_load_reports_duplicate_node_identity() {
        let file = tempfile::Builder::new().suffix(".dae").tempfile().unwrap();
        std::fs::write(
            file.path(),
            "node {\n a: 'socks5://127.0.0.1:1080'\n b: 'socks5://127.0.0.1:1080'\n}\n",
        )
        .unwrap();

        let mut diagnostics = Vec::new();
        let error = load_operator_config(file.path().to_str().unwrap(), &mut diagnostics)
            .expect_err("duplicate node IDs must reject startup");
        assert_eq!(error.diagnostic.code, "duplicate-node-id");
        assert_eq!(error.diagnostic.setting.to_string(), "nodes[2]");
        assert_eq!(error.diagnostic.related_indices, [1]);
        let rendered = error.to_string();
        assert!(rendered.contains("node ID duplicates another node"));
        assert!(!rendered.contains("configuration validation failed"));
    }

    #[tokio::test]
    async fn boxproxy_test_rejects_non_utf8_without_rewriting_the_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let cli = Cli::try_parse_from([
            OsStr::new("honk-core"),
            OsStr::new("-t"),
            OsStr::new("-f"),
            OsStr::from_bytes(b"config-\xff.dae"),
        ])
        .unwrap();
        let error = super::run(cli).await.unwrap_err();
        assert!(error.to_string().contains("UTF-8"));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn dedicated_cgroup_migrates_from_root_cgroup2_and_avoids_occupied_primary() {
        let dir = tempfile::tempdir().unwrap();
        let proc_self = dir.path().join("proc_self");
        let cg2 = dir.path().join("cgroup2 mount");
        std::fs::create_dir_all(&proc_self).unwrap();
        std::fs::create_dir_all(&cg2).unwrap();
        std::fs::write(proc_self.join("cgroup"), "0::/\n").unwrap();
        let escaped = cg2.display().to_string().replace(' ', "\\040");
        std::fs::write(
            proc_self.join("mountinfo"),
            format!("21 1 0:21 / {escaped} rw,nosuid - cgroup2 none rw\n"),
        )
        .unwrap();
        std::fs::write(cg2.join("cgroup.controllers"), "cpu memory\n").unwrap();
        std::fs::write(cg2.join("cgroup.subtree_control"), "cpu\n").unwrap();

        let target = super::ensure_dedicated_cgroup_in(&proc_self, 4242)
            .unwrap()
            .expect("migrates from root cgroup2");
        assert_eq!(target, cg2.join("honk"));
        assert_eq!(
            std::fs::read_to_string(cg2.join("cgroup.subtree_control")).unwrap(),
            "+memory\n"
        );
        assert_eq!(
            std::fs::read_to_string(cg2.join("honk/cgroup.procs")).unwrap(),
            "4242\n"
        );

        // When /honk is occupied by another PID, isolate self into /honk-<pid>.
        std::fs::write(cg2.join("honk/cgroup.procs"), "99999\n").unwrap();
        std::fs::write(cg2.join("cgroup.subtree_control"), "cpu memory\n").unwrap();
        let non_cgroup_sibling = cg2.join("honk-other");
        std::fs::create_dir_all(&non_cgroup_sibling).unwrap();
        let isolated = super::ensure_dedicated_cgroup_in(&proc_self, 4242)
            .unwrap()
            .expect("uses per-pid cgroup when primary occupied");
        assert_eq!(isolated, cg2.join("honk-4242"));
        assert!(
            non_cgroup_sibling.exists(),
            "directory without empty cgroup.procs must not be pruned"
        );
        assert_eq!(
            std::fs::read_to_string(cg2.join("honk-4242/cgroup.procs")).unwrap(),
            "4242\n"
        );

        let occupied = isolated.join("cgroup.procs");
        std::fs::write(&occupied, "5150\n").unwrap();
        assert!(super::ensure_dedicated_cgroup_in(&proc_self, 4242).is_err());
        assert_eq!(std::fs::read_to_string(occupied).unwrap(), "5150\n");

        // Existing systemd/service cgroup is left untouched.
        std::fs::write(proc_self.join("cgroup"), "0::/system.slice/honk.service\n").unwrap();
        assert_eq!(super::ensure_dedicated_cgroup_in(&proc_self, 4242).unwrap(), None);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn dedicated_cgroup_falls_back_to_v1_memory_mount_when_v2_lacks_memory() {
        let dir = tempfile::tempdir().unwrap();
        let proc_self = dir.path().join("proc_self");
        let cg2 = dir.path().join("cg2");
        let memcg = dir.path().join("memcg");
        std::fs::create_dir_all(&proc_self).unwrap();
        std::fs::create_dir_all(&cg2).unwrap();
        std::fs::create_dir_all(&memcg).unwrap();
        std::fs::write(proc_self.join("cgroup"), "2:memory:/\n0::/\n").unwrap();
        std::fs::write(
            proc_self.join("mountinfo"),
            format!(
                "21 1 0:21 / {} rw - cgroup2 none rw\n22 1 0:22 / {} rw,nosuid - cgroup cgroup rw,memory\n",
                cg2.display(),
                memcg.display()
            ),
        )
        .unwrap();
        std::fs::write(cg2.join("cgroup.controllers"), "freezer\n").unwrap();

        let target = super::ensure_dedicated_cgroup_in(&proc_self, 5150)
            .unwrap()
            .expect("falls back to cgroup v1 memory mount");
        assert_eq!(target, memcg.join("honk"));
        assert_eq!(
            std::fs::read_to_string(memcg.join("honk/cgroup.procs")).unwrap(),
            "5150\n"
        );
    }

    #[tokio::test]
    async fn delay_without_a_url_refuses_a_chain() {
        let front = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        front.set_nonblocking(true).unwrap();
        let front_addr = front.local_addr().unwrap();
        let file = tempfile::Builder::new().suffix(".dae").tempfile().unwrap();
        std::fs::write(
            file.path(),
            format!(
                "node {{\n front: 'socks5://{front_addr}'\n land: 'socks5://127.0.0.1:1'\n via: front -> land\n}}\n"
            ),
        )
        .unwrap();
        let config = file.path().to_str().unwrap();
        let cli = Cli::try_parse_from(["honk-core", "-c", config, "delay", "via"]).unwrap();
        let error = super::handle_clash_command(&cli)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("proxy chain") && error.contains("URL"),
            "{error}"
        );
        assert_eq!(
            front.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = target.local_addr().unwrap().to_string();
        let cli = Cli::try_parse_from(["honk-core", "-c", config, "delay", "via", "--url", &url])
            .unwrap();
        super::handle_clash_command(&cli).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), target.accept())
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn parsing_retains_valid_siblings_and_drops_bad_pin() {
        let config = honk_config::parser::parse_dae_config(
            r#"
node {
    'socks5://127.0.0.1:1080#good'
    'trojan://PASSWORD@example.com:443?pinSHA256=invalid#bad'
}
"#,
        )
        .unwrap();
        let names: Vec<_> = config.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"good"), "{names:?}");
        assert!(!names.contains(&"bad"), "{names:?}");
        let assembled = config
            .assemble(honk_config::parser::resolve_group_filters)
            .unwrap();
        honk_outbound::runtime::OutboundRuntimeRegistry::build(&assembled.nodes)
            .expect("good node publishes after dropping bad TLS node");
    }

    #[test]
    fn subscription_drops_single_bad_pin_node_without_rejecting_siblings() {
        let sub = honk_config::subscription::Subscription {
            name: "mixed".into(),
            url: "https://example.com/sub".into(),
            ..Default::default()
        };
        let body = "\
socks5://127.0.0.1:1080#good\n\
trojan://PASSWORD@example.com:443?pinSHA256=invalid#bad\n";
        let mut diagnostics = Vec::new();
        let nodes =
            crate::subscription::parse_subscription_content_with_diagnostics(&sub, body, &mut diagnostics)
                .unwrap();
        let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "malformed-subscription-entry" && !d.terminal),
            "{diagnostics:?}"
        );
    }

    #[cfg(feature = "native-api")]
    #[test]
    fn boxproxy_startup_config_promotes_to_db_when_user_config_allows_writes() {
        use clap::Parser as _;

        let root = tempfile::tempdir().unwrap();
        let honk_dir = root.path().join("honk");
        let data_dir = honk_dir.join("data");
        let run_cfg_dir = root.path().join("run").join("state").join("config");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&run_cfg_dir).unwrap();

        let user_cfg = honk_dir.join("config.dae");
        let user_text = format!(
            "global {{\n  data_dir: '{}'\n}}\nexperimental {{\n  native_api {{\n    enabled: true\n    listen: '127.0.0.1:9527'\n    secret: 'test-token'\n    config_write: true\n  }}\n}}\nrouting {{ fallback: direct }}\n",
            data_dir.display()
        );
        std::fs::write(&user_cfg, &user_text).unwrap();

        let startup_cfg = run_cfg_dir.join("startup-config.dae");
        let startup_text = format!(
            "{user_text}\n\nglobal {{\n    data_dir: '{}'\n}}\nexperimental {{\n    native_api {{\n        config_write: false\n    }}\n}}\n",
            data_dir.display()
        );
        std::fs::write(&startup_cfg, &startup_text).unwrap();

        let mut cli = Cli::try_parse_from([
            "honk-core",
            "-c",
            startup_cfg.to_str().unwrap(),
            "-d",
            data_dir.to_str().unwrap(),
            "--store",
            "file",
        ])
        .unwrap();
        super::maybe_upgrade_android_store(&mut cli);
        assert_eq!(cli.store, super::ConfigStore::Db);
        assert_eq!(cli.config, user_cfg);
        assert_eq!(cli.data_dir, data_dir);

        // User explicitly setting `config_write: false` keeps read-only file store.
        std::fs::write(&user_cfg, user_text.replace("config_write: true", "config_write: false"))
            .unwrap();
        std::fs::write(
            &startup_cfg,
            startup_text.replace("config_write: true", "config_write: false"),
        )
        .unwrap();
        let mut cli_ro = Cli::try_parse_from([
            "honk-core",
            "-c",
            startup_cfg.to_str().unwrap(),
            "-d",
            data_dir.to_str().unwrap(),
            "--store",
            "file",
        ])
        .unwrap();
        super::maybe_upgrade_android_store(&mut cli_ro);
        assert_eq!(cli_ro.store, super::ConfigStore::File);
        assert_eq!(cli_ro.config, startup_cfg);

        // Anonymous loopback never authorizes config_write or database promotion.
        let anonymous_user = user_text.replace(
            "secret: 'test-token'",
            "allow_anonymous_loopback: true",
        );
        let anonymous_startup = format!(
            "{anonymous_user}\n\nglobal {{\n    data_dir: '{}'\n}}\nexperimental {{\n    native_api {{\n        config_write: false\n    }}\n}}\n",
            data_dir.display()
        );
        std::fs::write(&user_cfg, &anonymous_user).unwrap();
        std::fs::write(&startup_cfg, &anonymous_startup).unwrap();
        let mut cli_anonymous = Cli::try_parse_from([
            "honk-core",
            "-c",
            startup_cfg.to_str().unwrap(),
            "-d",
            data_dir.to_str().unwrap(),
            "--store",
            "file",
        ])
        .unwrap();
        super::maybe_upgrade_android_store(&mut cli_anonymous);
        assert_eq!(cli_anonymous.store, super::ConfigStore::File);
        assert_eq!(cli_anonymous.config, startup_cfg);

        // Explicit mismatched `data_dir` stays fail-safe in file store.
        let bad_user = user_text.replace(&data_dir.display().to_string(), "/tmp/other-honk-data");
        std::fs::write(&user_cfg, &bad_user).unwrap();
        std::fs::write(
            &startup_cfg,
            format!(
                "{bad_user}\n\nglobal {{\n    data_dir: '{}'\n}}\nexperimental {{\n    native_api {{\n        config_write: false\n    }}\n}}\n",
                data_dir.display()
            ),
        )
        .unwrap();
        let mut cli_mismatch = Cli::try_parse_from([
            "honk-core",
            "-c",
            startup_cfg.to_str().unwrap(),
            "-d",
            data_dir.to_str().unwrap(),
            "--store",
            "file",
        ])
        .unwrap();
        super::maybe_upgrade_android_store(&mut cli_mismatch);
        assert_eq!(cli_mismatch.store, super::ConfigStore::File);
        assert_eq!(cli_mismatch.config, startup_cfg);
    }
}
