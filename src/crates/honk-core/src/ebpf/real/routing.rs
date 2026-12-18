use super::*;
use crate::ebpf::DomainRouteWriteError;
use crate::ebpf::common::btf;
#[cfg(test)]
use crate::ebpf::interface::TcProgram;
use crate::ebpf::maps::DOMAIN_MAP_CAPACITY;
use aya::maps::{ArrayOfMaps as AyaArrayOfMaps, IterableMap};
use aya::programs::{ProgramFd, SchedClassifier};
#[cfg(test)]
use aya::programs::{TestRun, TestRunOptions};
use aya_obj::btf::{Btf, BtfKind};
use aya_obj::generated::{
    bpf_attr, bpf_btf_info, bpf_cmd, bpf_func_info, bpf_line_info, bpf_map_type, bpf_prog_type,
};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{FromRawFd, OwnedFd};

const FACT_MAP_CAPACITY: u32 = 2_048_000;
const BPF_F_NO_PREALLOC: u32 = 1;
const VERIFIER_LOG_SIZE: usize = 1 << 20;
const LINUX_ENOTSUPP: i32 = 524;
pub(super) const ROUTING_GENERATION_SEQUENCE_MAP: &str = "ROUTING_GENERATION_SEQUENCE";

type RoutingLpm = AyaLpmTrie<AyaMapData, [u32; 4], DomainRouting>;
type RoutingDomain = AyaHashMap<AyaMapData, [u32; 4], DomainRouting>;
type RoutingDescriptor = AyaArray<AyaMapData, RoutingPolicyDescriptor>;

pub(super) struct TailCallRoutingTarget {
    pub(super) prog_array_fd: OwnedFd,
    pub(super) stage_prog_array_fd: OwnedFd,
    pub(super) pkt_scratch_fd: OwnedFd,
    pub(super) input_offset: i16,
    pub(super) output_offset: i16,
    pub(super) status_offset: i16,
    pub(super) cont_offset: i16,
}

pub(super) struct RoutingGeneration {
    pub(super) domain: RoutingDomain,
    _destination_v4: RoutingLpm,
    _destination_v6: RoutingLpm,
    _source_v4: RoutingLpm,
    _source_v6: RoutingLpm,
    _mac: RoutingLpm,
    descriptor: RoutingDescriptor,
    pub(super) trace_policy: u32,
    pub(super) fingerprint: [u8; 32],
    _btf: Option<OwnedFd>,
    programs: Vec<OwnedFd>,
    _chain_prog_array: Option<OwnedFd>,
    _chain_scratch_map: Option<OwnedFd>,
    links: Vec<OwnedFd>,
}

struct RoutingMaps {
    destination_v4: RoutingLpm,
    destination_v6: RoutingLpm,
    source_v4: RoutingLpm,
    source_v6: RoutingLpm,
    mac: RoutingLpm,
    domain: RoutingDomain,
}

pub(super) struct Target {
    fd: ProgramFd,
    function_id: u32,
    btf: Btf,
}

impl Target {
    fn try_clone(&self) -> anyhow::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
            function_id: self.function_id,
            btf: self.btf.clone(),
        })
    }

    pub(super) fn function_id(&self) -> u32 {
        self.function_id
    }

    pub(super) fn btf_bytes(&self) -> Vec<u8> {
        self.btf.to_bytes()
    }
}

pub(super) fn prepare_targets(program: &SchedClassifier) -> anyhow::Result<[Target; 2]> {
    let info = program.info()?;
    let btf_id = info
        .btf_id()
        .ok_or_else(|| anyhow::anyhow!("routing target has no BTF"))?;
    let kernel_btf = btf_fd_by_id(btf_id)?;
    let bytes = btf_bytes(&kernel_btf)?;
    let btf = Btf::parse(&bytes, Default::default())?;
    let target = |slot_name: &str| -> anyhow::Result<Target> {
        validate_routing_decision_abi(&bytes, slot_name)?;
        let function_id = btf.id_by_type_name_kind(slot_name, BtfKind::Func)?;
        Ok(Target {
            fd: program.fd()?.try_clone()?,
            function_id,
            btf: btf.clone(),
        })
    };
    let slot0 = target(ROUTING_SLOT_NAMES[0])?;
    let slot1 = target(ROUTING_SLOT_NAMES[1])?;
    tracing::debug!(
        prog_id = info.id(),
        btf_id,
        btf_bytes = bytes.len(),
        slot0_fn_id = slot0.function_id,
        slot1_fn_id = slot1.function_id,
        "[K5X-DIAG] prepared routing freplace targets"
    );
    Ok([slot0, slot1])
}

#[cfg(test)]
pub(super) fn prepare_test_target(bpf: &mut Ebpf) -> anyhow::Result<Option<[Target; 2]>> {
    let Some(program) = bpf.program_mut("routing_test") else {
        return Ok(None);
    };
    let program: &mut SchedClassifier = program.try_into()?;
    program.load()?;
    prepare_targets(program).map(Some)
}

fn bpf_syscall(cmd: bpf_cmd, attr: &mut bpf_attr) -> io::Result<i64> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            cmd as libc::c_uint,
            attr as *mut bpf_attr,
            size_of::<bpf_attr>(),
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as i64)
    }
}

fn bpf_fd(cmd: bpf_cmd, attr: &mut bpf_attr) -> io::Result<OwnedFd> {
    let fd = bpf_syscall(cmd, attr)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn verifier_text(log: &[u8]) -> String {
    let end = log.iter().position(|byte| *byte == 0).unwrap_or(log.len());
    String::from_utf8_lossy(&log[..end]).into_owned()
}

fn btf_fd_by_id(id: u32) -> anyhow::Result<OwnedFd> {
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_6.__bindgen_anon_1.btf_id = id;
    bpf_fd(bpf_cmd::BPF_BTF_GET_FD_BY_ID, &mut attr)
        .map_err(|error| anyhow::anyhow!("BPF_BTF_GET_FD_BY_ID({id}): {error}"))
}

fn btf_bytes(fd: &OwnedFd) -> anyhow::Result<Vec<u8>> {
    let mut bytes = vec![0u8; 4096];
    loop {
        let mut info: bpf_btf_info = unsafe { core::mem::zeroed() };
        info.btf = bytes.as_mut_ptr() as u64;
        info.btf_size = bytes.len() as u32;
        let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
        attr.info.bpf_fd = fd.as_raw_fd() as u32;
        attr.info.info_len = size_of::<bpf_btf_info>() as u32;
        attr.info.info = (&mut info as *mut bpf_btf_info) as u64;
        bpf_syscall(bpf_cmd::BPF_OBJ_GET_INFO_BY_FD, &mut attr)
            .map_err(|error| anyhow::anyhow!("BPF_OBJ_GET_INFO_BY_FD(BTF): {error}"))?;
        if info.btf_size as usize > bytes.len() {
            bytes.resize(info.btf_size as usize, 0);
            continue;
        }
        bytes.truncate(info.btf_size as usize);
        return Ok(bytes);
    }
}

/// Validate the freplace input and output before reading or writing generated fields.
fn validate_routing_decision_abi(data: &[u8], slot: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        btf::Btf::parse(data)
            .and_then(|btf| routing_decision_layout(&btf, slot))
            .is_some(),
        "incompatible RoutingDecision ABI for {slot}; rebuild the eBPF object"
    );
    Ok(())
}

