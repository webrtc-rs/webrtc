use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::error::Result;

struct DummyRelayConnObserver {
    turn_server_addr: String,
    username: Username,
    realm: Realm,
}

#[async_trait]
impl RelayConnObserver for DummyRelayConnObserver {
    fn turn_server_addr(&self) -> String {
        self.turn_server_addr.clone()
    }

    fn username(&self) -> Username {
        self.username.clone()
    }

    fn realm(&self) -> Realm {
        self.realm.clone()
    }

    async fn write_to(&self, _data: &[u8], _to: &str) -> std::result::Result<usize, util::Error> {
        Ok(0)
    }

    async fn perform_transaction(
        &mut self,
        _msg: &Message,
        _to: &str,
        _dont_wait: bool,
    ) -> Result<TransactionResult> {
        Err(Error::ErrFakeErr)
    }
}

#[tokio::test]
async fn test_relay_conn() -> Result<()> {
    let obs = DummyRelayConnObserver {
        turn_server_addr: String::new(),
        username: Username::new(ATTR_USERNAME, "username".to_owned()),
        realm: Realm::new(ATTR_REALM, "realm".to_owned()),
    };

    let (_read_ch_tx, read_ch_rx) = mpsc::channel(100);

    let config = RelayConnConfig {
        relayed_addr: SocketAddr::new(Ipv4Addr::new(0, 0, 0, 0).into(), 0),
        integrity: MessageIntegrity::default(),
        nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
        lifetime: Duration::from_secs(0),
        binding_mgr: Arc::new(Mutex::new(BindingManager::new())),
        read_ch_rx: Arc::new(Mutex::new(read_ch_rx)),
    };

    let rc = RelayConn::new(Arc::new(Mutex::new(obs)), config).await;

    let rci = rc.relay_conn.lock().await;
    let (bind_addr, bind_number) = {
        let mut bm = rci.binding_mgr.lock().await;
        let b = bm
            .create(SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), 1234))
            .unwrap();
        (b.addr, b.number)
    };

    //let binding_mgr = Arc::clone(&rci.binding_mgr);
    let rc_obs = Arc::clone(&rci.obs);
    let nonce = rci.nonce.clone();
    let integrity = rci.integrity.clone();

    if let Err(err) =
        RelayConnInternal::bind(rc_obs, bind_addr, bind_number, nonce, integrity).await
    {
        assert!(Error::ErrUnexpectedResponse != err);
    } else {
        panic!("should fail");
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum Answer {
    Granted,
    Denied,
    /// All retransmissions failed.
    Missing,
}

/// A TURN server that answers a CreatePermission request after `ANSWER_AFTER`.
struct SlowServer {
    answer: std::sync::Mutex<Answer>,
    permission_requests: AtomicUsize,
    /// Packets to a peer
    sent: AtomicUsize,
}

impl SlowServer {
    fn permission_requests(&self) -> usize {
        self.permission_requests.load(Ordering::SeqCst)
    }

    fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

struct SlowServerObserver(Arc<SlowServer>);

#[async_trait]
impl RelayConnObserver for SlowServerObserver {
    fn turn_server_addr(&self) -> String {
        String::new()
    }

    fn username(&self) -> Username {
        Username::new(ATTR_USERNAME, "username".to_owned())
    }

    fn realm(&self) -> Realm {
        Realm::new(ATTR_REALM, "realm".to_owned())
    }

    async fn write_to(&self, data: &[u8], _to: &str) -> std::result::Result<usize, util::Error> {
        self.0.sent.fetch_add(1, Ordering::SeqCst);
        Ok(data.len())
    }

    async fn perform_transaction(
        &mut self,
        msg: &Message,
        _to: &str,
        _ignore_result: bool,
    ) -> Result<TransactionResult> {
        if msg.typ.method != METHOD_CREATE_PERMISSION {
            return Err(Error::ErrFakeErr);
        }
        self.0.permission_requests.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(ANSWER_AFTER).await;
        let answer = *self.0.answer.lock().unwrap();
        let mut result = TransactionResult::default();
        match answer {
            Answer::Granted => result.msg.typ.class = CLASS_SUCCESS_RESPONSE,
            Answer::Denied => result.msg.typ.class = CLASS_ERROR_RESPONSE,
            Answer::Missing => result.err = Some(Error::ErrAllRetransmissionsFailed),
        }
        Ok(result)
    }
}

async fn slow_server_relay(answer: Answer) -> (RelayConn<SlowServerObserver>, Arc<SlowServer>) {
    let server = Arc::new(SlowServer {
        answer: std::sync::Mutex::new(answer),
        permission_requests: AtomicUsize::new(0),
        sent: AtomicUsize::new(0),
    });
    let (_read_ch_tx, read_ch_rx) = mpsc::channel(100);
    let config = RelayConnConfig {
        relayed_addr: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
        integrity: MessageIntegrity::default(),
        nonce: Nonce::new(ATTR_NONCE, "nonce".to_owned()),
        lifetime: Duration::from_secs(600),
        binding_mgr: Arc::new(Mutex::new(BindingManager::new())),
        read_ch_rx: Arc::new(Mutex::new(read_ch_rx)),
    };
    let observer = SlowServerObserver(Arc::clone(&server));
    let relay = RelayConn::new(Arc::new(Mutex::new(observer)), config).await;
    (relay, server)
}

/// Sends a packet and stops waiting after `CALLER_LIMIT`, like the ICE agent does. Returns whether it was done by then.
async fn impatient_send(relay: &RelayConn<SlowServerObserver>, peer: SocketAddr) -> bool {
    tokio::time::timeout(CALLER_LIMIT, relay.send_to(b"packet", peer))
        .await
        .is_ok()
}

const ANSWER_AFTER: Duration = Duration::from_millis(350);
const CALLER_LIMIT: Duration = Duration::from_millis(100);
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);
const OTHER_PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 1234);

