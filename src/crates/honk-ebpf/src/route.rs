//! Synchronous compiled routing facade for the eBPF data plane.
//!
//! The static TC programs own packet parsing and policy enforcement.  They
//! hand a fixed POD input to exactly one generation-selected extension slot;
//! there is deliberately no interpreter or fallback evaluator here.

#[cfg(feature = "compat-5x")]
use aya_ebpf::programs::TcContext;
#[cfg(feature = "routing-test")]
use aya_ebpf::bindings::__sk_buff;

use aya_ebpf_cty::c_long;
use honk_ebpf_common::{
    DATAPATH_FLAG_OFFLOAD_RULE_DIRECT, DATAPATH_FLAG_TRACE_ENABLED, L4ProtoType,
    ROUTE_TRACE_AMBIGUOUS, ROUTE_TRACE_DNS_OVERRIDE, ROUTE_TRACE_ENABLED, ROUTE_TRACE_LOST,
    ROUTE_TRACE_VERSION, ROUTING_FEATURE_PROCESS, ROUTING_INPUT_ALLOW_DIRECT_FINALITY,
    ROUTING_INPUT_MAC_PRESENT, ROUTING_PROCESS_MAX_LEN, RoutingDecision, RoutingInput,
};
#[cfg(not(feature = "compat-5x"))]
use honk_ebpf_common::KernelRouteOutput;
use honk_ebpf_common::KernelRouteWitness;

use crate::{
    errno::{EFAULT, EINVAL, ENOEXEC},
    maps::ROUTING_POLICY_ROOT,
};

pub const OUTBOUND_DIRECT: u8 = 0x0;
pub const OUTBOUND_BLOCK: u8 = 0x1;
pub const OUTBOUND_CONTROL_PLANE_ROUTING: u8 = 0xFD;

/// 32-bit words through the canonical effect, and of the whole map-backed output.
#[cfg(not(feature = "compat-5x"))]
const EFFECT_WORDS: usize = core::mem::offset_of!(KernelRouteOutput, mark_kind) / 4 + 1;
#[cfg(not(feature = "compat-5x"))]
const OUTPUT_WORDS: usize = core::mem::size_of::<KernelRouteOutput>() / 4;

/// Both extension targets share the documented two-pointer POD ABI. Generated
/// code uses only the normalized input and writes the complete decision.
///
/// # Safety
/// Non-null input must be readable and output writable for their ABI types.
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn honk_route_slot0(
    _input: *const RoutingInput,
    _decision: *mut KernelRouteOutput,
) -> i32 {
    if _input.is_null() || _decision.is_null() {
        return -EFAULT;
    }
    // Keep the full input and output ABI live under LLVM's interprocedural optimization.
    unsafe {
        for word in 0..32 {
            let _ = core::ptr::read_volatile(_input.cast::<u32>().add(word));
        }
        for word in 0..EFFECT_WORDS {
            let pointer = _decision.cast::<u32>().add(word);
            core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
        }
        if core::ptr::read_volatile(core::ptr::addr_of!((*_decision).flags)) & 1 != 0 {
            for word in EFFECT_WORDS..OUTPUT_WORDS {
                let pointer = _decision.cast::<u32>().add(word);
                core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
            }
        }
        core::ptr::read_volatile(core::ptr::addr_of!(ROUTING_SLOT0_ERROR))
    }
}

/// # Safety
/// Non-null input must be readable and output writable for their ABI types.
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn honk_route_slot1(
    _input: *const RoutingInput,
    _decision: *mut KernelRouteOutput,
) -> i32 {
    if _input.is_null() || _decision.is_null() {
        return -EFAULT;
    }
    unsafe {
        for word in 0..32 {
            let _ = core::ptr::read_volatile(_input.cast::<u32>().add(word));
        }
        for word in 0..EFFECT_WORDS {
            let pointer = _decision.cast::<u32>().add(word);
            core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
        }
        if core::ptr::read_volatile(core::ptr::addr_of!((*_decision).flags)) & 1 != 0 {
            for word in EFFECT_WORDS..OUTPUT_WORDS {
                let pointer = _decision.cast::<u32>().add(word);
                core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
            }
        }
        core::ptr::read_volatile(core::ptr::addr_of!(ROUTING_SLOT1_ERROR))
    }
}

