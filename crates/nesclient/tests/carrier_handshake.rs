//! The client-to-hub message path, on real connections.
//!
//! Input events and control messages travel the same way: the hub opens a bidi
//! stream on the carrier's own connection and announces what it is, the client
//! accepts it and writes framed messages back. Both stopped working at once
//! after media was split onto one connection per carrier and iroh moved from
//! 1.1 to 1.2 -- two changes in the same window, so this pins the mechanism
//! itself rather than either suspicion.
//!
//! Nothing here is a mock: two real endpoints, a real dial, real streams.

use iroh::endpoint::presets;
use nesprotocol::{ALPN_INPUT, BIDI_INPUT, MSG_INPUT_BATCH, STREAM_VERSION, encode_frame};

/// Read one framed message the way the hub does.
async fn read_frame(recv: &mut iroh::endpoint::RecvStream) -> Option<(u8, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.ok()?;
    let frame_len = u32::from_le_bytes(len_buf) as usize;
    if !(3..=65536).contains(&frame_len) {
        return None;
    }
    let mut frame = vec![0u8; frame_len];
    recv.read_exact(&mut frame).await.ok()?;
    Some((frame[0], frame[3..].to_vec()))
}

#[tokio::test]
async fn a_client_can_send_framed_messages_back_on_a_carrier_connection() {
    let hub = iroh::Endpoint::builder(presets::N0)
        .alpns(vec![ALPN_INPUT.to_vec()])
        .relay_mode(iroh::endpoint::RelayMode::Disabled)
        .bind()
        .await
        .expect("hub endpoint");
    let hub_addr = hub.addr();

    // Hub: accept, open the bidi, announce it, then read what comes back.
    let hub_task = tokio::spawn(async move {
        let incoming = hub.accept().await.expect("incoming");
        let conn = incoming.await.expect("connection");
        let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
        send.write_all(&[BIDI_INPUT, STREAM_VERSION])
            .await
            .expect("announce");
        let _ = send.finish();
        read_frame(&mut recv).await
    });

    let client = iroh::Endpoint::builder(presets::N0)
        .relay_mode(iroh::endpoint::RelayMode::Disabled)
        .bind()
        .await
        .expect("client endpoint");
    let conn = client
        .connect(hub_addr, ALPN_INPUT)
        .await
        .expect("dial the hub");

    let (mut send, mut recv) = conn.accept_bi().await.expect("accept_bi");
    let mut hdr = [0u8; 2];
    recv.read_exact(&mut hdr)
        .await
        .expect("read the announcement");
    assert_eq!(hdr[0], BIDI_INPUT, "wrong stream type announced");

    let mut buf = Vec::new();
    encode_frame(&mut buf, MSG_INPUT_BATCH, 0, &[1, 2, 3]);
    send.write_all(&buf).await.expect("write a frame");

    let got = tokio::time::timeout(std::time::Duration::from_secs(10), hub_task)
        .await
        .expect("the hub never finished reading")
        .expect("hub task panicked");

    let (msg_type, payload) = got.expect("the hub read nothing at all");
    assert_eq!(msg_type, MSG_INPUT_BATCH);
    assert_eq!(payload, vec![1, 2, 3]);
}
