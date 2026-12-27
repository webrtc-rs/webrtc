//! The queue that hands the events of one track to the application.

use crate::runtime::{Sender, TrySendError};
use log::warn;
use rtc::media_stream::MediaStreamTrackId;
use std::time::{Duration, Instant};

/// How often the packets dropped for one track are logged.
const DROPPED_PACKETS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The driver's side of a track's event queue. It is dropped when the track ends or is unbound.
pub(crate) struct TrackEvents<E> {
    pub(crate) tx: Sender<E>,
    dropped: DroppedPackets,
}

impl<E> TrackEvents<E> {
    pub(crate) fn new(track_id: MediaStreamTrackId, tx: Sender<E>) -> Self {
        Self {
            tx,
            dropped: DroppedPackets {
                track_id,
                count: 0,
                logged: 0,
                logged_at: None,
            },
        }
    }

    /// Queues the event of a received packet, or drops it if the application is too slow.
    pub(crate) fn send_packet(&mut self, event: E, now: Instant) {
        // overflow: DROPS — counted. A disconnected queue belongs to a track being unbound.
        if let Err(TrySendError::Full(_)) = self.tx.try_send(event) {
            self.dropped.add(now);
        }
    }
}

/// Counts the packets that the queue had no room for, and logs the count at most once per
/// [`DROPPED_PACKETS_LOG_INTERVAL`] and at the end: a track that the application does not poll
/// drops every packet from then on.
struct DroppedPackets {
    track_id: MediaStreamTrackId,
    count: u64,
    /// The count that was logged last, and when.
    logged: u64,
    logged_at: Option<Instant>,
}

impl DroppedPackets {
    fn add(&mut self, now: Instant) {
        self.count += 1;
        if self
            .logged_at
            .is_none_or(|at| now.duration_since(at) >= DROPPED_PACKETS_LOG_INTERVAL)
        {
            self.logged = self.count;
            self.logged_at = Some(now);
            warn!(
                "Dropped {} RTP/RTCP packets of track {} so far: \
                 the application does not poll the track fast enough",
                self.count, self.track_id
            );
        }
    }
}

impl Drop for DroppedPackets {
    fn drop(&mut self) {
        if self.count > self.logged {
            warn!(
                "Dropped {} RTP/RTCP packets of track {} in all: \
                 the application did not poll the track fast enough",
                self.count, self.track_id
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runtime::channel;
    use std::sync::{Mutex, Once};

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct Log;

    impl log::Log for Log {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            let line = record.args().to_string();
            if line.starts_with("Dropped ") {
                LINES.lock().unwrap().push(line);
            }
        }
        fn flush(&self) {}
    }

    /// Starts to keep the lines about dropped packets. There is one logger for all tests.
    pub(crate) fn keep_log() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            log::set_logger(&Log).unwrap();
            log::set_max_level(log::LevelFilter::Warn);
        });
    }

    /// The counts logged for a track since the last call, each with whether it is the final one.
    /// The id has to be one that no other test uses.
    pub(crate) fn take_logged(track_id: &str) -> Vec<(u64, bool)> {
        let track = format!(" of track {track_id} ");
        let mut lines = LINES.lock().unwrap();
        lines
            .extract_if(.., |line| line.contains(&track))
            .map(|line| {
                assert!(line.len() < 200, "the line has no payload: {line}");
                let count = line.split(' ').nth(1).unwrap().parse().unwrap();
                (count, line.contains(" in all"))
            })
            .collect()
    }

    #[test]
    fn dropped_packets_are_logged_at_intervals_and_at_the_end() {
        const ID: &str = "interval-track";
        keep_log();
        let (tx, _rx) = channel(1);
        let mut events = TrackEvents::new(ID.to_owned(), tx);
        let start = Instant::now();
        events.send_packet((), start);
        assert_eq!(take_logged(ID), []);
        for ms in [0, 1, 9_999, 10_000, 10_001] {
            events.send_packet((), start + Duration::from_millis(ms));
        }
        assert_eq!(take_logged(ID), [(1, false), (4, false)]);
        drop(events);
        assert_eq!(take_logged(ID), [(5, true)]);

        // Nothing is left to say if the last one was logged, or nothing was dropped.
        let (tx, _rx) = channel(1);
        let mut events = TrackEvents::new(ID.to_owned(), tx);
        events.send_packet((), start);
        events.send_packet((), start);
        drop(events);
        assert_eq!(take_logged(ID), [(1, false)]);
        let (tx, rx) = channel(1);
        drop(rx);
        TrackEvents::new(ID.to_owned(), tx).send_packet((), start);
        assert_eq!(take_logged(ID), []);
    }
}