fn routing_input_layout(btf: &btf::Btf, input: usize) -> Option<()> {
    let fields = [
        ("src_ip", offset_of!(RoutingInput, src_ip), 16),
        ("dst_ip", offset_of!(RoutingInput, dst_ip), 16),
        ("mac", offset_of!(RoutingInput, mac), 16),
        (
            "pname",
            offset_of!(RoutingInput, pname),
            ROUTING_PROCESS_MAX_LEN as u32,
        ),
        ("src_port", offset_of!(RoutingInput, src_port), 0),
        ("dst_port", offset_of!(RoutingInput, dst_port), 0),
        ("l4proto", offset_of!(RoutingInput, l4proto), 0),
        ("ip_version", offset_of!(RoutingInput, ip_version), 0),
        ("dscp", offset_of!(RoutingInput, dscp), 0),
        ("is_wan", offset_of!(RoutingInput, is_wan), 0),
        ("pname_len", offset_of!(RoutingInput, pname_len), 0),
        ("flags", offset_of!(RoutingInput, flags), 0),
    ];
    if btf.u32_at(input + 4)? != (4 << 24) | fields.len() as u32
        || btf.u32_at(input + 8)? != size_of::<RoutingInput>() as u32
    {
        return None;
    }
    for (i, (name, offset, count)) in fields.into_iter().enumerate() {
        let member = input + 12 + i * 12;
        if btf.string(btf.u32_at(member)?) != Some(name)
            || btf.u32_at(member + 8)? != offset as u32 * 8
        {
            return None;
        }
        let ty = btf.u32_at(member + 4)?;
        if count == 0 {
            if !btf.unsigned_integer_width(ty, 4) {
                return None;
            }
        } else {
            let array = btf.resolve_modifiers(ty)?;
            if btf.kind(array)? != 3
                || btf.u32_at(array + 20)? != count
                || !btf.unsigned_integer_width(btf.u32_at(array + 12)?, 1)
            {
                return None;
            }
        }
    }
    Some(())
}

fn routing_decision_layout(btf: &btf::Btf, slot: &str) -> Option<()> {
    let read = |offset| btf.u32_at(offset);
    let prototype = btf.type_by_id(read(btf.find_type(12, slot)? + 8)?)?;
    if read(prototype + 4)? != (13 << 24) | 2 {
        return None;
    }
    let input_pointer = btf.type_by_id(read(prototype + 16)?)?;
    if btf.kind(input_pointer)? != 2 {
        return None;
    }
    let signature_input = btf.resolve_composite(read(input_pointer + 8)?)?;
    let pointer = btf.type_by_id(read(prototype + 24)?)?;
    if btf.kind(pointer)? != 2 {
        return None;
    }
    // Generated code writes the decision prefix and the trace fields by offset.
    let output = btf.resolve_composite(read(pointer + 8)?)?;
    let output_fields = [
        ("decision", offset_of!(KernelRouteOutput, decision)),
        ("flags", offset_of!(KernelRouteOutput, flags)),
        ("mark_kind", offset_of!(KernelRouteOutput, mark_kind)),
        ("generation", offset_of!(KernelRouteOutput, generation)),
        ("policy_id", offset_of!(KernelRouteOutput, policy_id)),
        ("fact_state", offset_of!(KernelRouteOutput, fact_state)),
        ("input", offset_of!(KernelRouteOutput, input)),
        (
            "domain_bitmap",
            offset_of!(KernelRouteOutput, domain_bitmap),
        ),
        ("outcomes", offset_of!(KernelRouteOutput, outcomes)),
    ];
    if read(output + 4)? != (4 << 24) | output_fields.len() as u32
        || read(output + 8)? != size_of::<KernelRouteOutput>() as u32
    {
        return None;
    }
    for (index, (name, offset)) in output_fields.into_iter().enumerate() {
        let member = output + 12 + index * 12;
        if btf.string(read(member)?) != Some(name) || read(member + 8)? != offset as u32 * 8 {
            return None;
        }
        if name == "mark_kind" && !btf.unsigned_integer_width(read(member + 4)?, 4) {
            return None;
        }
        if name == "input" {
            let input = btf.resolve_composite(read(member + 4)?)?;
            if input != signature_input {
                return None;
            }
            routing_input_layout(btf, input)?;
        }
    }
    let structure = btf.resolve_composite(read(output + 16)?)?;
    let fields = [
        ("outbound", offset_of!(RoutingDecision, outbound)),
        ("mark", offset_of!(RoutingDecision, mark)),
        ("must", offset_of!(RoutingDecision, must)),
        ("domain_final", offset_of!(RoutingDecision, domain_final)),
        ("rule_id", offset_of!(RoutingDecision, rule_id)),
        (
            "direct_mark_index",
            offset_of!(RoutingDecision, direct_mark_index),
        ),
    ];
    if read(structure + 4)? != (4 << 24) | fields.len() as u32
        || read(structure + 8)? != size_of::<RoutingDecision>() as u32
    {
        return None;
    }
    for (index, (name, offset)) in fields.into_iter().enumerate() {
        let member = structure + 12 + index * 12;
        if btf.string(read(member)?) != Some(name) || read(member + 8)? != offset as u32 * 8 {
            return None;
        }
        let member_type = btf.resolve_modifiers(read(member + 4)?)?;
        if btf.kind(member_type)? != 1
            || read(member_type + 8)? != 4
            || read(member_type + 12)? & 0x00ff_ffff != 32
        {
            return None;
        }
    }
    Some(())
}

fn load_btf(bytes: &[u8]) -> anyhow::Result<OwnedFd> {
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_7.btf = bytes.as_ptr() as u64;
    attr.__bindgen_anon_7.btf_size = bytes.len() as u32;
    let first_error = match bpf_fd(bpf_cmd::BPF_BTF_LOAD, &mut attr) {
        Ok(fd) => return Ok(fd),
        Err(error) => error,
    };
    let mut log = vec![0u8; VERIFIER_LOG_SIZE];
    attr.__bindgen_anon_7.btf_log_buf = log.as_mut_ptr() as u64;
    attr.__bindgen_anon_7.btf_log_size = log.len() as u32;
    attr.__bindgen_anon_7.btf_log_level = 1;
    bpf_fd(bpf_cmd::BPF_BTF_LOAD, &mut attr).map_err(|error| {
        let log_text = verifier_text(&log);
        tracing::warn!(
            btf_bytes = bytes.len(),
            first_error = %first_error,
            retry_error = %error,
            "[K5X-DIAG] routing BPF_BTF_LOAD failed"
        );
        super::kernel_diag::log_verifier_chunks("ROUTING-BTF", "routing_btf", &log_text);
        anyhow::anyhow!("BPF_BTF_LOAD: {first_error}; diagnostic retry: {error}\n{log_text}")
    })
}

