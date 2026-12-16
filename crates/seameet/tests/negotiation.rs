#![cfg(all(feature = "sfu", feature = "tungstenite"))]

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use seameet::{ParticipantId, SdpMessage, SeaMeetServer};
use str0m::media::{Direction, MediaKind};
use str0m::Rtc;
use tokio_tungstenite::tungstenite::Message;

const ROOM: &str = "full";
const MEMBERS: usize = 25;
const TIMEOUT: Duration = Duration::from_secs(10);

fn offer_with_pairs(pairs: usize) -> String {
    let mut rtc = Rtc::new();
    let mut api = rtc.sdp_api();
    for _ in 0..pairs {
        api.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        api.add_media(MediaKind::Video, Direction::SendRecv, None, None);
    }
    let (offer, _pending) = api.apply().expect("offer");
    offer.to_sdp_string()
}

#[tokio::test]
async fn an_offer_for_a_full_room_negotiates_through_the_listener() {
    let server = SeaMeetServer::builder()
        .ws_addr("127.0.0.1:0")
        .udp_port(0)
        .local_only()
        .allow_unauthenticated_joins()
        .max_room_members(MEMBERS)
        .build()
        .await
        .expect("server");
    let addr = server.ws_local_addr().expect("listener");
    let running = tokio::spawn(server.run());

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let pid = ParticipantId::random();
    let send = |msg: &SdpMessage| Message::Text(serde_json::to_string(msg).expect("json"));
    ws.send(send(&SdpMessage::Join {
        participant: pid,
        room_id: ROOM.into(),
        display_name: None,
        token: None,
        protocol: None,
    }))
    .await
    .expect("join");

    let sdp = offer_with_pairs(MEMBERS);
    assert!(sdp.len() > 64 * 1024, "offer is {} bytes", sdp.len());
    ws.send(send(&SdpMessage::Offer {
        from: pid,
        to: None,
        room_id: ROOM.into(),
        sdp,
    }))
    .await
    .expect("offer");

    let answered = tokio::time::timeout(TIMEOUT, async {
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            match serde_json::from_str::<SdpMessage>(&raw) {
                Ok(SdpMessage::Answer { .. }) => return true,
                Ok(SdpMessage::Error { code, message }) => panic!("{code}: {message}"),
                _ => {}
            }
        }
        false
    })
    .await
    .expect("answer in time");
    assert!(answered, "connection closed before the answer");
    running.abort();
}
