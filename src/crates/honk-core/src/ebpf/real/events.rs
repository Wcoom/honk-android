use super::*;
use honk_ebpf_common::dae_ip::In6Addr;
use honk_ebpf_common::event::{
    COMPAT_EVENT_RING_MASK, COMPAT_EVENT_RING_SIZE, CompatEventHead, CompatEventSlot, DaeEvent,
    DaeEventType,
};

/// Format a `DaeEvent` IP field — four u32 chunks of a 16-byte address in
/// network order, IPv4-mapped for v4 flows — as an `IpAddr` for logging.
pub fn event_ip(chunks: &[u32; 4]) -> std::net::IpAddr {
    let mut bytes = [0u8; 16];
    for (i, chunk) in chunks.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&chunk.to_ne_bytes());
    }
    let v6 = std::net::Ipv6Addr::from(bytes);
    match v6.to_ipv4_mapped() {
        Some(v4) => std::net::IpAddr::V4(v4),
        None => std::net::IpAddr::V6(v6),
    }
}

/// Maximum eBPF datapath events logged per second; excess events within the
/// window are counted and reported in aggregate when the window rolls over,
/// so a conntrack overflow burst cannot storm the log.
pub const EVENT_LOG_MAX_PER_SEC: u32 = 32;

fn dispatch_expiry_event(
    event: &DaeEvent,
    expiry_hints: &tokio::sync::mpsc::Sender<FlowExpiryHint>,
) -> bool {
    if event.type_ != DaeEventType::FlowExpired as u32 {
        return false;
    }
    if matches!(event.l4proto, 6 | 17)
        && event.incarnation != 0
        && event.incarnation <= honk_ebpf_common::conn::FLOW_INCARNATION_MAX
    {
        let hint = FlowExpiryHint {
            key: TuplesKey {
                src_ip: In6Addr {
                    u6_addr32: event.sip,
                },
                dst_ip: In6Addr {
                    u6_addr32: event.dip,
                },
                src_port: event.sport,
                dst_port: event.dport,
                l4proto: event.l4proto,
                padding: [0; 3],
            },
            incarnation: event.incarnation,
        };
        // Advisory only: the ordinary janitor backs up a full hint queue.
        let _ = expiry_hints.try_send(hint);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn handle_dae_event(
    ev: &DaeEvent,
    expiry_hints: &tokio::sync::mpsc::Sender<FlowExpiryHint>,
    window: &mut std::time::Instant,
    emitted: &mut u32,
    suppressed: &mut u64,
) {
    if dispatch_expiry_event(ev, expiry_hints) {
        return;
    }
    if window.elapsed() >= std::time::Duration::from_secs(1) {
        if *suppressed > 0 {
            warn!(
                "eBPF datapath events suppressed: {} in the last second",
                *suppressed
            );
        }
        *window = std::time::Instant::now();
        *emitted = 0;
        *suppressed = 0;
    }
    if *emitted >= EVENT_LOG_MAX_PER_SEC {
        *suppressed += 1;
        return;
    }
    *emitted += 1;
    let pname_end = ev
        .pname
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(ev.pname.len());
    let pname = String::from_utf8_lossy(&ev.pname[..pname_end]);
    let sip = event_ip(&ev.sip);
    let dip = event_ip(&ev.dip);
    let is_overflow = ev.type_ == DaeEventType::UdpConnOverflow as u32
        || ev.type_ == DaeEventType::TcpConnOverflow as u32;
    let is_token_exhaustion = ev.type_ == DaeEventType::UdpDecisionTokenExhausted as u32;
    let kind = match ev.type_ {
        t if t == DaeEventType::UdpConnOverflow as u32 => "udp_conn_overflow",
        t if t == DaeEventType::TcpConnOverflow as u32 => "tcp_conn_overflow",
        t if t == DaeEventType::Blocked as u32 => "blocked",
        t if t == DaeEventType::UdpDecisionTokenExhausted as u32 => "udp_decision_token_exhausted",
        _ => "unknown",
    };
    if is_overflow {
        debug!(target: "honk-ebpf", event = kind, pid = ev.pid, pname = %pname, l4proto = ev.l4proto, %sip, sport = ev.sport, %dip, dport = ev.dport, outbound = ev.outbound, "eBPF conntrack overflow");
    } else if is_token_exhaustion {
        warn!(target: "honk-ebpf", event = kind, "UDP decision token allocator exhausted");
    } else {
        debug!(target: "honk-ebpf", event = kind, pid = ev.pid, pname = %pname, l4proto = ev.l4proto, %sip, sport = ev.sport, %dip, dport = ev.dport, outbound = ev.outbound, "eBPF datapath event");
    }
}

/// Drain functional expiry hints before rate-limiting diagnostic events.
pub async fn consume_dae_events(
    mut async_fd: tokio::io::unix::AsyncFd<aya::maps::RingBuf<aya::maps::MapData>>,
    expiry_hints: tokio::sync::mpsc::Sender<FlowExpiryHint>,
) {
    let mut window = std::time::Instant::now();
    let mut emitted: u32 = 0;
    let mut suppressed: u64 = 0;
    loop {
        let mut guard = match async_fd.readable_mut().await {
            Ok(g) => g,
            Err(e) => {
                debug!("DaeEvent ringbuf AsyncFd wait failed: {}", e);
                break;
            }
        };
        {
            let ring_buf = guard.get_inner_mut();
            while let Some(item) = ring_buf.next() {
                let bytes: &[u8] = &item;
                if bytes.len() < core::mem::size_of::<DaeEvent>() {
                    continue;
                }
                let ev: DaeEvent =
                    unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const DaeEvent) };
                handle_dae_event(
                    &ev,
                    &expiry_hints,
                    &mut window,
                    &mut emitted,
                    &mut suppressed,
                );
            }
        }
        guard.clear_ready();
    }
}

