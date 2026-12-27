use std::sync::atomic::Ordering;
use std::sync::Arc;

use portable_atomic::AtomicU32;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

fn create_test_stream() -> Stream {
    let (awake_write_loop_ch_tx, _awake_write_loop_ch_rx) = mpsc::channel(1);
    Stream::new(
        "client".to_owned(),
        0,
        0,
        Arc::new(AtomicU32::default()),
        Arc::new(AtomicU8::default()),
        Arc::new(awake_write_loop_ch_tx),
        Arc::new(PendingQueue::default()),
    )
}

#[test]
fn test_stream_buffered_amount() -> Result<()> {
    let s = create_test_stream();

    assert_eq!(s.buffered_amount(), 0);
    assert_eq!(s.buffered_amount_low_threshold(), 0);

    s.buffered_amount.store(8192, Ordering::SeqCst);
    s.set_buffered_amount_low_threshold(2048);
    assert_eq!(s.buffered_amount(), 8192, "unexpected bufferedAmount");
    assert_eq!(
        s.buffered_amount_low_threshold(),
        2048,
        "unexpected threshold"
    );

    Ok(())
}

#[tokio::test]
async fn test_stream_amount_on_buffered_amount_low() -> Result<()> {
    let s = create_test_stream();

    s.buffered_amount.store(4096, Ordering::SeqCst);
    s.set_buffered_amount_low_threshold(2048);

    let n_cbs = Arc::new(AtomicU32::new(0));
    let n_cbs2 = n_cbs.clone();

    s.on_buffered_amount_low(Box::new(move || {
        n_cbs2.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }));

    // Negative value should be ignored (by design)
    s.on_buffer_released(-32).await; // bufferedAmount = 3072
    assert_eq!(s.buffered_amount(), 4096, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 0, "callback count mismatch");

    // Above to above, no callback
    s.on_buffer_released(1024).await; // bufferedAmount = 3072
    assert_eq!(s.buffered_amount(), 3072, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 0, "callback count mismatch");

    // Above to equal, callback should be made
    s.on_buffer_released(1024).await; // bufferedAmount = 2048
    assert_eq!(s.buffered_amount(), 2048, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 1, "callback count mismatch");

    // Eaual to below, no callback
    s.on_buffer_released(1024).await; // bufferedAmount = 1024
    assert_eq!(s.buffered_amount(), 1024, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 1, "callback count mismatch");

    // Blow to below, no callback
    s.on_buffer_released(1024).await; // bufferedAmount = 0
    assert_eq!(s.buffered_amount(), 0, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 1, "callback count mismatch");

    // Capped at 0, no callback
    s.on_buffer_released(1024).await; // bufferedAmount = 0
    assert_eq!(s.buffered_amount(), 0, "unexpected bufferedAmount");
    assert_eq!(n_cbs.load(Ordering::SeqCst), 1, "callback count mismatch");

    Ok(())
}

#[tokio::test]
async fn test_stream() -> std::result::Result<(), io::Error> {
    let (awake_write_loop_ch_tx, _awake_write_loop_ch_rx) = mpsc::channel(1);
    let s = Stream::new(
        "test_poll_stream".to_owned(),
        0,
        4096,
        Arc::new(AtomicU32::new(4096)),
        Arc::new(AtomicU8::new(AssociationState::Established as u8)),
        Arc::new(awake_write_loop_ch_tx),
        Arc::new(PendingQueue::new()),
    );

    // getters
    assert_eq!(s.stream_identifier(), 0);
    assert_eq!(s.buffered_amount(), 0);
    assert_eq!(s.buffered_amount_low_threshold(), 0);
    assert_eq!(s.get_num_bytes_in_reassembly_queue().await, 0);

    // setters
    s.set_default_payload_type(PayloadProtocolIdentifier::Binary);
    s.set_reliability_params(true, ReliabilityType::Reliable, 0);

    // write
    let n = s.write(&Bytes::from("Hello ")).await?;
    assert_eq!(n, 6);
    assert_eq!(s.buffered_amount(), 6);
    let n = s
        .write_sctp(&Bytes::from("world"), PayloadProtocolIdentifier::Binary)
        .await?;
    assert_eq!(n, 5);
    assert_eq!(s.buffered_amount(), 11);

    // async read
    //  1. pretend that we've received a chunk
    s.handle_data(ChunkPayloadData {
        unordered: true,
        beginning_fragment: true,
        ending_fragment: true,
        user_data: Bytes::from_static(&[0, 1, 2, 3, 4]),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    })
    .await;
    //  2. read it
    let mut buf = [0; 5];
    s.read(&mut buf).await?;
    assert_eq!(buf, [0, 1, 2, 3, 4]);

    // shutdown write
    s.shutdown(Shutdown::Write).await?;
    // write must fail
    assert!(s.write(&Bytes::from("error")).await.is_err());
    // read should continue working
    s.handle_data(ChunkPayloadData {
        unordered: true,
        beginning_fragment: true,
        ending_fragment: true,
        user_data: Bytes::from_static(&[5, 6, 7, 8, 9]),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    })
    .await;
    let mut buf = [0; 5];
    s.read(&mut buf).await?;
    assert_eq!(buf, [5, 6, 7, 8, 9]);

    // shutdown read
    s.shutdown(Shutdown::Read).await?;
    // read must return 0
    assert_eq!(s.read(&mut buf).await, Ok(0));

    Ok(())
}