fn line_info(
    btf: &mut Btf,
    bytecode: &crate::control::routing_matcher::codegen::RoutingBytecode,
) -> anyhow::Result<Vec<bpf_line_info>> {
    let file_name_off = btf.add_string("honk-routing.generated");
    let mut records = Vec::with_capacity(bytecode.lines.len().max(1));
    if bytecode.lines.is_empty() {
        records.push(bpf_line_info {
            insn_off: 0,
            file_name_off,
            line_off: btf.add_string("generated routing policy"),
            line_col: 1 << 10,
        });
        return Ok(records);
    }
    for line in &bytecode.lines {
        anyhow::ensure!(
            (line.insn_offset as usize) < bytecode.insns.len(),
            "generated source offset {} exceeds {} instructions",
            line.insn_offset,
            bytecode.insns.len()
        );
        anyhow::ensure!(line.line < (1 << 22), "generated source line is too large");
        records.push(bpf_line_info {
            insn_off: line.insn_offset,
            file_name_off,
            line_off: btf.add_string(&line.text),
            line_col: (line.line << 10) | 1,
        });
    }
    records.sort_by_key(|record| record.insn_off);
    records.dedup_by_key(|record| record.insn_off);
    Ok(records)
}

fn create_bpf_map(
    map_type: bpf_map_type,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    name: &[u8; 16],
) -> anyhow::Result<OwnedFd> {
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_1.map_type = map_type as u32;
    attr.__bindgen_anon_1.key_size = key_size;
    attr.__bindgen_anon_1.value_size = value_size;
    attr.__bindgen_anon_1.max_entries = max_entries;
    attr.__bindgen_anon_1.map_name = name.map(|byte| byte as libc::c_char);
    bpf_fd(bpf_cmd::BPF_MAP_CREATE, &mut attr).map_err(|error| {
        anyhow::anyhow!(
            "BPF_MAP_CREATE(type={}, k={}, v={}, max={}): {error}",
            map_type as u32,
            key_size,
            value_size,
            max_entries
        )
    })
}

pub(super) fn update_prog_array_slot(
    prog_array_fd: RawFd,
    slot: u32,
    prog_fd: RawFd,
) -> anyhow::Result<()> {
    let key = slot;
    let value = prog_fd as u32;
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_2.map_fd = prog_array_fd as u32;
    attr.__bindgen_anon_2.key = (&key as *const u32) as u64;
    attr.__bindgen_anon_2.__bindgen_anon_1.value = (&value as *const u32) as u64;
    attr.__bindgen_anon_2.flags = 0;
    bpf_syscall(bpf_cmd::BPF_MAP_UPDATE_ELEM, &mut attr).map_err(|error| {
        anyhow::anyhow!(
            "BPF_MAP_UPDATE_ELEM(PROG_ARRAY fd={prog_array_fd}, slot={slot}, prog_fd={prog_fd}): {error}"
        )
    })?;
    Ok(())
}

struct TailCallLoadError {
    raw_os_error: Option<i32>,
    insns: usize,
    error: anyhow::Error,
}

fn tailcall_prog_name(chunk_idx: Option<usize>) -> [libc::c_char; 16] {
    let mut buf = [0u8; 16];
    let text = match chunk_idx {
        Some(idx) => format!("honk_rtc_{idx}"),
        None => "honk_route_tc".to_string(),
    };
    let bytes = text.as_bytes();
    let len = bytes.len().min(15);
    buf[..len].copy_from_slice(&bytes[..len]);
    buf.map(|byte| byte as libc::c_char)
}

fn load_tailcall_routing_program_inner(
    slot_name: &str,
    chunk_idx: Option<usize>,
    bytecode: &crate::control::routing_matcher::codegen::RoutingBytecode,
) -> Result<OwnedFd, TailCallLoadError> {
    let started = std::time::Instant::now();
    if bytecode.insns.is_empty() {
        return Err(TailCallLoadError {
            raw_os_error: None,
            insns: 0,
            error: anyhow::anyhow!("generated tail-call routing program is empty"),
        });
    }
    let insns = bytecode.insns.len();
    let license = b"GPL\0";
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_SCHED_CLS as u32;
    attr.__bindgen_anon_3.insn_cnt = insns as u32;
    attr.__bindgen_anon_3.insns = bytecode.insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.prog_name = tailcall_prog_name(chunk_idx);
    match bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(program) => {
            tracing::info!(
                slot = slot_name,
                chunk = ?chunk_idx,
                insns,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "[K5X-DIAG] BPF_PROG_LOAD(SCHED_CLS tail-call routing) succeeded"
            );
            Ok(program)
        }
        Err(first_error) => {
            let first_errno = first_error.raw_os_error();
            let mut log = vec![0u8; VERIFIER_LOG_SIZE];
            attr.__bindgen_anon_3.log_level = 2;
            attr.__bindgen_anon_3.log_size = log.len() as u32;
            attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;
            let retry = match bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
                Ok(program) => Ok(program),
                Err(retry_err)
                    if retry_err.raw_os_error() == Some(libc::ENOSPC)
                        || verifier_text(&log).is_empty() =>
                {
                    // `log_level=2` overflows 1 MiB on large programs and returns
                    // `ENOSPC`, hiding the real verifier conclusion. Fall back to
                    // `log_level=1` so the summary / rejection line is captured.
                    log.fill(0);
                    attr.__bindgen_anon_3.log_level = 1;
                    bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr)
                }
                Err(retry_err) => Err(retry_err),
            };
            retry.map_err(|error| {
                let log_text = verifier_text(&log);
                tracing::error!(
                    slot = slot_name,
                    chunk = ?chunk_idx,
                    insns,
                    first_error = %first_error,
                    retry_error = %error,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "[K5X-DIAG] BPF_PROG_LOAD(SCHED_CLS tail-call routing) failed"
                );
                super::kernel_diag::log_verifier_chunks("ROUTING-TC", slot_name, &log_text);
                TailCallLoadError {
                    raw_os_error: first_errno,
                    insns,
                    error: anyhow::anyhow!(
                        "BPF_PROG_LOAD SCHED_CLS routing for {slot_name}: {first_error}; retry: {error}\n{log_text}"
                    ),
                }
            })
        }
    }
}

pub(super) fn load_tailcall_routing_program(
    slot_name: &str,
    bytecode: &crate::control::routing_matcher::codegen::RoutingBytecode,
) -> anyhow::Result<OwnedFd> {
    load_tailcall_routing_program_inner(slot_name, None, bytecode).map_err(|err| err.error)
}

