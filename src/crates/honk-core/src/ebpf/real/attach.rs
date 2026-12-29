use super::*;
use crate::ebpf::common::{
    btf,
    syscall::{attach_cgroup_link, map_raw_fd},
};
use anyhow::Context as _;
use honk_ebpf_common::event::{
    CompatEventHead, CompatEventSlot, EVENT_COMPAT_HEAD_NAME, EVENT_COMPAT_SLOTS_NAME,
};

/// Raise `RLIMIT_MEMLOCK` to `RLIM_INFINITY` before BPF map/program syscalls.
/// Linux < 5.11 (including Android 5.4 and 5.10) charges BPF memory against
/// `RLIMIT_MEMLOCK` rather than memcg; Android 5.4 defaults to 8 MiB, which
/// rejects `CONN_STATE_MAP` / `REDIRECT_TRACK` / LPM routing maps with `EPERM`.
pub(super) fn raise_memlock_rlimit() {
    let lim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &lim) };
    if rc == 0 {
        debug!("raised RLIMIT_MEMLOCK to RLIM_INFINITY");
    } else {
        warn!(
            error = %std::io::Error::last_os_error(),
            "setrlimit(RLIMIT_MEMLOCK, RLIM_INFINITY) failed"
        );
    }
}

struct StartupPins<'a> {
    root: &'a Path,
    names: Vec<String>,
}

impl Drop for StartupPins<'_> {
    fn drop(&mut self) {
        for name in &self.names {
            if let Err(error) = std::fs::remove_file(self.root.join(name))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                debug!(map = name, %error, "remove failed-start eBPF map pin");
            }
        }
    }
}