#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
pub static mut ROUTING_SLOT0_ERROR: i32 = -ENOEXEC;
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
pub static mut ROUTING_SLOT1_ERROR: i32 = -(ENOEXEC + 1);

/// # Safety
/// Non-null pointers must address valid, non-overlapping state and byte arrays.
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn honk_normalize_process_step(
    state: *mut honk_ebpf_common::routing_policy::ProcessNameNormalizer,
    input: *const [u8; 16],
    output: *mut [u8; ROUTING_PROCESS_MAX_LEN],
) -> i32 {
    if state.is_null() || input.is_null() || output.is_null() {
        return 1;
    }
    let advance = unsafe { (*state).advance(&*input, &mut *output) };
    i32::from(!advance)
}

// Verify Unicode decoding independently rather than multiplying WAN parser states.
/// # Safety
/// Non-null input and output must address valid, non-overlapping byte arrays.
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn honk_normalize_process_name(
    input: *const [u8; 16],
    output: *mut [u8; ROUTING_PROCESS_MAX_LEN],
) -> u32 {
    if input.is_null() || output.is_null() {
        return 0;
    }
    unsafe { honk_ebpf_common::conn::zero_in_place_volatile(output) };
    let mut state =
        core::mem::MaybeUninit::<honk_ebpf_common::routing_policy::ProcessNameNormalizer>::uninit();
    unsafe { honk_ebpf_common::conn::zero_in_place_volatile(state.as_mut_ptr()) };
    for _ in 0..16 {
        if unsafe { honk_normalize_process_step(state.as_mut_ptr(), input, output) } != 0 {
            break;
        }
    }
    unsafe { (*state.as_ptr()).normalized_len() as u32 }
}

/// Bounded inline process-name normalizer for `compat-5x` (zero bpf2bpf subprog
/// calls, so callers may execute `bpf_tail_call` on ARM64 Linux 5.4 / 5.10 / 5.15).
#[cfg(feature = "compat-5x")]
#[inline(always)]
fn normalize_process_name_compat(
    input: &[u8; 16],
    output: &mut [u8; ROUTING_PROCESS_MAX_LEN],
) -> u32 {
    unsafe { honk_ebpf_common::conn::zero_in_place_volatile(output as *mut _) };
    let mut written: usize = 0;
    let mut trimmed: usize = 0;
    let mut i: usize = 0;
    while i < 16 {
        let b = unsafe { core::ptr::read_volatile(input.as_ptr().add(i)) };
        if b == 0 {
            break;
        }
        let ws = b == b' ' || (b >= 0x09 && b <= 0x0d);
        if written != 0 || !ws {
            let dst_idx = unsafe { core::ptr::read_volatile(&written) } & 0x0f;
            unsafe { core::ptr::write_volatile(output.as_mut_ptr().add(dst_idx), b) };
            written += 1;
            if !ws {
                trimmed = written;
            }
        }
        i += 1;
    }
    trimmed as u32
}

