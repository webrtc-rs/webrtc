use std::io;
use std::net::SocketAddr;

use super::*;

type Result<T> = std::result::Result<T, util::Error>;

impl From<Error> for util::Error {
    fn from(e: Error) -> Self {
        util::Error::from_std(e)
    }
}

struct DumbConn;

#[async_trait]
impl Conn for DumbConn {
    async fn connect(&self, _addr: SocketAddr) -> Result<()> {
        Err(io::Error::other("Not applicable").into())
    }

    async fn recv(&self, _b: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    async fn recv_from(&self, _buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        Err(io::Error::other("Not applicable").into())
    }

    async fn send(&self, _b: &[u8]) -> Result<usize> {
        Ok(0)
    }

    async fn send_to(&self, _buf: &[u8], _target: SocketAddr) -> Result<usize> {
        Err(io::Error::other("Not applicable").into())
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "Addr Not Available").into())
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

fn create_association_internal(config: Config) -> AssociationInternal {
    let (close_loop_ch_tx, _close_loop_ch_rx) = broadcast::channel(1);
    let (accept_ch_tx, _accept_ch_rx) = mpsc::channel(1);
    let (handshake_completed_ch_tx, _handshake_completed_ch_rx) = mpsc::channel(1);
    let (awake_write_loop_ch_tx, _awake_write_loop_ch_rx) = mpsc::channel(1);
    AssociationInternal::new(
        config,
        close_loop_ch_tx,
        accept_ch_tx,
        handshake_completed_ch_tx,
        Arc::new(awake_write_loop_ch_tx),
    )
}

#[test]
fn test_config_mtu() -> Result<()> {
    // 0 means the default; a nonzero value is used as given and
    // bounds the DATA chunk payload size.
    let a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    assert_eq!(a.mtu, INITIAL_MTU);
    assert_eq!(
        a.max_payload_size,
        INITIAL_MTU - (COMMON_HEADER_SIZE + DATA_CHUNK_HEADER_SIZE)
    );

    let a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 8192,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    assert_eq!(a.mtu, 8192);
    assert_eq!(
        a.max_payload_size,
        8192 - (COMMON_HEADER_SIZE + DATA_CHUNK_HEADER_SIZE)
    );

    Ok(())
}

#[test]
fn test_create_forward_tsn_forward_one_abandoned() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });

    a.cumulative_tsn_ack_point = 9;
    a.advanced_peer_tsn_ack_point = 10;
    a.inflight_queue.push_no_check(ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        tsn: 10,
        stream_identifier: 1,
        stream_sequence_number: 2,
        user_data: Bytes::from_static(b"ABC"),
        nsent: 1,
        abandoned: Arc::new(AtomicBool::new(true)),
        ..Default::default()
    });

    let fwdtsn = a.create_forward_tsn();

    assert_eq!(fwdtsn.new_cumulative_tsn, 10, "should be able to serialize");
    assert_eq!(fwdtsn.streams.len(), 1, "there should be one stream");
    assert_eq!(fwdtsn.streams[0].identifier, 1, "si should be 1");
    assert_eq!(fwdtsn.streams[0].sequence, 2, "ssn should be 2");

    Ok(())
}

#[test]
fn test_create_forward_tsn_forward_two_abandoned_with_the_same_si() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });

    a.cumulative_tsn_ack_point = 9;
    a.advanced_peer_tsn_ack_point = 12;
    a.inflight_queue.push_no_check(ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        tsn: 10,
        stream_identifier: 1,
        stream_sequence_number: 2,
        user_data: Bytes::from_static(b"ABC"),
        nsent: 1,
        abandoned: Arc::new(AtomicBool::new(true)),
        ..Default::default()
    });
    a.inflight_queue.push_no_check(ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        tsn: 11,
        stream_identifier: 1,
        stream_sequence_number: 3,
        user_data: Bytes::from_static(b"DEF"),
        nsent: 1,
        abandoned: Arc::new(AtomicBool::new(true)),
        ..Default::default()
    });
    a.inflight_queue.push_no_check(ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        tsn: 12,
        stream_identifier: 2,
        stream_sequence_number: 1,
        user_data: Bytes::from_static(b"123"),
        nsent: 1,
        abandoned: Arc::new(AtomicBool::new(true)),
        ..Default::default()
    });

    let fwdtsn = a.create_forward_tsn();

    assert_eq!(fwdtsn.new_cumulative_tsn, 12, "should be able to serialize");
    assert_eq!(fwdtsn.streams.len(), 2, "there should be two stream");

    let mut si1ok = false;
    let mut si2ok = false;
    for s in &fwdtsn.streams {
        match s.identifier {
            1 => {
                assert_eq!(3, s.sequence, "ssn should be 3");
                si1ok = true;
            }
            2 => {
                assert_eq!(1, s.sequence, "ssn should be 1");
                si2ok = true;
            }
            _ => panic!("unexpected stream identifier"),
        }
    }
    assert!(si1ok, "si=1 should be present");
    assert!(si2ok, "si=2 should be present");

    Ok(())
}