#[tokio::test(start_paused = true)]
async fn test_permission_request_survives_a_cancelled_send() {
    let (relay, server) = slow_server_relay(Answer::Granted).await;

    assert!(!impatient_send(&relay, PEER).await);
    tokio::time::sleep(ANSWER_AFTER).await;
    assert_eq!(server.sent(), 1);

    // The permission is there, so the next send is immediate and asks for nothing.
    assert!(impatient_send(&relay, PEER).await);
    assert_eq!(server.sent(), 2);
    assert_eq!(server.permission_requests(), 1);
}

#[tokio::test(start_paused = true)]
async fn test_cancelled_send_survives_the_permission_request_of_another_peer() {
    let (relay, server) = slow_server_relay(Answer::Granted).await;

    assert!(!impatient_send(&relay, PEER).await);
    assert!(!impatient_send(&relay, OTHER_PEER).await);
    // The second request starts when the first one is answered.
    tokio::time::sleep(2 * ANSWER_AFTER).await;
    assert_eq!(server.permission_requests(), 2);
    assert_eq!(server.sent(), 2);
}

#[tokio::test(start_paused = true)]
async fn test_cancelled_sends_to_a_denied_peer_share_a_permission_request() {
    let (relay, server) = slow_server_relay(Answer::Denied).await;

    for _ in 0..12 {
        impatient_send(&relay, PEER).await;
    }
    tokio::time::sleep(12 * ANSWER_AFTER).await;
    // Four sends start within the 350 ms of a request, and its answer ends all of them.
    assert_eq!(server.permission_requests(), 3);
    assert_eq!(server.sent(), 0);
}

#[tokio::test(start_paused = true)]
async fn test_unanswered_permission_request_is_not_a_permission() {
    let (relay, server) = slow_server_relay(Answer::Missing).await;

    assert!(relay.send_to(b"packet", PEER).await.is_err());
    assert_eq!(server.sent(), 0);

    *server.answer.lock().unwrap() = Answer::Granted;
    assert!(relay.send_to(b"packet", PEER).await.is_ok());
    assert_eq!(server.permission_requests(), 2);
    assert_eq!(server.sent(), 1);
}

#[tokio::test(start_paused = true)]
async fn test_close_does_not_wait_for_a_pending_permission_request() {
    let (relay, server) = slow_server_relay(Answer::Granted).await;

    assert!(!impatient_send(&relay, PEER).await);
    let closing = Instant::now();
    relay.close().await.unwrap();
    assert!(closing.elapsed() < ANSWER_AFTER - CALLER_LIMIT);
    tokio::time::sleep(ANSWER_AFTER).await;
    assert_eq!(server.sent(), 0);
}