#[tokio::test]
async fn test_poll_stream() -> std::result::Result<(), io::Error> {
    let (awake_write_loop_ch_tx, _awake_write_loop_ch_rx) = mpsc::channel(1);
    let s = Arc::new(Stream::new(
        "test_poll_stream".to_owned(),
        0,
        4096,
        Arc::new(AtomicU32::new(4096)),
        Arc::new(AtomicU8::new(AssociationState::Established as u8)),
        Arc::new(awake_write_loop_ch_tx),
        Arc::new(PendingQueue::new()),
    ));
    let mut poll_stream = PollStream::new(s.clone());

    // getters
    assert_eq!(poll_stream.stream_identifier(), 0);
    assert_eq!(poll_stream.buffered_amount(), 0);
    assert_eq!(poll_stream.buffered_amount_low_threshold(), 0);
    assert_eq!(poll_stream.get_num_bytes_in_reassembly_queue().await, 0);

    // async write
    let n = poll_stream.write(&[1, 2, 3]).await?;
    assert_eq!(n, 3);
    poll_stream.flush().await?;
    assert_eq!(poll_stream.buffered_amount(), 3);

    // async read
    //  1. pretend that we've received a chunk
    let sc = s.clone();
    sc.handle_data(ChunkPayloadData {
        unordered: true,
        beginning_fragment: true,
        ending_fragment: true,
        user_data: Bytes::from_static(&[0, 1, 2, 3, 4]),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    })
    .await;
    //  2. read it
    let mut buf = [0; 5];
    poll_stream.read_exact(&mut buf).await?;
    assert_eq!(buf, [0, 1, 2, 3, 4]);

    // shutdown write
    poll_stream.shutdown().await?;
    // write must fail
    assert!(poll_stream.write(&[1, 2, 3]).await.is_err());
    // read should continue working
    sc.handle_data(ChunkPayloadData {
        unordered: true,
        beginning_fragment: true,
        ending_fragment: true,
        user_data: Bytes::from_static(&[5, 6, 7, 8, 9]),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    })
    .await;
    let mut buf = [0; 5];
    poll_stream.read_exact(&mut buf).await?;
    assert_eq!(buf, [5, 6, 7, 8, 9]);

    // misc.
    let clone = poll_stream.clone();
    assert_eq!(clone.stream_identifier(), poll_stream.stream_identifier());

    Ok(())
}