#[tokio::test]
async fn test_handle_forward_tsn_forward_3unreceived_chunks() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    a.use_forward_tsn = true;

    let prev_tsn = a.peer_last_tsn;

    let fwdtsn = ChunkForwardTsn {
        new_cumulative_tsn: a.peer_last_tsn + 3,
        streams: vec![ChunkForwardTsnStream {
            identifier: 0,
            sequence: 0,
        }],
    };

    let p = a.handle_forward_tsn(&fwdtsn).await?;

    let delayed_ack_triggered = a.delayed_ack_triggered;
    let immediate_ack_triggered = a.immediate_ack_triggered;
    assert_eq!(
        a.peer_last_tsn,
        prev_tsn + 3,
        "peerLastTSN should advance by 3 "
    );
    assert!(delayed_ack_triggered, "delayed sack should be triggered");
    assert!(
        !immediate_ack_triggered,
        "immediate sack should NOT be triggered"
    );
    assert!(p.is_empty(), "should return empty");

    Ok(())
}

#[tokio::test]
async fn test_handle_forward_tsn_forward_1for1_missing() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    a.use_forward_tsn = true;

    let prev_tsn = a.peer_last_tsn;

    // this chunk is blocked by the missing chunk at tsn=1
    a.payload_queue.push(
        ChunkPayloadData {
            beginning_fragment: true,
            ending_fragment: true,
            tsn: a.peer_last_tsn + 2,
            stream_identifier: 0,
            stream_sequence_number: 1,
            user_data: Bytes::from_static(b"ABC"),
            ..Default::default()
        },
        a.peer_last_tsn,
    );

    let fwdtsn = ChunkForwardTsn {
        new_cumulative_tsn: a.peer_last_tsn + 1,
        streams: vec![ChunkForwardTsnStream {
            identifier: 0,
            sequence: 1,
        }],
    };

    let p = a.handle_forward_tsn(&fwdtsn).await?;

    let delayed_ack_triggered = a.delayed_ack_triggered;
    let immediate_ack_triggered = a.immediate_ack_triggered;
    assert_eq!(
        a.peer_last_tsn,
        prev_tsn + 2,
        "peerLastTSN should advance by 2"
    );
    assert!(delayed_ack_triggered, "delayed sack should be triggered");
    assert!(
        !immediate_ack_triggered,
        "immediate sack should NOT be triggered"
    );
    assert!(p.is_empty(), "should return empty");

    Ok(())
}

#[tokio::test]
async fn test_handle_forward_tsn_forward_1for2_missing() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    a.use_forward_tsn = true;

    let prev_tsn = a.peer_last_tsn;

    // this chunk is blocked by the missing chunk at tsn=1
    a.payload_queue.push(
        ChunkPayloadData {
            beginning_fragment: true,
            ending_fragment: true,
            tsn: a.peer_last_tsn + 3,
            stream_identifier: 0,
            stream_sequence_number: 1,
            user_data: Bytes::from_static(b"ABC"),
            ..Default::default()
        },
        a.peer_last_tsn,
    );

    let fwdtsn = ChunkForwardTsn {
        new_cumulative_tsn: a.peer_last_tsn + 1,
        streams: vec![ChunkForwardTsnStream {
            identifier: 0,
            sequence: 1,
        }],
    };

    let p = a.handle_forward_tsn(&fwdtsn).await?;

    let immediate_ack_triggered = a.immediate_ack_triggered;
    assert_eq!(
        a.peer_last_tsn,
        prev_tsn + 1,
        "peerLastTSN should advance by 1"
    );
    assert!(
        immediate_ack_triggered,
        "immediate sack should be triggered"
    );
    assert!(p.is_empty(), "should return empty");

    Ok(())
}

