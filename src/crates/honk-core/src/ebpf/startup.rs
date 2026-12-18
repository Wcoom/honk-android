use super::{PnameSupportCell, PolicyBackend, mock::MockEbpfBackend, userspace::UserspaceBackend};
use honk_config::{Config, datapath::DatapathConfig};

use std::sync::{Arc, atomic::AtomicBool};
use tracing::info;

pub(crate) struct StartedBackend {
    pub(crate) policy: Box<dyn PolicyBackend>,
    #[cfg(feature = "legacy-tc")]
    pub(crate) interfaces: Option<(crate::daens::Dae0Guard, super::real::InterfaceHandoff)>,
}

#[cfg(feature = "legacy-tc")]
fn attach_daens_programs(policy: &mut impl super::EbpfBackend) -> anyhow::Result<()> {
    policy.attach_sk_lookup()?;
    info!("tproxy_sk_lookup attached in daens");
    policy.attach_dae0peer_ingress()
}

pub(crate) async fn start_backend(
    cli: &crate::Cli,
    config: &Config,
    _degradations: &crate::degradations::Degradations,
    admission: &Arc<AtomicBool>,
    pname: &PnameSupportCell,
) -> anyhow::Result<StartedBackend> {
    let packet = matches!(
        config.datapath,
        Some(DatapathConfig::Xdp(_) | DatapathConfig::Tun(_))
    );
    #[cfg(feature = "legacy-tc")]
    if !packet && !cli.mock_ebpf {
        let object = match &cli.bpf_object {
            Some(path) => {
                info!("Loading real eBPF backend from {}", path.display());
                Some(std::fs::read(path).map_err(|e| {
                    anyhow::anyhow!("failed to read eBPF object file {}: {}", path.display(), e)
                })?)
            }
            None => {
                info!("Loading real eBPF backend from built-in object");
                None
            }
        };
        let bpf_bytes = match object.as_deref() {
            Some(custom) => custom,
            None => {
                let (use_compat, reason) = super::real::kernel_diag::probe_should_use_compat_5x();
                if use_compat {
                    info!(
                        reason = %reason,
                        compat_bytes = crate::DEFAULT_COMPAT_BPF_OBJECT.len(),
                        "[K5X-DIAG] selecting built-in compat-5x eBPF object (Linux 5.4/5.10/5.15+ path)"
                    );
                    crate::DEFAULT_COMPAT_BPF_OBJECT
                } else {
                    info!(
                        reason = %reason,
                        modern_bytes = crate::DEFAULT_BPF_OBJECT.len(),
                        "[K5X-DIAG] selecting built-in modern eBPF object (Linux 6.1+ freplace/SOCKMAP path)"
                    );
                    crate::DEFAULT_BPF_OBJECT
                }
            }
        };

        // Run the full non-destructive 5.x capability & per-program verifier
        // audit only when explicitly requested via `HONK_KERNEL_5X_DIAG=1`.
        if std::env::var_os("HONK_KERNEL_5X_DIAG").is_some() {
            super::real::kernel_diag::run_full_kernel_5x_report(bpf_bytes, &cli.bpf_pin_root);
        }

        // The object uses the real ifindex; attach host ingress before moving its peer.
        info!(
            lan_interfaces = ?config.global.lan_interface,
            wan_interfaces = ?config.global.wan_interface,
            "[K5X-DIAG] step 1/5: create_dae0_link_with_forwarding"
        );
        let (guard, dae0) = crate::daens::create_dae0_link_with_forwarding(
            !config.global.lan_interface.is_empty(),
        )?;
        info!(
            ifindex = dae0.ifindex(),
            peer_ifindex = dae0.peer_ifindex(),
            peer_mac = ?dae0.peer_mac(),
            "dae0 link created before eBPF load (ifindex={})",
            dae0.ifindex()
        );
        info!("[K5X-DIAG] step 2/5: start_interfaces (topology + RealEbpfBackend::load + bind_interfaces)");
        let (mut policy, handoff) = super::real::start_interfaces(
            bpf_bytes,
            &cli.bpf_pin_root,
            config.global.tproxy_port,
            &dae0,
            &config.global.lan_interface,
            &config.global.wan_interface,
            _degradations,
            super::interface::read_topology,
        )
        .await?;
        use super::EbpfBackend;
        let use_xt_tproxy = policy.is_compat_5x();
        info!("[K5X-DIAG] step 3/5: attach_dae0_programs");
        policy.attach_dae0_programs()?;
        info!("dae0 programs attached");
        info!(
            tproxy_mark = format_args!("{:#x}", config.global.tproxy_mark),
            tproxy_port = config.global.tproxy_port,
            use_xt_tproxy,
            "[K5X-DIAG] step 4/5: setup_daens_namespace"
        );
        crate::daens::setup_daens_namespace_with_tproxy(
            config.global.tproxy_mark,
            config.global.tproxy_port,
            use_xt_tproxy,
        )?;
        info!("dae0peer moved to daens netns");
        info!(
            use_xt_tproxy,
            "[K5X-DIAG] step 5/5: attach_daens_programs (sk_lookup + dae0peer_ingress)"
        );
        attach_daens_programs(&mut policy)?;
        info!(
            "Using eBPF TC redirect datapath (tproxy_mark=0x{:x})",
            config.global.tproxy_mark
        );
        return Ok(StartedBackend {
            policy: Box::new(policy),
            interfaces: Some((guard, handoff)),
        });
    }
    let policy: Box<dyn PolicyBackend> = match packet {
        true => Box::new(UserspaceBackend::new(
            Arc::clone(admission),
            Arc::clone(pname),
        )),
        false if crate::PACKET_ONLY => anyhow::bail!(crate::TC_BUILD_ERROR),
        false => {
            if cli.mock_ebpf {
                info!("Using mock eBPF backend");
            } else {
                info!("eBPF feature not compiled in, using mock backend");
            }
            info!("Skipping real interface binding (mock mode)");
            info!("Skipping eBPF datapath setup (mock mode)");
            Box::new(MockEbpfBackend::new())
        }
    };
    Ok(StartedBackend {
        policy,
        #[cfg(feature = "legacy-tc")]
        interfaces: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ebpf::{DatapathKind, PnameSupport};
    use clap::Parser;

    #[cfg(feature = "legacy-tc")]
    #[test]
    fn tc_requires_both_daens_hooks() {
        let mut policy = MockEbpfBackend::new();
        attach_daens_programs(&mut policy).unwrap();
        assert_eq!(policy.daens_hooks, ["sk_lookup", "dae0peer_ingress"]);

        let mut policy = MockEbpfBackend::new();
        policy.fail_peer_ingress = true;
        assert!(attach_daens_programs(&mut policy).is_err());
    }

    #[tokio::test]
    async fn packet_backends_start_closed_without_tc_authority() -> anyhow::Result<()> {
        let degradations = Default::default();
        let cli = crate::Cli::parse_from(["honk-core"]);
        for body in [
            "xdp { wan: eth0 }",
            "tun { name: honk0\naddress4: 192.0.2.1/32\ntable: 202\nrule_priority: 10000\ncapture { 0.0.0.0/0 } }",
        ] {
            let config = honk_config::parser::parse_dae_config(&format!("datapath {{ {body} }}"))?;
            let admission = Arc::new(AtomicBool::new(true));
            let pname = Arc::new(parking_lot::RwLock::new(PnameSupport::HostFull));
            let started = start_backend(&cli, &config, &degradations, &admission, &pname).await?;
            let facts = started.policy.observe_datapath();
            assert_eq!(facts.kind, DatapathKind::PacketUserspace);
            assert_eq!(facts.admission, Some(false));
            assert!(started.policy.tc().is_err());
        }
        Ok(())
    }
}
