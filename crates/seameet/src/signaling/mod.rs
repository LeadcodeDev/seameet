//! Signaling layer for the SeaMeet real-time communication framework.
//!
//! Provides transport-agnostic signaling for SDP offer/answer exchange,
//! ICE candidate forwarding, and room management.
//!
//! The wire messages ([`message`]) are always available. The WebSocket
//! client needs `tungstenite`; the engine, transport and listener used by the
//! server need `sfu`.

#[cfg(feature = "sfu")]
pub mod engine;
pub mod message;
pub mod traits;
#[cfg(feature = "sfu")]
pub mod transport;

#[cfg(all(test, feature = "sfu"))]
mod room_server;
#[cfg(feature = "tungstenite")]
pub mod ws;
#[cfg(feature = "sfu")]
pub mod ws_listener;

pub use message::SdpMessage;
pub use traits::SignalingBackend;

#[cfg(feature = "tungstenite")]
pub use ws::{WsSignaling, WsSignalingConfig};

#[cfg(all(test, feature = "sfu"))]
mod tests {
    use super::*;
    use crate::domain::ParticipantId;
    use std::time::Duration;

    #[cfg(feature = "tungstenite")]
    use room_server::RoomServer;
    #[cfg(feature = "tungstenite")]
    use ws::WsSignaling;

    /// Starts a local room server and returns the `ws://` URL.
    #[cfg(feature = "tungstenite")]
    async fn start_server() -> String {
        let server = RoomServer::bind("127.0.0.1:0").await.expect("bind");
        let addr = server.local_addr().expect("local_addr");
        server.run();
        format!("ws://{addr}")
    }