#[tokio::test]
async fn test_handle_forward_tsn_dup_forward_tsn_chunk_should_generate_sack() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    a.use_forward_tsn = true;

    let prev_tsn = a.peer_last_tsn;

    let fwdtsn = ChunkForwardTsn {
        new_cumulative_tsn: a.peer_last_tsn,
        streams: vec![ChunkForwardTsnStream {
            identifier: 0,
            sequence: 1,
        }],
    };

    let p = a.handle_forward_tsn(&fwdtsn).await?;

    assert_eq!(a.peer_last_tsn, prev_tsn, "peerLastTSN should not advance");
    assert_eq!(a.ack_state, AckState::Immediate, "sack should be requested");
    assert!(p.is_empty(), "should return empty");

    Ok(())
}

#[tokio::test]
async fn test_assoc_create_new_stream() -> Result<()> {
    let (close_loop_ch_tx, _close_loop_ch_rx) = broadcast::channel(1);
    let (accept_ch_tx, _accept_ch_rx) = mpsc::channel(ACCEPT_CH_SIZE);
    let (handshake_completed_ch_tx, _handshake_completed_ch_rx) = mpsc::channel(1);
    let (awake_write_loop_ch_tx, _awake_write_loop_ch_rx) = mpsc::channel(1);
    let mut a = AssociationInternal::new(
        Config {
            net_conn: Arc::new(DumbConn {}),
            max_receive_buffer_size: 0,
            max_message_size: 0,
            mtu: 0,
            name: "client".to_owned(),
            local_port: 5000,
            remote_port: 5000,
        },
        close_loop_ch_tx,
        accept_ch_tx,
        handshake_completed_ch_tx,
        Arc::new(awake_write_loop_ch_tx),
    );

    for i in 0..ACCEPT_CH_SIZE {
        let s = a.create_stream(i as u16, true);
        if let Some(s) = s {
            let result = a.streams.get(&s.stream_identifier);
            assert!(result.is_some(), "should be in a.streams map");
        } else {
            panic!("{i} should success");
        }
    }

    let new_si = ACCEPT_CH_SIZE as u16;
    let s = a.create_stream(new_si, true);
    assert!(s.is_none(), "should be none");
    let result = a.streams.get(&new_si);
    assert!(result.is_none(), "should NOT be in a.streams map");

    let to_be_ignored = ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        tsn: a.peer_last_tsn + 1,
        stream_identifier: new_si,
        user_data: Bytes::from_static(b"ABC"),
        ..Default::default()
    };

    let p = a.handle_data(&to_be_ignored).await?;
    assert!(p.is_empty(), "should return empty");

    Ok(())
}

async fn handle_init_test(name: &str, initial_state: AssociationState, expect_err: bool) {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5002,
        remote_port: 5001,
    });
    a.set_state(initial_state);
    let pkt = Packet {
        source_port: 5001,
        destination_port: 5002,
        ..Default::default()
    };
    let mut init = ChunkInit {
        initial_tsn: 1234,
        num_outbound_streams: 1001,
        num_inbound_streams: 1002,
        initiate_tag: 5678,
        advertised_receiver_window_credit: 512 * 1024,
        ..Default::default()
    };
    init.set_supported_extensions();

    let result = a.handle_init(&pkt, &init).await;
    if expect_err {
        assert!(result.is_err(), "{name} should fail");
        return;
    } else {
        assert!(result.is_ok(), "{name} should be ok");
    }
    assert_eq!(
        a.peer_last_tsn,
        if init.initial_tsn == 0 {
            u32::MAX
        } else {
            init.initial_tsn - 1
        },
        "{name} should match"
    );
    assert_eq!(a.my_max_num_outbound_streams, 1001, "{name} should match");
    assert_eq!(a.my_max_num_inbound_streams, 1002, "{name} should match");
    assert_eq!(a.peer_verification_tag, 5678, "{name} should match");
    assert_eq!(a.destination_port, pkt.source_port, "{name} should match");
    assert_eq!(a.source_port, pkt.destination_port, "{name} should match");
    assert!(a.use_forward_tsn, "{name} should be set to true");
}

