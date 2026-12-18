//! Socket lookup/assign helpers for TC programs — the TC-side counterpart
//! of `SockMap::redirect_sk_lookup` (which aya-ebpf only offers for
//! `SkLookupContext` programs). All helpers release the lookup's implicit
//! socket reference, which the verifier requires.

use crate::ctx::raw_skb;
#[cfg(not(feature = "compat-5x"))]
use core::ffi::c_long;
use core::ffi::c_void;

use aya_ebpf::{Global, programs::TcContext};
#[cfg(not(feature = "compat-5x"))]
use aya_ebpf_bindings::helpers::{bpf_map_lookup_elem, bpf_sk_assign};
use aya_ebpf_bindings::{
    bindings::{bpf_sock, bpf_sock_tuple},
    helpers::{bpf_sk_lookup_udp, bpf_sk_release},
};

#[cfg(not(feature = "compat-5x"))]
use crate::errno::ENOENT;
#[cfg(not(feature = "compat-5x"))]
use crate::routing::bpf_sock_is_dae_socket;

const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;

#[unsafe(no_mangle)]
pub static IPV6_SOCKETS_AVAILABLE: Global<u8> = Global::new(1);

/// TC-side `SockMap::redirect_sk_lookup`: look the socket up by sockmap
/// index and assign it to the current skb.
///
/// `map` is the raw map-definition pointer (a `&static` BTF map's address).
/// `Ok(())` when the assign succeeded; `Err(-ENOENT)` when the index holds
/// no socket; `Err(errno)` propagated from `bpf_sk_assign` otherwise.
#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
pub(crate) fn sk_assign_by_index(
    ctx: &TcContext,
    map: *const c_void,
    index: &u32,
    flags: u64,
) -> Result<(), c_long> {
    let sk =
        unsafe { bpf_map_lookup_elem(map as *mut c_void, index as *const u32 as *const c_void) };
    if sk.is_null() {
        return Err(-(ENOENT as c_long));
    }
    sk_assign_released(ctx, sk as *const bpf_sock, flags)
}

/// Assign `sk` to the TC skb, then release the lookup's implicit reference.
/// `Ok(())` when `bpf_sk_assign` returned 0, `Err(errno)` otherwise.
#[cfg(not(feature = "compat-5x"))]
#[inline(always)]
pub(crate) fn sk_assign_released(
    ctx: &TcContext,
    sk: *const bpf_sock,
    flags: u64,
) -> Result<(), c_long> {
    let ret = unsafe { bpf_sk_assign(raw_skb(ctx) as *mut c_void, sk as *mut c_void, flags) };
    let _: c_long = unsafe { bpf_sk_release(sk as *mut _) };
    if ret == 0 { Ok(()) } else { Err(ret as c_long) }
}

/// Outcome of a socket probe, captured before the reference is released so
/// callers can never leak it.
pub(crate) struct SkProbe {
    /// The destination socket carries the configured honk mark.
    pub is_dae_socket: bool,
    /// Wildcard binds need an independent route-locality check because socket
    /// lookup alone also matches forwarded destinations.
    pub is_wildcard: bool,
}

/// Probe the UDP socket matching `tuple`, releasing its reference before returning.
#[inline(always)]
pub(crate) fn probe_udp_socket(
    ctx: &TcContext,
    tuple: &mut bpf_sock_tuple,
    tuple_size: u32,
    netns_id: u64,
) -> Option<SkProbe> {
    let sk = unsafe { bpf_sk_lookup_udp(raw_skb(ctx) as *mut _, tuple, tuple_size, netns_id, 0) };
    if sk.is_null() {
        return None;
    }
    let family = unsafe { (*sk).family };
    let is_wildcard = if family == AF_INET {
        socket_is_v4_wildcard(sk)
    } else if family == AF_INET6 && IPV6_SOCKETS_AVAILABLE.load() != 0 {
        socket_is_v6_wildcard(sk)
    } else {
        true
    };
    #[cfg(feature = "compat-5x")]
    let is_dae_socket = crate::socket_identity::is_control_plane_sock(sk as *const _);
    #[cfg(not(feature = "compat-5x"))]
    let is_dae_socket = bpf_sock_is_dae_socket(sk as *const _);
    let probe = SkProbe {
        is_dae_socket,
        is_wildcard,
    };
    unsafe { bpf_sk_release(sk as *mut c_void) };
    Some(probe)
}

// Family-specific subprograms keep LLVM from folding these field reads into
// pointer arithmetic on `bpf_sock`, which the verifier rejects at opt-level 2.
// Under `compat-5x`, callers use `bpf_tail_call` (which forbids bpf2bpf calls
// on ARM64 < 6.0), so `black_box(sk)` + volatile reads keep constant-offset
// accesses inline without LLVM hoisting a select(24, 28) + `r0 += r1`.
#[cfg_attr(feature = "compat-5x", inline(always))]
#[cfg_attr(not(feature = "compat-5x"), inline(never))]
fn socket_is_v4_wildcard(sk: *const bpf_sock) -> bool {
    #[cfg(feature = "compat-5x")]
    let sk = core::hint::black_box(sk);
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip4)) == 0 }
}

// Linux 6.12's CONFIG_IPV6=n converter cannot size src_ip6 reads. The loader
// excludes this path only when AF_INET6 socket creation proves the family absent.
#[cfg_attr(feature = "compat-5x", inline(always))]
#[cfg_attr(not(feature = "compat-5x"), inline(never))]
fn socket_is_v6_wildcard(sk: *const bpf_sock) -> bool {
    #[cfg(feature = "compat-5x")]
    let sk = core::hint::black_box(sk);
    unsafe {
        #[cfg(feature = "compat-5x")]
        {
            (core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[0]))
                | core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[1]))
                | core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[2]))
                | core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[3])))
                == 0
        }
        #[cfg(not(feature = "compat-5x"))]
        {
            core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[0])) == 0
                && core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[1])) == 0
                && core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[2])) == 0
                && core::ptr::read_volatile(core::ptr::addr_of!((*sk).src_ip6[3])) == 0
        }
    }
}
