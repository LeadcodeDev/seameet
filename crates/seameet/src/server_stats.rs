#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerStats {
    pub rooms: usize,
    pub participants: usize,
    pub packets_received: u64,
    pub packets_forwarded: u64,
    pub packets_dropped: u64,
    pub recording_packets_dropped: u64,
    pub send_errors: u64,
    /// Forwarded packets a receiver discarded because it had no free media
    /// slot for their source, or no outgoing stream for the slot. It grows
    /// while a client does not answer `request_renegotiation`.
    pub packets_unrouted: u64,
    /// Datagrams refused because they came from a new source address of a
    /// participant that already had its maximum number of UDP routes.
    pub route_refusals: u64,
    /// Datagrams dropped because the participant's media task already had `UDP_INFLIGHT_CAP` datagrams waiting.
    pub datagrams_dropped: u64,
}