/// Idle polling bounds for the compat event ring. Active writers are drained at the
/// base cadence; idle or failing lookups back off to the cap to avoid 20 wakeups/s.
const COMPAT_EVENT_POLL_BASE: std::time::Duration = std::time::Duration::from_millis(50);
const COMPAT_EVENT_POLL_CAP: std::time::Duration = std::time::Duration::from_millis(250);
const COMPAT_EVENT_STALL_WARN: std::time::Duration = std::time::Duration::from_secs(2);

fn next_compat_poll_delay(current: std::time::Duration) -> std::time::Duration {
    current.saturating_mul(2).min(COMPAT_EVENT_POLL_CAP)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CompatDrainResult {
    events: u32,
    skipped: u64,
    pending: bool,
}

/// Advance the consumer cursor only across slots that are visibly published for
/// their sequence. An in-flight writer (head advanced, slot not yet written) or a
/// transient slot lookup failure leaves `read_seq` unchanged so the event is retried
/// on the next tick instead of being skipped permanently.
fn drain_compat_ring(
    read_seq: &mut u32,
    write_seq: u32,
    mut read_slot: impl FnMut(u32) -> Option<(u32, DaeEvent)>,
    mut on_event: impl FnMut(&DaeEvent),
) -> CompatDrainResult {
    let mut result = CompatDrainResult::default();
    if write_seq == *read_seq {
        return result;
    }
    let pending = write_seq.wrapping_sub(*read_seq);
    if pending > COMPAT_EVENT_RING_SIZE {
        let skipped = pending - COMPAT_EVENT_RING_SIZE;
        *read_seq = write_seq.wrapping_sub(COMPAT_EVENT_RING_SIZE);
        result.skipped = u64::from(skipped);
    }
    let mut attempts = 0u32;
    while *read_seq != write_seq && attempts <= COMPAT_EVENT_RING_SIZE {
        attempts += 1;
        let mut next_seq = read_seq.wrapping_add(1);
        if next_seq == 0 {
            next_seq = 1;
        }
        let idx = next_seq & COMPAT_EVENT_RING_MASK;
        match read_slot(idx) {
            Some((seq, event)) if seq == next_seq => {
                on_event(&event);
                *read_seq = next_seq;
                result.events += 1;
            }
            Some(_) | None => {
                result.pending = true;
                break;
            }
        }
    }
    if *read_seq != write_seq {
        result.pending = true;
    }
    result
}

/// Poll the spin-locked compat event ring (`EVENT_COMPAT_HEAD` + `EVENT_COMPAT_SLOTS`)
/// on Linux 5.4 / 5.10 kernels that lack `BPF_MAP_TYPE_RINGBUF`.
pub async fn consume_compat_dae_events(
    head: AyaArray<AyaMapData, CompatEventHead>,
    slots: AyaArray<AyaMapData, CompatEventSlot>,
    expiry_hints: tokio::sync::mpsc::Sender<FlowExpiryHint>,
) {
    let lock_flag = aya_obj::generated::BPF_F_LOCK as u64;
    let mut read_seq: u32 = head.get(&0, lock_flag).map(|h| h.write_seq).unwrap_or(0);
    let mut window = std::time::Instant::now();
    let mut emitted: u32 = 0;
    let mut suppressed: u64 = 0;
    let mut delay = COMPAT_EVENT_POLL_BASE;
    let mut stalled_since: Option<std::time::Instant> = None;
    loop {
        tokio::time::sleep(delay).await;
        let write_seq = match head.get(&0, lock_flag) {
            Ok(h) => h.write_seq,
            Err(error) => {
                debug!("Compat DaeEvent head lookup failed: {}", error);
                delay = next_compat_poll_delay(delay);
                continue;
            }
        };
        if write_seq == read_seq {
            stalled_since = None;
            delay = next_compat_poll_delay(delay);
            continue;
        }
        let result = drain_compat_ring(
            &mut read_seq,
            write_seq,
            |idx| {
                slots
                    .get(&idx, lock_flag)
                    .ok()
                    .map(|slot| (slot.seq, slot.event))
            },
            |event| {
                handle_dae_event(
                    event,
                    &expiry_hints,
                    &mut window,
                    &mut emitted,
                    &mut suppressed,
                )
            },
        );
        if result.skipped > 0 {
            warn!(
                "Compat DaeEvent ring overflow: skipped {} unpublished events",
                result.skipped
            );
        }
        if result.events > 0 {
            stalled_since = None;
            delay = COMPAT_EVENT_POLL_BASE;
        } else if result.pending {
            delay = COMPAT_EVENT_POLL_BASE;
            let since = stalled_since.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= COMPAT_EVENT_STALL_WARN {
                warn!(
                    read_seq,
                    write_seq, "Compat DaeEvent ring stalled waiting for slot publication"
                );
                *since = std::time::Instant::now();
            }
        } else {
            delay = next_compat_poll_delay(delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_dispatch_preserves_tuple_and_drops_only_advisory_overflow() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut event: DaeEvent = unsafe { core::mem::zeroed() };
        event.type_ = DaeEventType::FlowExpired as u32;
        event.l4proto = 6;
        event.incarnation = 42;
        event.sip = unsafe { In6Addr::from_ipv4_bytes([192, 0, 2, 1]).u6_addr32 };
        event.dip = unsafe { In6Addr::from_ipv4_bytes([198, 51, 100, 2]).u6_addr32 };
        event.sport = 49152;
        event.dport = 443;

        assert!(dispatch_expiry_event(&event, &tx));
        event.incarnation = 43;
        assert!(dispatch_expiry_event(&event, &tx));
        let hint = rx.try_recv().unwrap();
        assert_eq!(hint.incarnation, 42);
        assert_eq!(unsafe { hint.key.src_ip.u6_addr32 }, event.sip);
        assert_eq!(unsafe { hint.key.dst_ip.u6_addr32 }, event.dip);
        assert_eq!(hint.key.src_port, 49152);
        assert_eq!(hint.key.dst_port, 443);
        assert_eq!(hint.key.l4proto, 6);
        assert_eq!(hint.key.padding, [0; 3]);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        event.l4proto = 17;
        assert!(dispatch_expiry_event(&event, &tx));
        assert_eq!(rx.try_recv().unwrap().key.l4proto, 17);
        event.incarnation = 0;
        assert!(dispatch_expiry_event(&event, &tx));
        event.incarnation = honk_ebpf_common::conn::FLOW_INCARNATION_MAX + 1;
        assert!(dispatch_expiry_event(&event, &tx));
        event.incarnation = 44;
        event.l4proto = 1;
        assert!(dispatch_expiry_event(&event, &tx));
        event.type_ = DaeEventType::Blocked as u32;
        assert!(!dispatch_expiry_event(&event, &tx));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        drop(tx);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }

    fn event_for(seq: u32) -> DaeEvent {
        let mut event: DaeEvent = unsafe { core::mem::zeroed() };
        event.pid = seq;
        event
    }

    #[test]
    fn preempted_writer_slot_is_retried_not_skipped() {
        let mut read_seq = 0;
        let mut slots: [Option<(u32, DaeEvent)>; 256] = [None; 256];
        let mut seen = Vec::new();
        let pending = drain_compat_ring(
            &mut read_seq,
            1,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(
            pending,
            CompatDrainResult {
                events: 0,
                skipped: 0,
                pending: true,
            }
        );
        assert_eq!(read_seq, 0);
        assert!(seen.is_empty());

        slots[1] = Some((1, event_for(1)));
        let drained = drain_compat_ring(
            &mut read_seq,
            1,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(
            drained,
            CompatDrainResult {
                events: 1,
                skipped: 0,
                pending: false,
            }
        );
        assert_eq!(read_seq, 1);
        assert_eq!(seen, [1]);
    }

    #[test]
    fn out_of_order_slots_and_lookup_failures_hold_the_cursor() {
        let mut read_seq = 0;
        let mut slots: [Option<(u32, DaeEvent)>; 256] = [None; 256];
        slots[2] = Some((2, event_for(2)));
        let mut seen = Vec::new();
        let first = drain_compat_ring(
            &mut read_seq,
            2,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(first.events, 0);
        assert!(first.pending);
        assert_eq!(read_seq, 0);

        // A transient lookup error for the next slot also leaves the cursor in place.
        slots[1] = Some((1, event_for(1)));
        let error = drain_compat_ring(&mut read_seq, 2, |_| None, |ev| seen.push(ev.pid));
        assert_eq!(error.events, 0);
        assert!(error.pending);
        assert_eq!(read_seq, 0);

        let drained = drain_compat_ring(
            &mut read_seq,
            2,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(drained.events, 2);
        assert!(!drained.pending);
        assert_eq!(read_seq, 2);
        assert_eq!(seen, [1, 2]);
    }

    #[test]
    fn overflow_counts_skipped_events_and_drains_the_ring_window() {
        let mut read_seq = 0;
        let mut slots: [Option<(u32, DaeEvent)>; 256] = [None; 256];
        for seq in 45..=300u32 {
            slots[(seq & COMPAT_EVENT_RING_MASK) as usize] = Some((seq, event_for(seq)));
        }
        let mut seen = Vec::new();
        let drained = drain_compat_ring(
            &mut read_seq,
            300,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(
            drained,
            CompatDrainResult {
                events: 256,
                skipped: 44,
                pending: false,
            }
        );
        assert_eq!(read_seq, 300);
        assert_eq!(seen.len(), 256);
        assert_eq!(seen.first(), Some(&45));
        assert_eq!(seen.last(), Some(&300));
    }

    #[test]
    fn sequence_wrap_skips_zero() {
        let mut read_seq = u32::MAX - 1;
        let mut slots: [Option<(u32, DaeEvent)>; 256] = [None; 256];
        slots[(u32::MAX & COMPAT_EVENT_RING_MASK) as usize] = Some((u32::MAX, event_for(9)));
        slots[1] = Some((1, event_for(10)));
        let mut seen = Vec::new();
        let drained = drain_compat_ring(
            &mut read_seq,
            1,
            |idx| slots[idx as usize],
            |ev| seen.push(ev.pid),
        );
        assert_eq!(
            drained,
            CompatDrainResult {
                events: 2,
                skipped: 0,
                pending: false,
            }
        );
        assert_eq!(read_seq, 1);
        assert_eq!(seen, [9, 10]);
    }

    #[test]
    fn polling_backoff_doubles_to_cap_and_resets() {
        let mut delay = COMPAT_EVENT_POLL_BASE;
        for expected in [100, 200, 250, 250].map(std::time::Duration::from_millis) {
            delay = next_compat_poll_delay(delay);
            assert_eq!(delay, expected);
        }
        delay = COMPAT_EVENT_POLL_BASE;
        assert_eq!(delay, std::time::Duration::from_millis(50));
    }

    #[test]
    fn repeated_batches_deliver_every_event_once() {
        let mut read_seq = 0;
        let mut seen = Vec::new();
        for batch in 0..64u32 {
            let start = batch * 16 + 1;
            let mut slots: [Option<(u32, DaeEvent)>; 256] = [None; 256];
            for seq in start..start + 16 {
                slots[(seq & COMPAT_EVENT_RING_MASK) as usize] = Some((seq, event_for(seq)));
            }
            let drained = drain_compat_ring(
                &mut read_seq,
                start + 15,
                |idx| slots[idx as usize],
                |ev| seen.push(ev.pid),
            );
            assert_eq!(drained.events, 16, "batch {batch}");
            assert!(!drained.pending);
            assert_eq!(drained.skipped, 0);
        }
        assert_eq!(seen, (1..=1024).collect::<Vec<_>>());
    }
}