/// Prepare `RoutingInput`/`KernelRouteOutput` and tail-call the active JIT
/// `SCHED_CLS` routing slot in `ROUTING_PROG_ARRAY`, which will then tail-call
/// `COMPAT_STAGE_PROGS[cont_id]`. Returns a negative errno only if the lookup
/// or tail-call fails.
#[cfg(feature = "compat-5x")]
#[inline(always)]
pub fn prepare_and_tail_call(
    ctx: &TcContext,
    pkt: &mut crate::transport::ParsedPacket,
    compat: &mut crate::maps::CompatRouteState,
    use_compat_pname: bool,
    flags: u32,
    cont_id: u32,
) -> c_long {
    let zero = 0u32;
    pkt.route_witness.output.flags = 0;
    let Some(descriptor) = ROUTING_POLICY_ROOT.get_value(0, &zero) else {
        return -(EFAULT as c_long);
    };
    let generation = descriptor.generation;
    let policy_id = descriptor.trace_policy;
    let trace_enabled = policy_id != 0 && flags & DATAPATH_FLAG_TRACE_ENABLED != 0;

    compat.flags = flags;
    compat.routing_generation = generation;
    compat.policy_id = policy_id;
    compat.trace_enabled = trace_enabled as u8;

    // Read process name directly from the fixed-offset map value buffer
    // `compat.handoff_pname` instead of passing a nullable `Option<&[u8; 16]>`:
    // Linux 5.4 loses branch correlation across a spilled NULL option pointer
    // and rejects dereferencing it as `invalid mem access 'inv'`.
    if use_compat_pname
        && pkt.routing_input.is_wan != 0
        && descriptor.features & ROUTING_FEATURE_PROCESS != 0
        && compat.has_handoff_pname != 0
    {
        pkt.routing_input.pname_len =
            normalize_process_name_compat(&compat.handoff_pname, &mut pkt.routing_input.pname);
    } else {
        unsafe {
            honk_ebpf_common::conn::zero_in_place_volatile(&mut pkt.routing_input.pname as *mut _)
        };
        pkt.routing_input.pname_len = 0;
    }
    if trace_enabled {
        pkt.route_witness.output.flags = ROUTE_TRACE_VERSION | ROUTE_TRACE_ENABLED;
    }
    pkt.routing_input.flags = (pkt.routing_input.flags & ROUTING_INPUT_MAC_PRESENT)
        | if flags & DATAPATH_FLAG_OFFLOAD_RULE_DIRECT != 0 {
            ROUTING_INPUT_ALLOW_DIRECT_FINALITY
        } else {
            0
        };
    pkt.route_status = -ENOEXEC;
    pkt.route_cont_id = cont_id;

    let slot = descriptor.slot;
    if slot >= 2 {
        return -(EINVAL as c_long);
    }
    unsafe { crate::maps::ROUTING_PROG_ARRAY.tail_call(ctx, slot) };
    -(ENOEXEC as c_long)
}

/// Finalize the decision produced by the JIT tail-called routing program.
#[cfg(feature = "compat-5x")]
#[inline(always)]
pub fn finish_compat_route(
    pkt: &mut crate::transport::ParsedPacket,
    compat: &crate::maps::CompatRouteState,
) -> Result<(RoutingDecision, u64), c_long> {
    let status = pkt.route_status;
    let trace_enabled = compat.trace_enabled != 0;
    if trace_enabled {
        pkt.route_witness.output.generation = compat.routing_generation;
        pkt.route_witness.output.policy_id = compat.policy_id;
    }
    let mut decision = pkt.route_witness.output.decision;
    if status == 0
        && pkt.routing_input.dst_port == 53
        && (pkt.routing_input.l4proto == L4ProtoType::Tcp as u32
            || pkt.routing_input.l4proto == L4ProtoType::Udp as u32)
        && decision.must == 0
    {
        decision.outbound = OUTBOUND_CONTROL_PLANE_ROUTING as u32;
        if trace_enabled {
            pkt.route_witness.output.flags |= ROUTE_TRACE_DNS_OVERRIDE;
        }
    }
    if status == 0 {
        Ok((decision, compat.routing_generation))
    } else if status < 0 {
        Err(status as c_long)
    } else {
        Err(-(EINVAL as c_long))
    }
}

