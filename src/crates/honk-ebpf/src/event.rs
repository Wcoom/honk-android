//! Direct ring reservations keep event payloads off the bounded TC call-chain stack.
//! In `compat-5x` mode (Linux 5.4 / 5.10 without `BPF_MAP_TYPE_RINGBUF`), events are
//! written in-place into a spin-locked ring array (`EVENT_COMPAT_HEAD` + `EVENT_COMPAT_SLOTS`).

#[cfg(not(feature = "compat-5x"))]
use crate::maps::EVENT_RINGBUF;
#[cfg(feature = "compat-5x")]
use crate::maps::{EVENT_COMPAT_HEAD, EVENT_COMPAT_SLOTS};
use crate::maps::{FLOW_EXPIRY_HINT, FlowExpiryHint};
use aya_ebpf_bindings::helpers::bpf_ktime_get_ns;
#[cfg(feature = "compat-5x")]
use aya_ebpf_bindings::helpers::{bpf_spin_lock, bpf_spin_unlock};
#[cfg(feature = "compat-5x")]
use honk_ebpf_common::event::COMPAT_EVENT_RING_MASK;
#[cfg(not(feature = "compat-5x"))]
use honk_ebpf_common::event::DaeEvent;

#[cfg(feature = "compat-5x")]
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn write_compat_event(
    timestamp: u64,
    type_: u32,
    pid: u32,
    pname: Option<&[u8; 16]>,
    outbound: u8,
    l4proto: u8,
    sip: Option<&[u32; 4]>,
    dip: Option<&[u32; 4]>,
    sport: u16,
    dport: u16,
    incarnation: u64,
) -> i32 {
    let Some(head_ptr) = EVENT_COMPAT_HEAD.get_ptr_mut(0) else {
        return -1;
    };
    let head = unsafe { &mut *head_ptr };
    unsafe { bpf_spin_lock(&mut head.lock) };
    let mut seq = head.write_seq.wrapping_add(1);
    if seq == 0 {
        seq = 1;
    }
    head.write_seq = seq;
    unsafe { bpf_spin_unlock(&mut head.lock) };

    let Some(slot_ptr) = EVENT_COMPAT_SLOTS.get_ptr_mut(seq & COMPAT_EVENT_RING_MASK) else {
        return -1;
    };
    let slot = unsafe { &mut *slot_ptr };
    unsafe { bpf_spin_lock(&mut slot.lock) };
    let e = &raw mut slot.event;
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).timestamp), timestamp);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).type_), type_);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).pid), pid);
        let p_dst = core::ptr::addr_of_mut!((*e).pname) as *mut u8;
        match pname {
            Some(p) => {
                for i in 0..16 {
                    core::ptr::write_volatile(p_dst.add(i), p[i]);
                }
            }
            None => {
                for i in 0..16 {
                    core::ptr::write_volatile(p_dst.add(i), 0);
                }
            }
        }
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).outbound), outbound);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).l4proto), l4proto);
        let pad_dst = core::ptr::addr_of_mut!((*e).pad) as *mut u8;
        core::ptr::write_volatile(pad_dst, 0);
        core::ptr::write_volatile(pad_dst.add(1), 0);
        let s_dst = core::ptr::addr_of_mut!((*e).sip) as *mut u32;
        match sip {
            Some(s) => {
                for i in 0..4 {
                    core::ptr::write_volatile(s_dst.add(i), s[i]);
                }
            }
            None => {
                for i in 0..4 {
                    core::ptr::write_volatile(s_dst.add(i), 0);
                }
            }
        }
        let d_dst = core::ptr::addr_of_mut!((*e).dip) as *mut u32;
        match dip {
            Some(d) => {
                for i in 0..4 {
                    core::ptr::write_volatile(d_dst.add(i), d[i]);
                }
            }
            None => {
                for i in 0..4 {
                    core::ptr::write_volatile(d_dst.add(i), 0);
                }
            }
        }
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).sport), sport);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).dport), dport);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*e).incarnation), incarnation);
        slot.seq = seq;
        bpf_spin_unlock(&mut slot.lock);
    }
    0
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub fn send_dae_event(
    type_: u32,
    pid: u32,
    pname: Option<&[u8; 16]>,
    outbound: u8,
    l4proto: u8,
    sip: Option<&[u32; 4]>,
    dip: Option<&[u32; 4]>,
    sport: u16,
    dport: u16,
) -> i32 {
    #[cfg(feature = "compat-5x")]
    {
        write_compat_event(
            unsafe { bpf_ktime_get_ns() },
            type_,
            pid,
            pname,
            outbound,
            l4proto,
            sip,
            dip,
            sport,
            dport,
            0,
        )
    }
    #[cfg(not(feature = "compat-5x"))]
    {
        let Some(mut reservation) = EVENT_RINGBUF.reserve(0) else {
            return -1;
        };
        let e: &mut DaeEvent = unsafe {
            honk_ebpf_common::conn::zero_in_place_volatile(reservation.as_mut_ptr());
            reservation.assume_init_mut()
        };

        e.timestamp = unsafe { bpf_ktime_get_ns() };
        e.type_ = type_;
        e.pid = pid;
        e.outbound = outbound;
        e.l4proto = l4proto;
        e.sport = sport;
        e.dport = dport;

        if let Some(p) = pname {
            let dst = e.pname.as_mut_ptr();
            unsafe {
                for i in 0..16 {
                    core::ptr::write_volatile(dst.add(i), p[i]);
                }
            }
        }
        if let Some(s) = sip {
            let dst = e.sip.as_mut_ptr();
            unsafe {
                for i in 0..4 {
                    core::ptr::write_volatile(dst.add(i), s[i]);
                }
            }
        }
        if let Some(d) = dip {
            let dst = e.dip.as_mut_ptr();
            unsafe {
                for i in 0..4 {
                    core::ptr::write_volatile(dst.add(i), d[i]);
                }
            }
        }

        reservation.submit(0);
        0
    }
}