#[tokio::test]
async fn test_assoc_handle_init() -> Result<()> {
    handle_init_test("normal", AssociationState::Closed, false).await;

    handle_init_test(
        "unexpected state established",
        AssociationState::Established,
        true,
    )
    .await;

    handle_init_test(
        "unexpected state shutdownAckSent",
        AssociationState::ShutdownAckSent,
        true,
    )
    .await;

    handle_init_test(
        "unexpected state shutdownPending",
        AssociationState::ShutdownPending,
        true,
    )
    .await;

    handle_init_test(
        "unexpected state shutdownReceived",
        AssociationState::ShutdownReceived,
        true,
    )
    .await;

    handle_init_test(
        "unexpected state shutdownSent",
        AssociationState::ShutdownSent,
        true,
    )
    .await;

    Ok(())
}

#[tokio::test]
async fn test_assoc_max_message_size_default() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    assert_eq!(
        a.max_message_size.load(Ordering::SeqCst),
        65536,
        "should match"
    );

    let stream = a.create_stream(1, false);
    assert!(stream.is_some(), "should succeed");

    if let Some(s) = stream {
        let p = Bytes::from(vec![0u8; 65537]);
        let ppi = PayloadProtocolIdentifier::from(s.default_payload_type.load(Ordering::SeqCst));

        if let Err(err) = s.write_sctp(&p.slice(..65536), ppi).await {
            assert_ne!(
                err,
                Error::ErrOutboundPacketTooLarge,
                "should be not Error::ErrOutboundPacketTooLarge"
            );
        } else {
            panic!("should be error");
        }

        if let Err(err) = s.write_sctp(&p.slice(..65537), ppi).await {
            assert_eq!(
                err,
                Error::ErrOutboundPacketTooLarge,
                "should be Error::ErrOutboundPacketTooLarge"
            );
        } else {
            panic!("should be error");
        }
    }

    Ok(())
}

#[tokio::test]
async fn test_assoc_max_message_size_explicit() -> Result<()> {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 30000,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });

    assert_eq!(
        a.max_message_size.load(Ordering::SeqCst),
        30000,
        "should match"
    );

    let stream = a.create_stream(1, false);
    assert!(stream.is_some(), "should succeed");

    if let Some(s) = stream {
        let p = Bytes::from(vec![0u8; 30001]);
        let ppi = PayloadProtocolIdentifier::from(s.default_payload_type.load(Ordering::SeqCst));

        if let Err(err) = s.write_sctp(&p.slice(..30000), ppi).await {
            assert_ne!(
                err,
                Error::ErrOutboundPacketTooLarge,
                "should be not Error::ErrOutboundPacketTooLarge"
            );
        } else {
            panic!("should be error");
        }

        if let Err(err) = s.write_sctp(&p.slice(..30001), ppi).await {
            assert_eq!(
                err,
                Error::ErrOutboundPacketTooLarge,
                "should be Error::ErrOutboundPacketTooLarge"
            );
        } else {
            panic!("should be error");
        }
    }

    Ok(())
}