fn load_tailcall_routing_chunks_with_budget(
    slot_name: &str,
    plan: &crate::control::routing_matcher::RoutingPushPlan,
    map_fds: crate::control::routing_matcher::codegen::RoutingMapFds,
    tc_fds: crate::control::routing_matcher::codegen::TailCallRoutingFds,
    max_chunk_insns: usize,
) -> Result<(Vec<OwnedFd>, Option<OwnedFd>, Option<OwnedFd>, Vec<usize>), TailCallLoadError> {
    use crate::control::routing_matcher::codegen::{
        COMPAT_CHAIN_SCRATCH_SIZE, TailCallChainFds, emit_tailcall_routing_chunks,
        plan_tailcall_routing_chunks,
    };

    let chunk_plan =
        plan_tailcall_routing_chunks(plan, max_chunk_insns).map_err(|error| TailCallLoadError {
            raw_os_error: None,
            insns: 0,
            error,
        })?;
    let chunk_count = chunk_plan.chunk_count();
    let (chain_prog_array, chain_scratch_map, chain_fds) = if chunk_count > 1 {
        let prog_array = create_bpf_map(
            bpf_map_type::BPF_MAP_TYPE_PROG_ARRAY,
            4,
            4,
            chunk_count as u32,
            b"honk_rchain_prg\0",
        )
        .map_err(|error| TailCallLoadError {
            raw_os_error: None,
            insns: 0,
            error,
        })?;
        let scratch_map = create_bpf_map(
            bpf_map_type::BPF_MAP_TYPE_PERCPU_ARRAY,
            4,
            COMPAT_CHAIN_SCRATCH_SIZE,
            1,
            b"honk_rchain_scr\0",
        )
        .map_err(|error| TailCallLoadError {
            raw_os_error: None,
            insns: 0,
            error,
        })?;
        let fds = TailCallChainFds {
            chain_prog_array: prog_array.as_raw_fd(),
            chain_scratch_map: scratch_map.as_raw_fd(),
        };
        (Some(prog_array), Some(scratch_map), Some(fds))
    } else {
        (None, None, None)
    };

    let bytecodes =
        emit_tailcall_routing_chunks(plan, map_fds, tc_fds, chain_fds, &chunk_plan).map_err(
            |error| TailCallLoadError {
                raw_os_error: None,
                insns: 0,
                error,
            },
        )?;
    let insn_counts: Vec<usize> = bytecodes.iter().map(|b| b.insns.len()).collect();
    let mut programs = Vec::with_capacity(bytecodes.len());
    for (idx, bytecode) in bytecodes.iter().enumerate() {
        let label = if bytecodes.len() == 1 {
            slot_name.to_string()
        } else {
            format!("{slot_name}#chunk{idx}")
        };
        let chunk_tag = (bytecodes.len() > 1).then_some(idx);
        programs.push(load_tailcall_routing_program_inner(
            &label, chunk_tag, bytecode,
        )?);
    }

    if let Some(prog_array) = chain_prog_array.as_ref() {
        for (idx, prog) in programs.iter().enumerate().skip(1) {
            update_prog_array_slot(prog_array.as_raw_fd(), idx as u32, prog.as_raw_fd()).map_err(
                |error| TailCallLoadError {
                    raw_os_error: None,
                    insns: insn_counts[idx],
                    error,
                },
            )?;
        }
    }

    Ok((programs, chain_prog_array, chain_scratch_map, insn_counts))
}

fn load_routing_candidate(
    targets: &[Target],
    slot_name: &str,
    plan: &crate::control::routing_matcher::RoutingPushPlan,
    learned_domains: &[(LpmKey, DomainRouting)],
) -> anyhow::Result<(RoutingMaps, OwnedFd, OwnedFd)> {
    let first = targets
        .first()
        .ok_or_else(|| anyhow::anyhow!("no routing target for {slot_name}"))?;
    let maps = create_maps(&plan.facts, learned_domains)?;
    let bytecode =
        crate::control::routing_matcher::codegen::emit_routing_program(plan, maps.fds())?;
    let (btf, program) = load_extension(first, slot_name, &bytecode)?;
    Ok((maps, btf, program))
}

fn load_extension(
    target: &Target,
    slot_name: &str,
    bytecode: &crate::control::routing_matcher::codegen::RoutingBytecode,
) -> anyhow::Result<(OwnedFd, OwnedFd)> {
    let started = std::time::Instant::now();
    anyhow::ensure!(
        !bytecode.insns.is_empty(),
        "generated routing program is empty"
    );
    let mut btf = target.btf.clone();
    let function_id = btf.id_by_type_name_kind(slot_name, BtfKind::Func)?;
    let lines = line_info(&mut btf, bytecode)?;
    let btf_bytes = btf.to_bytes();
    let btf_fd = load_btf(&btf_bytes)?;
    let functions = [bpf_func_info {
        insn_off: 0,
        type_id: function_id,
    }];
    let license = b"GPL\0";
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_3.prog_type = bpf_prog_type::BPF_PROG_TYPE_EXT as u32;
    attr.__bindgen_anon_3.insn_cnt = bytecode.insns.len() as u32;
    attr.__bindgen_anon_3.insns = bytecode.insns.as_ptr() as u64;
    attr.__bindgen_anon_3.license = license.as_ptr() as u64;
    attr.__bindgen_anon_3.prog_name = b"honk_route\0\0\0\0\0\0".map(|byte| byte as libc::c_char);
    attr.__bindgen_anon_3.prog_btf_fd = btf_fd.as_raw_fd() as u32;
    attr.__bindgen_anon_3.func_info_rec_size = size_of::<bpf_func_info>() as u32;
    attr.__bindgen_anon_3.func_info = functions.as_ptr() as u64;
    attr.__bindgen_anon_3.func_info_cnt = functions.len() as u32;
    attr.__bindgen_anon_3.line_info_rec_size = size_of::<bpf_line_info>() as u32;
    attr.__bindgen_anon_3.line_info = lines.as_ptr() as u64;
    attr.__bindgen_anon_3.line_info_cnt = lines.len() as u32;
    attr.__bindgen_anon_3.attach_btf_id = target.function_id;
    attr.__bindgen_anon_3.__bindgen_anon_1.attach_prog_fd = target.fd.as_fd().as_raw_fd() as u32;
    let program = match bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
        Ok(program) => {
            tracing::info!(
                slot = slot_name,
                insns = bytecode.insns.len(),
                lines = lines.len(),
                btf_bytes = btf_bytes.len(),
                attach_btf_id = target.function_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "[K5X-DIAG] BPF_PROG_LOAD(BPF_PROG_TYPE_EXT) succeeded"
            );
            program
        }
        Err(first_error) => {
            let mut log = vec![0u8; VERIFIER_LOG_SIZE];
            attr.__bindgen_anon_3.log_level = 2;
            attr.__bindgen_anon_3.log_size = log.len() as u32;
            attr.__bindgen_anon_3.log_buf = log.as_mut_ptr() as u64;
            let retry = match bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr) {
                Ok(program) => Ok(program),
                Err(retry_err)
                    if retry_err.raw_os_error() == Some(libc::ENOSPC)
                        || verifier_text(&log).is_empty() =>
                {
                    // Fallback to log_level=1 when level=2 overflows 1 MiB or is rejected.
                    log.fill(0);
                    attr.__bindgen_anon_3.log_level = 1;
                    bpf_fd(bpf_cmd::BPF_PROG_LOAD, &mut attr)
                }
                Err(retry_err) => Err(retry_err),
            };
            retry.map_err(|error| {
                let log_text = verifier_text(&log);
                let true_size = unsafe { attr.__bindgen_anon_3.log_true_size };
                tracing::error!(
                    slot = slot_name,
                    insns = bytecode.insns.len(),
                    lines = lines.len(),
                    attach_btf_id = target.function_id,
                    first_error = %first_error,
                    retry_error = %error,
                    log_true_size = true_size,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "[K5X-DIAG] BPF_PROG_LOAD(BPF_PROG_TYPE_EXT) failed"
                );
                super::kernel_diag::log_verifier_chunks("ROUTING-EXT", slot_name, &log_text);
                anyhow::anyhow!(
                    "BPF_PROG_LOAD EXT for {slot_name}: {first_error}; diagnostic retry: {error}; log bytes={true_size}\n{log_text}"
                )
            })?
        }
    };
    Ok((btf_fd, program))
}

