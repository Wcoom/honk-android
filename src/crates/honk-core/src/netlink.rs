//! Minimal synchronous rtnetlink client (NETLINK_ROUTE).
//!
//! Replaces the engine's `ip`/`nsenter` shell-outs: netkit/veth pair creation,
//! link up/down/netns-move, v4/v6 addresses, routes (incl. table 100 +
//! RTN_LOCAL), fwmark rules, and static neighbours. Message headers use
//! the stable kernel ABI layouts directly (the musl libc crate does not
//! export all of them); each request waits for the kernel's
//! NLMSG_ERROR ack.
//!
//! Netlink sockets are namespace-bound at creation: a socket opened
//! inside a scoped `setns` operates on that namespace, which is how the
//! daens-internal setup works without `nsenter`.

use honk_xsk::rtnl::{self, TailPolicy};
use honk_xsk::topology::{TunRoute, TunRouteKind, TunRule, TunRuleAction, TunRuleSelector};
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::time::Duration;

use nix::sys::socket::{MsgFlags, NetlinkAddr, recv, recvfrom, send};
pub(crate) mod addresses;
#[cfg(feature = "packet-ebpf")]
mod links;
#[cfg(feature = "legacy-tc")]
pub(crate) use links::LinkSnapshot;
#[cfg(feature = "legacy-tc")]
use links::{for_each_attr, invalid_data};
#[cfg(feature = "legacy-tc")]
mod netns_id;

#[cfg(feature = "legacy-tc")]
pub(crate) fn ipv6_socket_available() -> std::io::Result<bool> {
    match socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(_) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::EAFNOSUPPORT) => Ok(false),
        Err(error) => Err(error),
    }
}

// ---- kernel ABI (stable) --------------------------------------------------

const AF_INET: i32 = libc::AF_INET;
const AF_INET6: i32 = libc::AF_INET6;

const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_ACK: u16 = 0x04;
#[cfg(feature = "legacy-tc")]
const NLM_F_ECHO: u16 = 0x08;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
#[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_DUMP_INTR: u16 = 0x10;
#[cfg(feature = "packet-ebpf")]
const NLM_F_DUMP: u16 = 0x300;
#[cfg(feature = "legacy-tc")]
const NLA_F_NESTED: u16 = 1 << 15;

const NLMSG_ERROR: u16 = 2;
#[cfg(feature = "packet-ebpf")]
const NLMSG_DONE: u16 = 3;

pub(crate) const RTM_NEWLINK: u16 = 16;
#[cfg(feature = "packet-ebpf")]
const RTM_GETLINK: u16 = 18;
pub(crate) const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_DELRULE: u16 = 33;
const RTM_NEWRULE: u16 = 32;
#[cfg(feature = "legacy-tc")]
const RTM_NEWNEIGH: u16 = 28;
#[cfg(feature = "legacy-tc")]
const RTM_NEWQDISC: u16 = 36;
#[cfg(feature = "legacy-tc")]
const RTM_NEWTFILTER: u16 = 44;
#[cfg(feature = "legacy-tc")]
const RTM_DELTFILTER: u16 = 45;
#[cfg(feature = "legacy-tc")]
const RTM_GETTFILTER: u16 = 46;

#[cfg(feature = "legacy-tc")]
const TC_H_CLSACT_HANDLE: u32 = 0xFFFF_0000;
#[cfg(feature = "legacy-tc")]
const TC_H_CLSACT_PARENT: u32 = 0xFFFF_FFF1;
#[cfg(feature = "legacy-tc")]
const TC_H_MIN_INGRESS: u32 = 0xFFFF_FFF2;
#[cfg(feature = "legacy-tc")]
const TC_H_MIN_EGRESS: u32 = 0xFFFF_FFF3;
#[cfg(feature = "legacy-tc")]
const ETH_P_ALL: u16 = 0x0003;
#[cfg(feature = "legacy-tc")]
const TCA_KIND: u16 = 1;
#[cfg(feature = "legacy-tc")]
const TCA_OPTIONS: u16 = 2;
#[cfg(feature = "legacy-tc")]
const TCA_BPF_FD: u16 = 6;
#[cfg(feature = "legacy-tc")]
const TCA_BPF_NAME: u16 = 7;
#[cfg(feature = "legacy-tc")]
const TCA_BPF_FLAGS: u16 = 8;
#[cfg(feature = "legacy-tc")]
const TCA_BPF_ID: u16 = 11;
#[cfg(feature = "legacy-tc")]
const TCA_BPF_FLAG_ACT_DIRECT: u32 = 1;

const ARPHRD_ETHER: u16 = 1;
const IFF_UP: u32 = 0x1;

#[cfg(feature = "packet-ebpf")]
const IFLA_ADDRESS: u16 = 1;
const IFLA_MTU: u16 = 4;
#[cfg(feature = "packet-ebpf")]
const IFLA_IFNAME: u16 = 3;
#[cfg(feature = "packet-ebpf")]
const IFLA_MASTER: u16 = 10;
#[cfg(feature = "packet-ebpf")]
const IFLA_LINKINFO: u16 = 18;
#[cfg(feature = "legacy-tc")]
const IFLA_NET_NS_FD: u16 = 28;
#[cfg(feature = "packet-ebpf")]
const IFLA_INFO_KIND: u16 = 1;
#[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
const IFLA_INFO_DATA: u16 = 2;
#[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
const VETH_INFO_PEER: u16 = 1;
#[cfg(feature = "legacy-tc")]
const IFLA_NETKIT_PEER_INFO: u16 = 1;
#[cfg(feature = "legacy-tc")]
const IFLA_NETKIT_MODE: u16 = 5;
#[cfg(feature = "legacy-tc")]
const NETKIT_L2: u32 = 0;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_FLAGS: u16 = 8;
const IFA_F_NOPREFIXROUTE: u32 = 0x200;
const IFA_F_NODAD: u32 = 2;