impl RealEbpfBackend {
    /// `local_ip` is the IPv4 (`u32::from_ne_bytes` of the octets) of the first
    /// resolved LAN, else WAN, interface; 0 when it has none. No configured
    /// interface is attached here: `bind_interfaces` does that. Only the TC
    /// variants in `programs` are verified now; see
    /// [`crate::ebpf::interface::initial_programs`].
    pub async fn load(
        obj: &[u8],
        pin_root: &Path,
        tproxy_port: u16,
        dae0: &crate::daens::Dae0Setup,
        local_ip: u32,
        programs: &[crate::ebpf::interface::TcProgram],
    ) -> anyhow::Result<Self> {
        let version =
            kernel_version().ok_or_else(|| anyhow::anyhow!("cannot determine kernel version"))?;
        // Support Linux 5.4+ via the dual-object compat-5x path (5.4 verified;
        // 5.10+ supported via the same compat-5x tail-call / xt_TPROXY architecture).
        // Set HONK_MIN_KERNEL=1 to restore the upstream 6.12+ floor.
        let min_version = if std::env::var_os("HONK_MIN_KERNEL").is_some() {
            (6, 12, 0)
        } else {
            (5, 4, 0)
        };
        if version < (6, 1, 0) {
            info!(
                running_major = version.0,
                running_minor = version.1,
                running_patch = version.2,
                "running on Linux 5.x kernel ({}.{}.{}); Linux 5.4+ compat floor active",
                version.0,
                version.1,
                version.2
            );
        }
        anyhow::ensure!(
            version >= min_version,
            "compiled routing requires Linux {}.{} or newer (running {}.{}.{}); \
             set HONK_MIN_KERNEL=1 to restore the upstream floor",
            min_version.0,
            min_version.1,
            version.0,
            version.1,
            version.2
        );
        debug!(
            kernel = ?version,
            obj_bytes = obj.len(),
            pin_root = %pin_root.display(),
            tproxy_port,
            local_ip = format_args!("{local_ip:#x}"),
            initial_tc_programs = ?programs,
            "RealEbpfBackend::load entering"
        );
        raise_memlock_rlimit();
        layout::validate_object(obj)?;
        let compat_offsets = layout::detect_compat_layout(obj)?;
        let compat_5x = compat_offsets.is_some();
        debug!(
            compat_5x,
            ?compat_offsets,
            "layout::validate_object OK"
        );
        let kernel_btf_bundle = if compat_5x {
            match btf::load_kernel() {
                Ok(bundle) => {
                    debug!(
                        btf_bytes = bundle.0.len(),
                        "compat-5x: optional kernel BTF loaded"
                    );
                    Some(bundle)
                }
                Err(error) => {
                    info!(
                        error = %format_args!("{error:#}"),
                        "compat-5x: kernel BTF absent (not required in compat-5x mode)"
                    );
                    None
                }
            }
        } else {
            let bundle = btf::load_kernel()?;
            debug!(btf_bytes = bundle.0.len(), "btf::load_kernel OK");
            Some(bundle)
        };
        let (process_name_offsets, pname_mode) = if compat_5x {
            (None, PnameCaptureMode::Comm)
        } else {
            let (kernel_data, kernel_btf) = kernel_btf_bundle
                .as_ref()
                .expect("modern mode requires kernel BTF");
            let offsets = process_name::detect(kernel_data);
            debug!(?offsets, "process_name::detect result");
            let mode = process_name::select_capture_mode(obj, kernel_btf, offsets);
            (offsets, mode)
        };
        info!(
            ?pname_mode,
            compat_5x, "selected pname capture mode"
        );
        let tcp_daens_netns_id = crate::daens::daens_netns_id()?;
        debug!(tcp_daens_netns_id, "daens::daens_netns_id OK");
        let tcp_daens_netns_cookie = crate::daens::daens_netns_cookie()?;
        debug!(
            tcp_daens_netns_cookie,
            "daens::daens_netns_cookie OK"
        );
        let ipv6_sockets_available =
            u8::from(crate::netlink::ipv6_socket_available().context("probe IPv6 socket family")?);
        debug!(ipv6_sockets_available, "ipv6_socket_available");

        info!(
            "Loading eBPF programs ({} bytes, compat_5x={})",
            obj.len(),
            compat_5x
        );
        let (dae0_ifindex, dae0peer_ifindex, dae0peer_mac) =
            (dae0.ifindex(), dae0.peer_ifindex(), dae0.peer_mac());
        let wan_ifindex = 0u32;
        // Enable bpf_redirect_peer on kernels >= 6.8, and also on backported
        // LTS kernels that received the CVE-2024-37959 fix:
        //   5.15.164+, 6.1.99+, 6.6.40+
        // https://www.kernel.org/doc/Documentation/networking/netkit.rst
        let use_redirect_peer = if compat_5x {
            0
        } else {
            let (major, minor, patch) = version;
            ((major > 6 || (major == 6 && minor >= 8))
                || (major == 5 && minor == 15 && patch >= 164)
                || (major == 6 && minor == 1 && patch >= 99)
                || (major == 6 && minor == 6 && patch >= 40)) as u8
        };
        let use_tcx = version >= (6, 6, 0);

        let dae_param = DaeParam {
            tproxy_port: tproxy_port.to_be() as u32,
            dae0_ifindex,
            wan_ifindex,
            dae0peer_mac,
            use_redirect_peer,
            has_bpf_get_current_task: matches!(pname_mode, PnameCaptureMode::Argv0) as u8,
            // [compat-5x] TGID-only control-plane bypass: SO_MARK / sk_mark bypass disabled.
            dae_socket_mark: if compat_5x {
                0
            } else {
                honk_outbound::util::bypass_mark()
            },
            control_plane_pid: std::process::id(),
            tcp_daens_netns_id,
            local_ip,
            ..Default::default()
        };
        debug!(
            tproxy_port,
            dae0_ifindex,
            dae0peer_ifindex,
            dae0peer_mac = ?dae0peer_mac,
            use_redirect_peer,
            has_bpf_get_current_task = dae_param.has_bpf_get_current_task,
            dae_socket_mark = format_args!("{:#x}", dae_param.dae_socket_mark),
            control_plane_pid = dae_param.control_plane_pid,
            tcp_daens_netns_id,
            local_ip = format_args!("{local_ip:#x}"),
            "DaeParam globals prepared"
        );
        std::fs::create_dir_all(pin_root)?;
        let sequence_pin = pin_root.join(UDP_DECISION_SEQUENCE_MAP);
        if sequence_pin.try_exists()? {
            info!(pin = %sequence_pin.display(), "validating existing UDP_DECISION_SEQUENCE pin");
            syscall::validate_pinned_udp_decision_sequence(&sequence_pin)?;
        }
        let routing_generation_sequence = routing::open_routing_generation_sequence(
            &pin_root.join(routing::ROUTING_GENERATION_SEQUENCE_MAP),
        )?;
        debug!("open_routing_generation_sequence OK");

        // A stale pin must never hide a generation-owned map. Persistent
        // allocators are opened separately because generation reuse is forbidden.
        let _ = std::fs::remove_file(pin_root.join("LISTEN_SOCKET_MAP"));
        let mut loader = EbpfLoader::new();
        if std::env::var_os("HONK_KERNEL_5X_DIAG").is_some() {
            loader.verifier_log_level(aya::VerifierLogLevel::DEBUG | aya::VerifierLogLevel::STATS);
        }
        loader
            .override_global("PARAM", &dae_param, true)
            .override_global("WAN_IFINDEX", &wan_ifindex, true)
            .override_global("DAE0PEER_IFINDEX", &dae0peer_ifindex, true)
            .override_global("TCP_DAENS_NETNS_COOKIE", &tcp_daens_netns_cookie, true)
            .override_global("IPV6_SOCKETS_AVAILABLE", &ipv6_sockets_available, true)
            .map_pin_path(UDP_DECISION_SEQUENCE_MAP, sequence_pin.as_path());
        if let Some((_, ref kernel_btf)) = kernel_btf_bundle {
            loader.btf(kernel_btf);
        }
        if matches!(pname_mode, PnameCaptureMode::Argv0)
            && let Some(offsets) = process_name_offsets.as_ref()
        {
            loader
                .override_global("TASK_MM_OFFSET", &offsets.task_mm, true)
                .override_global("MM_ARG_START_OFFSET", &offsets.mm_arg_start, true);
        }
        let receive_trace_offsets = if compat_5x {
            None
        } else {
            let detected = kernel_btf_bundle
                .as_ref()
                .and_then(|(kernel_data, _)| receive_trace::detect(kernel_data));
            debug!(?detected, "receive_trace::detect result");
            detected
        };
        if let Some(offsets) = &receive_trace_offsets {
            offsets.configure(&mut loader);
        }
        let mut bpf = loader.load(obj).map_err(|error| {
            warn!(error = %error, error_debug = ?error, "RealEbpfBackend EbpfLoader::load FAILED");
            anyhow::anyhow!("EbpfLoader::load failed: {error} (debug={error:?})")
        })?;
        debug!(compat_5x, "RealEbpfBackend EbpfLoader::load OK");
        layout::validate_loaded_maps_with_mode(&bpf, compat_5x)?;
        layout::validate_socket_identity(&bpf)?;
        syscall::validate_udp_decision_sequence_fd(map_raw_fd(
            bpf.map(UDP_DECISION_SEQUENCE_MAP)
                .ok_or_else(|| anyhow::anyhow!("UDP decision sequence map unavailable"))?,
        ))?;
        debug!("loaded maps & socket identity & UDP_DECISION_SEQUENCE validated");
        let retained_maps = programs::retain_consumer_maps(&mut bpf)?;
        for name in [
            "COOKIE_PID_MAP",
            "UDP_DECISION_EPOCH",
            "UDP_DECISION_INFLIGHT",
            "UDP_DECISION_RETIRE_FENCE",
            "TCP_REQUEST_BINDINGS",
            "REQUEST_FENCE",
        ] {
            if let Err(error) = std::fs::remove_file(pin_root.join(name))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(anyhow::Error::new(error)
                    .context(format!("remove obsolete eBPF map pin {name}")));
            }
        }
        let retirement_grace_inner = retirement::init_retirement_grace(&mut bpf)?;
        let mut pinned_maps = StartupPins {
            root: pin_root,
            names: Vec::new(),
        };
        for (name, map) in bpf.maps() {
            // aya exposes ELF internal sections (.rodata, .bss, etc.) as maps.
            // These cannot be pinned to bpffs; skip them to avoid noisy warnings.
            if name.starts_with('.') {
                debug!("skipping internal map '{}'", name);
                continue;
            }
            if name == UDP_DECISION_SEQUENCE_MAP || name == routing::ROUTING_GENERATION_SEQUENCE_MAP
            {
                continue;
            }
            let pin_path = pin_root.join(name);
            if let Err(error) = std::fs::remove_file(&pin_path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                debug!("remove stale pin '{}': {}", name, error);
            }
            if let Err(e) = map.pin(&pin_path) {
                warn!("pin '{}': {}", name, e);
            } else {
                // Only successful new pins belong to this attempt; failed replacement leaves
                // a pre-existing pin owned by someone else.
                pinned_maps.names.push(name.to_owned());
                debug!("pinned '{}'", name);
            }
        }
        let tail_call_routing = if let Some(offsets) = compat_offsets {
            let routing_prog_array_fd = crate::ebpf::common::syscall::map_data(
                bpf.map(ROUTING_PROG_ARRAY_NAME).ok_or_else(|| {
                    anyhow::anyhow!("compat-5x map '{ROUTING_PROG_ARRAY_NAME}' not found")
                })?,
            )
            .fd()
            .as_fd()
            .try_clone_to_owned()?;
            let stage_prog_array_fd = crate::ebpf::common::syscall::map_data(
                bpf.map(COMPAT_STAGE_PROGS_NAME).ok_or_else(|| {
                    anyhow::anyhow!("compat-5x map '{COMPAT_STAGE_PROGS_NAME}' not found")
                })?,
            )
            .fd()
            .as_fd()
            .try_clone_to_owned()?;
            let pkt_scratch_fd = crate::ebpf::common::syscall::map_data(
                bpf.map("PKT_SCRATCH_KEY")
                    .ok_or_else(|| anyhow::anyhow!("compat-5x map 'PKT_SCRATCH_KEY' not found"))?,
            )
            .fd()
            .as_fd()
            .try_clone_to_owned()?;

            for (slot, stage_name) in COMPAT_STAGE_PROGRAM_NAMES.iter().enumerate() {
                let stage_prog: &mut aya::programs::SchedClassifier = bpf
                    .program_mut(stage_name)
                    .ok_or_else(|| anyhow::anyhow!("compat-5x stage '{stage_name}' not found"))?
                    .try_into()?;
                if let Err(error) = stage_prog.load() {
                    if let aya::programs::ProgramError::LoadError { verifier_log, .. } = &error {
                        super::kernel_diag::log_verifier_chunks(
                            "COMPAT-STAGE",
                            stage_name,
                            &verifier_log.to_string(),
                        );
                    }
                    return Err(anyhow::anyhow!(
                        "load compat-5x stage '{stage_name}' (slot {slot}): {error} (debug={error:?})"
                    ));
                }
                let stage_fd = stage_prog.fd()?.as_fd().as_raw_fd();
                routing::update_prog_array_slot(
                    stage_prog_array_fd.as_raw_fd(),
                    slot as u32,
                    stage_fd,
                )?;
                info!(
                    slot,
                    program = stage_name,
                    "loaded & populated compat-5x tail-call stage"
                );
            }
            Some(routing::TailCallRoutingTarget {
                prog_array_fd: routing_prog_array_fd,
                stage_prog_array_fd,
                pkt_scratch_fd,
                input_offset: offsets.input_offset,
                output_offset: offsets.output_offset,
                status_offset: offsets.status_offset,
                cont_offset: offsets.cont_offset,
            })
        } else {
            None
        };