fn attach_extension(program: &OwnedFd, target: &Target) -> anyhow::Result<OwnedFd> {
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.link_create.__bindgen_anon_1.prog_fd = program.as_raw_fd() as u32;
    attr.link_create.__bindgen_anon_2.target_fd = target.fd.as_fd().as_raw_fd() as u32;
    attr.link_create.__bindgen_anon_3.target_btf_id = target.function_id;
    attr.link_create.attach_type = 0;
    match bpf_fd(bpf_cmd::BPF_LINK_CREATE, &mut attr) {
        Ok(fd) => {
            tracing::debug!(
                target_btf_id = target.function_id,
                "[K5X-DIAG] BPF_LINK_CREATE(EXT) succeeded"
            );
            Ok(fd)
        }
        Err(error) => {
            tracing::error!(
                target_btf_id = target.function_id,
                raw_os_error = ?error.raw_os_error(),
                error = %error,
                "[K5X-DIAG] BPF_LINK_CREATE(EXT) failed"
            );
            Err(anyhow::anyhow!(
                "BPF_LINK_CREATE EXT target btf {}: {error}",
                target.function_id
            ))
        }
    }
}

fn create_lpm(entries: &[(LpmKey, DomainRouting)]) -> anyhow::Result<RoutingLpm> {
    let mut map = RoutingLpm::create(FACT_MAP_CAPACITY, BPF_F_NO_PREALLOC)?;
    for (key, value) in entries {
        map.insert(&AyaLpmKey::new(key.prefix_len, key.data), value, 0)?;
    }
    Ok(map)
}

fn create_maps(
    facts: &crate::control::routing_matcher::RoutingFactMaps,
    domain_entries: &[(LpmKey, DomainRouting)],
) -> anyhow::Result<RoutingMaps> {
    let mut domain = RoutingDomain::create(DOMAIN_MAP_CAPACITY, BPF_F_NO_PREALLOC)?;
    for (key, value) in domain_entries {
        domain.insert(&key.data, value, 0)?;
    }
    Ok(RoutingMaps {
        destination_v4: create_lpm(&facts.destination_v4)?,
        destination_v6: create_lpm(&facts.destination_v6)?,
        source_v4: create_lpm(&facts.source_v4)?,
        source_v6: create_lpm(&facts.source_v6)?,
        mac: create_lpm(&facts.mac)?,
        domain,
    })
}

impl RoutingMaps {
    fn fds(&self) -> crate::control::routing_matcher::codegen::RoutingMapFds {
        crate::control::routing_matcher::codegen::RoutingMapFds {
            destination_v4: lpm_fd(&self.destination_v4),
            destination_v6: lpm_fd(&self.destination_v6),
            source_v4: lpm_fd(&self.source_v4),
            source_v6: lpm_fd(&self.source_v6),
            mac: lpm_fd(&self.mac),
            domain: map_fd(&self.domain),
        }
    }
}

fn map_fd<K: Pod, V: Pod>(map: &AyaHashMap<AyaMapData, K, V>) -> RawFd {
    map.map().fd().as_fd().as_raw_fd()
}

fn lpm_fd(map: &RoutingLpm) -> RawFd {
    map.map().fd().as_fd().as_raw_fd()
}

/// Build a minimal valid BTF blob describing `(u32, RoutingPolicyDescriptor)`
/// so that `BPF_MAP_CREATE` runs `map_check_btf()` on the inner descriptor array.
///
/// On Linux 6.1 (before `btf_record_equal` unified `timer_off` / `spin_lock_off` /
/// `kptr_off_tab` in Linux 6.2+), `ROUTING_POLICY_ROOT`'s BTF inner map template
/// has `timer_off = -ENOENT` (struct with 0 timers), whereas a BTF-less standalone
/// `Array::create(1, 0)` keeps `timer_off = -EINVAL`. `bpf_map_meta_equal()` compares
/// `meta0->timer_off == meta1->timer_off` directly and rejects the update with `EINVAL`.
/// Attaching matching struct BTF makes `timer_off == -ENOENT` on Linux 6.1 and stays
/// fully compatible with Linux 6.2+/6.6+.
fn routing_descriptor_btf_bytes() -> Vec<u8> {
    let mut strings = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };

    let mut types = Vec::<u32>::new();
    // Type ID 1: INT u32 (key type; satisfies array_map_check_btf)
    let u32_name = add_str("u32");
    types.extend_from_slice(&[u32_name, 1 << 24, 4, 32]);
    // Type ID 2: INT u64
    let u64_name = add_str("u64");
    types.extend_from_slice(&[u64_name, 1 << 24, 8, 64]);
    // Type ID 3: STRUCT RoutingPolicyDescriptor (size 24, 5 fields)
    let struct_name = add_str("RoutingPolicyDescriptor");
    let members: [(&str, u32, usize); 5] = [
        ("slot", 1, offset_of!(RoutingPolicyDescriptor, slot)),
        ("features", 1, offset_of!(RoutingPolicyDescriptor, features)),
        (
            "generation",
            2,
            offset_of!(RoutingPolicyDescriptor, generation),
        ),
        (
            "domain_map_id",
            1,
            offset_of!(RoutingPolicyDescriptor, domain_map_id),
        ),
        (
            "trace_policy",
            1,
            offset_of!(RoutingPolicyDescriptor, trace_policy),
        ),
    ];
    types.extend_from_slice(&[
        struct_name,
        (4 << 24) | members.len() as u32,
        size_of::<RoutingPolicyDescriptor>() as u32,
    ]);
    for (name, type_id, byte_offset) in members {
        types.extend_from_slice(&[add_str(name), type_id, (byte_offset as u32) * 8]);
    }

    let type_len = (types.len() * 4) as u32;
    let str_len = strings.len() as u32;
    let mut out = Vec::with_capacity(btf::BTF_HEADER_LEN + type_len as usize + str_len as usize);
    out.extend_from_slice(&[0x9f, 0xeb, 1, 0]);
    for word in [btf::BTF_HEADER_LEN as u32, 0, type_len, type_len, str_len] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for word in types {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&strings);
    out
}

