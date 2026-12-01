use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use str0m::Candidate;

pub(crate) const MAX_REMOTE_CANDIDATES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Accepted,
    Refused,
    CapReached,
}

pub(crate) fn admit(
    addr: SocketAddr,
    allow_private: bool,
    seen: &mut HashSet<SocketAddr>,
) -> Admission {
    if !remote_candidate_allowed(addr.ip(), allow_private) {
        return Admission::Refused;
    }
    if seen.contains(&addr) {
        return Admission::Accepted;
    }
    if seen.len() >= MAX_REMOTE_CANDIDATES {
        return Admission::CapReached;
    }
    seen.insert(addr);
    Admission::Accepted
}

pub(crate) fn filter_sdp_candidates(
    sdp: &str,
    allow_private: bool,
    seen: &mut HashSet<SocketAddr>,
) -> (String, usize) {
    let mut out = String::with_capacity(sdp.len());
    let mut dropped = 0;
    for line in sdp.split_inclusive('\n') {
        let keep = match line.trim_end().strip_prefix("a=") {
            Some(attr) if attr.starts_with("candidate:") => Candidate::from_sdp_string(attr)
                .is_ok_and(|c| admit(c.addr(), allow_private, seen) == Admission::Accepted),
            _ => true,
        };
        if keep {
            out.push_str(line);
        } else {
            dropped += 1;
        }
    }
    (out, dropped)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_loopback_and_link_local_candidates_are_dropped() {
        let sdp = "v=0\r\n\
            a=candidate:1 1 udp 2130706431 127.0.0.1 6379 typ host\r\n\
            a=candidate:2 1 udp 2130706431 169.254.169.254 80 typ host\r\n\
            a=candidate:3 1 udp 2130706431 [::1] 5000 typ host\r\n\
            a=candidate:4 1 udp 2130706431 198.51.100.7 5000 typ host\r\n\
            a=end-of-candidates\r\n";
        let mut seen = HashSet::new();
        let (out, dropped) = filter_sdp_candidates(sdp, false, &mut seen);
        assert_eq!(
            out,
            "v=0\r\n\
            a=candidate:4 1 udp 2130706431 198.51.100.7 5000 typ host\r\n\
            a=end-of-candidates\r\n"
        );
        assert_eq!(dropped, 3);
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn known_candidates_do_not_consume_the_cap() {
        let mut seen = HashSet::new();
        let addr: SocketAddr = "198.51.100.7:5000".parse().unwrap();
        for _ in 0..MAX_REMOTE_CANDIDATES * 2 {
            assert_eq!(admit(addr, false, &mut seen), Admission::Accepted);
        }
        assert_eq!(seen.len(), 1);
    }
}