/// Evaluate one input against the committed descriptor and slot. Production
/// supplies raw fixed-width pname metadata; the optional differential target
/// supplies an already-canonical input and reaches this same root/slot path.
#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
fn evaluate_policy(
    input: &mut RoutingInput,
    pname: Option<&[u8; 16]>,
    input_is_canonical: bool,
    flags: u32,
    output: &mut KernelRouteOutput,
) -> (i32, RoutingDecision, u64) {
    let zero = 0u32;
    output.flags = 0;
    let Some(descriptor) = ROUTING_POLICY_ROOT.get_value(0, &zero) else {
        return (-EFAULT, RoutingDecision::default(), 0);
    };
    let generation = descriptor.generation;
    let policy_id = descriptor.trace_policy;
    let trace_enabled = policy_id != 0 && flags & DATAPATH_FLAG_TRACE_ENABLED != 0;
    if !input_is_canonical {
        if input.is_wan != 0
            && descriptor.features & ROUTING_FEATURE_PROCESS != 0
            && let Some(pname) = pname
        {
            input.pname_len = unsafe { honk_normalize_process_name(pname, &mut input.pname) };
        } else {
            unsafe { honk_ebpf_common::conn::zero_in_place_volatile(&mut input.pname as *mut _) };
            input.pname_len = 0;
        }
    }
    if trace_enabled {
        output.flags = ROUTE_TRACE_VERSION | ROUTE_TRACE_ENABLED;
    }
    input.flags = (input.flags & ROUTING_INPUT_MAC_PRESENT)
        | if flags & DATAPATH_FLAG_OFFLOAD_RULE_DIRECT != 0 {
            ROUTING_INPUT_ALLOW_DIRECT_FINALITY
        } else {
            0
        };
    let status = match descriptor.slot {
        0 => unsafe { honk_route_slot0(input, output) },
        1 => unsafe { honk_route_slot1(input, output) },
        _ => -EINVAL,
    };
    // freplace writes are opaque to LLVM; retain the replacement's whole output.
    unsafe {
        for word in 0..EFFECT_WORDS {
            let pointer = core::ptr::from_mut(output).cast::<u32>().add(word);
            core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
        }
        if trace_enabled {
            for word in EFFECT_WORDS..OUTPUT_WORDS {
                let pointer = core::ptr::from_mut(output).cast::<u32>().add(word);
                core::ptr::write_volatile(pointer, core::ptr::read_volatile(pointer));
            }
        }
    }
    if trace_enabled {
        output.generation = generation;
        output.policy_id = policy_id;
    }
    let mut decision = output.decision;
    if status == 0
        && input.dst_port == 53
        && (input.l4proto == L4ProtoType::Tcp as u32 || input.l4proto == L4ProtoType::Udp as u32)
        && decision.must == 0
    {
        decision.outbound = OUTBOUND_CONTROL_PLANE_ROUTING as u32;
        if trace_enabled {
            output.flags |= ROUTE_TRACE_DNS_OVERRIDE;
        }
    }
    (status, decision, generation)
}

/// Invoke the committed policy and return its decision and descriptor generation.
#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
pub fn route(
    input: &mut RoutingInput,
    pname: Option<&[u8; 16]>,
    flags: u32,
    output: &mut KernelRouteOutput,
) -> Result<(RoutingDecision, u64), c_long> {
    let (status, decision, generation) = evaluate_policy(input, pname, false, flags, output);
    if status == 0 {
        Ok((decision, generation))
    } else if status < 0 {
        Err(status as c_long)
    } else {
        Err(-(EINVAL as c_long))
    }
}

/// Test-run-only classifier for real generated-policy differential checks.
#[cfg(all(feature = "routing-test", not(feature = "compat-5x")))]
#[unsafe(no_mangle)]
#[unsafe(link_section = "classifier")]
pub fn routing_test(_ctx: *mut __sk_buff) -> c_long {
    let Some(result) = crate::maps::ROUTING_TEST_OUTPUT.get_ptr_mut(0) else {
        return crate::action::TC_ACT_SHOT;
    };
    let result = unsafe { &mut *result };
    let Some(input) = crate::maps::ROUTING_TEST_INPUT.get_ptr_mut(0) else {
        result.status = -EFAULT;
        return crate::action::TC_ACT_OK;
    };
    let (status, decision, _) = evaluate_policy(
        unsafe { &mut *input },
        None,
        true,
        crate::maps::datapath_flags(),
        &mut result.trace,
    );
    result.status = status;
    result.decision = decision;
    crate::action::TC_ACT_OK
}

