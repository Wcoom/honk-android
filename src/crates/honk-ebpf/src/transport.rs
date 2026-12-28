use crate::ctx::raw_skb;
use crate::maps::PARSE_CTX_MAP;
use aya_ebpf::{
    bindings::{__be16, __be32, bpf_hdr_start_off::BPF_HDR_START_NET},
    programs::TcContext,
};
use aya_ebpf_bindings::helpers::{bpf_skb_load_bytes, bpf_skb_load_bytes_relative};
use core::{ffi::c_long, mem, ptr};
use honk_ebpf_common::{Tuples, conn::ParseTransportCtx, dae_ip::In6Addr};
use network_types::{
    eth::EthHdr,
    icmp::Icmpv6Hdr,
    ip::{Ipv4Hdr, Ipv6Hdr},
    tcp::TcpHdr,
    udp::UdpHdr,
};

pub const PARSE_FRAGMENT: i32 = 2;
/// Fast-path pull size.  256 bytes covers Ethernet (14) + IPv6 (40) +
/// extension headers (up to ~120) + large TCP options (up to 40).
/// Previously 128 was too small for real-world IPv6 + TCP option combos,
/// causing unnecessary slow-path fallback.
pub const HEADER_PULL_SIZE: u32 = 256;
pub const ETH_HLEN: u32 = 14;
pub const VLAN_VID_MASK: u32 = 0x0fff;
pub const ETH_P_IP: u16 = 0x0800;
pub const ETH_P_IPV6: u16 = 0x86DD;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;
pub const IPPROTO_ICMPV6: u8 = 58;
pub const IPPROTO_HOPOPTS: u8 = 0;
pub const IPPROTO_ROUTING: u8 = 43;
pub const IPPROTO_FRAGMENT: u8 = 44;
pub const IPPROTO_DSTOPTS: u8 = 60;
pub const IPV6_MAX_EXTENSIONS: usize = 8;

/// True for IPv6 extension headers (hop-by-hop, routing, fragment, destination options).
#[inline(always)]
pub fn is_extension_header(nexthdr: u8) -> bool {
    matches!(
        nexthdr,
        IPPROTO_HOPOPTS | IPPROTO_ROUTING | IPPROTO_FRAGMENT | IPPROTO_DSTOPTS
    )
}