fn create_routing_descriptor_with_btf() -> anyhow::Result<RoutingDescriptor> {
    let btf_fd = load_btf(&routing_descriptor_btf_bytes())
        .map_err(|e| anyhow::anyhow!("load RoutingPolicyDescriptor BTF: {e:#}"))?;
    let mut attr: bpf_attr = unsafe { core::mem::zeroed() };
    attr.__bindgen_anon_1.map_type = aya_obj::generated::bpf_map_type::BPF_MAP_TYPE_ARRAY as u32;
    attr.__bindgen_anon_1.key_size = size_of::<u32>() as u32;
    attr.__bindgen_anon_1.value_size = size_of::<RoutingPolicyDescriptor>() as u32;
    attr.__bindgen_anon_1.max_entries = 1;
    attr.__bindgen_anon_1.map_flags = 0;
    attr.__bindgen_anon_1.btf_fd = btf_fd.as_raw_fd() as u32;
    attr.__bindgen_anon_1.btf_key_type_id = 1;
    attr.__bindgen_anon_1.btf_value_type_id = 3;
    attr.__bindgen_anon_1.map_name = b"routing_desc\0\0\0\0".map(|b| b as libc::c_char);
    let fd = bpf_fd(bpf_cmd::BPF_MAP_CREATE, &mut attr)
        .map_err(|e| anyhow::anyhow!("BPF_MAP_CREATE(routing_desc with BTF): {e}"))?;
    drop(btf_fd);
    let map_data = AyaMapData::from_fd(fd)?;
    let map = aya::maps::Map::from_map_data(map_data)?;
    Ok(RoutingDescriptor::try_from(map)?)
}

pub(super) fn open_routing_generation_sequence(
    pin: &Path,
) -> anyhow::Result<AyaArray<AyaMapData, u64>> {
    let sequence = if pin.try_exists()? {
        let data = AyaMapData::from_pin(pin)?;
        let info = data.info()?;
        anyhow::ensure!(
            info.max_entries() == 1 && info.map_flags() == 0,
            "{ROUTING_GENERATION_SEQUENCE_MAP} has incompatible map shape"
        );
        AyaArray::<_, u64>::try_from(aya::maps::Map::from_map_data(data)?)?
    } else {
        let sequence = AyaArray::<_, u64>::create(1, 0)?;
        sequence.map().pin(pin)?;
        sequence
    };
    anyhow::ensure!(
        sequence.get(&0, 0)? <= DNS_ROUTE_GENERATION_MAX,
        "{ROUTING_GENERATION_SEQUENCE_MAP} exceeds its generation space"
    );
    Ok(sequence)
}

impl RealEbpfBackend {
    pub(super) fn observed_routing_generation(&self) -> anyhow::Result<Option<u64>> {
        let root = self
            .maps()?
            .get(ROUTING_POLICY_ROOT_NAME)
            .ok_or_else(|| anyhow::anyhow!("routing root unavailable"))?;
        let root = AyaArrayOfMaps::<_, RoutingDescriptor>::try_from(root)?;
        let descriptor = match root.get(&0, 0) {
            Ok(descriptor) => descriptor,
            Err(MapError::KeyNotFound) if self.routing_generation.is_none() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let owner = self
            .routing_generation
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("routing root has no owner"))?;
        let value = descriptor.get(&0, 0)?;
        anyhow::ensure!(
            descriptor.map().info()?.id() == owner.descriptor.map().info()?.id()
                && value.generation == self.routing_generation_counter
                && value.generation != 0
                && value.slot == self.routing_slot
                && value.slot < ROUTING_SLOT_NAMES.len() as u32
                && value.trace_policy == owner.trace_policy
                && value.domain_map_id == owner.domain.map().info()?.id(),
            "routing root differs from its owner"
        );
        Ok(Some(value.generation))
    }

    fn reserve_routing_generation(&mut self) -> anyhow::Result<u64> {
        let generation = self
            .routing_generation_sequence
            .get(&0, 0)?
            .checked_add(1)
            .filter(|generation| *generation <= DNS_ROUTE_GENERATION_MAX)
            .ok_or_else(|| anyhow::anyhow!("routing generation counter exhausted"))?;
        // The process singleton lock serializes reservations across backend lifetimes.
        self.routing_generation_sequence.set(0, &generation, 0)?;
        Ok(generation)
    }

    fn publish_routing_descriptor(
        &mut self,
        value: RoutingPolicyDescriptor,
    ) -> anyhow::Result<RoutingDescriptor> {
        let (mut descriptor, used_btf) = match create_routing_descriptor_with_btf() {
            Ok(descriptor) => (descriptor, true),
            Err(err) => {
                tracing::warn!(
                    error = %format_args!("{err:#}"),
                    "[K5X-DIAG] BTF-typed routing descriptor creation failed; falling back to untyped array"
                );
                (RoutingDescriptor::create(1, 0)?, false)
            }
        };
        descriptor.set(0, &value, 0)?;
        let root = self
            .maps_mut()?
            .get_mut(ROUTING_POLICY_ROOT_NAME)
            .ok_or_else(|| anyhow::anyhow!("map '{ROUTING_POLICY_ROOT_NAME}' not found"))?;
        let mut root = AyaArrayOfMaps::<_, RoutingDescriptor>::try_from(root)?;
        let is_einval = |err: &aya::maps::MapError| {
            matches!(
                err,
                aya::maps::MapError::SyscallError(syscall)
                    if syscall.io_error.raw_os_error() == Some(libc::EINVAL)
            )
        };
        match root.set(0, &descriptor, 0) {
            Ok(()) => {
                tracing::info!(
                    used_btf,
                    generation = value.generation,
                    slot = value.slot,
                    domain_map_id = value.domain_map_id,
                    features = format_args!("{:#x}", value.features),
                    trace_policy = value.trace_policy,
                    "[K5X-DIAG] published routing policy descriptor"
                );
                Ok(descriptor)
            }
            Err(first_err) if used_btf && is_einval(&first_err) => {
                tracing::warn!(
                    error = %format_args!("{first_err:#}"),
                    "[K5X-DIAG] BTF-typed routing descriptor publication returned EINVAL; retrying with untyped array"
                );
                let mut fallback = RoutingDescriptor::create(1, 0)?;
                fallback.set(0, &value, 0)?;
                root.set(0, &fallback, 0).map_err(|fallback_err| {
                    anyhow::Error::new(fallback_err).context(format!(
                        "routing descriptor publication failed after BTF error: {first_err}"
                    ))
                })?;
                tracing::info!(
                    used_btf = false,
                    generation = value.generation,
                    slot = value.slot,
                    domain_map_id = value.domain_map_id,
                    "[K5X-DIAG] published routing policy descriptor via untyped array fallback"
                );
                Ok(fallback)
            }
            Err(err) => {
                tracing::error!(
                    used_btf,
                    error = %format_args!("{err:#}"),
                    "[K5X-DIAG] ROUTING_POLICY_ROOT.set(0) failed"
                );
                Err(err.into())
            }
        }
    }

    pub(super) fn fence_routing_generation(&mut self) -> anyhow::Result<()> {
        let Some(active) = self.routing_generation.as_ref() else {
            return Ok(());
        };
        let mut value = active.descriptor.get(&0, 0)?;
        value.generation = self.reserve_routing_generation()?;
        let descriptor = self.publish_routing_descriptor(value)?;
        self.routing_generation.as_mut().unwrap().descriptor = descriptor;
        self.routing_generation_counter = value.generation;
        Ok(())
    }

    fn routing_targets(&self, slot: usize) -> anyhow::Result<Vec<Target>> {
        let targets = self.bindings.routing_targets(slot);
        #[cfg(test)]
        let targets = targets.chain(
            self.routing_test_targets
                .as_ref()
                .map(|targets| &targets[slot]),
        );
        targets.map(Target::try_clone).collect()
    }