/// Publish the same invocation before any handoff/cache reference becomes visible.
#[inline(always)]
pub fn capture(
    witness: &mut KernelRouteWitness,
    tuple: &honk_ebpf_common::TuplesKey,
    token: u32,
    ambiguous: bool,
) -> u32 {
    if witness.output.flags & ROUTE_TRACE_ENABLED == 0 {
        return 0;
    }
    if witness.output.policy_id == u32::MAX {
        return ROUTE_TRACE_LOST;
    }
    let Some(sequence) = crate::maps::ROUTE_TRACE_SEQUENCE.get_ptr_mut(0) else {
        return ROUTE_TRACE_LOST;
    };
    let sequence = unsafe { &mut *sequence };
    unsafe { aya_ebpf_bindings::helpers::bpf_spin_lock(&mut sequence.lock) };
    let id = if sequence.next >= ROUTE_TRACE_LOST - 1 {
        ROUTE_TRACE_LOST
    } else {
        sequence.next += 1;
        sequence.next
    };
    unsafe { aya_ebpf_bindings::helpers::bpf_spin_unlock(&mut sequence.lock) };
    if id == ROUTE_TRACE_LOST {
        return id;
    }
    // Copy the initialized tuple padding as well as its fields without allowing
    // LLVM to lower the fixed-size ABI copy to a memcpy in the TC caller.
    unsafe {
        let dst = &raw mut witness.tuple;
        let src_ip = core::ptr::addr_of_mut!((*dst).src_ip) as *mut u64;
        core::ptr::write_volatile(src_ip, tuple.src_ip.u6_addr64[0]);
        core::ptr::write_volatile(src_ip.add(1), tuple.src_ip.u6_addr64[1]);
        let dst_ip = core::ptr::addr_of_mut!((*dst).dst_ip) as *mut u64;
        core::ptr::write_volatile(dst_ip, tuple.dst_ip.u6_addr64[0]);
        core::ptr::write_volatile(dst_ip.add(1), tuple.dst_ip.u6_addr64[1]);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).src_port), tuple.src_port);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).dst_port), tuple.dst_port);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).l4proto), tuple.l4proto);
        let padding = core::ptr::addr_of_mut!((*dst).padding) as *mut u8;
        core::ptr::write_volatile(padding, 0);
        core::ptr::write_volatile(padding.add(1), 0);
        core::ptr::write_volatile(padding.add(2), 0);
    }
    witness.capture_id = id;
    witness.decision_token = token;
    witness.observed_ns = unsafe { aya_ebpf_bindings::helpers::bpf_ktime_get_ns() };
    if ambiguous {
        witness.output.flags |= ROUTE_TRACE_AMBIGUOUS;
    }
    if crate::maps::ROUTE_TRACE_MAP
        .insert(&id, &*witness, 1)
        .is_err()
    {
        ROUTE_TRACE_LOST
    } else {
        id
    }
}

#[inline(always)]
pub fn captured_generation(trace_id: u32) -> u64 {
    if trace_id == 0 || trace_id == ROUTE_TRACE_LOST {
        return 0;
    }
    crate::maps::ROUTE_TRACE_MAP
        .get_ptr(&trace_id)
        .map_or(0, |value| unsafe { (*value).output.generation })
}

/// Build the fixed input used by both LAN and WAN routing paths.
///
/// Addresses are copied as wire bytes. Ports are host-order integers. The
/// six-byte MAC occupies the final six bytes of the canonical 16-byte key;
/// the MAC-presence flag distinguishes a real L2 fact from an absent L3 header.
#[inline(always)]
pub fn build_input(
    input: &mut RoutingInput,
    tuples: &honk_ebpf_common::redirect_need::Tuples,
    mac: Option<&[u8; 6]>,
    l4proto: u8,
    ip_version: u8,
    is_wan: bool,
) {
    unsafe { honk_ebpf_common::conn::zero_in_place_volatile(input as *mut RoutingInput) };
    input.src_ip = *tuples.five.src_ip.as_bytes();
    input.dst_ip = *tuples.five.dst_ip.as_bytes();
    input.src_port = tuples.five.src_port as u32;
    input.dst_port = tuples.five.dst_port as u32;
    input.l4proto = l4proto as u32;
    input.ip_version = ip_version as u32;
    input.dscp = tuples.dscp as u32;
    input.is_wan = is_wan as u32;
    if let Some(mac) = mac {
        let dst = unsafe { input.mac.as_mut_ptr().add(10) };
        unsafe {
            core::ptr::write_volatile(dst, mac[0]);
            core::ptr::write_volatile(dst.add(1), mac[1]);
            core::ptr::write_volatile(dst.add(2), mac[2]);
            core::ptr::write_volatile(dst.add(3), mac[3]);
            core::ptr::write_volatile(dst.add(4), mac[4]);
            core::ptr::write_volatile(dst.add(5), mac[5]);
        }
        input.flags = ROUTING_INPUT_MAC_PRESENT;
    }
}
