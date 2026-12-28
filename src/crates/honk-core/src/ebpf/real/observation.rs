use super::*;
use crate::ebpf::interface::{Binding, BindingHandle, Direction};
use crate::ebpf::{
    DatapathAttachment, DatapathCheck, DatapathKind, DatapathObservation, DatapathObservationError,
    DatapathProgram, MAX_DATAPATH_ATTACHMENTS, MAX_DATAPATH_PROGRAMS,
};
use aya::maps::IterableMap;
use aya::programs::{ProgramError, links::FdLink};
use aya_obj::generated::bpf_attach_type;

impl RealEbpfBackend {
    pub(super) fn observe_backend(&self) -> DatapathObservation {
        let mut result = DatapathObservation::unknown(DatapathKind::Real);
        let Some(loader) = &self.programs else {
            result.programs = DatapathCheck::Absent;
            result.hooks = DatapathCheck::Absent;
            result.routing = DatapathCheck::Absent;
            return result;
        };
        result.listeners_published = Some(self.listeners_published);
        if let Some(bpf) = loader.try_object() {
            result.programs = DatapathCheck::Absent;
            for (index, (name, program)) in bpf.programs().enumerate() {
                if index == MAX_DATAPATH_PROGRAMS {
                    result.programs = DatapathCheck::Unknown;
                    result.record_error(DatapathObservationError::Limit);
                    break;
                }
                match program.info() {
                    Ok(info) => {
                        result.loaded_programs.push(DatapathProgram {
                            name: name.to_owned(),
                            id: info.id(),
                        });
                        if result.programs != DatapathCheck::Error {
                            result.programs = DatapathCheck::Verified;
                        }
                    }
                    Err(ProgramError::NotLoaded) => {}
                    Err(error) => {
                        tracing::warn!(
                            program = name,
                            error = %error,
                            "observe_backend: program.info() failed"
                        );
                        result.programs = DatapathCheck::Error;
                        result.record_error(DatapathObservationError::Programs);
                    }
                }
            }
        } else {
            result.programs = DatapathCheck::Unknown;
        }
        match self.observed_routing_generation() {
            Ok(Some(generation)) => {
                result.routing = DatapathCheck::Verified;
                result.routing_generation = Some(generation);
            }
            Ok(None) => result.routing = DatapathCheck::Absent,
            Err(error) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "observe_backend: observed_routing_generation failed"
                );
                result.routing = DatapathCheck::Error;
                result.record_error(DatapathObservationError::Routing);
            }
        }
        match self.array_get::<u32>("DATAPATH_STATE_MAP", 0) {
            Ok(Some(0)) => result.admission = Some(false),
            Ok(Some(1)) => result.admission = Some(true),
            other => {
                tracing::warn!(
                    result = ?other,
                    "observe_backend: unexpected DATAPATH_STATE_MAP[0]"
                );
                result.record_error(DatapathObservationError::Admission);
            }
        }
        match self
            .hash_map::<TuplesKey, FlowMapValue<ConnState>>("CONN_STATE_MAP")
            .and_then(|map| Ok(map.map().info()?.max_entries()))
        {
            Ok(capacity) => result.conn_state_capacity = Some(capacity),
            Err(error) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "observe_backend: CONN_STATE_MAP info failed"
                );
                result.record_error(DatapathObservationError::Maps);
            }
        }
        // A retained link FD alone does not prove its hook is still installed.
        // TCX, cgroup, sk_lookup, and dae0peer queries below check every
        // required hook against the currently loaded program set.
        let owned = self.bindings.owned();
        if owned.is_empty()
            && self.cgroup_links.is_empty()
            && self.tcp_proof_link.is_none()
            && self.dae0_ingress_link.is_none()
            && self.dae0peer_ingress_link.is_none()
            && self.sk_lookup_link.is_none()
        {
            result.hooks = DatapathCheck::Absent;
        }
        if result.programs == DatapathCheck::Unknown {
            result.checked_at = std::time::SystemTime::now();
            return result;
        }
        let tracked = owned.len() + usize::from(self.dae0_ingress_link.is_some());
        let dae0 = self
            .dae0_ingress_link
            .as_ref()
            .filter(|_| owned.len() < MAX_DATAPATH_ATTACHMENTS)
            .map(|link| observe_dae0(link, &result.loaded_programs));
        let bound = owned
            .iter()
            .take(MAX_DATAPATH_ATTACHMENTS)
            .map(|(binding, link_id, handle)| {
                observe_binding(binding, *link_id, handle, &result.loaded_programs)
            })
            .chain(dae0)
            .collect::<Vec<_>>();
        for observed in bound {
            match observed {
                Ok(attachment) => {
                    if attachment.state != DatapathCheck::Verified {
                        tracing::warn!(
                            program = %attachment.program,
                            interface = %attachment.interface,
                            egress = attachment.egress,
                            state = ?attachment.state,
                            "observe_backend: TC attachment not verified"
                        );
                        result.record_error(DatapathObservationError::Hooks);
                    }
                    result.attachments.push(attachment);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format_args!("{error:#}"),
                        "observe_backend: observe TC attachment failed"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
            }
        }
        if tracked > MAX_DATAPATH_ATTACHMENTS {
            result.record_error(DatapathObservationError::Limit);
        }
        // Interface and identity links are counted from the handles retained by
        // this backend. The daens hooks and TCP child-proof are hard startup
        // contracts, so their required count stays fixed even when a link is
        // unexpectedly missing from the backend state.
        let verified_extra = self.verify_non_host_tc_hooks(&mut result);
        let daens_hooks = if self.compat_5x { 2 } else { 3 };
        let required = owned.len()
            + self.cgroup_links.len()
            + daens_hooks
            + 1;
        result.verify_required_hooks(required.saturating_sub(verified_extra));
        result.checked_at = std::time::SystemTime::now();
        result
    }

    fn verify_non_host_tc_hooks(&self, result: &mut DatapathObservation) -> usize {
        let mut verified = 0usize;
        if !self.cgroup_links.is_empty() || self.tcp_proof_link.is_some() {
            match detect_cgroup_path().and_then(|path| Ok(std::fs::File::open(path)?)) {
                Ok(cgroup_file) => {
                    let fd = cgroup_file.as_raw_fd();
                    for link in self.cgroup_links.iter().chain(self.tcp_proof_link.iter()) {
                        let attach_type = link.attach_type as u32;
                        let name = link.program;
                        match verify_target_prog(fd, attach_type, name, &result.loaded_programs) {
                            Ok(true) => verified += 1,
                            Ok(false) => {
                                tracing::warn!(
                                    program = name,
                                    attach_type,
                                    "verify_non_host_tc_hooks: cgroup program not in query result"
                                );
                                result.record_error(DatapathObservationError::Hooks);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    program = name,
                                    attach_type,
                                    error = %format_args!("{error:#}"),
                                    "verify_non_host_tc_hooks: cgroup query failed"
                                );
                                result.record_error(DatapathObservationError::Hooks);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format_args!("{error:#}"),
                        "verify_non_host_tc_hooks: open cgroup2 path failed"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
            }
        }

        if let Some(link) = &self.dae0peer_ingress_link {
            let progs = &result.loaded_programs;
            match crate::daens::with_daens_netns("observe dae0peer_ingress", || {
                observe_named_tc(link, "dae0peer", progs)
            }) {
                Ok(attachment) if attachment.state == DatapathCheck::Verified => verified += 1,
                Ok(attachment) => {
                    tracing::warn!(
                        state = ?attachment.state,
                        program = %attachment.program,
                        "verify_non_host_tc_hooks: dae0peer_ingress not verified"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format_args!("{error:#}"),
                        "verify_non_host_tc_hooks: observe dae0peer_ingress failed"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
            }
        }

        if self.sk_lookup_link.is_some() {
            match crate::daens::daens_fd().and_then(|netns| {
                verify_target_prog(
                    netns.as_raw_fd(),
                    bpf_attach_type::BPF_SK_LOOKUP as u32,
                    "tproxy_sk_lookup",
                    &result.loaded_programs,
                )
            }) {
                Ok(true) => verified += 1,
                Ok(false) => {
                    tracing::warn!(
                        "verify_non_host_tc_hooks: tproxy_sk_lookup not found in daens BPF_PROG_QUERY"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
                Err(error) => {
                    tracing::warn!(
                        error = %format_args!("{error:#}"),
                        "verify_non_host_tc_hooks: daens BPF_SK_LOOKUP query failed"
                    );
                    result.record_error(DatapathObservationError::Hooks);
                }
            }
        }

        verified
    }
}

fn verify_target_prog(
    target_fd: RawFd,
    attach_type: u32,
    prog_name: &str,
    programs: &[DatapathProgram],
) -> anyhow::Result<bool> {
    let expected = programs
        .iter()
        .find(|p| p.name == prog_name)
        .ok_or_else(|| anyhow::anyhow!("program {prog_name} not loaded"))?
        .id;
    let attached = bindings::query_target_progs(target_fd, attach_type)?;
    Ok(attached.contains(&expected))
}

/// An owned interface binding: the held link must be the one the owner
/// recorded, on the same interface index, and on that interface's chain.
fn observe_binding(
    binding: &Binding,
    link_id: u32,
    handle: &BindingHandle,
    programs: &[DatapathProgram],
) -> anyhow::Result<DatapathAttachment> {
    match handle {
        BindingHandle::Tcx(link) => {
            let info = bindings::link_info(link.as_raw_fd())?;
            anyhow::ensure!(
                info.id == link_id
                    && info.ifindex == binding.ifindex.get()
                    && info.attach_type == bindings::tcx_attach_type(binding.direction),
                "interface identity changed during observation"
            );
            let program = programs
                .iter()
                .find(|program| program.id == info.program_id)
                .ok_or_else(|| anyhow::anyhow!("hook program is not owned"))?;
            let verified = bindings::query_chain(binding.ifindex.get(), binding.direction)
                .map_err(|error| anyhow::anyhow!("query TCX chain: {error}"))?
                .contains_link(link_id);
            Ok(DatapathAttachment {
                program: program.name.clone(),
                interface: binding.interface.clone(),
                egress: binding.direction == Direction::Egress,
                state: if verified {
                    DatapathCheck::Verified
                } else {
                    DatapathCheck::Absent
                },
            })
        }
        BindingHandle::Netlink(guard) => {
            anyhow::ensure!(
                guard.ifindex == binding.ifindex.get() && guard.direction == binding.direction,
                "interface identity changed during observation"
            );
            let prog_id = guard.program_id.load(std::sync::atomic::Ordering::Relaxed);
            let program = programs
                .iter()
                .find(|program| program.id == prog_id)
                .ok_or_else(|| anyhow::anyhow!("hook program is not owned"))?;
            let mut nl = crate::netlink::NlSock::new()?;
            let verified = nl.tc_has_bpf_filter(
                guard.ifindex,
                guard.direction == Direction::Egress,
                guard.priority,
                guard.handle,
            )?;
            Ok(DatapathAttachment {
                program: program.name.clone(),
                interface: binding.interface.clone(),
                egress: binding.direction == Direction::Egress,
                state: if verified {
                    DatapathCheck::Verified
                } else {
                    DatapathCheck::Absent
                },
            })
        }
    }
}

/// The dae0 ingress link is an Aya link: its IDs come from Aya, the chain from
/// the same private query.
fn observe_dae0(
    link: &aya::programs::tc::SchedClassifierLink,
    programs: &[DatapathProgram],
) -> anyhow::Result<DatapathAttachment> {
    observe_named_tc(link, "dae0", programs)
}

fn observe_named_tc(
    link: &aya::programs::tc::SchedClassifierLink,
    ifname: &str,
    programs: &[DatapathProgram],
) -> anyhow::Result<DatapathAttachment> {
    let ifindex = nix::net::if_::if_nametoindex(ifname)?;
    if let Ok(fd) = <&FdLink>::try_from(link) {
        let info = fd.info()?;
        let program = programs
            .iter()
            .find(|program| program.id == info.program_id())
            .ok_or_else(|| anyhow::anyhow!("hook program is not owned"))?;
        let verified = bindings::query_chain(ifindex, Direction::Ingress)
            .map_err(|error| anyhow::anyhow!("query TCX chain: {error}"))?
            .contains_link(info.id());
        return Ok(DatapathAttachment {
            program: program.name.clone(),
            interface: ifname.to_owned(),
            egress: false,
            state: if verified {
                DatapathCheck::Verified
            } else {
                DatapathCheck::Absent
            },
        });
    }
    // Fallback for Netlink clsact attachments (Linux < 6.6 where aya yields NlLink).
    let expected_name = if ifname == "dae0peer" {
        "dae0peer_ingress"
    } else {
        "dae0_ingress"
    };
    let program = programs
        .iter()
        .find(|program| program.name == expected_name)
        .ok_or_else(|| anyhow::anyhow!("hook program {expected_name} is not owned"))?;
    let mut nl = crate::netlink::NlSock::new()?;
    let verified = nl.tc_has_bpf_prog_id(ifindex, false, program.id)?;
    Ok(DatapathAttachment {
        program: program.name.clone(),
        interface: ifname.to_owned(),
        egress: false,
        state: if verified {
            DatapathCheck::Verified
        } else {
            DatapathCheck::Absent
        },
    })
}