const RTA_DST: u16 = 1;
#[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
const RTA_GATEWAY: u16 = 5;
const RTA_OIF: u16 = 4;
const RTA_PRIORITY: u16 = 6;
const RTA_TABLE: u16 = 15;

#[cfg(feature = "legacy-tc")]
const NDA_DST: u16 = 1;
#[cfg(feature = "legacy-tc")]
const NDA_LLADDR: u16 = 2;

const FRA_FWMARK: u16 = 10;
const FRA_TABLE: u16 = 15;
const FRA_FWMASK: u16 = 16;
const FRA_PRIORITY: u16 = 6;
const FRA_IIFNAME: u16 = 3;

#[cfg(feature = "legacy-tc")]
const NUD_PERMANENT: u16 = 0x80;
const RTN_UNICAST: u8 = 1;
#[cfg(feature = "legacy-tc")]
const RTN_LOCAL: u8 = 2;
const RTPROT_STATIC: u8 = 4;
const RT_SCOPE_LINK: u8 = 253;
const RT_SCOPE_UNIVERSE: u8 = 0;
#[cfg(feature = "legacy-tc")]
const RT_SCOPE_HOST: u8 = 254;
const FR_ACT_TO_TBL: u8 = 1;
const RTN_BLACKHOLE: u8 = 6;
const FR_ACT_PROHIBIT: u8 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct IfInfoMsg {
    ifi_family: u8,
    ifi_pad: u8,
    ifi_type: u16,
    ifi_index: i32,
    ifi_flags: u32,
    ifi_change: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IfAddrMsg {
    ifa_family: u8,
    ifa_prefixlen: u8,
    ifa_flags: u8,
    ifa_scope: u8,
    ifa_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtMsg {
    rtm_family: u8,
    rtm_dst_len: u8,
    rtm_src_len: u8,
    rtm_tos: u8,
    rtm_table: u8,
    rtm_protocol: u8,
    rtm_scope: u8,
    rtm_type: u8,
    rtm_flags: u32,
}

#[cfg(feature = "legacy-tc")]
#[repr(C)]
#[derive(Clone, Copy)]
struct NdMsg {
    ndm_family: u8,
    ndm_pad1: u8,
    ndm_pad2: u16,
    ndm_ifindex: i32,
    ndm_state: u16,
    ndm_flags: u8,
    ndm_type: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[cfg(feature = "legacy-tc")]
struct TcMsg {
    tcm_family: u8,
    tcm_pad1: u8,
    tcm_pad2: u16,
    tcm_ifindex: i32,
    tcm_handle: u32,
    tcm_parent: u32,
    tcm_info: u32,
}

const NLMSG_ALIGNTO: usize = 4;

#[cfg(any(test, feature = "legacy-tc"))]
fn align(len: usize) -> usize {
    len.div_ceil(NLMSG_ALIGNTO) * NLMSG_ALIGNTO
}

#[derive(Clone, Debug)]
enum Attr {
    U32(u32),
    Bytes(Vec<u8>),
    Str(String),
    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    Nested(Vec<(u16, Attr)>),
}

fn attr_payload(attr: &Attr, out: &mut Vec<u8>) {
    match attr {
        Attr::U32(v) => out.extend_from_slice(&v.to_ne_bytes()),
        Attr::Bytes(b) => out.extend_from_slice(b),
        Attr::Str(s) => {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
        Attr::Nested(children) => {
            for (ty, child) in children {
                put_attr(out, *ty, child);
            }
        }
    }
}

fn put_attr(buf: &mut Vec<u8>, rta_type: u16, attr: &Attr) {
    let mut payload = Vec::new();
    attr_payload(attr, &mut payload);
    let len = (4 + payload.len()) as u16;
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(&rta_type.to_ne_bytes());
    buf.extend_from_slice(&payload);
    while !buf.len().is_multiple_of(NLMSG_ALIGNTO) {
        buf.push(0);
    }
}

fn pod_bytes<T>(v: &T) -> &[u8] {
    // SAFETY: used only with #[repr(C)] POD message headers defined above.
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, std::mem::size_of::<T>()) }
}

fn ifinfo(ifindex: i32, flags: u32, change: u32) -> IfInfoMsg {
    IfInfoMsg {
        ifi_family: 0,
        ifi_pad: 0,
        ifi_type: ARPHRD_ETHER,
        ifi_index: ifindex,
        ifi_flags: flags,
        ifi_change: change,
    }
}

#[cfg(feature = "legacy-tc")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LinkPairKind {
    Netkit,
    Veth,
}

#[cfg(feature = "legacy-tc")]
fn netkit_unavailable(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EOPNOTSUPP)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum MutationError {
    #[error("kernel mutation refused: {0}")]
    Refused(#[source] io::Error),
    #[error("kernel mutation outcome unconfirmed: {0}")]
    Unconfirmed(#[source] io::Error),
}

#[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
impl MutationError {
    fn into_io(self) -> io::Error {
        match self {
            Self::Refused(error) | Self::Unconfirmed(error) => error,
        }
    }
}

fn encode_request(
    seq: u32,
    kind: u16,
    flags: u16,
    header: &[u8],
    attrs: &[(u16, Attr)],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(256);
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(&flags.to_ne_bytes());
    bytes.extend_from_slice(&seq.to_ne_bytes());
    bytes.extend_from_slice(&0u32.to_ne_bytes());
    bytes.extend_from_slice(header);
    for (kind, value) in attrs {
        put_attr(&mut bytes, *kind, value);
    }
    let length = bytes.len() as u32;
    bytes[..4].copy_from_slice(&length.to_ne_bytes());
    bytes
}

fn mutation_ack(bytes: &[u8], sequence: u32) -> Result<Option<()>, MutationError> {
    let malformed = || {
        MutationError::Unconfirmed(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed rtnetlink mutation acknowledgement",
        ))
    };
    for message in rtnl::messages(bytes, TailPolicy::AllowUnpaddedTail) {
        let message = message.map_err(|_| malformed())?;
        if message.seq == sequence && message.kind == NLMSG_ERROR {
            let error = i32::from_ne_bytes(
                message
                    .body
                    .get(..4)
                    .ok_or_else(malformed)?
                    .try_into()
                    .unwrap(),
            );
            return match error {
                0 => Ok(Some(())),
                i32::MIN..=-1 => Err(MutationError::Refused(io::Error::from_raw_os_error(
                    error.checked_neg().ok_or_else(malformed)?,
                ))),
                _ => Err(malformed()),
            };
        }
    }
    Ok(None)
}

fn ip_bytes(address: IpAddr) -> Vec<u8> {
    match address {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

fn tun_address(ifindex: u32, address: IpAddr) -> (IfAddrMsg, Vec<(u16, Attr)>) {
    let v6 = address.is_ipv6();
    let flags = IFA_F_NOPREFIXROUTE | if v6 { IFA_F_NODAD } else { 0 };
    let header = IfAddrMsg {
        ifa_family: if v6 { AF_INET6 as u8 } else { AF_INET as u8 },
        ifa_prefixlen: if v6 { 128 } else { 32 },
        ifa_flags: flags as u8,
        ifa_scope: RT_SCOPE_UNIVERSE,
        ifa_index: ifindex,
    };
    (
        header,
        vec![
            (IFA_LOCAL, Attr::Bytes(ip_bytes(address))),
            (IFA_ADDRESS, Attr::Bytes(ip_bytes(address))),
            (IFA_FLAGS, Attr::U32(flags)),
        ],
    )
}

fn tun_route_request(route: &TunRoute, add: bool) -> (u16, u16, RtMsg, Vec<(u16, Attr)>) {
    let unicast = matches!(route.kind, TunRouteKind::Unicast { .. });
    let header = RtMsg {
        rtm_family: if route.destination.is_ipv6() {
            AF_INET6 as u8
        } else {
            AF_INET as u8
        },
        rtm_dst_len: route.prefix_len,
        rtm_src_len: 0,
        rtm_tos: 0,
        rtm_table: u8::try_from(route.table).unwrap_or(0),
        rtm_protocol: RTPROT_STATIC,
        rtm_scope: if unicast && route.destination.is_ipv4() {
            RT_SCOPE_LINK
        } else {
            RT_SCOPE_UNIVERSE
        },
        rtm_type: if unicast { RTN_UNICAST } else { RTN_BLACKHOLE },
        rtm_flags: 0,
    };
    let mut attrs = vec![
        (RTA_TABLE, Attr::U32(route.table)),
        (RTA_DST, Attr::Bytes(ip_bytes(route.destination))),
        (RTA_PRIORITY, Attr::U32(route.metric)),
    ];
    if let TunRouteKind::Unicast { oif } = route.kind {
        attrs.push((RTA_OIF, Attr::U32(oif)));
    }
    (
        if add { RTM_NEWROUTE } else { RTM_DELROUTE },
        NLM_F_REQUEST | NLM_F_ACK | if add { NLM_F_CREATE | NLM_F_EXCL } else { 0 },
        header,
        attrs,
    )
}

fn tun_rule(rule: &TunRule, name: &str) -> ([u8; 12], Vec<(u16, Attr)>) {
    let (table, action) = match rule.action {
        TunRuleAction::Lookup(table) => (table, FR_ACT_TO_TBL),
        TunRuleAction::Prohibit => (0, FR_ACT_PROHIBIT),
    };
    let mut header = [0; 12];
    header[0] = if rule.ipv6 {
        AF_INET6 as u8
    } else {
        AF_INET as u8
    };
    header[4] = u8::try_from(table).unwrap_or(0);
    header[7] = action;
    let mut attrs = vec![
        (FRA_TABLE, Attr::U32(table)),
        (FRA_PRIORITY, Attr::U32(rule.priority)),
    ];
    match rule.selector {
        TunRuleSelector::Fwmark(mark) => {
            attrs.push((FRA_FWMARK, Attr::U32(mark)));
            attrs.push((FRA_FWMASK, Attr::U32(u32::MAX)));
        }
        TunRuleSelector::Iif => attrs.push((FRA_IIFNAME, Attr::Str(name.to_owned()))),
        TunRuleSelector::All => {}
    }
    (header, attrs)
}

/// One synchronous namespace-bound netlink connection; route is the default.
pub(crate) struct NlSock {
    pub(crate) fd: OwnedFd,
    pub(crate) seq: u32,
}

impl NlSock {
    pub(crate) fn new() -> io::Result<Self> {
        Self::from_protocol(libc::NETLINK_ROUTE)
    }

    pub(crate) fn from_protocol(protocol: i32) -> io::Result<Self> {
        let fd = rtnl::open_socket(protocol, false, 0)?;
        rtnl::set_recv_timeout(fd.as_fd(), Duration::from_secs(2))?;
        Ok(Self { fd, seq: 0 })
    }

    /// Receive one datagram. The length is probed with MSG_PEEK|MSG_TRUNC
    /// before consuming: reading an oversize datagram straight away would
    /// silently drop its truncated remainder and make the next datagram
    /// look like the retry. EINTR is retried, oversize is a hard error.
    pub(crate) fn recv_one(&self, buf: &mut Vec<u8>) -> io::Result<usize> {
        const MAX_BUF: usize = 1 << 20;
        loop {
            let needed = rtnl::retry_eintr(|| {
                recv(
                    self.fd.as_raw_fd(),
                    &mut [0u8; 1],
                    MsgFlags::MSG_PEEK | MsgFlags::MSG_TRUNC,
                )
                .map_err(io::Error::from)
            })?;
            if needed > MAX_BUF {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "netlink message exceeds 1 MiB",
                ));
            }
            if needed > buf.len() {
                buf.resize(needed, 0);
            }
            let (received, source) = rtnl::retry_eintr(|| {
                recvfrom::<NetlinkAddr>(self.fd.as_raw_fd(), buf).map_err(io::Error::from)
            })?;
            if source.is_some_and(|source| source.pid() != 0) {
                continue;
            }
            return Ok(received);
        }
    }

    pub(crate) fn send_datagram(&self, buf: &[u8]) -> io::Result<()> {
        let sent = rtnl::retry_eintr(|| {
            send(self.fd.as_raw_fd(), buf, MsgFlags::empty()).map_err(io::Error::from)
        })?;
        if sent == buf.len() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short netlink datagram send",
            ))
        }
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    fn request(
        &mut self,
        msg_type: u16,
        flags: u16,
        header: &[u8],
        attrs: &[(u16, Attr)],
    ) -> io::Result<()> {
        self.request_owned(msg_type, flags, header, attrs)
            .map_err(MutationError::into_io)
    }

    fn request_owned(
        &mut self,
        msg_type: u16,
        flags: u16,
        header: &[u8],
        attrs: &[(u16, Attr)],
    ) -> Result<(), MutationError> {
        self.seq = self.seq.checked_add(1).ok_or_else(|| {
            MutationError::Refused(io::Error::other("rtnetlink sequence exhausted"))
        })?;
        let request = encode_request(self.seq, msg_type, flags, header, attrs);
        self.send_datagram(&request).map_err(|error| {
            if error.kind() == io::ErrorKind::WriteZero {
                MutationError::Unconfirmed(error)
            } else {
                MutationError::Refused(error)
            }
        })?;
        let mut response = vec![0; 4096];
        loop {
            let length = self
                .recv_one(&mut response)
                .map_err(MutationError::Unconfirmed)?;
            if mutation_ack(&response[..length], self.seq)?.is_some() {
                return Ok(());
            }
        }
    }

    pub(crate) fn set_link_mtu(&mut self, ifindex: u32, mtu: u32) -> Result<(), MutationError> {
        self.request_owned(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&ifinfo(ifindex as i32, 0, 0)),
            &[(IFLA_MTU, Attr::U32(mtu))],
        )
    }

    #[cfg(feature = "packet-ebpf")]
    pub(crate) fn set_host_tun_queue_len(
        &mut self,
        ifindex: u32,
        slots: u32,
    ) -> Result<(), MutationError> {
        self.request_owned(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&ifinfo(ifindex as i32, 0, 0)),
            &[(libc::IFLA_TXQLEN, Attr::U32(slots))],
        )
    }

    #[cfg(feature = "packet-ebpf")]
    pub(crate) fn add_host_tun_fifo(
        &mut self,
        ifindex: u32,
        slots: u32,
    ) -> Result<(), MutationError> {
        // With an explicit major and no REPLACE flag, an existing foreign root returns EEXIST.
        let mut header = [0u8; 20];
        header[4..8].copy_from_slice(&ifindex.to_ne_bytes());
        header[8..12].copy_from_slice(&0x0001_0000u32.to_ne_bytes());
        header[12..16].copy_from_slice(&u32::MAX.to_ne_bytes());
        self.request_owned(
            libc::RTM_NEWQDISC,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
            &header,
            &[
                (libc::TCA_KIND, Attr::Str("pfifo".into())),
                (libc::TCA_OPTIONS, Attr::U32(slots)),
            ],
        )
    }

    pub(crate) fn set_tun_link_up(&mut self, ifindex: u32) -> Result<(), MutationError> {
        self.request_owned(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&ifinfo(ifindex as i32, IFF_UP, IFF_UP)),
            &[],
        )
    }

    pub(crate) fn add_tun_address(
        &mut self,
        ifindex: u32,
        address: IpAddr,
    ) -> Result<(), MutationError> {
        let (header, attrs) = tun_address(ifindex, address);
        self.request_owned(
            RTM_NEWADDR,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
            pod_bytes(&header),
            &attrs,
        )
    }

    pub(crate) fn add_tun_route(&mut self, route: &TunRoute) -> Result<(), MutationError> {
        self.tun_route(route, true)
    }

    pub(crate) fn del_tun_route(&mut self, route: &TunRoute) -> Result<(), MutationError> {
        self.tun_route(route, false)
    }

    fn tun_route(&mut self, route: &TunRoute, add: bool) -> Result<(), MutationError> {
        let (kind, flags, header, attrs) = tun_route_request(route, add);
        self.request_owned(kind, flags, pod_bytes(&header), &attrs)
    }

    pub(crate) fn add_tun_rule(&mut self, rule: &TunRule, name: &str) -> Result<(), MutationError> {
        self.tun_rule(rule, name, true)
    }

    pub(crate) fn del_tun_rule(&mut self, rule: &TunRule, name: &str) -> Result<(), MutationError> {
        self.tun_rule(rule, name, false)
    }

    fn tun_rule(&mut self, rule: &TunRule, name: &str, add: bool) -> Result<(), MutationError> {
        let (header, attrs) = tun_rule(rule, name);
        let kind = if add { RTM_NEWRULE } else { RTM_DELRULE };
        let flags = NLM_F_REQUEST | NLM_F_ACK | if add { NLM_F_CREATE | NLM_F_EXCL } else { 0 };
        self.request_owned(kind, flags, &header, &attrs)
    }

    #[cfg(feature = "legacy-tc")]
    /// Create an L2 netkit pair when supported, otherwise a veth pair.
    pub(crate) fn add_link_pair(&mut self, name: &str, peer: &str) -> io::Result<LinkPairKind> {
        match self.add_netkit_pair(name, peer) {
            Ok(()) => {
                tracing::info!(name, peer, "created netkit link pair");
                Ok(LinkPairKind::Netkit)
            }
            Err(error) if netkit_unavailable(&error) => {
                tracing::info!(
                    name,
                    peer,
                    raw_os_error = ?error.raw_os_error(),
                    error = %error,
                    "netkit unavailable (expected on Linux < 6.7); falling back to veth pair"
                );
                self.add_veth_pair(name, peer).map_err(|veth_err| {
                    tracing::error!(
                        name,
                        peer,
                        raw_os_error = ?veth_err.raw_os_error(),
                        error = %veth_err,
                        "add_veth_pair fallback failed"
                    );
                    veth_err
                })?;
                Ok(LinkPairKind::Veth)
            }
            Err(error) => {
                tracing::error!(
                    name,
                    peer,
                    raw_os_error = ?error.raw_os_error(),
                    error = %error,
                    "add_netkit_pair failed with unexpected error"
                );
                Err(error)
            }
        }
    }

    #[cfg(feature = "legacy-tc")]
    fn add_netkit_pair(&mut self, name: &str, peer: &str) -> io::Result<()> {
        let header = ifinfo(0, 0, 0);
        let mut peer_payload = pod_bytes(&ifinfo(0, 0, 0)).to_vec();
        put_attr(&mut peer_payload, IFLA_IFNAME, &Attr::Str(peer.to_string()));

        let attrs = [
            (IFLA_IFNAME, Attr::Str(name.to_string())),
            (
                IFLA_LINKINFO,
                Attr::Nested(vec![
                    (IFLA_INFO_KIND, Attr::Str("netkit".to_string())),
                    (
                        IFLA_INFO_DATA,
                        Attr::Nested(vec![
                            (IFLA_NETKIT_MODE, Attr::U32(NETKIT_L2)),
                            (IFLA_NETKIT_PEER_INFO, Attr::Bytes(peer_payload)),
                        ]),
                    ),
                ]),
            ),
        ];
        self.request(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
            pod_bytes(&header),
            &attrs,
        )
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    /// Create a veth pair (`name` ↔ `peer_name`).
    pub(crate) fn add_veth_pair(&mut self, name: &str, peer: &str) -> io::Result<()> {
        let header = ifinfo(0, 0, 0);
        let mut peer_payload = pod_bytes(&ifinfo(0, 0, 0)).to_vec();
        put_attr(&mut peer_payload, IFLA_IFNAME, &Attr::Str(peer.to_string()));

        let attrs = [
            (IFLA_IFNAME, Attr::Str(name.to_string())),
            (
                IFLA_LINKINFO,
                Attr::Nested(vec![
                    (IFLA_INFO_KIND, Attr::Str("veth".to_string())),
                    (
                        IFLA_INFO_DATA,
                        Attr::Nested(vec![(VETH_INFO_PEER, Attr::Bytes(peer_payload))]),
                    ),
                ]),
            ),
        ];
        self.request(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
            pod_bytes(&header),
            &attrs,
        )
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    /// Bring a link up (or down).
    pub(crate) fn set_link_up(&mut self, ifindex: u32, up: bool) -> io::Result<()> {
        let header = ifinfo(ifindex as i32, if up { IFF_UP } else { 0 }, IFF_UP);
        self.request(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&header),
            &[],
        )
    }

    #[cfg(feature = "legacy-tc")]
    /// Move a link into the namespace held by `ns_fd`.
    pub(crate) fn set_link_netns_fd(&mut self, ifindex: u32, ns_fd: &OwnedFd) -> io::Result<()> {
        let header = ifinfo(ifindex as i32, 0, 0);
        let fd_no = ns_fd.as_raw_fd() as u32;
        let attrs = [(IFLA_NET_NS_FD, Attr::U32(fd_no))];
        let r = self.request(
            RTM_NEWLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&header),
            &attrs,
        );
        tracing::debug!(ifindex, fd_no, ok = r.is_ok(), "set_link_netns_fd");
        r
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    /// Delete a link by index.
    pub(crate) fn del_link(&mut self, ifindex: u32) -> io::Result<()> {
        let header = ifinfo(ifindex as i32, 0, 0);
        self.request(
            RTM_DELLINK,
            NLM_F_REQUEST | NLM_F_ACK,
            pod_bytes(&header),
            &[],
        )
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    /// Add (or remove) an address on an interface.
    pub(crate) fn addr_op(
        &mut self,
        add: bool,
        ifindex: u32,
        family: u8,
        addr: &[u8],
        prefix: u8,
    ) -> io::Result<()> {
        let header = IfAddrMsg {
            ifa_family: family,
            ifa_prefixlen: prefix,
            ifa_flags: 0,
            ifa_scope: RT_SCOPE_UNIVERSE,
            ifa_index: ifindex,
        };
        let attrs = [
            (IFA_LOCAL, Attr::Bytes(addr.to_vec())),
            (IFA_ADDRESS, Attr::Bytes(addr.to_vec())),
        ];
        let (ty, flags) = if add {
            (
                RTM_NEWADDR,
                NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
            )
        } else {
            (RTM_DELADDR, NLM_F_REQUEST | NLM_F_ACK)
        };
        self.request(ty, flags, pod_bytes(&header), &attrs)
    }

    #[cfg(any(feature = "legacy-tc", all(test, feature = "packet-ebpf")))]
    /// Add a route. `dst` is (network, prefix) or None for default.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_route(
        &mut self,
        family: u8,
        table: u32,
        route_type: u8,
        scope: u8,
        proto: u8,
        dst: Option<(&[u8], u8)>,
        gateway: Option<&[u8]>,
        oif: Option<u32>,
    ) -> io::Result<()> {
        let header = RtMsg {
            rtm_family: family,
            rtm_dst_len: dst.map(|(_, p)| p).unwrap_or(0),
            rtm_src_len: 0,
            rtm_tos: 0,
            rtm_table: if table <= 255 { table as u8 } else { 0 },
            rtm_protocol: proto,
            rtm_scope: scope,
            rtm_type: route_type,
            rtm_flags: 0,
        };
        let mut attrs: Vec<(u16, Attr)> = Vec::new();
        if table > 255 {
            attrs.push((RTA_TABLE, Attr::U32(table)));
        }
        if let Some((net, _)) = dst {
            attrs.push((RTA_DST, Attr::Bytes(net.to_vec())));
        }
        if let Some(gw) = gateway {
            attrs.push((RTA_GATEWAY, Attr::Bytes(gw.to_vec())));
        }
        if let Some(idx) = oif {
            attrs.push((RTA_OIF, Attr::U32(idx)));
        }
        self.request(
            RTM_NEWROUTE,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
            pod_bytes(&header),
            &attrs,
        )
    }

    #[cfg(feature = "legacy-tc")]
    /// Add/delete a fwmark → table rule.
    fn rule_fwmark(
        &mut self,
        add: bool,
        family: u8,
        fwmark: u32,
        fwmask: u32,
        table: u32,
    ) -> io::Result<()> {
        // fib_rule_hdr: family, dst_len, src_len, tos, table, res1, res2,
        // action, flags(u32)
        let header: [u8; 12] = [
            family,
            0,
            0,
            0,
            if table <= 255 { table as u8 } else { 0 },
            0,
            0,
            FR_ACT_TO_TBL,
            0,
            0,
            0,
            0,
        ];
        let mut attrs: Vec<(u16, Attr)> = vec![
            (FRA_FWMARK, Attr::U32(fwmark)),
            (FRA_FWMASK, Attr::U32(fwmask)),
        ];
        if table > 255 {
            attrs.push((FRA_TABLE, Attr::U32(table)));
        }
        let (ty, flags) = if add {
            (RTM_NEWRULE, NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE)
        } else {
            (RTM_DELRULE, NLM_F_REQUEST | NLM_F_ACK)
        };
        self.request(ty, flags, &header, &attrs)
    }

    #[cfg(feature = "legacy-tc")]
    pub(crate) fn add_rule_fwmark(
        &mut self,
        family: u8,
        fwmark: u32,
        fwmask: u32,
        table: u32,
    ) -> io::Result<()> {
        self.rule_fwmark(true, family, fwmark, fwmask, table)
    }

    #[cfg(feature = "legacy-tc")]
    pub(crate) fn del_rule_fwmark(
        &mut self,
        family: u8,
        fwmark: u32,
        fwmask: u32,
        table: u32,
    ) -> io::Result<()> {
        self.rule_fwmark(false, family, fwmark, fwmask, table)
    }

    #[cfg(feature = "legacy-tc")]
    /// Replace a static neighbour entry (IP → MAC, permanent).
    pub(crate) fn neigh_replace(
        &mut self,
        ifindex: u32,
        family: u8,
        ip: &[u8],
        mac: &[u8; 6],
    ) -> io::Result<()> {
        let header = NdMsg {
            ndm_family: family,
            ndm_pad1: 0,
            ndm_pad2: 0,
            ndm_ifindex: ifindex as i32,
            ndm_state: NUD_PERMANENT,
            ndm_flags: 0,
            ndm_type: 0,
        };
        let attrs = [
            (NDA_DST, Attr::Bytes(ip.to_vec())),
            (NDA_LLADDR, Attr::Bytes(mac.to_vec())),
        ];
        self.request(
            RTM_NEWNEIGH,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
            pod_bytes(&header),
            &attrs,
        )
    }
}