        enum EventSource {
            RingBuf(tokio::io::unix::AsyncFd<aya::maps::RingBuf<aya::maps::MapData>>),
            CompatArray(
                AyaArray<AyaMapData, CompatEventHead>,
                AyaArray<AyaMapData, CompatEventSlot>,
            ),
        }
        let event_source = if compat_5x {
            let head_map = bpf.take_map(EVENT_COMPAT_HEAD_NAME).ok_or_else(|| {
                anyhow::anyhow!("required {EVENT_COMPAT_HEAD_NAME} map not found")
            })?;
            let slots_map = bpf.take_map(EVENT_COMPAT_SLOTS_NAME).ok_or_else(|| {
                anyhow::anyhow!("required {EVENT_COMPAT_SLOTS_NAME} map not found")
            })?;
            let head =
                AyaArray::<AyaMapData, CompatEventHead>::try_from(head_map).map_err(|error| {
                    anyhow::anyhow!("required {EVENT_COMPAT_HEAD_NAME} open: {error}")
                })?;
            let slots =
                AyaArray::<AyaMapData, CompatEventSlot>::try_from(slots_map).map_err(|error| {
                    anyhow::anyhow!("required {EVENT_COMPAT_SLOTS_NAME} open: {error}")
                })?;
            EventSource::CompatArray(head, slots)
        } else {
            let event_map = bpf
                .take_map("EVENT_RINGBUF")
                .ok_or_else(|| anyhow::anyhow!("required EVENT_RINGBUF map not found"))?;
            let event_ring = aya::maps::RingBuf::try_from(event_map)
                .map_err(|error| anyhow::anyhow!("required EVENT_RINGBUF open: {error}"))?;
            let event_fd = unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(
                    event_ring,
                    tokio::io::Interest::READABLE,
                )
            }
            .map_err(|error| anyhow::anyhow!("required EVENT_RINGBUF AsyncFd setup: {error}"))?;
            EventSource::RingBuf(event_fd)
        };
        match pname_mode {
            PnameCaptureMode::Argv0 => {
                info!("process-name routing uses argv[0] basename")
            }
            PnameCaptureMode::Comm => {
                warn!("kernel argv capture unavailable; using thread comm")
            }
        }
        // Linux < 5.7 lacks cgroup `BPF_LINK_CREATE`. Use Aya's legacy
        // `BPF_PROG_ATTACH` path there, while every newer kernel uses the raw
        // link syscall so a two-segment release string cannot trigger Aya's
        // version fallback.
        let legacy_cgroup = version < (5, 7, 0);
        let mut cgroup_links = Vec::with_capacity(5);
        let cgroup_path = detect_cgroup_path()
            .map_err(|error| anyhow::anyhow!("required socket identity capture: {error}"))?;
        let cgroup_file = std::fs::File::open(&cgroup_path)
            .map_err(|e| anyhow::anyhow!("open cgroup {}: {}", cgroup_path, e))?;
        if is_android_runtime() {
            upgrade_android_cgroup_legacy_hooks(&cgroup_file);
        }
        use aya_obj::generated::bpf_attach_type::*;
        let (create_name, cg_addr_hooks) = match pname_mode {
            PnameCaptureMode::Argv0 => (
                "tproxy_wan_cg_sock_create",
                [
                    ("tproxy_wan_cg_connect4", BPF_CGROUP_INET4_CONNECT),
                    ("tproxy_wan_cg_connect6", BPF_CGROUP_INET6_CONNECT),
                    ("tproxy_wan_cg_sendmsg4", BPF_CGROUP_UDP4_SENDMSG),
                    ("tproxy_wan_cg_sendmsg6", BPF_CGROUP_UDP6_SENDMSG),
                ],
            ),
            PnameCaptureMode::Comm => (
                "tproxy_wan_cg_sock_create_comm",
                [
                    ("tproxy_wan_cg_connect4_comm", BPF_CGROUP_INET4_CONNECT),
                    ("tproxy_wan_cg_connect6_comm", BPF_CGROUP_INET6_CONNECT),
                    ("tproxy_wan_cg_sendmsg4_comm", BPF_CGROUP_UDP4_SENDMSG),
                    ("tproxy_wan_cg_sendmsg6_comm", BPF_CGROUP_UDP6_SENDMSG),
                ],
            ),
        };
        let p: &mut aya::programs::CgroupSock = bpf
            .program_mut(create_name)
            .and_then(|p| p.try_into().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("required socket identity program {} not found", create_name)
            })?;
        if let Err(error) = p.load() {
            if let aya::programs::ProgramError::LoadError { verifier_log, .. } = &error {
                super::kernel_diag::log_verifier_chunks(
                    "CGROUP_SOCK",
                    create_name,
                    &verifier_log.to_string(),
                );
            }
            if compat_5x {
                warn!(
                    program = create_name,
                    error = %error,
                    "compat-5x: cgroup sock_create unsupported; continuing"
                );
            } else {
                return Err(anyhow::anyhow!(
                    "required socket identity program {create_name} load: {error} (debug={error:?})"
                ));
            }
        } else {
            let attached: anyhow::Result<CgroupLink> = if legacy_cgroup {
                let id = p
                    .attach(&cgroup_file, aya::programs::CgroupAttachMode::AllowMultiple)
                    .map_err(anyhow::Error::new)?;
                Ok(CgroupLink {
                    program: create_name,
                    attach_type: BPF_CGROUP_INET_SOCK_CREATE,
                    _handle: CgroupLinkHandle::Sock {
                        _link: p.take_link(id).map_err(anyhow::Error::new)?,
                    },
                })
            } else {
                let prog_fd = p.fd().map_err(anyhow::Error::new)?;
                Ok(CgroupLink {
                    program: create_name,
                    attach_type: BPF_CGROUP_INET_SOCK_CREATE,
                    _handle: CgroupLinkHandle::Raw {
                        _fd: attach_cgroup_link(
                            prog_fd.as_fd(),
                            cgroup_file.as_fd(),
                            BPF_CGROUP_INET_SOCK_CREATE,
                        )?,
                    },
                })
            };
            match attached {
                Ok(link) => cgroup_links.push(link),
                Err(error) if compat_5x => warn!(
                    program = create_name,
                    error = %error,
                    "compat-5x: cgroup sock_create attach unavailable; continuing"
                ),
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "required socket identity program {create_name} attach: {error}"
                    ));
                }
            }
        }
        for (name, attach_type) in cg_addr_hooks {
            let p: &mut aya::programs::CgroupSockAddr = bpf
                .program_mut(name)
                .and_then(|p| p.try_into().ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("required socket identity program {} not found", name)
                })?;
            if let Err(error) = p.load() {
                if let aya::programs::ProgramError::LoadError { verifier_log, .. } = &error {
                    super::kernel_diag::log_verifier_chunks(
                        "CGROUP_SOCK_ADDR",
                        name,
                        &verifier_log.to_string(),
                    );
                }
                if compat_5x {
                    warn!(
                        program = name,
                        error = %error,
                        "compat-5x: cgroup sock_addr unsupported; continuing"
                    );
                } else {
                    return Err(anyhow::anyhow!(
                        "required socket identity program {name} load: {error} (debug={error:?})"
                    ));
                }
                continue;
            }
            let attached: anyhow::Result<CgroupLink> = if legacy_cgroup {
                let id = p
                    .attach(&cgroup_file, aya::programs::CgroupAttachMode::AllowMultiple)
                    .map_err(anyhow::Error::new)?;
                Ok(CgroupLink {
                    program: name,
                    attach_type,
                    _handle: CgroupLinkHandle::SockAddr {
                        _link: p.take_link(id).map_err(anyhow::Error::new)?,
                    },
                })
            } else {
                let prog_fd = p.fd().map_err(anyhow::Error::new)?;
                Ok(CgroupLink {
                    program: name,
                    attach_type,
                    _handle: CgroupLinkHandle::Raw {
                        _fd: attach_cgroup_link(
                            prog_fd.as_fd(),
                            cgroup_file.as_fd(),
                            attach_type,
                        )?,
                    },
                })
            };
            match attached {
                Ok(link) => cgroup_links.push(link),
                Err(error) if compat_5x => warn!(
                    program = name,
                    error = %error,
                    "compat-5x: cgroup sock_addr attach unavailable; continuing"
                ),
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "required socket identity program {name} attach: {error}"
                    ));
                }
            }
        }
        let tcp_proof_link = tcp_binding::attach(&mut bpf, &cgroup_file, legacy_cgroup)?;
        info!(
            "Attached {} cgroup identity + 1 sock_ops programs to {}",
            cgroup_links.len(),
            cgroup_path
        );
        // Initialize outbound connectivity map: all entries are alive by default.
        // This map is updated by health checks; until then we must not drop
        // proxy-bound traffic. Skipping entries here marks every outbound
        // dead, so an insert error aborts startup.
        for index in 0..honk_ebpf_common::MAX_OUTBOUNDS * 6 {
            set_array_value(
                bpf.map_mut("OUTBOUND_CONNECTIVITY_MAP")
                    .ok_or_else(|| anyhow::anyhow!("OUTBOUND_CONNECTIVITY_MAP unavailable"))?,
                "OUTBOUND_CONNECTIVITY_MAP",
                index,
                &1u64,
            )
            .map_err(|e| anyhow::anyhow!("OUTBOUND_CONNECTIVITY_MAP init: {e}"))?;
        }

        let bindings =
            bindings::InterfaceBindings::preload_with_mode(&mut bpf, programs, compat_5x)?;

        info!("eBPF loaded and attached (compat_5x={})", compat_5x);

        // Consumer handles are duplicates; the loader retains the original relocation FDs.
        // Wait on the ringbuf fd with AsyncFd (official aya-log 0.4 pattern).
        // A fixed-interval flush was waking every 100ms even when empty and
        // could burn a full core under high eBPF log volume via spawn_blocking.
        let async_logger = match aya_log::EbpfLogger::init(&mut bpf) {
            Ok(logger) => {
                debug!("eBPF logger initialized");
                match unsafe {
                    tokio::io::unix::AsyncFd::register_with_interest(
                        logger,
                        tokio::io::Interest::READABLE,
                    )
                } {
                    Ok(async_logger) => Some(async_logger),
                    Err(e) => {
                        warn!(
                            "eBPF logger AsyncFd setup failed (logs will not be drained): {}",
                            e
                        );
                        None
                    }
                }
            }
            Err(e) => {
                debug!(
                    "eBPF logger init failed (no log statements or aya-log mismatch): {}",
                    e
                );
                None
            }
        };
        let tcp_live_pins = tcp_binding::take_live_pins(&mut bpf)?;
        #[cfg(test)]
        let routing_test_targets = routing::prepare_test_target(&mut bpf)?;
        let (programs, maps) = programs::ProgramLoader::new_with_mode(
            bpf,
            retained_maps,
            receive_trace_offsets.is_some(),
            compat_5x,
        )?;
        if compat_5x {
            let sk_id_fd = crate::ebpf::common::syscall::map_data(
                maps.get("SOCKET_IDENTITY")
                    .ok_or_else(|| anyhow::anyhow!("compat-5x map 'SOCKET_IDENTITY' not found"))?,
            )
            .fd()
            .as_fd()
            .try_clone_to_owned()?;
            honk_outbound::util::enable_tgid_socket_bypass(sk_id_fd);
            info!(
                control_plane_pid = std::process::id(),
                "compat-5x TGID-only bypass enabled (SO_MARK / sk_mark bypass disabled; SOCKET_IDENTITY tagged per socket)"
            );
        }

        // Spawned only after the last fallible step: an early return would detach them.
        let log_flush_handle = async_logger.map(|mut async_logger| {
            tokio::spawn(async move {
                loop {
                    let mut guard = match async_logger.readable_mut().await {
                        Ok(g) => g,
                        Err(e) => {
                            debug!("eBPF logger AsyncFd wait failed: {}", e);
                            break;
                        }
                    };
                    // Non-blocking drain; returns immediately when empty.
                    guard.get_inner_mut().flush();
                    guard.clear_ready();
                }
            })
        });
        let (expiry_tx, expiry_rx) = tokio::sync::mpsc::channel(RETIRE_BATCH_CAPACITY);
        let event_flush_handle = Some(match event_source {
            EventSource::RingBuf(event_fd) => tokio::spawn(consume_dae_events(event_fd, expiry_tx)),
            EventSource::CompatArray(head, slots) => {
                tokio::spawn(consume_compat_dae_events(head, slots, expiry_tx))
            }
        });

        Ok(Self {
            maps: Some(maps),
            programs: Some(programs),
            #[cfg(test)]
            routing_test_targets,
            pin_root: pin_root.to_path_buf(),
            pinned_maps: std::mem::take(&mut pinned_maps.names),
            bindings,
            cgroup_links,
            pname_mode,
            dae0_ingress_link: None,
            dae0peer_ingress_link: None,
            sk_lookup_link: None,
            listeners_published: false,
            log_flush_handle,
            event_flush_handle,
            expiry_hints: Some(expiry_rx),
            retirement_grace_inner,
            retirement_owner: 0,
            retirement_failed: false,
            #[cfg(test)]
            retirement_faults: Default::default(),
            tcp_proof_link: Some(tcp_proof_link),
            cap_lookup_batch: BatchCapability::new(),
            cap_flow_lookup_batch: BatchCapability::new(),
            tcp_live_pins,
            routing_generation: None,
            routing_slot: 0,
            routing_generation_counter: 0,
            routing_generation_sequence,
            next_trace_policy: 0,
            trace_dictionaries: Default::default(),
            udp_staging_quiesce_incomplete: false,
            aux_deletes: Default::default(),
            compat_5x,
            tail_call_routing,
            use_tcx,
        })
    }

    fn attach_tc_at(
        bpf: &mut Ebpf,
        prog: &str,
        iface: &str,
        dir: aya::programs::TcAttachType,
        use_tcx: bool,
    ) -> anyhow::Result<aya::programs::tc::SchedClassifierLinkId> {
        let p: &mut aya::programs::SchedClassifier = bpf
            .program_mut(prog)
            .ok_or_else(|| anyhow::anyhow!("prog '{}' not found", prog))?
            .try_into()?;
        // The program may already be loaded (`load` preloads the TC variants).
        match p.load() {
            Ok(()) => {
                debug!(prog, iface, ?dir, "attach_tc_at: program loaded");
            }
            Err(aya::programs::ProgramError::AlreadyLoaded) => {
                debug!(
                    prog,
                    iface,
                    ?dir,
                    "attach_tc_at: program already loaded"
                );
            }
            Err(e) => {
                if let aya::programs::ProgramError::LoadError { verifier_log, .. } = &e {
                    super::kernel_diag::log_verifier_chunks(
                        "TC_ATTACH_LOAD",
                        prog,
                        &verifier_log.to_string(),
                    );
                }
                return Err(anyhow::anyhow!("load '{}': {} (debug={:?})", prog, e, e));
            }
        }
        let name = std::ffi::CString::new(iface)
            .map_err(|e| anyhow::anyhow!("interface name '{}': {}", iface, e))?;
        // Older Android kernels use the cls_bpf netlink backend. Ensure its
        // clsact parent exists before selecting that backend explicitly.
        if !use_tcx && let Ok(ifindex) = nix::net::if_::if_nametoindex(iface) {
            match crate::netlink::NlSock::new().and_then(|mut nl| nl.tc_ensure_clsact(ifindex)) {
                Ok(()) => debug!(
                    prog,
                    iface, ifindex, "attach_tc_at: tc_ensure_clsact OK (kernel < 6.6)"
                ),
                Err(err) => warn!(
                    "tc_ensure_clsact('{}', ifindex={}) failed: {}",
                    iface, ifindex, err
                ),
            }
        }
        let attach = if use_tcx {
            aya::programs::tc::TcAttach::Tcx {
                attach_type: dir,
                order: aya::programs::LinkOrder::default(),
            }
        } else {
            aya::programs::tc::TcAttach::Netlink {
                parent: dir.into(),
                options: aya::programs::tc::NlOptions::default(),
            }
        };
        let id = p
            .attach(name.as_c_str(), attach)
            .map_err(|e| anyhow::anyhow!("attach '{}': {} (raw={:?})", prog, e, e))?;
        debug!(
            prog,
            iface,
            ?dir,
            ?id,
            "attached TC program '{}' to {} ({:?})",
            prog,
            iface,
            dir
        );
        Ok(id)
    }

    pub fn attach_tc(
        bpf: &mut Ebpf,
        prog: &str,
        iface: &str,
        use_tcx: bool,
    ) -> anyhow::Result<aya::programs::tc::SchedClassifierLinkId> {
        Self::attach_tc_at(
            bpf,
            prog,
            iface,
            aya::programs::TcAttachType::Ingress,
            use_tcx,
        )
    }
}