/// `unregister_stream` (a peer's stream reset) wakes readers with `notify_waiters`, which stores
/// no permit. The hook lands the reset exactly between `read_sctp`'s empty-queue/shutdown check
/// and its wait. Unless the reader registers for the wakeup before the check, it misses it and
/// waits forever (bounded here by the timeout).
#[tokio::test]
async fn test_stream_reset_between_check_and_wait_wakes_reader() -> Result<()> {
    const SI: u16 = 1;
    const ITERATIONS: usize = 300;

    for i in 0..ITERATIONS {
        let mut a = create_association_internal(Config {
            net_conn: Arc::new(DumbConn {}),
            max_receive_buffer_size: 0,
            max_message_size: 0,
            mtu: 0,
            name: "client".to_owned(),
            local_port: 5000,
            remote_port: 5000,
        });
        let s = a.create_stream(SI, false).expect("create stream");
        let a = Arc::new(std::sync::Mutex::new(a));

        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let a = Arc::clone(&a);
            let fired = Arc::clone(&fired);
            *s.read_wait_hook.lock().unwrap() = Some(Box::new(move || {
                if !fired.swap(true, Ordering::SeqCst) {
                    let mut a = a.lock().unwrap();
                    let unregistered =
                        std::pin::pin!(tokio::task::unconstrained(a.unregister_stream(SI)));
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    // Nothing holds the queue here, so it does not have to wait.
                    assert!(unregistered.poll(&mut cx).is_ready());
                }
            }));
        }

        let mut buf = vec![0u8; 64];
        let res =
            tokio::time::timeout(std::time::Duration::from_secs(2), s.read_sctp(&mut buf)).await;
        assert!(
            fired.load(Ordering::SeqCst),
            "hook did not run (iteration {i})"
        );
        let (n, ppi) =
            res.unwrap_or_else(|_| panic!("reader missed the reset wakeup (iteration {i})"))?;
        assert_eq!((n, ppi), (0, PayloadProtocolIdentifier::Unknown));
    }

    Ok(())
}

#[tokio::test]
async fn test_read_shutdown_releases_receive_window() {
    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 1024,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    let s = a.create_stream(1, false).unwrap();
    let original = a.get_my_receiver_window_credit().await;
    s.handle_data(ChunkPayloadData {
        stream_identifier: 1,
        tsn: 1,
        stream_sequence_number: 0,
        beginning_fragment: true,
        ending_fragment: false,
        user_data: bytes::Bytes::from(vec![1; 1024]),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    })
    .await;
    assert_eq!(a.get_my_receiver_window_credit().await, 0);
    s.shutdown(std::net::Shutdown::Read).await.unwrap();
    assert_eq!(a.get_my_receiver_window_credit().await, original);
    assert_eq!(s.read(&mut [0; 1024]).await.unwrap(), 0);
    s.handle_forward_tsn_for_ordered(0).await;
    assert_eq!(a.get_my_receiver_window_credit().await, original);
}