/// Address families and route enums re-exported for call sites.
#[cfg(feature = "legacy-tc")]
pub(crate) const FAM_V4: u8 = AF_INET as u8;
#[cfg(feature = "legacy-tc")]
pub(crate) const FAM_V6: u8 = AF_INET6 as u8;
#[cfg(feature = "legacy-tc")]
pub(crate) const ROUTE_UNICAST: u8 = RTN_UNICAST;
#[cfg(feature = "legacy-tc")]
pub(crate) const ROUTE_LOCAL: u8 = RTN_LOCAL;
#[cfg(feature = "legacy-tc")]
pub(crate) const PROTO_STATIC: u8 = RTPROT_STATIC;
#[cfg(feature = "legacy-tc")]
pub(crate) const SCOPE_LINK: u8 = RT_SCOPE_LINK;
#[cfg(feature = "legacy-tc")]
pub(crate) const SCOPE_UNIVERSE: u8 = RT_SCOPE_UNIVERSE;
#[cfg(feature = "legacy-tc")]
pub(crate) const SCOPE_HOST: u8 = RT_SCOPE_HOST;

#[cfg(feature = "legacy-tc")]
/// Read an interface's ifindex in the mounted sysfs view, not a scoped setns view.
pub(crate) fn ifindex_of(name: &str) -> io::Result<u32> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))?;
    s.trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(feature = "legacy-tc")]