    /// The active generation is read only at commit, after off-lock verification.
    pub(super) fn extend_routing_target(
        &mut self,
        prepared: &super::bindings::PreparedTcProgram,
    ) -> anyhow::Result<()> {
        if self.tail_call_routing.is_some() {
            return Ok(());
        }
        let Some(targets) = prepared.routing.as_ref() else {
            return Ok(());
        };
        let Some(generation) = self.routing_generation.as_mut() else {
            return Ok(());
        };
        let target = &targets[self.routing_slot as usize];
        let program = generation
            .programs
            .first()
            .ok_or_else(|| anyhow::anyhow!("active routing generation has no program"))?;
        let link = attach_extension(program, target)?;
        generation.links.push(link);
        Ok(())
    }

    pub(super) fn publish_compiled_routing(
        &mut self,
        plan: &crate::control::routing_matcher::RoutingPushPlan,
        learned_domains: &[(LpmKey, DomainRouting)],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            plan.rules
                .iter()
                .map(|rule| rule.action.mark)
                .chain(std::iter::once(plan.fallback.mark))
                .all(|mark| mark.is_none_or(|value| value
                    & honk_config::routing::DATAPATH_RESERVED_MARK_MASK
                    == 0)),
            "TC routing cannot execute marks with datapath-reserved bits"
        );
        let generation = self.reserve_routing_generation()?;
        let trace_policy = if plan.trace_enabled() {
            self.next_trace_policy = self.next_trace_policy.saturating_add(1);
            self.next_trace_policy
        } else {
            0
        };
        let active = self.routing_slot;
        anyhow::ensure!(
            active < ROUTING_SLOT_NAMES.len() as u32,
            "invalid active routing slot {active}"
        );
        let started = std::time::Instant::now();
        let slot = active ^ 1;
        let slot_name = ROUTING_SLOT_NAMES[slot as usize];
        let (maps, btf, programs, chain_prog_array, chain_scratch_map, links) =
            if let Some(tc) = self.tail_call_routing.as_ref() {
                use crate::control::routing_matcher::codegen::{
                    COMPAT_DEFAULT_CHUNK_MAX_INSNS, COMPAT_FALLBACK_CHUNK_MAX_INSNS,
                };
                tracing::info!(
                    generation,
                    slot,
                    slot_name,
                    mode = "compat-5x-tailcall",
                    rules = plan.rules.len(),
                    learned_domains = learned_domains.len(),
                    "[K5X-DIAG] publishing compiled routing generation (tail-call SCHED_CLS)"
                );
                let maps = create_maps(&plan.facts, learned_domains)?;
                let tc_fds = crate::control::routing_matcher::codegen::TailCallRoutingFds {
                    pkt_scratch_map: tc.pkt_scratch_fd.as_raw_fd(),
                    stage_prog_array: tc.stage_prog_array_fd.as_raw_fd(),
                    input_offset: tc.input_offset,
                    output_offset: tc.output_offset,
                    status_offset: tc.status_offset,
                    cont_offset: tc.cont_offset,
                };
                let (programs, chain_prog_array, chain_scratch_map, insn_counts) =
                    match load_tailcall_routing_chunks_with_budget(
                        slot_name,
                        plan,
                        maps.fds(),
                        tc_fds,
                        COMPAT_DEFAULT_CHUNK_MAX_INSNS,
                    ) {
                        Ok(loaded) => loaded,
                        Err(err)
                            if err.raw_os_error == Some(LINUX_ENOTSUPP)
                                && err.insns > COMPAT_FALLBACK_CHUNK_MAX_INSNS =>
                        {
                            tracing::warn!(
                                slot = slot_name,
                                failed_chunk_insns = err.insns,
                                fallback_budget = COMPAT_FALLBACK_CHUNK_MAX_INSNS,
                                "BPF_PROG_LOAD returned ENOTSUPP (524) on Linux < 6.1 ARM64 (likely fragmented high-order kcalloc in bpf_int_jit_compile); retrying with single-page (order-0) tail-call chunks"
                            );
                            load_tailcall_routing_chunks_with_budget(
                                slot_name,
                                plan,
                                maps.fds(),
                                tc_fds,
                                COMPAT_FALLBACK_CHUNK_MAX_INSNS,
                            )
                            .map_err(|retry_err| retry_err.error)?
                        }
                        Err(err) => return Err(err.error),
                    };
                let entry_fd = programs
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("tail-call routing emitted zero chunks"))?
                    .as_raw_fd();
                update_prog_array_slot(tc.prog_array_fd.as_raw_fd(), slot, entry_fd)?;
                let total_insns: usize = insn_counts.iter().sum();
                let max_insns = insn_counts.iter().copied().max().unwrap_or(0);
                tracing::info!(
                    generation,
                    slot,
                    slot_name,
                    chunks = programs.len(),
                    total_insns,
                    max_chunk_insns = max_insns,
                    "[K5X-DIAG] installed compat-5x tail-call routing chain"
                );
                (
                    maps,
                    None,
                    programs,
                    chain_prog_array,
                    chain_scratch_map,
                    Vec::new(),
                )
            } else {
                let targets = self.routing_targets(slot as usize)?;
                tracing::info!(
                    generation,
                    slot,
                    slot_name,
                    mode = "modern-freplace",
                    targets = targets.len(),
                    rules = plan.rules.len(),
                    learned_domains = learned_domains.len(),
                    "[K5X-DIAG] publishing compiled routing generation"
                );
                let (maps, btf, program) =
                    load_routing_candidate(&targets, slot_name, plan, learned_domains)?;
                let mut links = Vec::with_capacity(targets.len());
                for target in &targets {
                    links.push(attach_extension(&program, target)?);
                }
                (maps, Some(btf), vec![program], None, None, links)
            };

        let domain_map_id = maps.domain.map().info()?.id();
        let descriptor_value = RoutingPolicyDescriptor {
            slot,
            features: plan.features,
            generation,
            domain_map_id,
            trace_policy,
        };
        let descriptor = self.publish_routing_descriptor(descriptor_value)?;

        let candidate = RoutingGeneration {
            domain: maps.domain,
            _destination_v4: maps.destination_v4,
            _destination_v6: maps.destination_v6,
            _source_v4: maps.source_v4,
            _source_v6: maps.source_v6,
            _mac: maps.mac,
            descriptor,
            trace_policy,
            fingerprint: plan.fingerprint,
            _btf: btf,
            programs,
            _chain_prog_array: chain_prog_array,
            _chain_scratch_map: chain_scratch_map,
            links,
        };
        let previous = self.routing_generation.replace(candidate);
        self.routing_slot = slot;
        self.routing_generation_counter = generation;
        // Successful map-in-map replacement already waited out old non-sleepable TC readers.
        drop(previous);
        tracing::info!(
            generation,
            slot,
            slot_name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "[K5X-DIAG] published compiled routing generation cleanly"
        );
        Ok(())
    }

    pub(super) fn active_domain_mut(
        &mut self,
    ) -> Result<&mut RoutingDomain, DomainRouteWriteError> {
        self.routing_generation
            .as_mut()
            .map(|generation| &mut generation.domain)
            .ok_or_else(|| {
                DomainRouteWriteError::Other(anyhow::anyhow!("no active routing generation"))
            })
    }
}