/// The reset sent in answer to the peer's is between the data of the stream before it and after
/// it, also if all of it waits for room in the pending queue and then leaves together.
#[tokio::test]
async fn test_reset_answer_stays_before_data_of_reopened_stream() -> Result<()> {
    const SI: u16 = 1;
    const PEER_RSN: u32 = 7;

    let mut a = create_association_internal(Config {
        net_conn: Arc::new(DumbConn {}),
        max_receive_buffer_size: 0,
        max_message_size: 0,
        mtu: 0,
        name: "client".to_owned(),
        local_port: 5000,
        remote_port: 5000,
    });
    a.set_state(AssociationState::Established);
    a.rwnd = 1024;
    let first_tsn = a.my_next_tsn;
    let write = |s: Arc<Stream>, byte: u8| {
        let data = bytes::Bytes::from(vec![byte; 100]);
        Box::pin(async move { s.write_sctp(&data, PayloadProtocolIdentifier::Binary).await })
    };

    // A large write holds the queue in the same way until there is room.
    let pending_queue = Arc::clone(&a.pending_queue);
    let full = pending_queue.lock_for_test().await;
    let mut before = write(a.create_stream(SI, false).unwrap(), 0xAA);
    let waits = poll_fn(|cx| Poll::Ready(before.as_mut().poll(cx).is_pending())).await;
    assert!(waits);
    a.handle_reconfig(&ChunkReconfig {
        param_a: Some(Box::new(ParamOutgoingResetRequest {
            reconfig_request_sequence_number: PEER_RSN,
            sender_last_tsn: a.peer_last_tsn,
            stream_identifiers: vec![SI],
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;
    let reopened = a.open_stream(SI, PayloadProtocolIdentifier::Binary)?;
    let mut after = write(reopened, 0xBB);
    let waits = poll_fn(|cx| Poll::Ready(after.as_mut().poll(cx).is_pending())).await;
    assert!(waits);
    drop(full);
    before.await?;
    after.await?;
    while pending_queue.len() < 3 {
        tokio::task::yield_now().await;
    }

    let mut sent = vec![];
    for _ in 0..2 {
        for packet in a.gather_outbound().await.0 {
            for c in &packet.chunks {
                if let Some(d) = c.as_any().downcast_ref::<ChunkPayloadData>() {
                    sent.push(format!("{:02x} {}", d.user_data[0], d.tsn - first_tsn));
                } else if let Some(r) = c.as_any().downcast_ref::<ChunkReconfig>() {
                    let p = r.param_a.as_ref().unwrap().as_any();
                    let p = p.downcast_ref::<ParamOutgoingResetRequest>().unwrap();
                    assert_eq!(p.reconfig_response_sequence_number, PEER_RSN);
                    sent.push(format!("reset {}", p.sender_last_tsn - first_tsn));
                }
            }
        }
    }
    assert_eq!(sent, ["aa 0", "reset 0", "bb 1"]);
    Ok(())
}

/// An association right after the SCTP handshake; the receivers keep its channels open.
#[allow(clippy::type_complexity)]
fn established_association() -> (
    AssociationInternal,
    (
        broadcast::Receiver<()>,
        mpsc::Receiver<Arc<Stream>>,
        mpsc::Receiver<Option<Error>>,
        mpsc::Receiver<()>,
    ),
) {
    let (close_tx, close_rx) = broadcast::channel(1);
    let (accept_tx, accept_rx) = mpsc::channel(1024);
    let (handshake_tx, handshake_rx) = mpsc::channel(1);
    let (awake_tx, awake_rx) = mpsc::channel(1);
    let mut a = AssociationInternal::new(
        Config {
            net_conn: Arc::new(DumbConn {}),
            max_receive_buffer_size: 0,
            max_message_size: 0,
            mtu: 0,
            name: "server".to_owned(),
            local_port: 5000,
            remote_port: 5000,
        },
        close_tx,
        accept_tx,
        handshake_tx,
        Arc::new(awake_tx),
    );
    a.set_state(AssociationState::Established);
    a.peer_last_tsn = 1000;
    (a, (close_rx, accept_rx, handshake_rx, awake_rx))
}

fn reset_request(rsn: u32, sender_last_tsn: u32, streams: Vec<u16>) -> ChunkReconfig {
    ChunkReconfig {
        param_a: Some(Box::new(ParamOutgoingResetRequest {
            reconfig_request_sequence_number: rsn,
            reconfig_response_sequence_number: 0,
            sender_last_tsn,
            stream_identifiers: streams,
        })),
        param_b: None,
    }
}

fn data_chunk(tsn: u32, stream_identifier: u16) -> ChunkPayloadData {
    ChunkPayloadData {
        tsn,
        stream_identifier,
        beginning_fragment: true,
        ending_fragment: true,
        payload_type: PayloadProtocolIdentifier::Binary,
        user_data: Bytes::from_static(b"x"),
        ..Default::default()
    }
}

/// A peer controls how many reset requests wait for data that has not arrived, and how many of
/// ours it leaves unanswered. Neither may grow without a limit, and a held request is answered
/// again only once it is due.
#[tokio::test]
async fn test_reset_requests_are_bounded() {
    let (mut a, mut channels) = established_association();
    a.handle_data(&data_chunk(1001, 7)).await.unwrap();

    // Due once TSN 1003 is in.
    let reply = a
        .handle_reconfig(&reset_request(1, 1003, vec![7]))
        .await
        .unwrap();
    assert_eq!(reply.len(), 1, "in progress");
    for rsn in 2..1000 {
        a.handle_reconfig(&reset_request(rsn, 1_000_000, vec![]))
            .await
            .unwrap();
    }
    assert_eq!(a.reconfig_requests.len(), MAX_EARLY_RESETS);

    let reply = a.handle_data(&data_chunk(1002, 8)).await.unwrap();
    assert_eq!(reply.len(), 0, "no request is due yet");
    assert!(a.streams.contains_key(&7));
    let reply = a.handle_data(&data_chunk(1003, 8)).await.unwrap();
    assert_eq!(reply.len(), 1, "only the request that is due is answered");
    assert!(!a.streams.contains_key(&7));
    assert_eq!(a.reconfig_requests.len(), MAX_EARLY_RESETS - 1);

    // Streams opened and reset by a peer that never answers our own resets.
    a.gather_outbound().await;
    let first = a.my_next_rsn;
    for i in 0..1500 {
        // The application takes the stream and drops it.
        while channels.1.try_recv().is_ok() {}
        let (tsn, id) = (1004 + i, 100 + i as u16);
        a.handle_data(&data_chunk(tsn, id)).await.unwrap();
        a.handle_reconfig(&reset_request(5000 + i, tsn, vec![id]))
            .await
            .unwrap();
        // Sends this side's reset of the stream.
        a.gather_outbound().await;
    }
    assert_eq!(a.my_next_rsn, first + 1500, "each stream was reset");
    assert_eq!(a.reconfigs.len(), MAX_UNANSWERED_RESETS);
    assert!(a.reconfigs.contains_key(&(first + 1499)), "newest kept");
    assert!(!a.reconfigs.contains_key(&first), "oldest dropped");
}

/// However small or far ahead its chunks are, a peer cannot make an association hold more than
/// the receive window and its headroom allow.
#[tokio::test]
async fn test_small_and_early_chunks_are_bounded() {
    const SENT: u32 = 50_000;
    let endless = |tsn: u32| ChunkPayloadData {
        beginning_fragment: tsn == 1001,
        ending_fragment: false,
        ..data_chunk(tsn, 0)
    };
    // One message that never ends, in order.
    let in_order = |i: u32| endless(1001 + i);
    // The same behind a gap at TSN 1001 and below a chunk that came first, so that every
    // further one fills a gap.
    let below_the_highest = |i: u32| endless(if i == 0 { 9000 } else { 1001 + i });
    // Behind a gap, with a sequence number the stream has passed: never held for the stream.
    let stale = |i: u32| ChunkPayloadData {
        stream_sequence_number: 40_000,
        ..data_chunk(1002 + i, 0)
    };
    let cases: [(&str, &dyn Fn(u32) -> ChunkPayloadData); 3] = [
        ("in order", &in_order),
        ("below the highest TSN", &below_the_highest),
        ("stale", &stale),
    ];
    for (name, chunk) in cases {
        let (mut a, _channels) = established_association();
        for i in 0..SENT {
            a.handle_data(&chunk(i)).await.unwrap();
        }
        let held = match a.streams.get(&0) {
            Some(s) => {
                let queue = s.reassembly_queue.lock().await;
                queue.ordered.iter().map(|set| set.chunks.len()).sum()
            }
            None => 0,
        };
        assert!(held <= 8192, "{name}: {held} chunks held");
        let tracked = a.payload_queue.len();
        assert!(tracked <= 8192, "{name}: {tracked} TSNs tracked");
        assert_eq!(a.payload_queue.get_num_bytes(), 0, "{name}");
    }
}

/// A FORWARD TSN chunk may name a TSN 2^31 - 1 ahead. Walking there took seconds, in which
/// nothing else ran on that thread.
#[tokio::test]
async fn test_forward_tsn_far_ahead_is_cheap() {
    let (mut a, _channels) = established_association();
    a.use_forward_tsn = true;
    a.handle_data(&data_chunk(1002, 0)).await.unwrap();
    let new_cumulative_tsn = 1000 + (u32::MAX >> 1);
    let started = SystemTime::now();
    a.handle_forward_tsn(&ChunkForwardTsn {
        new_cumulative_tsn,
        streams: vec![],
    })
    .await
    .unwrap();
    assert!(started.elapsed().unwrap().as_secs() < 1);
    assert_eq!(a.peer_last_tsn, new_cumulative_tsn);
    assert!(a.payload_queue.is_empty());
}

/// A peer can send INIT again until its COOKIE ECHO, each time with another TSN to start from.
#[tokio::test]
async fn test_repeated_init_is_bounded() {
    let (mut a, _channels) = established_association();
    a.set_state(AssociationState::Closed);
    let p = a.create_packet(vec![]);
    for round in 0..5 {
        let init = ChunkInit {
            initial_tsn: 1000 + round * 10_000,
            ..Default::default()
        };
        a.handle_init(&p, &init).await.unwrap();
        for i in 1..8000 {
            // A sequence number the stream has passed: tracked, but not held for the stream.
            let c = ChunkPayloadData {
                stream_sequence_number: 40_000,
                ..data_chunk(init.initial_tsn + i, 0)
            };
            a.handle_data(&c).await.unwrap();
        }
    }
    let tracked = a.payload_queue.len();
    assert!(tracked <= 8192, "{tracked} TSNs tracked");
}

/// What the application has not read of a stream the peer reset still counts against the receive
/// window, so a peer that fills and resets one stream after the other cannot pile it up. What was
/// acknowledged stays readable.
#[tokio::test]
async fn test_unread_data_of_reset_streams_is_bounded() {
    const MESSAGES: u32 = 1000;
    let (mut a, mut channels) = established_association();
    let window = a.max_receive_buffer_size;
    let mut streams = vec![];
    for round in 0..50 {
        for ssn in 0..MESSAGES {
            let c = ChunkPayloadData {
                stream_sequence_number: ssn as u16,
                ..data_chunk(a.peer_last_tsn + 1, 1)
            };
            a.handle_data(&c).await.unwrap();
        }
        a.handle_reconfig(&reset_request(round, a.peer_last_tsn, vec![1]))
            .await
            .unwrap();
        streams.extend(channels.1.try_recv());
    }
    let received = a.peer_last_tsn - 1000;
    assert_eq!(received, window.div_ceil(MIN_CHUNK_CHARGE as u32));
    assert_eq!(a.get_my_receiver_window_credit().await, 0);

    // Dropping a stream releases what it held, and so does reading.
    streams.remove(0);
    assert!(a.get_my_receiver_window_credit().await > 0);
    let mut read = 0;
    for s in &streams {
        while s.read(&mut [0; 8]).await.unwrap() > 0 {
            read += 1;
        }
    }
    assert_eq!(read, received - MESSAGES);
    assert_eq!(a.get_my_receiver_window_credit().await, window);
}

/// The rest of a message cannot arrive after the reset, so what did must not take up the window.
#[tokio::test]
async fn test_reset_releases_incomplete_messages() {
    for unordered in [false, true] {
        let (mut a, mut channels) = established_association();
        let c = ChunkPayloadData {
            ending_fragment: false,
            unordered,
            ..data_chunk(1001, 1)
        };
        a.handle_data(&c).await.unwrap();
        let window = a.max_receive_buffer_size;
        assert!(a.get_my_receiver_window_credit().await < window);
        a.handle_reconfig(&reset_request(1, 1001, vec![1]))
            .await
            .unwrap();
        assert_eq!(a.get_my_receiver_window_credit().await, window);
        let s = channels.1.try_recv().unwrap();
        assert_eq!(s.read(&mut [0; 8]).await.unwrap(), 0);
    }
}

/// The peer's reset overtook the last message of the stream. This side's reset must follow all
/// the same, or the peer's data channel never finishes closing (RFC 8831 6.7).
#[tokio::test]
async fn test_held_reset_is_followed_by_own_reset() {
    let (mut a, _channels) = established_association();
    a.handle_data(&data_chunk(1001, 7)).await.unwrap();
    let rsn = a.my_next_rsn;
    a.handle_reconfig(&reset_request(1, 1002, vec![7]))
        .await
        .unwrap();
    a.gather_outbound().await;
    assert_eq!(a.my_next_rsn, rsn, "reset before the data was in");
    a.handle_data(&data_chunk(1002, 7)).await.unwrap();
    a.gather_outbound().await;
    assert_eq!(a.my_next_rsn, rsn + 1);
    assert_eq!(a.reconfigs.len(), 1);
}