fn ordered_chunk(ssn: u16) -> ChunkPayloadData {
    ChunkPayloadData {
        stream_sequence_number: ssn,
        tsn: u32::from(ssn),
        beginning_fragment: true,
        ending_fragment: true,
        user_data: Bytes::from_static(b"last"),
        payload_type: PayloadProtocolIdentifier::Binary,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_read_shutdown_between_empty_read_and_wait() -> Result<()> {
    let s = Arc::new(create_test_stream());
    let weak = Arc::downgrade(&s);
    *s.read_wait_hook.lock().unwrap() = Some(Box::new(move || {
        let s = weak.upgrade().unwrap();
        // Simulate DATA followed by a reset as soon as the reader releases the queue.
        s.reassembly_queue
            .try_lock()
            .unwrap()
            .push(ordered_chunk(0));
        s.read_notifier.notify_one();
        s.read_shutdown.store(true, Ordering::SeqCst);
        s.read_notifier.notify_waiters();
    }));

    let mut buf = [0; 4];
    let n = tokio::time::timeout(std::time::Duration::from_secs(2), s.read(&mut buf))
        .await
        .expect("reader missed shutdown")?;
    assert_eq!(&buf[..n], b"last");
    Ok(())
}

#[tokio::test]
async fn test_read_shutdown_drains_only_pre_shutdown_data() -> Result<()> {
    let s = create_test_stream();
    s.handle_data(ordered_chunk(0)).await;
    s.shutdown(Shutdown::Read).await?;
    s.handle_data(ordered_chunk(1)).await;

    let mut buf = [0; 4];
    assert_eq!(s.read(&mut buf).await?, 4);
    assert_eq!(s.read(&mut buf).await?, 0);
    s.handle_data(ordered_chunk(2)).await;
    assert_eq!(s.read(&mut buf).await?, 0);
    assert_eq!(s.get_num_bytes_in_reassembly_queue().await, 0);
    Ok(())
}

#[tokio::test]
async fn test_read_shutdown_ignores_late_forward_tsn() -> Result<()> {
    let s = create_test_stream();
    s.handle_data(ordered_chunk(1)).await;
    s.shutdown(Shutdown::Read).await?;

    let mut buf = [0; 4];
    assert_eq!(s.read(&mut buf).await?, 0);
    s.handle_forward_tsn_for_ordered(0).await;
    assert_eq!(s.read(&mut buf).await?, 0);
    Ok(())
}

#[tokio::test]
async fn test_read_shutdown_keeps_only_drainable_messages() -> Result<()> {
    let s = create_test_stream();
    for ssn in [0, 1, 3] {
        s.handle_data(ordered_chunk(ssn)).await;
    }
    s.handle_data(ChunkPayloadData {
        unordered: true,
        user_data: Bytes::from_static(b"free"),
        ..ordered_chunk(4)
    })
    .await;
    s.handle_data(ChunkPayloadData {
        unordered: true,
        ending_fragment: false,
        ..ordered_chunk(5)
    })
    .await;

    s.shutdown(Shutdown::Read).await?;
    assert_eq!(s.get_num_bytes_in_reassembly_queue().await, 12);
    let mut buf = [0; 4];
    for expected in [b"free", b"last", b"last"] {
        assert_eq!(s.read(&mut buf).await?, 4);
        assert_eq!(&buf, expected);
    }
    assert_eq!(s.read(&mut buf).await?, 0);
    assert_eq!(s.get_num_bytes_in_reassembly_queue().await, 0);
    Ok(())
}

// Poll exactly once while the targeted lock is held, then cancel the shutdown.
async fn cancel_pending_shutdown(s: &Stream, how: Shutdown) {
    let mut shutdown = Box::pin(s.shutdown(how));
    std::future::poll_fn(|cx| {
        assert!(shutdown.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn test_retry_shutdown_during_receive_cleanup() -> Result<()> {
    for how in [Shutdown::Read, Shutdown::Both] {
        let s = create_test_stream();
        s.state
            .store(AssociationState::Established as u8, Ordering::SeqCst);
        s.handle_data(ChunkPayloadData {
            ending_fragment: false,
            ..ordered_chunk(0)
        })
        .await;

        let queue = s.reassembly_queue.lock().await;
        cancel_pending_shutdown(&s, how).await;
        drop(queue);

        s.shutdown(how).await?;
        assert_eq!(s.get_num_bytes_in_reassembly_queue().await, 0);
        assert_eq!(s.pending_queue.len(), usize::from(how == Shutdown::Both));
        s.shutdown(Shutdown::Both).await?;
        assert_eq!(s.pending_queue.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn test_retry_shutdown_during_reset() -> Result<()> {
    let s = create_test_stream();
    s.state
        .store(AssociationState::Established as u8, Ordering::SeqCst);
    let guard = s.pending_queue.lock_for_test().await;
    cancel_pending_shutdown(&s, Shutdown::Both).await;
    assert!(s.pending_queue.is_empty());

    // Force both retries to wait on the queue before either can insert the marker.
    let (first, second, ()) = tokio::join!(
        biased;
        s.shutdown(Shutdown::Both),
        s.shutdown(Shutdown::Both),
        async { drop(guard) }
    );
    first?;
    second?;
    assert_eq!(s.pending_queue.len(), 1);
    let reset = s.pending_queue.peek().unwrap();
    assert_eq!(reset.stream_identifier, s.stream_identifier());
    assert!(reset.user_data.is_empty());
    Ok(())
}

#[tokio::test]
async fn test_retry_shutdown_after_unregister() -> Result<()> {
    let s = create_test_stream();
    s.state
        .store(AssociationState::Established as u8, Ordering::SeqCst);
    let guard = s.pending_queue.lock_for_test().await;
    cancel_pending_shutdown(&s, Shutdown::Both).await;
    s.on_unregister().await;
    drop(guard);

    s.shutdown(Shutdown::Both).await?;
    assert!(s.pending_queue.is_empty());
    Ok(())
}

/// The peer resets the stream while a write is on its way to the queue. The write must fail: behind
/// this side's reset, the peer would take its data for the next stream with the same identifier.
#[tokio::test]
async fn test_stream_reset_during_write_refuses_the_data() -> Result<()> {
    let mut s = create_test_stream();
    s.max_payload_size = 1200;
    s.max_message_size.store(65536, Ordering::SeqCst);
    s.state
        .store(AssociationState::Established as u8, Ordering::SeqCst);

    let chunks = s.prepare_write(
        &Bytes::from_static(b"old"),
        PayloadProtocolIdentifier::Binary,
    )?;
    s.on_unregister().await;
    assert_eq!(
        s.send_payload_data(chunks).await,
        Err(Error::ErrStreamClosed)
    );
    assert!(s.pending_queue.is_empty());
    assert_eq!(s.buffered_amount(), 0);
    Ok(())
}