#[cfg(test)]
impl RealEbpfBackend {
    /// Load the production object without attaching any network or cgroup hook.
    /// The resulting backend can publish a real generated policy and exercise
    /// the optional `routing_test` classifier with `BPF_PROG_TEST_RUN`.
    pub(crate) fn load_routing_test_fixture(obj: &[u8], param: DaeParam) -> anyhow::Result<Self> {
        let programs: Vec<_> = TcProgram::ALL
            .into_iter()
            .filter(|program| program.routes())
            .collect();
        Self::load_routing_test_fixture_with_programs(obj, param, &programs)
    }

    pub(crate) fn load_routing_test_fixture_with_programs(
        obj: &[u8],
        mut param: DaeParam,
        programs: &[TcProgram],
    ) -> anyhow::Result<Self> {
        let version =
            kernel_version().ok_or_else(|| anyhow::anyhow!("cannot determine kernel version"))?;
        anyhow::ensure!(
            version >= (6, 12, 0),
            "routing tests require Linux 6.12 or newer"
        );
        layout::validate_object(obj)?;
        param.tcp_daens_netns_id = crate::daens::daens_netns_id()?;
        let mut loader = EbpfLoader::new();
        loader.override_global("PARAM", &param, true);
        let mut bpf = loader.load(obj)?;
        layout::validate_loaded_maps(&bpf)?;
        let retained_maps = programs::retain_consumer_maps(&mut bpf)?;
        let retirement_grace_inner = retirement::init_retirement_grace(&mut bpf)?;
        let tcp_live_pins = tcp_binding::take_live_pins(&mut bpf)?;
        let bindings = bindings::InterfaceBindings::preload(&mut bpf, programs)?;
        let routing_test_targets = prepare_test_target(&mut bpf)?;
        let (programs, maps) = programs::ProgramLoader::new(bpf, retained_maps, false)?;
        Ok(Self {
            maps: Some(maps),
            programs: Some(programs),
            routing_test_targets,
            pin_root: PathBuf::new(),
            pinned_maps: Vec::new(),
            bindings,
            cgroup_sock_links: Vec::new(),
            cgroup_sock_addr_links: Vec::new(),
            pname_mode: PnameCaptureMode::Argv0,
            dae0_ingress_link: None,
            dae0peer_ingress_link: None,
            sk_lookup_link: None,
            listeners_published: false,
            log_flush_handle: None,
            event_flush_handle: None,
            expiry_hints: None,
            retirement_grace_inner,
            retirement_owner: 0,
            retirement_failed: false,
            retirement_faults: Default::default(),
            tcp_proof_link: None,
            cap_lookup_batch: BatchCapability::new(),
            cap_flow_lookup_batch: BatchCapability::new(),
            tcp_live_pins,
            routing_generation: None,
            routing_slot: 0,
            routing_generation_counter: 0,
            routing_generation_sequence: AyaArray::create(1, 0)?,
            next_trace_policy: 0,
            trace_dictionaries: Default::default(),
            udp_staging_quiesce_incomplete: false,
            aux_deletes: Default::default(),
            compat_5x: false,
            tail_call_routing: None,
        })
    }

    pub(crate) fn test_interface_chain(
        ifindex: u32,
        direction: crate::ebpf::interface::Direction,
    ) -> std::io::Result<Vec<u32>> {
        Ok(bindings::query_chain(ifindex, direction)?.links)
    }

    pub(crate) fn test_local_ip(lan: &[&str], wan: &[&str]) -> u32 {
        let owned = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let (_, plan) = crate::ebpf::interface::read_and_plan(&owned(lan), &owned(wan)).unwrap();
        crate::ebpf::interface::local_ip(&plan)
    }

    /// Preload TC variants if needed; every requested binding must succeed.
    pub(crate) fn bind_test_interfaces(
        &mut self,
        lan: &[&str],
        wan: &[&str],
    ) -> crate::ebpf::interface::ApplyReport {
        let owned = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let (lan, wan) = (owned(lan), owned(wan));
        self.load_tc_programs(&TcProgram::ALL).unwrap();
        let (topology, plan) = crate::ebpf::interface::read_and_plan(&lan, &wan).unwrap();
        let report = self.bind_interfaces(&plan, &topology);
        assert!(report.failed.is_empty(), "bind failed: {:?}", report.failed);
        assert!(!report.topology_changed);
        report
    }

    pub(crate) fn run_routing_test(
        &mut self,
        input: &RoutingInput,
    ) -> anyhow::Result<RoutingTestResult> {
        self.array_set("ROUTING_TEST_INPUT", 0, input)?;
        let packet = [0u8; 64];
        {
            let object = self.bpf()?;
            let program: &SchedClassifier = object
                .program("routing_test")
                .ok_or_else(|| anyhow::anyhow!("routing-test program is absent"))?
                .try_into()?;
            program.test_run(TestRunOptions {
                data_in: Some(&packet),
                ..Default::default()
            })?;
        }
        self.array_get("ROUTING_TEST_OUTPUT", 0)?
            .ok_or_else(|| anyhow::anyhow!("routing test produced no output"))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn routing_descriptor_btf_is_valid() {
    let bytes = routing_descriptor_btf_bytes();
    let parsed_aya = Btf::parse(&bytes, Default::default()).expect("aya Btf::parse must accept");
    assert_eq!(
        parsed_aya
            .id_by_type_name_kind("u32", BtfKind::Int)
            .expect("u32 int type"),
        1
    );
    assert_eq!(
        parsed_aya
            .id_by_type_name_kind("RoutingPolicyDescriptor", BtfKind::Struct)
            .expect("RoutingPolicyDescriptor struct type"),
        3
    );
    let parsed = btf::Btf::parse(&bytes).expect("internal Btf::parse must accept");
    let record = parsed
        .find_type(4, "RoutingPolicyDescriptor")
        .expect("RoutingPolicyDescriptor struct");
    assert_eq!(
        parsed.u32_at(record + 8),
        Some(size_of::<RoutingPolicyDescriptor>() as u32)
    );
    assert_eq!(
        parsed.sized_member_offset("RoutingPolicyDescriptor", "slot", 4),
        Some(offset_of!(RoutingPolicyDescriptor, slot) as u32)
    );
    assert_eq!(
        parsed.sized_member_offset("RoutingPolicyDescriptor", "features", 4),
        Some(offset_of!(RoutingPolicyDescriptor, features) as u32)
    );
    assert_eq!(
        parsed.sized_member_offset("RoutingPolicyDescriptor", "generation", 8),
        Some(offset_of!(RoutingPolicyDescriptor, generation) as u32)
    );
    assert_eq!(
        parsed.sized_member_offset("RoutingPolicyDescriptor", "domain_map_id", 4),
        Some(offset_of!(RoutingPolicyDescriptor, domain_map_id) as u32)
    );
    assert_eq!(
        parsed.sized_member_offset("RoutingPolicyDescriptor", "trace_policy", 4),
        Some(offset_of!(RoutingPolicyDescriptor, trace_policy) as u32)
    );
}
