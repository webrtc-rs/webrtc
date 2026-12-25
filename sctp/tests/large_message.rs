//! Unit tests of this crate use a much larger send queue, so this has to be an integration test.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::net::UdpSocket;
use webrtc_sctp::association::{Association, Config};
use webrtc_sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;

async fn association_pair() -> (Association, Association) {
    let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    a.connect(b.local_addr().unwrap()).await.unwrap();
    b.connect(a.local_addr().unwrap()).await.unwrap();
    let config = |conn: UdpSocket, name: &str| Config {
        net_conn: Arc::new(conn),
        max_receive_buffer_size: 0,
        max_message_size: u32::MAX,
        mtu: 0,
        name: name.to_owned(),
        local_port: 5000,
        remote_port: 5000,
    };
    let (client, server) = tokio::join!(
        Association::client(config(a, "client")),
        Association::server(config(b, "server")),
    );
    (client.unwrap(), server.unwrap())
}

/// A message larger than the send queue (128 KiB) goes out on an association with no other traffic.
#[tokio::test]
async fn test_message_larger_than_send_queue() {
    const PPI: PayloadProtocolIdentifier = PayloadProtocolIdentifier::Binary;

    for unordered in [false, true] {
        for len in [128 * 1024, 128 * 1024 + 1, 512 * 1024] {
            let (client, server) = association_pair().await;
            let message: Bytes = (0..len).map(|i| (i % 251) as u8).collect();

            tokio::time::timeout(Duration::from_secs(10), async {
                let tx = client.open_stream(1, PPI).await.unwrap();
                tx.set_reliability_params(
                    unordered,
                    webrtc_sctp::stream::ReliabilityType::Reliable,
                    0,
                );
                let receive = async {
                    let rx = server.accept_stream().await.unwrap();
                    let mut buf = vec![0u8; len];
                    let (n, _) = rx.read_sctp(&mut buf).await.unwrap();
                    buf.truncate(n);
                    buf
                };
                let (sent, received) = tokio::join!(tx.write_sctp(&message, PPI), receive);
                assert_eq!(sent.unwrap(), len);
                assert!(received == message, "the message changed on the way");
            })
            .await
            .unwrap_or_else(|_| panic!("{len} bytes, unordered: {unordered}: timed out"));

            let _ = tokio::join!(client.close(), server.close());
        }
    }
}