/// [honk-android] Detect Android userspace at runtime (even when built as a
/// static `aarch64-unknown-linux-musl` binary) so Android-specific legacy
/// cgroup hook migration never runs on standard Linux hosts where an exclusive
/// hook (e.g. `sock_ops`) must report a conflict instead of being migrated.
pub(super) fn is_android_runtime() -> bool {
    cfg!(target_os = "android")
        || Path::new("/system/build.prop").is_file()
        || Path::new("/system/bin/app_process64").is_file()
        || Path::new("/system/bin/app_process").is_file()
        || Path::new("/apex/com.android.conscrypt/cacerts").is_dir()
}

/// [honk-android] Android netd pre-attaches 15 BPF programs to the root cgroup
/// in legacy mode (`attach_flags == 0`). The kernel refuses any `BPF_LINK_CREATE`
/// or `BPF_F_ALLOW_MULTI` attachment on a hook that currently holds a legacy
/// program. For each cgroup hook honk uses, query whether it is in legacy mode
/// (`attach_flags == 0` with `prog_cnt > 0`), and if so, detach each program and
/// immediately re-attach the exact same program FD with `BPF_F_ALLOW_MULTI`.
fn upgrade_android_cgroup_legacy_hooks(cgroup_file: &std::fs::File) {
    use aya_obj::generated::{BPF_F_ALLOW_MULTI, bpf_attach_type::*, bpf_attr, bpf_cmd::*};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let cgroup_fd = cgroup_file.as_raw_fd() as u32;
    // Only upgrade the 6 cgroup attach types honk itself attaches, avoiding
    // unnecessary detach/reattach of unrelated Android netd hooks (bind4/6, release).
    let hooks = [
        BPF_CGROUP_INET_SOCK_CREATE as u32,
        BPF_CGROUP_SOCK_OPS as u32,
        BPF_CGROUP_INET4_CONNECT as u32,
        BPF_CGROUP_INET6_CONNECT as u32,
        BPF_CGROUP_UDP4_SENDMSG as u32,
        BPF_CGROUP_UDP6_SENDMSG as u32,
    ];

    for attach_type in hooks {
        let mut prog_ids = [0u32; 16];
        let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
        attr.query.__bindgen_anon_1.target_fd = cgroup_fd;
        attr.query.attach_type = attach_type;
        attr.query.__bindgen_anon_2.prog_cnt = prog_ids.len() as u32;
        attr.query.prog_ids = prog_ids.as_mut_ptr() as u64;
        if let Err(errno) =
            unsafe { crate::ebpf::common::syscall::bpf_syscall(BPF_PROG_QUERY as _, &mut attr) }
        {
            warn!(
                attach_type,
                errno, "upgrade_android_cgroup_legacy_hooks: BPF_PROG_QUERY failed"
            );
            continue;
        }
        let count = (unsafe { attr.query.__bindgen_anon_2.prog_cnt } as usize).min(prog_ids.len());
        let flags = unsafe { attr.query.attach_flags };
        debug!(
            attach_type,
            count,
            flags = format_args!("{flags:#x}"),
            prog_ids = ?&prog_ids[..count],
            "upgrade_android_cgroup_legacy_hooks: queried hook"
        );
        if count == 0 || (flags & BPF_F_ALLOW_MULTI) != 0 {
            continue;
        }
        let mut fds: Vec<(u32, OwnedFd)> = Vec::with_capacity(count);
        for &id in &prog_ids[..count] {
            let mut gattr: bpf_attr = unsafe { core::mem::zeroed() };
            gattr.__bindgen_anon_6.__bindgen_anon_1.prog_id = id;
            if let Ok(fd) = unsafe {
                crate::ebpf::common::syscall::bpf_syscall(BPF_PROG_GET_FD_BY_ID as _, &mut gattr)
            } {
                fds.push((id, unsafe { OwnedFd::from_raw_fd(fd as i32) }));
            }
        }
        if fds.len() != count {
            continue;
        }
        for (id, prog_fd) in &fds {
            let mut dattr: bpf_attr = unsafe { core::mem::zeroed() };
            dattr.__bindgen_anon_5.__bindgen_anon_1.target_fd = cgroup_fd;
            dattr.__bindgen_anon_5.attach_bpf_fd = prog_fd.as_raw_fd() as u32;
            dattr.__bindgen_anon_5.attach_type = attach_type;
            let _ = unsafe {
                crate::ebpf::common::syscall::bpf_syscall(BPF_PROG_DETACH as _, &mut dattr)
            };

            let mut aattr: bpf_attr = unsafe { core::mem::zeroed() };
            aattr.__bindgen_anon_5.__bindgen_anon_1.target_fd = cgroup_fd;
            aattr.__bindgen_anon_5.attach_bpf_fd = prog_fd.as_raw_fd() as u32;
            aattr.__bindgen_anon_5.attach_type = attach_type;
            aattr.__bindgen_anon_5.attach_flags = BPF_F_ALLOW_MULTI;
            if let Err(errno) = unsafe {
                crate::ebpf::common::syscall::bpf_syscall(BPF_PROG_ATTACH as _, &mut aattr)
            } {
                warn!(
                    attach_type,
                    prog_id = *id,
                    errno,
                    "failed to upgrade legacy cgroup hook to multi"
                );
            } else {
                info!(
                    attach_type,
                    prog_id = *id,
                    "upgraded Android legacy cgroup hook to BPF_F_ALLOW_MULTI"
                );
            }
        }
    }
}