/// At most one advisory hint per tuple owner per second on each CPU while
/// cached. Physical reclamation always belongs to fenced userspace retirement.
/// Suppression is recorded only once the ring accepted the hint, so a full ring
/// never silences the tuple for the next second.
#[cfg_attr(feature = "compat-5x", inline(always))]
#[cfg_attr(not(feature = "compat-5x"), inline(never))]
pub fn send_flow_expired(key: &honk_ebpf_common::redirect_need::TuplesKey, incarnation: u64) {
    let now = unsafe { bpf_ktime_get_ns() };
    if let Some(previous) = FLOW_EXPIRY_HINT.get_ptr(key) {
        let previous = unsafe { &*previous };
        if previous.incarnation == incarnation
            && now.saturating_sub(previous.last_hint_ns) < 1_000_000_000
        {
            return;
        }
    }
    #[cfg(feature = "compat-5x")]
    {
        let sip = unsafe { &key.src_ip.u6_addr32 };
        let dip = unsafe { &key.dst_ip.u6_addr32 };
        if write_compat_event(
            now,
            honk_ebpf_common::event::DaeEventType::FlowExpired as u32,
            0,
            None,
            0,
            key.l4proto,
            Some(sip),
            Some(dip),
            key.src_port,
            key.dst_port,
            incarnation,
        ) != 0
        {
            return;
        }
    }
    #[cfg(not(feature = "compat-5x"))]
    {
        let Some(mut reservation) = EVENT_RINGBUF.reserve(0) else {
            return;
        };
        let event: &mut DaeEvent = unsafe {
            honk_ebpf_common::conn::zero_in_place_volatile(reservation.as_mut_ptr());
            reservation.assume_init_mut()
        };
        event.timestamp = now;
        event.type_ = honk_ebpf_common::event::DaeEventType::FlowExpired as u32;
        event.incarnation = incarnation;
        event.l4proto = key.l4proto;
        event.sip = unsafe { key.src_ip.u6_addr32 };
        event.dip = unsafe { key.dst_ip.u6_addr32 };
        event.sport = key.src_port;
        event.dport = key.dst_port;
        reservation.submit(0);
    }
    if let Some(previous) = FLOW_EXPIRY_HINT.get_ptr_mut(key) {
        let previous = unsafe { &mut *previous };
        previous.incarnation = incarnation;
        previous.last_hint_ns = now;
    } else {
        let _ = FLOW_EXPIRY_HINT.insert(
            key,
            &FlowExpiryHint {
                incarnation,
                last_hint_ns: now,
            },
            0,
        );
    }
}