/// Read an interface's MAC from /sys (namespace-relative).
pub(crate) fn mac_of(name: &str) -> io::Result<[u8; 6]> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{name}/address"))?;
    let mut mac = [0u8; 6];
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad MAC"));
    }
    for (i, p) in parts.iter().enumerate() {
        mac[i] =
            u8::from_str_radix(p, 16).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
    Ok(mac)
}

#[cfg(feature = "legacy-tc")]
impl NlSock {
    /// Look up a link by name with a 6-byte MAC (client-side filter over
    /// [`Self::dump_links`]); L3 links without a MAC read as not found.
    pub(crate) fn get_link(&mut self, name: &str) -> io::Result<(u32, [u8; 6])> {
        self.dump_links()?
            .into_iter()
            .rev()
            .find_map(|link| match link.mac {
                Some(mac) if link.name == name => Some((link.ifindex.get(), mac)),
                _ => None,
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("link '{name}' not found"))
            })
    }

    /// Ensure the `clsact` qdisc exists on `ifindex` (idempotent: `EEXIST` is OK).
    pub(crate) fn tc_ensure_clsact(&mut self, ifindex: u32) -> io::Result<()> {
        let header = TcMsg {
            tcm_family: 0,
            tcm_pad1: 0,
            tcm_pad2: 0,
            tcm_ifindex: ifindex as i32,
            tcm_handle: TC_H_CLSACT_HANDLE,
            tcm_parent: TC_H_CLSACT_PARENT,
            tcm_info: 0,
        };
        let attrs = [(TCA_KIND, Attr::Str("clsact".to_owned()))];
        match self.request(
            RTM_NEWQDISC,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_EXCL | NLM_F_CREATE,
            pod_bytes(&header),
            &attrs,
        ) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Attach (`create = true`) or atomically replace (`create = false`) a `cls_bpf`
    /// direct-action filter on `ifindex` under `clsact` ingress/egress.
    /// Returns the kernel-assigned `(priority, handle)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn tc_attach_bpf(
        &mut self,
        ifindex: u32,
        egress: bool,
        prog_fd: std::os::fd::RawFd,
        name: &str,
        priority: u16,
        handle: u32,
        create: bool,
    ) -> io::Result<(u16, u32)> {
        if create {
            self.tc_ensure_clsact(ifindex)?;
        }
        let parent = if egress {
            TC_H_MIN_EGRESS
        } else {
            TC_H_MIN_INGRESS
        };
        let header = TcMsg {
            tcm_family: 0,
            tcm_pad1: 0,
            tcm_pad2: 0,
            tcm_ifindex: ifindex as i32,
            tcm_handle: handle,
            tcm_parent: parent,
            tcm_info: (u32::from(priority) << 16) | u32::from(ETH_P_ALL.to_be()),
        };
        let options = vec![
            (TCA_BPF_FD, Attr::U32(prog_fd as u32)),
            (TCA_BPF_NAME, Attr::Str(name.to_owned())),
            (TCA_BPF_FLAGS, Attr::U32(TCA_BPF_FLAG_ACT_DIRECT)),
        ];
        let attrs = [
            (TCA_KIND, Attr::Str("bpf".to_owned())),
            (TCA_OPTIONS | NLA_F_NESTED, Attr::Nested(options)),
        ];
        let mut flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_ECHO;
        if create {
            flags |= NLM_F_CREATE | NLM_F_EXCL;
        }

        self.seq += 1;
        let seq = self.seq;
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&RTM_NEWTFILTER.to_ne_bytes());
        buf.extend_from_slice(&flags.to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(pod_bytes(&header));
        for (ty, attr) in &attrs {
            put_attr(&mut buf, *ty, attr);
        }
        let len = buf.len() as u32;
        buf[0..4].copy_from_slice(&len.to_ne_bytes());
        self.send_datagram(&buf)?;

        let mut resp = vec![0u8; 4096];
        let mut assigned: Option<(u16, u32)> = None;
        loop {
            let n = self.recv_one(&mut resp)?;
            let mut off = 0usize;
            while off + 16 <= n {
                let hlen = u32::from_ne_bytes(resp[off..off + 4].try_into().unwrap()) as usize;
                let htype = u16::from_ne_bytes(resp[off + 4..off + 6].try_into().unwrap());
                let hseq = u32::from_ne_bytes(resp[off + 8..off + 12].try_into().unwrap());
                if hlen < 16 || off + hlen > n {
                    return Err(invalid_data("malformed netlink message header"));
                }
                if hseq == seq {
                    match htype {
                        RTM_NEWTFILTER if hlen >= 16 + std::mem::size_of::<TcMsg>() => {
                            let body = &resp[off + 16..off + hlen];
                            let tcm_handle = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                            let tcm_info = u32::from_ne_bytes(body[16..20].try_into().unwrap());
                            let prio = (tcm_info >> 16) as u16;
                            assigned = Some((prio, tcm_handle));
                        }
                        NLMSG_ERROR => {
                            if hlen < 20 {
                                return Err(invalid_data("short NLMSG_ERROR"));
                            }
                            let err = i32::from_ne_bytes(
                                resp[off + 16..off + 20].try_into().unwrap(),
                            );
                            if err != 0 {
                                return Err(io::Error::from_raw_os_error(-err));
                            }
                            return assigned.ok_or_else(|| {
                                io::Error::other("RTM_NEWTFILTER ACK without echo reply")
                            });
                        }
                        _ => {}
                    }
                }
                off += align(hlen);
            }
        }
    }

    /// Delete one `cls_bpf` filter previously installed via [`Self::tc_attach_bpf`].
    pub(crate) fn tc_detach_bpf(
        &mut self,
        ifindex: u32,
        egress: bool,
        priority: u16,
        handle: u32,
    ) -> io::Result<()> {
        let parent = if egress {
            TC_H_MIN_EGRESS
        } else {
            TC_H_MIN_INGRESS
        };
        let header = TcMsg {
            tcm_family: 0,
            tcm_pad1: 0,
            tcm_pad2: 0,
            tcm_ifindex: ifindex as i32,
            tcm_handle: handle,
            tcm_parent: parent,
            tcm_info: (u32::from(priority) << 16) | u32::from(ETH_P_ALL.to_be()),
        };
        match self.request(RTM_DELTFILTER, NLM_F_REQUEST | NLM_F_ACK, pod_bytes(&header), &[]) {
            Ok(()) => Ok(()),
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOENT | libc::ENODEV | libc::EINVAL)
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Dump `clsact` filters on `(ifindex, egress)` and return `(priority, handle, opt_bpf_prog_id)`.
    fn tc_dump_bpf_filters(
        &mut self,
        ifindex: u32,
        egress: bool,
    ) -> io::Result<Vec<(u16, u32, Option<u32>)>> {
        let parent = if egress {
            TC_H_MIN_EGRESS
        } else {
            TC_H_MIN_INGRESS
        };
        let header = TcMsg {
            tcm_family: 0,
            tcm_pad1: 0,
            tcm_pad2: 0,
            tcm_ifindex: ifindex as i32,
            tcm_handle: 0,
            tcm_parent: parent,
            tcm_info: 0,
        };
        self.seq += 1;
        let seq = self.seq;
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&RTM_GETTFILTER.to_ne_bytes());
        buf.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(pod_bytes(&header));
        let len = buf.len() as u32;
        buf[0..4].copy_from_slice(&len.to_ne_bytes());
        self.send_datagram(&buf)?;

        let mut resp = vec![0u8; 8192];
        let mut filters = Vec::new();
        loop {
            let n = self.recv_one(&mut resp)?;
            let mut off = 0usize;
            while off + 16 <= n {
                let hlen = u32::from_ne_bytes(resp[off..off + 4].try_into().unwrap()) as usize;
                let htype = u16::from_ne_bytes(resp[off + 4..off + 6].try_into().unwrap());
                let hseq = u32::from_ne_bytes(resp[off + 8..off + 12].try_into().unwrap());
                if hlen < 16 || off + hlen > n {
                    return Err(invalid_data("malformed netlink message header"));
                }
                if hseq != seq {
                    off += align(hlen);
                    continue;
                }
                match htype {
                    NLMSG_DONE => return Ok(filters),
                    NLMSG_ERROR => {
                        if hlen < 20 {
                            return Err(invalid_data("short NLMSG_ERROR"));
                        }
                        let err =
                            i32::from_ne_bytes(resp[off + 16..off + 20].try_into().unwrap());
                        if err == 0 {
                            return Ok(filters);
                        }
                        if err == -libc::ENOENT || err == -libc::EINVAL {
                            return Ok(filters);
                        }
                        return Err(io::Error::from_raw_os_error(-err));
                    }
                    RTM_NEWTFILTER if hlen >= 16 + std::mem::size_of::<TcMsg>() => {
                        let body = &resp[off + 16..off + hlen];
                        let tcm_handle = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                        let tcm_info = u32::from_ne_bytes(body[16..20].try_into().unwrap());
                        let prio = (tcm_info >> 16) as u16;
                        let mut prog_id = None;
                        let attrs_bytes = &body[std::mem::size_of::<TcMsg>()..];
                        let _ = for_each_attr(attrs_bytes, |rta_type, payload| {
                            if rta_type == TCA_OPTIONS {
                                let _ = for_each_attr(payload, |opt_ty, opt_val| {
                                    if opt_ty == TCA_BPF_ID && opt_val.len() == 4 {
                                        prog_id =
                                            Some(u32::from_ne_bytes(opt_val.try_into().unwrap()));
                                    }
                                    Ok(())
                                });
                            }
                            Ok(())
                        });
                        filters.push((prio, tcm_handle, prog_id));
                    }
                    _ => {}
                }
                off += align(hlen);
            }
        }
    }

    pub(crate) fn tc_has_bpf_filter(
        &mut self,
        ifindex: u32,
        egress: bool,
        priority: u16,
        handle: u32,
    ) -> io::Result<bool> {
        Ok(self
            .tc_dump_bpf_filters(ifindex, egress)?
            .into_iter()
            .any(|(p, h, _)| p == priority && h == handle))
    }

    pub(crate) fn tc_has_bpf_prog_id(
        &mut self,
        ifindex: u32,
        egress: bool,
        expected_prog_id: u32,
    ) -> io::Result<bool> {
        Ok(self
            .tc_dump_bpf_filters(ifindex, egress)?
            .into_iter()
            .any(|(_, _, id)| id == Some(expected_prog_id)))
    }
}