    /// Helper: receive the next SdpMessage, skipping Ready, Join, PeerJoined, and RoomStatus control messages.
    #[cfg(feature = "tungstenite")]
    async fn recv_skip_control(ws: &mut WsSignaling) -> SdpMessage {
        loop {
            let msg = ws.recv().await.expect("recv");
            if matches!(
                msg,
                SdpMessage::Ready { .. }
                    | SdpMessage::Join { .. }
                    | SdpMessage::PeerJoined { .. }
                    | SdpMessage::RoomStatus { .. }
            ) {
                continue;
            }
            return msg;
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_ws_connect() {
        let url = start_server().await;
        let ws = WsSignaling::connect(&url).await;
        assert!(ws.is_ok());
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_offer_answer_exchange() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let mut a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "room-1".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join");

        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "room-1".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        tokio::time::sleep(Duration::from_millis(50)).await;

        a.send(SdpMessage::Offer {
            from: id_a,
            to: Some(id_b),
            room_id: "room-1".into(),
            sdp: "offer-sdp".into(),
        })
        .await
        .expect("A send offer");

        let msg = recv_skip_control(&mut b).await;
        match msg {
            SdpMessage::Offer { from, sdp, .. } => {
                assert_eq!(from, id_a);
                assert_eq!(sdp, "offer-sdp");
            }
            other => panic!("expected Offer, got {other:?}"),
        }

        b.send(SdpMessage::Answer {
            from: id_b,
            to: id_a,
            room_id: "room-1".into(),
            sdp: "answer-sdp".into(),
        })
        .await
        .expect("B send answer");

        let msg = recv_skip_control(&mut a).await;
        match msg {
            SdpMessage::Answer { from, sdp, .. } => {
                assert_eq!(from, id_b);
                assert_eq!(sdp, "answer-sdp");
            }
            other => panic!("expected Answer, got {other:?}"),
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_ice_candidate_forward() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "room-ice".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join");
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "room-ice".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        tokio::time::sleep(Duration::from_millis(50)).await;

        a.send(SdpMessage::IceCandidate {
            from: id_a,
            to: id_b,
            room_id: "room-ice".into(),
            candidate: "candidate:1 1 udp 2130706431 10.0.0.1 5000 typ host".into(),
            sdp_mid: Some("0".into()),
            sdp_mline_index: Some(0),
        })
        .await
        .expect("A send ICE");

        let msg = recv_skip_control(&mut b).await;
        match msg {
            SdpMessage::IceCandidate {
                from, candidate, ..
            } => {
                assert_eq!(from, id_a);
                assert!(candidate.contains("host"));
            }
            other => panic!("expected IceCandidate, got {other:?}"),
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_auto_leave_on_disconnect() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "room-leave".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join");
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "room-leave".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        tokio::time::sleep(Duration::from_millis(50)).await;

        a.close().await.expect("A close");
        drop(a);

        // After disconnect, B receives a RoomStatus without A (replaces PeerLeft).
        // Skip any earlier RoomStatus messages from the join phase.
        let msg = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let msg = b.recv().await.expect("recv");
                if let SdpMessage::RoomStatus {
                    room_id,
                    participants,
                    ..
                } = &msg
                {
                    if room_id == "room-leave" && !participants.iter().any(|p| p.id == id_a) {
                        return msg;
                    }
                }
            }
        })
        .await
        .expect("timeout waiting for room_status without A");

        match msg {
            SdpMessage::RoomStatus {
                room_id,
                participants,
                ..
            } => {
                assert_eq!(room_id, "room-leave");
                assert!(
                    participants.iter().any(|p| p.id == id_b),
                    "B should still be in room_status"
                );
            }
            other => panic!("expected RoomStatus, got {other:?}"),
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_reconnection_backoff() {
        use std::time::Instant;
        use ws::WsSignalingConfig;

        let config = WsSignalingConfig {
            recv_timeout: Duration::from_secs(5),
            max_reconnect_attempts: 2,
            base_backoff: Duration::from_millis(100),
        };

        let start = Instant::now();
        let result = WsSignaling::connect_with_config("ws://127.0.0.1:1", config).await;
        let elapsed = start.elapsed();

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("failed to connect after 2 attempts"));

        assert!(
            elapsed >= Duration::from_millis(250),
            "expected backoff delays, elapsed: {elapsed:?}"
        );
    }

    // ── New multi-room tests ────────────────────────────────────────────

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_second_join_on_connection_is_rejected() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let mut a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "alpha".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join alpha");
        a.send(SdpMessage::Join {
            participant: id_b,
            room_id: "beta".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join beta");

        let rejected = loop {
            match tokio::time::timeout(Duration::from_secs(2), a.recv()).await {
                Ok(Ok(SdpMessage::Error { code, .. })) => break code,
                Ok(Ok(_)) => continue,
                other => panic!("expected Error, got {other:?}"),
            }
        };
        assert_eq!(rejected, 409);

        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "beta".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join beta");

        let participants = loop {
            match tokio::time::timeout(Duration::from_secs(2), b.recv()).await {
                Ok(Ok(SdpMessage::RoomStatus { participants, .. })) => break participants,
                Ok(Ok(_)) => continue,
                other => panic!("expected RoomStatus, got {other:?}"),
            }
        };
        let ids: Vec<_> = participants.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![id_b]);
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_disconnect_leaves_room() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        for (ws, id) in [(&b, id_b), (&a, id_a)] {
            ws.send(SdpMessage::Join {
                participant: id,
                room_id: "r1".into(),
                display_name: None,
                token: None,
            })
            .await
            .expect("join");
        }

        loop {
            match tokio::time::timeout(Duration::from_secs(2), b.recv()).await {
                Ok(Ok(SdpMessage::RoomStatus { participants, .. }))
                    if participants.iter().any(|p| p.id == id_a) =>
                {
                    break
                }
                Ok(Ok(_)) => continue,
                other => panic!("expected RoomStatus with A, got {other:?}"),
            }
        }

        a.close().await.expect("A close");
        drop(a);

        let remaining = loop {
            match tokio::time::timeout(Duration::from_secs(2), b.recv()).await {
                Ok(Ok(SdpMessage::RoomStatus { participants, .. })) => break participants,
                Ok(Ok(_)) => continue,
                other => panic!("expected RoomStatus without A, got {other:?}"),
            }
        };
        let ids: Vec<_> = remaining.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![id_b]);
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_initiator_flag() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let mut a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        // A joins first → should be initiator.
        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "init-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join");

        let msg = a.recv().await.expect("A recv ready");
        match msg {
            SdpMessage::Ready {
                room_id, initiator, ..
            } => {
                assert_eq!(room_id, "init-room");
                assert!(initiator, "first joiner should be initiator");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // B joins second → should NOT be initiator.
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "init-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        let msg = b.recv().await.expect("B recv ready");
        match msg {
            SdpMessage::Ready {
                room_id, initiator, ..
            } => {
                assert_eq!(room_id, "init-room");
                assert!(!initiator, "second joiner should not be initiator");
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_room_id_routing() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();
        let id_c = ParticipantId::random();

        let a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");
        let mut c = WsSignaling::connect(&url).await.expect("connect C");

        // A and B in room "alpha". A and C in room "beta".
        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "alpha".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join alpha");
        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "beta".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join beta");
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "alpha".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join alpha");
        c.send(SdpMessage::Join {
            participant: id_c,
            room_id: "beta".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("C join beta");

        tokio::time::sleep(Duration::from_millis(100)).await;

        // A sends an offer in "alpha" to B.
        a.send(SdpMessage::Offer {
            from: id_a,
            to: Some(id_b),
            room_id: "alpha".into(),
            sdp: "offer-for-b".into(),
        })
        .await
        .expect("A offer in alpha");

        // B should receive it.
        let msg = recv_skip_control(&mut b).await;
        match msg {
            SdpMessage::Offer { sdp, .. } => {
                assert_eq!(sdp, "offer-for-b");
            }
            other => panic!("expected Offer for B, got {other:?}"),
        }

        // C should NOT receive it (different room, different target).
        // Drain C's pending messages — should only be Ready/Join, no Offer.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut saw_offer = false;
        loop {
            match tokio::time::timeout(Duration::from_millis(100), c.recv()).await {
                Ok(Ok(SdpMessage::Offer { .. })) => {
                    saw_offer = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(!saw_offer, "C should not receive offers from room alpha");
    }

    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_screen_share_routing() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        let a = WsSignaling::connect(&url).await.expect("connect A");
        let mut b = WsSignaling::connect(&url).await.expect("connect B");

        a.send(SdpMessage::Join {
            participant: id_a,
            room_id: "screen-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A join");
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "screen-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        tokio::time::sleep(Duration::from_millis(50)).await;

        a.send(SdpMessage::ScreenShareStarted {
            from: id_a,
            room_id: "screen-room".into(),
            track_id: 99,
        })
        .await
        .expect("A screen share");

        let msg = recv_skip_control(&mut b).await;
        match msg {
            SdpMessage::ScreenShareStarted { from, track_id, .. } => {
                assert_eq!(from, id_a);
                assert_eq!(track_id, 99);
            }
            other => panic!("expected ScreenShareStarted, got {other:?}"),
        }
    }

    /// Starts a server that requires E2EE with a short (200ms) deadline so
    /// the test runs quickly. Returns the `ws://` URL.
    #[cfg(feature = "tungstenite")]
    async fn start_e2ee_server(timeout: Duration) -> String {
        let server = RoomServer::bind("127.0.0.1:0")
            .await
            .expect("bind")
            .require_e2ee(true)
            .with_e2ee_join_timeout(timeout);
        let addr = server.local_addr().expect("local_addr");
        server.run();
        format!("ws://{addr}")
    }

    /// A peer that joins but never publishes its E2EE public key must be
    /// disconnected with a 403 `e2ee_required` error.
    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_e2ee_required_timeout_disconnects() {
        let url = start_e2ee_server(Duration::from_millis(200)).await;
        let id = ParticipantId::random();

        let mut ws = WsSignaling::connect(&url).await.expect("connect");
        ws.send(SdpMessage::Join {
            participant: id,
            room_id: "e2ee-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("join");

        // Wait past the deadline. Expect an Error message from the server.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        let mut got_error = false;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, ws.recv()).await {
                Ok(Ok(SdpMessage::Error { code, message })) => {
                    assert_eq!(code, 403);
                    assert_eq!(message, "e2ee_required");
                    got_error = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) => break,
                Err(_) => break,
            }
        }
        assert!(got_error, "expected 403 e2ee_required before deadline");
    }

    /// Same participant reconnecting with a fresh WebSocket must not be
    /// removed from the room by the original connection's cleanup path.
    /// This is the M3 invariant: identity survives a transient WS drop.
    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_reconnect_preserves_room_membership() {
        let url = start_server().await;
        let id_a = ParticipantId::random();
        let id_b = ParticipantId::random();

        // Peer B joins and stays connected to observe A's reconnect.
        let mut b = WsSignaling::connect(&url).await.expect("connect B");
        b.send(SdpMessage::Join {
            participant: id_b,
            room_id: "reconnect-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("B join");

        // First A connection.
        let a1 = WsSignaling::connect(&url).await.expect("connect A1");
        a1.send(SdpMessage::Join {
            participant: id_a,
            room_id: "reconnect-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A1 join");

        // Wait until B has observed A in the room before swapping connections.
        let saw_a = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = b.recv().await.expect("recv on B");
                if let SdpMessage::RoomStatus {
                    room_id,
                    participants,
                    ..
                } = &msg
                {
                    if room_id == "reconnect-room"
                        && participants.iter().any(|p| p.id == id_a)
                    {
                        return true;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for B to see A1 join");
        assert!(saw_a);

        // Second A connection arrives before A1 closes — common during a
        // brief network blip on mobile.
        let a2 = WsSignaling::connect(&url).await.expect("connect A2");
        a2.send(SdpMessage::Join {
            participant: id_a,
            room_id: "reconnect-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("A2 join");

        tokio::time::sleep(Duration::from_millis(50)).await;

        // Now drop the original connection. Its cleanup must detect that a
        // newer generation has taken over and skip removing A from the room.
        a1.close().await.expect("A1 close");
        drop(a1);

        // After A1's stale cleanup has had time to run, every subsequent
        // RoomStatus that B receives MUST still contain A. We watch a
        // window of ~500ms after the drop.
        let result: Result<Result<(), &'static str>, _> =
            tokio::time::timeout(Duration::from_millis(500), async {
                loop {
                    let msg = b.recv().await.expect("recv on B");
                    if let SdpMessage::RoomStatus {
                        room_id,
                        participants,
                        ..
                    } = &msg
                    {
                        if room_id == "reconnect-room"
                            && !participants.iter().any(|p| p.id == id_a)
                        {
                            return Err("A was removed from room after A1 closed");
                        }
                    }
                }
            })
            .await;

        if let Ok(Err(e)) = result {
            panic!("{e}");
        }
        // `Err(timeout)` means we observed no "A missing" snapshot in the
        // window — that's the success case.

        // A2 should still be functional — send a message to verify.
        a2.send(SdpMessage::Offer {
            from: id_a,
            to: None,
            room_id: "reconnect-room".into(),
            sdp: "v=0\r\n".into(),
        })
        .await
        .expect("A2 still writable after A1 cleanup");
    }

    /// A peer that publishes its E2EE public key inside the deadline keeps
    /// the connection alive past it.
    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_e2ee_required_handshake_disarms_timer() {
        let url = start_e2ee_server(Duration::from_millis(200)).await;
        let id = ParticipantId::random();

        let mut ws = WsSignaling::connect(&url).await.expect("connect");
        ws.send(SdpMessage::Join {
            participant: id,
            room_id: "e2ee-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("join");

        ws.send(SdpMessage::E2eePublicKey {
            from: id,
            room_id: "e2ee-room".into(),
            public_key: format!("B{}=", "A".repeat(86)),
            identity_key: None,
            signature: None,
        })
        .await
        .expect("e2ee public key");

        // Past the deadline, no Error should arrive.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let res = tokio::time::timeout(Duration::from_millis(50), ws.recv()).await;
        match res {
            Ok(Ok(SdpMessage::Error { message, .. })) if message == "e2ee_required" => {
                panic!("connection was killed despite publishing e2ee_public_key");
            }
            _ => {}
        }
    }

    /// A malformed key does not satisfy `require_e2ee`.
    #[cfg(feature = "tungstenite")]
    #[tokio::test]
    async fn test_e2ee_required_ignores_malformed_key() {
        let url = start_e2ee_server(Duration::from_millis(200)).await;
        let id = ParticipantId::random();

        let mut ws = WsSignaling::connect(&url).await.expect("connect");
        ws.send(SdpMessage::Join {
            participant: id,
            room_id: "e2ee-room".into(),
            display_name: None,
            token: None,
        })
        .await
        .expect("join");
        ws.send(SdpMessage::E2eePublicKey {
            from: id,
            room_id: "e2ee-room".into(),
            public_key: "test-pubkey".into(),
            identity_key: None,
            signature: None,
        })
        .await
        .expect("e2ee public key");

        let killed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(SdpMessage::Error { message, .. }) if message == "e2ee_required" => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(killed, "a malformed key must not disarm the deadline");
    }
}