#[inline(always)]
pub fn ipv6_optlen(hdr_ext_len: u8) -> u32 {
    (hdr_ext_len as u32 + 1) * 8
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct FragHdr {
    pub nexthdr: u8,
    pub reserved: u8,
    pub frag_off: __be16,
    pub identification: __be32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ParsedPacket {
    pub ethh: EthHdr,
    // Uses the two alignment bytes before tuples. Zero means no UDP payload in this skb.
    pub udp_payload_offset: u16,
    pub tuples: Tuples,
    pub tcph: TcpHdr,
    pub udph: UdpHdr,
    pub l4proto: u8,
    pub listener_l4proto: u8,
    pub is_fragmented: u8,
    pub link_h_len: u8,
    pub routing_input: honk_ebpf_common::RoutingInput,
    pub route_witness: honk_ebpf_common::KernelRouteWitness,
    pub trace_id: u32,
    pub frag_id: u32,
    pub incarnation: u64,
    #[cfg(feature = "compat-5x")]
    pub route_status: i32,
    #[cfg(feature = "compat-5x")]
    pub route_cont_id: u32,
}

// Keep both offsets in existing padding so the per-CPU map layout stays stable.
const _: () = {
    assert!(mem::offset_of!(ParsedPacket, tuples) == 16);
    let old_end = mem::offset_of!(ParsedPacket, is_fragmented) + 1;
    let align = mem::align_of::<honk_ebpf_common::RoutingInput>();
    assert!(mem::offset_of!(ParsedPacket, routing_input) == old_end.next_multiple_of(align));
};

/// Malformed packet: invalid header, bad length, too many extension headers.
/// Maps to -EFAULT (14) — drop the packet.
pub const ERR_MALFORMED: c_long = -14;

/// Fast path could not pull enough data; fall back to slow path.
pub const ERR_FALLBACK: c_long = -1;

/// Unsupported packet type (not IP); pass through.
pub const PASS_UNSUPPORTED: c_long = 1;

/// Parsed ICMPv6 Redirect; egress suppresses it when locally originated.
pub const PASS_NDP_REDIRECT: c_long = 3;

/// Link-header length for a program bound to a link whose type declares none.
/// A device set up as Ethernet and then retyped (e.g. to `ARPHRD_RAWIP`) still
/// carries an Ethernet header, so trust the kernel's network-header position,
/// never packet contents alone.
#[inline(always)]
pub fn l3_link_h_len(ctx: &TcContext) -> u32 {
    let (data, data_end) = (ctx.data(), ctx.data_end());
    let head = (data_end - data) as u32;
    // ponytail: a linear head outside 15..=65550 bytes keeps bare-IP parsing; pull first if such Ethernet frames appear.
    if !(ETH_HLEN + 1..=ETH_HLEN + 1 + 0xffff).contains(&head)
        || data + mem::size_of::<EthHdr>() > data_end
    {
        return 0;
    }
    // An AF_PACKET reservation of 14 bytes (e.g. on an L3 bond) can still hold bare IP,
    // so bytes 12-13 must match the protocol. Checked first: a packet read rejects
    // ordinary bare IP without a call or helper.
    if unsafe { (*(data as *const EthHdr)).ether_type } != ctx.skb.protocol() as u16 {
        return 0;
    }
    network_header_at_eth_hlen(ctx, head)
}

// The helper reads only up to the linear tail, so at one offset a 1-byte read
// succeeds iff the network header is at most 14 bytes in and a 2-byte read
// fails iff it is at least 14 bytes in.
// #[inline(never)]: keeps the probe buffer out of the classifiers' combined stack.
#[cfg_attr(feature = "compat-5x", inline(always))]
#[cfg_attr(not(feature = "compat-5x"), inline(never))]
fn network_header_at_eth_hlen(ctx: &TcContext, head: u32) -> u32 {
    let skb = raw_skb(ctx) as *const _;
    let offset = head - ETH_HLEN - 1;
    let mut bytes = [0u8; 2];
    let to = bytes.as_mut_ptr() as *mut _;
    if unsafe { bpf_skb_load_bytes_relative(skb, offset, to, 1, BPF_HDR_START_NET) } != 0
        || unsafe { bpf_skb_load_bytes_relative(skb, offset, to, 2, BPF_HDR_START_NET) } == 0
    {
        return 0;
    }
    ETH_HLEN
}

/// True when an Ethernet frame still carries a non-zero-VID tag (hwaccel
/// `vlan_tci`, cleared by `vlan_do_receive` before the VLAN device's own TC).
/// Redirecting it into daens would drop it as OTHERHOST, so the VLAN device
/// must classify it instead. VID 0 priority tags are delivered normally.
#[inline(always)]
pub fn is_vlan_tagged(ctx: &TcContext, link_h_len: u32) -> bool {
    link_h_len == ETH_HLEN && unsafe { (*raw_skb(ctx)).vlan_tci } & VLAN_VID_MASK != 0
}

/// Destinations that must never enter routing/conntrack: L2
/// broadcast/multicast, IPv4 limited broadcast + multicast + 0.0.0.0, IPv6
/// multicast. DHCP, mDNS, SSDP and LLMNR ride these — routing them through
/// the proxy breaks LAN service discovery (and DHCP leases on OpenWrt).
/// The L2 check (I/G bit) needs no netmask math and covers subnet-directed
/// broadcasts for free.
#[inline(always)]
pub fn dst_is_special(pkt: &ParsedPacket, link_h_len: u32) -> bool {
    if link_h_len == ETH_HLEN && pkt.ethh.dst_addr[0] & 1 != 0 {
        return true;
    }
    let dst = &pkt.tuples.five.dst_ip;
    if dst.is_v4_mapped() {
        let ip = u32::from_be(unsafe { dst.u6_addr32[3] });
        // 0.0.0.0 / 255.255.255.255 / 224.0.0.0/4
        ip == 0 || ip == 0xFFFFFFFF || (ip & 0xF0000000) == 0xE0000000
    } else {
        // ff00::/8
        (unsafe { dst.u6_addr8[0] }) == 0xFF
    }
}

/// Proxy preliminaries need a userspace domain decision only for QUIC long headers.
#[inline(always)]
pub fn udp_has_quic_long_header(ctx: &TcContext, pkt: &ParsedPacket) -> bool {
    let offset = pkt.udp_payload_offset;
    if offset == 0 {
        return false;
    }
    let mut first = 0u8;
    let ret = unsafe {
        bpf_skb_load_bytes(raw_skb(ctx) as *mut _, offset as u32, &raw mut first as *mut _, 1)
    };
    ret == 0 && first & 0x80 != 0
}

trait ParseTransportExt {
    fn ipv4_header_len(&mut self) -> Result<u32, c_long>;
    // Return the absolute L4 offset, including the actual extension chain.
    fn parse_fast(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long>;
    fn parse_slow(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long>;
    fn parse(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long>;
    fn fill_tuples(&self, tuples: &mut Tuples);
}

#[inline(always)]
unsafe fn copy_unaligned_bytes<const N: usize>(dst: *mut u8, src: *const u8) {
    let mut off = 0usize;
    while off + 8 <= N {
        let v = unsafe { ptr::read_unaligned(src.add(off) as *const u64) };
        unsafe { ptr::write_unaligned(dst.add(off) as *mut u64, v) };
        off += 8;
    }
    if off + 4 <= N {
        let v = unsafe { ptr::read_unaligned(src.add(off) as *const u32) };
        unsafe { ptr::write_unaligned(dst.add(off) as *mut u32, v) };
        off += 4;
    }
    if off + 2 <= N {
        let v = unsafe { ptr::read_unaligned(src.add(off) as *const u16) };
        unsafe { ptr::write_unaligned(dst.add(off) as *mut u16, v) };
        off += 2;
    }
    if off < N {
        let v = unsafe { ptr::read(src.add(off)) };
        unsafe { ptr::write(dst.add(off), v) };
    }
}

impl ParseTransportExt for ParseTransportCtx {
    #[inline(always)]
    fn ipv4_header_len(&mut self) -> Result<u32, c_long> {
        let ihl = self.iph.ihl();
        if self.iph.version() != 4 || ihl < 20 {
            return Err(ERR_MALFORMED);
        }
        self.ihl = ihl;
        self.l4proto = self.iph.proto;
        let frag_off = u16::from_be_bytes(self.iph.frags);
        self.is_fragmented = ((frag_off & 0x2000) != 0) as u8;
        self.frag_id = u16::from_be_bytes(self.iph.id) as u32;
        if frag_off & 0x1FFF != 0 {
            return Err(PARSE_FRAGMENT as c_long);
        }
        Ok(ihl as u32)
    }

    #[inline(always)]
    fn parse_slow(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long> {
        let skb_ptr = raw_skb(ctx) as *mut _;
        let mut offset = 0u32;
        let mut ret: c_long;

        if link_h_len == ETH_HLEN {
            ret = unsafe {
                bpf_skb_load_bytes(
                    skb_ptr,
                    offset,
                    &mut self.ethh as *mut _ as *mut _,
                    mem::size_of::<EthHdr>() as u32,
                )
            };
            if ret != 0 {
                return Err(PASS_UNSUPPORTED);
            }
            offset += mem::size_of::<EthHdr>() as u32;
        } else {
            self.ethh.ether_type = ctx.skb.protocol() as u16;
        }

        if self.ethh.ether_type == ETH_P_IP.to_be() {
            ret = unsafe {
                bpf_skb_load_bytes(
                    skb_ptr,
                    offset,
                    &mut self.iph as *mut _ as *mut _,
                    mem::size_of::<Ipv4Hdr>() as u32,
                )
            };
            if ret != 0 {
                return Err(ERR_MALFORMED);
            }
            offset += self.ipv4_header_len()?;
        } else if self.ethh.ether_type == ETH_P_IPV6.to_be() {
            ret = unsafe {
                bpf_skb_load_bytes(
                    skb_ptr,
                    offset,
                    &mut self.ipv6h as *mut _ as *mut _,
                    mem::size_of::<Ipv6Hdr>() as u32,
                )
            };
            if ret != 0 {
                return Err(ERR_MALFORMED);
            }

            if self.ipv6h.version() != 6 {
                return Err(ERR_MALFORMED);
            }
            offset += mem::size_of::<Ipv6Hdr>() as u32;
            self.ihl = mem::size_of::<Ipv6Hdr>() as u8;
            let mut nexthdr = self.ipv6h.next_hdr;

            for _ in 0..IPV6_MAX_EXTENSIONS {
                if nexthdr == IPPROTO_FRAGMENT {
                    let mut fragh: FragHdr = unsafe { mem::zeroed() };
                    ret = unsafe {
                        bpf_skb_load_bytes(
                            skb_ptr,
                            offset,
                            &mut fragh as *mut _ as *mut _,
                            mem::size_of::<FragHdr>() as u32,
                        )
                    };
                    if ret != 0 {
                        return Err(ERR_MALFORMED);
                    }
                    nexthdr = fragh.nexthdr;
                    self.l4proto = nexthdr;
                    self.frag_id = u32::from_be(fragh.identification);
                    offset += mem::size_of::<FragHdr>() as u32;
                    let frag_off = u16::from_be(fragh.frag_off);
                    self.is_fragmented |= (frag_off & 0x0001) as u8;
                    if frag_off & 0xFFF8 != 0 {
                        return Err(PARSE_FRAGMENT as c_long);
                    }
                    continue;
                }

                if !is_extension_header(nexthdr) {
                    break;
                }

                let mut ext = [0u8; 2];
                ret = unsafe { bpf_skb_load_bytes(skb_ptr, offset, ext.as_mut_ptr().cast(), 2) };
                if ret != 0 {
                    return Err(ERR_MALFORMED);
                }
                nexthdr = ext[0];
                offset += ipv6_optlen(ext[1]);
            }

            if is_extension_header(nexthdr) {
                return Err(ERR_MALFORMED);
            }

            self.l4proto = nexthdr;
        } else {
            return Err(PASS_UNSUPPORTED);
        }

        let (dst, len) = match self.l4proto {
            IPPROTO_TCP => ((&raw mut self.tcph).cast(), mem::size_of::<TcpHdr>()),
            IPPROTO_UDP => {
                self.listener_l4proto = IPPROTO_UDP;
                ((&raw mut self.udph).cast(), mem::size_of::<UdpHdr>())
            }
            IPPROTO_ICMPV6 if self.ethh.ether_type == ETH_P_IPV6.to_be() => {
                ((&raw mut self.icmp6h).cast(), mem::size_of::<Icmpv6Hdr>())
            }
            _ => return Err(PASS_UNSUPPORTED),
        };
        if unsafe { bpf_skb_load_bytes(skb_ptr, offset, dst, len as u32) } != 0 {
            return Err(ERR_MALFORMED);
        }
        Ok(offset)
    }

    #[inline(always)]
    fn parse_fast(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long> {
        // Linear packets need no pull. A request beyond skb->len fails on short skbs.
        let pull = unsafe { (*raw_skb(ctx)).len }.min(HEADER_PULL_SIZE);
        if ctx.data_end() - ctx.data() < pull as usize && ctx.pull_data(pull).is_err() {
            return Err(ERR_FALLBACK);
        }

        let data = ctx.data() as *const u8;
        let data_end = ctx.data_end() as *const u8;
        let mut offset = 0u32;

        if link_h_len == ETH_HLEN {
            let eth_ptr = data as *const EthHdr;
            if data.wrapping_add(mem::size_of::<EthHdr>()) > data_end {
                return Err(ERR_FALLBACK);
            }
            let eth = unsafe { &*eth_ptr };
            self.ethh.ether_type = eth.ether_type;
            self.ethh.dst_addr.copy_from_slice(&eth.dst_addr);
            self.ethh.src_addr.copy_from_slice(&eth.src_addr);
            offset += mem::size_of::<EthHdr>() as u32;
        } else {
            self.ethh.ether_type = ctx.skb.protocol() as u16;
        }

        if self.ethh.ether_type == ETH_P_IP.to_be() {
            let iph_ptr = unsafe { data.add(offset as usize) as *const Ipv4Hdr };
            if data.wrapping_add(offset as usize + mem::size_of::<Ipv4Hdr>()) > data_end {
                return Err(ERR_FALLBACK);
            }
            unsafe { ptr::copy_nonoverlapping(iph_ptr, &mut self.iph, 1) };
            offset += self.ipv4_header_len()?;
        } else if self.ethh.ether_type == ETH_P_IPV6.to_be() {
            let ipv6h_ptr = unsafe { data.add(offset as usize) as *const Ipv6Hdr };
            if data.wrapping_add(offset as usize + mem::size_of::<Ipv6Hdr>()) > data_end {
                return Err(ERR_FALLBACK);
            }
            let ipv6h = unsafe { &*ipv6h_ptr };

            unsafe { ptr::copy_nonoverlapping(ipv6h_ptr, &mut self.ipv6h, 1) };
            if ipv6h.version() != 6 {
                return Err(ERR_MALFORMED);
            }
            self.ihl = mem::size_of::<Ipv6Hdr>() as u8;
            offset += mem::size_of::<Ipv6Hdr>() as u32;

            let mut nexthdr = ipv6h.next_hdr;

            for _ in 0..IPV6_MAX_EXTENSIONS {
                if nexthdr == IPPROTO_FRAGMENT {
                    let fragh_ptr = data.wrapping_add(offset as usize).cast::<FragHdr>();
                    if data.wrapping_add(offset as usize + mem::size_of::<FragHdr>()) > data_end {
                        return Err(ERR_FALLBACK);
                    }
                    let fragh = unsafe { &*fragh_ptr };
                    nexthdr = fragh.nexthdr;
                    self.l4proto = nexthdr;
                    self.frag_id = u32::from_be(fragh.identification);
                    offset += mem::size_of::<FragHdr>() as u32;
                    let frag_off = u16::from_be(fragh.frag_off);
                    self.is_fragmented |= (frag_off & 0x0001) as u8;
                    if frag_off & 0xFFF8 != 0 {
                        return Err(PARSE_FRAGMENT as c_long);
                    }
                    continue;
                }
                if !is_extension_header(nexthdr) {
                    break;
                }
                let ext_hdr = data.wrapping_add(offset as usize);
                if data.wrapping_add(offset as usize + 2) > data_end {
                    return Err(ERR_FALLBACK);
                }
                nexthdr = unsafe { *ext_hdr };
                let hdr_ext_len = unsafe { *ext_hdr.add(1) };
                offset += ipv6_optlen(hdr_ext_len);
            }

            if is_extension_header(nexthdr) {
                return Err(ERR_MALFORMED);
            }

            self.l4proto = nexthdr;
        } else {
            return Err(PASS_UNSUPPORTED);
        }

        let l4 = data.wrapping_add(offset as usize);
        match self.l4proto {
            IPPROTO_TCP => {
                if l4.wrapping_add(mem::size_of::<TcpHdr>()) > data_end {
                    return Err(ERR_FALLBACK);
                }
                unsafe { ptr::copy_nonoverlapping(l4.cast(), &mut self.tcph, 1) };
            }
            IPPROTO_UDP => {
                if l4.wrapping_add(mem::size_of::<UdpHdr>()) > data_end {
                    return Err(ERR_FALLBACK);
                }
                unsafe { ptr::copy_nonoverlapping(l4.cast(), &mut self.udph, 1) };
                self.listener_l4proto = IPPROTO_UDP;
            }
            IPPROTO_ICMPV6 if self.ethh.ether_type == ETH_P_IPV6.to_be() => {
                if l4.wrapping_add(mem::size_of::<Icmpv6Hdr>()) > data_end {
                    return Err(ERR_FALLBACK);
                }
                unsafe { ptr::copy_nonoverlapping(l4.cast(), &mut self.icmp6h, 1) };
            }
            _ => return Err(PASS_UNSUPPORTED),
        }
        Ok(offset)
    }

    #[inline(always)]
    fn parse(&mut self, ctx: &TcContext, link_h_len: u32) -> Result<u32, c_long> {
        // Both paths parse the same skb. On fallback the helper reads overwrite
        // the partial headers, so initialize the per-CPU slot only once.
        self.zero_in_place();
        match self.parse_fast(ctx, link_h_len) {
            Err(ERR_FALLBACK) => self.parse_slow(ctx, link_h_len),
            other => other,
        }
    }

    #[inline(always)]
    fn fill_tuples(&self, tuples: &mut Tuples) {
        unsafe { honk_ebpf_common::conn::zero_in_place_volatile(tuples as *mut Tuples) };
        tuples.five.l4proto = self.l4proto;

        if self.ethh.ether_type == ETH_P_IP.to_be() {
            tuples.five.src_ip = In6Addr::from_ipv4_bytes(self.iph.src_addr);
            tuples.five.dst_ip = In6Addr::from_ipv4_bytes(self.iph.dst_addr);
            tuples.dscp = self.iph.dscp();
        } else {
            let src_v6 = self.ipv6h.src_addr().octets();
            let dst_v6 = self.ipv6h.dst_addr().octets();
            unsafe {
                copy_unaligned_bytes::<16>(
                    tuples.five.src_ip.u6_addr8.as_mut_ptr(),
                    src_v6.as_ptr(),
                );
                copy_unaligned_bytes::<16>(
                    tuples.five.dst_ip.u6_addr8.as_mut_ptr(),
                    dst_v6.as_ptr(),
                );
            }
            tuples.dscp = self.ipv6h.dscp();
        }

        match self.l4proto {
            IPPROTO_TCP => {
                tuples.five.src_port = u16::from_be_bytes(self.tcph.source);
                tuples.five.dst_port = u16::from_be_bytes(self.tcph.dest);
            }
            IPPROTO_UDP => {
                tuples.five.src_port = u16::from_be_bytes(self.udph.src);
                tuples.five.dst_port = u16::from_be_bytes(self.udph.dst);
            }
            _ => {}
        }
    }
}

/// Parse the packet into `out` via the scratch-map-based fast/slow path.
///
/// Flow (mirroring C's `parse_lan_ingress_packet`):
///   1. Obtain `ParseTransportCtx` from `PARSE_CTX_MAP` (PerCpuArray)
///   2. Call `parse_transport` (fast → fallback to slow)
///   3. Copy headers + compute 5-tuple into `ParsedPacket`
#[inline(always)]
pub fn parse_packet(ctx: &TcContext, link_h_len: u32, out: &mut ParsedPacket) -> c_long {
    // Fragment verdict recording also runs on parse failure.
    out.is_fragmented = 0;
    let tctx = match PARSE_CTX_MAP.get_ptr_mut(0) {
        Some(ptr) => unsafe { &mut *ptr },
        None => return ERR_MALFORMED,
    };
    let offset = match tctx.parse(ctx, link_h_len) {
        Ok(offset) => offset,
        Err(e) => {
            if e == PARSE_FRAGMENT as c_long {
                // Later fragments match on address pair and ID, plus the protocol for IPv4.
                out.frag_id = tctx.frag_id;
                tctx.fill_tuples(&mut out.tuples);
            }
            return e;
        }
    };

    // skb->len includes possible Ethernet padding. Only the IP datagram can
    // supply transport bytes. BIG TCP can leave the 16-bit length field zero.
    let skb_len = unsafe { (*raw_skb(ctx)).len };
    let ipv4 = tctx.ethh.ether_type == ETH_P_IP.to_be();
    let (base, len) = if ipv4 {
        (link_h_len, u16::from_be_bytes(tctx.iph.tot_len))
    } else {
        (
            link_h_len + mem::size_of::<Ipv6Hdr>() as u32,
            u16::from_be_bytes(tctx.ipv6h.payload_len),
        )
    };
    let end = if len == 0 && skb_len > base + u16::MAX as u32 {
        skb_len
    } else {
        base + len as u32
    };
    if end > skb_len || end < offset + 8 {
        return ERR_MALFORMED;
    }
    let available = end - offset;
    if tctx.l4proto == IPPROTO_ICMPV6 {
        return if tctx.icmp6h.type_ == 137 {
            PASS_NDP_REDIRECT
        } else {
            PASS_UNSUPPORTED
        };
    }
    out.udp_payload_offset = if tctx.l4proto == IPPROTO_TCP {
        // TCP data offset is the high nibble of byte 12, in 32-bit words.
        let data_offset = unsafe { *ptr::from_ref(&tctx.tcph).cast::<u8>().add(12) };
        let header_len = (data_offset >> 4) as u32 * 4;
        if header_len < 20 || available < 20 || (tctx.is_fragmented == 0 && header_len > available)
        {
            return ERR_MALFORMED;
        }
        0
    } else {
        let len = u16::from_be_bytes(tctx.udph.len) as u32;
        // UDP length covers all fragments. IPv6 jumbograms encode it as zero.
        let jumbo = !ipv4 && len == 0 && available > u16::MAX as u32;
        if (!jumbo && len < 8) || (tctx.is_fragmented == 0 && len > available) {
            return ERR_MALFORMED;
        }
        if len != 8 && available > 8 {
            (offset + 8) as u16
        } else {
            0
        }
    };

    // Miss-only routing scratch must not add clearing work to cached packets.
    unsafe {
        copy_unaligned_bytes::<{ mem::size_of::<EthHdr>() }>(
            ptr::from_mut(&mut out.ethh).cast::<u8>(),
            ptr::from_ref(&tctx.ethh).cast::<u8>(),
        );
        copy_unaligned_bytes::<{ mem::size_of::<TcpHdr>() }>(
            ptr::from_mut(&mut out.tcph).cast::<u8>(),
            ptr::from_ref(&tctx.tcph).cast::<u8>(),
        );
        copy_unaligned_bytes::<{ mem::size_of::<UdpHdr>() }>(
            ptr::from_mut(&mut out.udph).cast::<u8>(),
            ptr::from_ref(&tctx.udph).cast::<u8>(),
        );
    }
    out.link_h_len = link_h_len as u8;
    out.l4proto = tctx.l4proto;
    out.listener_l4proto = tctx.listener_l4proto;
    out.is_fragmented = tctx.is_fragmented;
    out.frag_id = tctx.frag_id;
    out.incarnation = 0;
    tctx.fill_tuples(&mut out.tuples);
    0
}