#[cfg(all(test, feature = "legacy-tc"))]
mod tests;

#[cfg(test)]
mod tun_tests;

#[cfg(test)]
pub(crate) mod eintr {
    use super::*;
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    use std::{
        os::unix::net::UnixDatagram,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };

    static HITS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn hit(_: libc::c_int) {
        HITS.fetch_add(1, Ordering::Relaxed);
    }
    struct Restore(SigAction);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the only sender has joined before restoring the child's original action.
            unsafe { sigaction(Signal::SIGUSR2, &self.0) }.unwrap();
        }
    }

    // Each caller runs alone in its own exact-test child process.
    pub(crate) fn interrupt<T>(op: impl FnOnce() -> T, release: impl FnOnce() + Send) -> T {
        let action = SigAction::new(SigHandler::Handler(hit), SaFlags::empty(), SigSet::empty());
        // SAFETY: the child has exclusive use of SIGUSR2 and the handler only increments an atomic.
        let (_restore, tid) = unsafe {
            (
                Restore(sigaction(Signal::SIGUSR2, &action).unwrap()),
                // pthread_t is a pointer on musl and an integer on glibc.
                libc::pthread_self() as usize,
            )
        };
        HITS.store(0, Ordering::Relaxed);
        thread::scope(|threads| {
            threads.spawn(move || {
                for _ in 0..50 {
                    thread::sleep(Duration::from_millis(5));
                    // SAFETY: the scoped sender joins before the target test thread can exit.
                    assert_eq!(
                        unsafe { libc::pthread_kill(tid as libc::pthread_t, libc::SIGUSR2) },
                        0
                    );
                    if HITS.load(Ordering::Relaxed) >= 2 {
                        break;
                    }
                }
                release();
            });
            op()
        })
    }

    pub(crate) fn pair() -> (UnixDatagram, UnixDatagram) {
        let (tx, rx) = UnixDatagram::pair().unwrap();
        tx.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (tx, rx)
    }

    #[test]
    fn blocking_send_retries_interrupted_call() {
        const TEST: &str = "netlink::eintr::blocking_send_retries_interrupted_call";
        if crate::test_support::run_exact_in_child("HONK_TEST_NL_EINTR", TEST) {
            return;
        }
        let (tx, rx) = pair();
        nix::sys::socket::setsockopt(&tx, nix::sys::socket::sockopt::SndBuf, &4096).unwrap();
        tx.set_nonblocking(true).unwrap();
        let data = [1; 512];
        while tx.send(&data).is_ok() {}
        tx.set_nonblocking(false).unwrap();
        let nl = NlSock {
            fd: tx.into(),
            seq: 0,
        };
        let result = interrupt(
            || nl.send_datagram(&data),
            || {
                rx.set_nonblocking(true).unwrap();
                while rx.recv(&mut [0; 512]).is_ok() {}
            },
        );
        assert!(HITS.load(Ordering::Relaxed) > 0);
        result.expect("interrupted send must complete");
    }
}
