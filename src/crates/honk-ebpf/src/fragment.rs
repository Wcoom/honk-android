//! Later fragments inherit the fate of the first one: the first fragment is
//! the only one carrying ports, so only it can be routed.

use crate::{
    action::{TC_ACT_REDIRECT, TC_ACT_SHOT},
    maps::{FRAG_VERDICT, PKT_SCRATCH_KEY},
    transport::{IPPROTO_UDP, ParsedPacket},
};
use aya_ebpf::helpers::bpf_ktime_get_ns;
#[cfg(not(feature = "compat-5x"))]
use core::mem;
use honk_ebpf_common::conn::{FRAGMENT_VERDICT_TTL_NS, FragmentKey, FragmentVerdict};

#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
fn key(pkt: &ParsedPacket) -> FragmentKey {
    let mut key: FragmentKey = unsafe { mem::zeroed() };
    key.src_ip = pkt.tuples.five.src_ip;
    key.dst_ip = pkt.tuples.five.dst_ip;
    key.id = pkt.frag_id;
    // RFC 8200 reassembles on source, destination and identification alone. A
    // later fragment stops at the Fragment header, so after extension headers
    // its parsed protocol differs from the first fragment's.
    if key.src_ip.is_v4_mapped() {
        key.l4proto = pkt.tuples.five.l4proto;
    }
    key
}

#[cfg(feature = "compat-5x")]
#[inline(always)]
fn write_key_in_place(dst: *mut FragmentKey, pkt: &ParsedPacket) {
    unsafe {
        honk_ebpf_common::conn::zero_in_place_volatile(dst);
        let src_ip = core::ptr::addr_of_mut!((*dst).src_ip) as *mut u32;
        let dst_ip = core::ptr::addr_of_mut!((*dst).dst_ip) as *mut u32;
        for i in 0..4 {
            core::ptr::write_volatile(src_ip.add(i), pkt.tuples.five.src_ip.u6_addr32[i]);
            core::ptr::write_volatile(dst_ip.add(i), pkt.tuples.five.dst_ip.u6_addr32[i]);
        }
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*dst).id), pkt.frag_id);
        if pkt.tuples.five.src_ip.is_v4_mapped() {
            core::ptr::write_volatile(
                core::ptr::addr_of_mut!((*dst).l4proto),
                pkt.tuples.five.l4proto,
            );
        }
    }
}

/// True for a non-first fragment of a datagram whose first fragment was
/// redirected or dropped within the TTL.
// #[inline(never)]: its own stack frame keeps the 40-byte key out of the callers' chain,
// which already sits near the 512-byte BPF stack limit.
#[cfg(not(feature = "compat-5x"))]
#[inline(never)]
pub fn condemned(pkt: &ParsedPacket) -> bool {
    FRAG_VERDICT.get_ptr(&key(pkt)).is_some_and(|recorded| {
        let age = unsafe { bpf_ktime_get_ns() }.wrapping_sub(unsafe { (*recorded).ktime_ns });
        age <= FRAGMENT_VERDICT_TTL_NS
    })
}

#[cfg(feature = "compat-5x")]
#[inline(always)]
pub fn condemned(pkt: &ParsedPacket) -> bool {
    let Some(compat) = crate::maps::COMPAT_ROUTE_STATE.get_ptr_mut(0) else {
        return false;
    };
    let key_ptr = unsafe { core::ptr::addr_of_mut!((*compat).frag_key) };
    write_key_in_place(key_ptr, pkt);
    FRAG_VERDICT
        .get_ptr(unsafe { &*key_ptr })
        .is_some_and(|recorded| {
            let age = unsafe { bpf_ktime_get_ns() }.wrapping_sub(unsafe { (*recorded).ktime_ns });
            age <= FRAGMENT_VERDICT_TTL_NS
        })
}

/// Entry-wrapper hook: remember a first fragment's SHOT or REDIRECT, or forget
/// the old outcome when an accepted datagram reuses its identification.
#[cfg(not(feature = "compat-5x"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn honk_fragment_record(verdict: i32) -> i32 {
    // The caller clears fragmentation before any pre-parse early exit.
    let Some(pkt) = PKT_SCRATCH_KEY.get_ptr_mut(0) else {
        return verdict;
    };
    let pkt = unsafe { &*pkt };
    if pkt.is_fragmented == 0 {
        return verdict;
    }
    if verdict != TC_ACT_SHOT as i32 && verdict != TC_ACT_REDIRECT as i32 {
        let _ = FRAG_VERDICT.remove(&key(pkt));
        return verdict;
    }
    if pkt.tuples.five.l4proto == IPPROTO_UDP
        && crate::contrack::is_short_lived_udp_traffic(&pkt.tuples.five)
    {
        return verdict;
    }
    let value = FragmentVerdict {
        verdict: verdict as u32,
        padding: 0,
        ktime_ns: unsafe { bpf_ktime_get_ns() },
    };
    let _ = FRAG_VERDICT.insert(&key(pkt), &value, 0);
    verdict
}

#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
pub fn record(verdict: i32) -> i32 {
    unsafe { honk_fragment_record(verdict) }
}

#[cfg(feature = "compat-5x")]
#[inline(always)]
pub fn record(verdict: i32) -> i32 {
    let Some(pkt) = PKT_SCRATCH_KEY.get_ptr_mut(0) else {
        return verdict;
    };
    let pkt = unsafe { &*pkt };
    if pkt.is_fragmented == 0 {
        return verdict;
    }
    let Some(compat) = crate::maps::COMPAT_ROUTE_STATE.get_ptr_mut(0) else {
        return verdict;
    };
    let key_ptr = unsafe { core::ptr::addr_of_mut!((*compat).frag_key) };
    write_key_in_place(key_ptr, pkt);
    let key_ref = unsafe { &*key_ptr };
    if verdict != TC_ACT_SHOT as i32 && verdict != TC_ACT_REDIRECT as i32 {
        let _ = FRAG_VERDICT.remove(key_ref);
        return verdict;
    }
    if pkt.tuples.five.l4proto == IPPROTO_UDP
        && crate::contrack::is_short_lived_udp_traffic(&pkt.tuples.five)
    {
        return verdict;
    }
    let value = FragmentVerdict {
        verdict: verdict as u32,
        padding: 0,
        ktime_ns: unsafe { bpf_ktime_get_ns() },
    };
    let _ = FRAG_VERDICT.insert(key_ref, &value, 0);
    verdict
}
