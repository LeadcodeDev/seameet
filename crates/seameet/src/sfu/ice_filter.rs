use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub(crate) const MAX_REMOTE_CANDIDATES: usize = 32;

pub(crate) fn remote_candidate_allowed(ip: IpAddr, allow_private: bool) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4_allowed(v4, allow_private),
        IpAddr::V6(v6) => v6_allowed(v6, allow_private),
    }
}

fn v4_allowed(ip: Ipv4Addr, allow_private: bool) -> bool {
    if ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.octets()[0] == 0
    {
        return false;
    }
    allow_private || !ip.is_private()
}

fn v6_allowed(ip: Ipv6Addr, allow_private: bool) -> bool {
    let first = ip.segments()[0];
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || first & 0xffc0 == 0xfe80 {
        return false;
    }
    allow_private || first & 0xfe00 != 0xfc00
}
