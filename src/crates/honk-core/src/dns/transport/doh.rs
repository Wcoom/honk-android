//! DNS over HTTPS (RFC 8484) over HTTP/2.
//!
//! One long-lived H2 session per upstream multiplexes concurrent POSTs of
//! `application/dns-message`. On session death the next query redials once.
//! Query ID is forced to 0 on the wire (cache-friendly) and restored for the
//! intercepted client.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use h2::client::{SendRequest, handshake};
use honk_outbound::SharedError;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tracing::debug;

use super::dial::CarrierIo;
use super::doh_message::DeterministicResponse;
use super::framing::force_dns_id_zero;
use super::lifecycle::{LifecycleSlot, SessionFailure, SessionObservation};
use super::owned_task::OwnedTask;
use super::retry::exchange_with_route_retry;
use super::{
    DialContext, DnsMessageBody, RouteExchange, build_doh_request, check_doh_status,
    doh_content_length, finish_doh_response,
};
use honk_outbound::tls::TlsConnector;

pub(super) const DOH_ALPN_WIRE: &[u8] = b"\x02h2";

type H2Sender = SendRequest<Bytes>;

struct H2State {
    sender: Option<H2Sender>,
    in_flight: usize,
    idle_deadline: Instant,
}

struct H2Session {
    state: Arc<Mutex<H2State>>,
    driver: OwnedTask,
    carrier_failure: Option<Arc<OnceLock<SharedError>>>,
}

// Cancellation and errors end a request just like a completed response.
struct H2Request {
    session: Arc<H2Session>,
    deadline: Instant,
}

impl Drop for H2Request {
    fn drop(&mut self) {
        let mut state = self.session.state.lock();
        state.in_flight -= 1;
        if state.in_flight == 0 {
            state.idle_deadline = Instant::now() + DOH_H2_IDLE_CLOSE;
        }
    }
}

impl H2Session {
    async fn ready(
        self: &Arc<Self>,
        reused: bool,
        timeout: Duration,
    ) -> anyhow::Result<(H2Request, H2Sender)> {
        if reused
            && self
                .carrier_failure
                .as_ref()
                .is_some_and(|failure| failure.get().is_some())
        {
            anyhow::bail!("DoH session is closing");
        }
        let sender = {
            let mut state = self.state.lock();
            let sender = state.sender.clone().context("DoH session is closing")?;
            state.in_flight += 1;
            sender
        };
        let request = H2Request {
            session: Arc::clone(self),
            deadline: Instant::now() + timeout,
        };
        let sender = tokio::time::timeout_at(request.deadline, sender.ready())
            .await
            .context("DoH session readiness timed out")?
            .map_err(|error| {
                if reused {
                    anyhow::anyhow!("DoH session unusable: {error}")
                } else {
                    self.h2_error("DoH session unusable", error)
                }
            })?;
        Ok((request, sender))
    }

    fn h2_error(&self, stage: &str, error: h2::Error) -> anyhow::Error {
        h2_error(stage, error, self.carrier_failure.as_deref())
    }

    async fn close(self: Arc<Self>, timeout: Duration) {
        self.state.lock().sender.take();
        self.driver.shutdown(timeout).await;
    }
}

/// Shared DoH (HTTP/2) client for one upstream.
pub struct DohClient {
    dial: DialContext,
    connector: TlsConnector,
    session: LifecycleSlot<H2Session>,
    active_tasks: Arc<AtomicUsize>,
}

impl DohClient {
    pub fn new(dial: DialContext) -> anyhow::Result<Arc<Self>> {
        Self::new_tracked(
            dial,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(crate::dns::upstream_pool::admission::AdmissionGate::new()),
        )
    }

    pub(in crate::dns) fn new_tracked(
        dial: DialContext,
        active_tasks: Arc<AtomicUsize>,
        admission: Arc<crate::dns::upstream_pool::admission::AdmissionGate>,
    ) -> anyhow::Result<Arc<Self>> {
        let connector = honk_outbound::tls::build_dns_connector(false, DOH_ALPN_WIRE)?;
        Ok(Arc::new(Self {
            dial,
            connector,
            session: LifecycleSlot::with_admission(admission),
            active_tasks,
        }))
    }

    pub async fn exchange(
        self: &Arc<Self>,
        raw_query: &[u8],
        feedback: Option<crate::observe::meter::CoreFlowMeter>,
    ) -> anyhow::Result<Vec<u8>> {
        self.exchange_routed(
            (raw_query, Default::default()),
            feedback.map(super::AttemptFeedback::Admitted),
            None,
            None,
        )
        .await
    }

    pub(crate) async fn exchange_routed(
        self: &Arc<Self>,
        query: super::WireQuery<'_>,
        feedback: Option<super::AttemptFeedback>,
        route: Option<RouteExchange<'_>>,
        retry: Option<bool>,
    ) -> anyhow::Result<Vec<u8>> {
        let routed = route.is_some();
        exchange_with_route_retry(
            "DoH",
            query.0,
            |reporter| async move { self.exchange_once(query, reporter.as_ref(), routed).await },
            |error| {
                let session = SessionFailure::<H2Session>::session(error);
                async move {
                    if let Some(session) = session {
                        self.retire_session(&session).await;
                    }
                }
            },
            feedback,
            route,
            retry,
        )
        .await
    }

    async fn exchange_once(
        &self,
        (raw_query, submitted): super::WireQuery<'_>,
        reporter: Option<&super::AttemptFeedback>,
        routed: bool,
    ) -> anyhow::Result<Vec<u8>> {
        let (request, mut sender) = self.get_sender(routed).await?;
        let session = &request.session;
        if let Some(reporter) = reporter {
            reporter.setup_succeeded();
        }

        tokio::time::timeout_at(request.deadline, async {
            let mut wire = raw_query.to_vec();
            let orig_id = force_dns_id_zero(&mut wire);

            let req = build_doh_request(&self.dial.endpoint, Some(wire.len()), "DoH")?;

            let (response_fut, mut send_stream) = sender
                .send_request(req, false)
                .map_err(|error| session.h2_error("DoH send_request", error))?;

            send_stream
                .send_data(Bytes::from(wire), true)
                .map_err(|error| session.h2_error("DoH send_data", error))?;
            submitted.record();
            if let Some(reporter) = reporter {
                reporter.tx(raw_query.len() as u64);
            }

            let response = response_fut
                .await
                .map_err(|error| session.h2_error("DoH response error", error))?;

            check_doh_status("DoH", response.status())?;
            let content_length = doh_content_length("DoH", response.headers())?;
            let mut body = response.into_body();
            let mut buf = DnsMessageBody::new("DoH", content_length)?;
            while let Some(chunk) = body.data().await {
                let chunk = chunk.map_err(|error| session.h2_error("DoH body read", error))?;
                buf.push(&chunk)?;
                body.flow_control()
                    .release_capacity(chunk.len())
                    .map_err(|error| session.h2_error("DoH release capacity", error))?;
            }

            let body = buf.into_bytes();
            if routed && body.get(..2).is_some_and(|id| id != [0, 0]) {
                return Err(DeterministicResponse {
                    transport: "DoH",
                    reason: "response ID does not match the query".into(),
                }
                .into());
            }
            let response = finish_doh_response("DoH", body, orig_id)?;
            if let Some(reporter) = reporter
                && super::is_valid_response(raw_query, &response)
            {
                reporter.rx(response.len() as u64);
            }
            Ok::<_, anyhow::Error>(response)
        })
        .await
        .with_context(|| format!("DoH exchange timed out after {:?}", self.dial.query_timeout))
        .and_then(std::convert::identity)
        .map_err(|error| SessionFailure::new(Arc::clone(session), error).into())
    }

    /// A sender on a live session. The connection driver can stop between
    /// queries (server GOAWAY, idle close), leaving a sender clone that only
    /// fails; `ready` catches that, and the session is rebuilt once before
    /// the query goes out, instead of the query spending its retry on it.
    async fn get_sender(&self, routed: bool) -> anyhow::Result<(H2Request, H2Sender)> {
        let observation = SessionObservation::start();
        let result = async {
            let mut retried = false;
            loop {
                let (session, reused) = self.session.acquire(|| self.handshake(routed)).await?;
                match session.ready(reused, self.dial.query_timeout).await {
                    Ok(ready) => {
                        if reused {
                            super::lifecycle::attached();
                        }
                        return Ok(ready);
                    }
                    Err(error)
                        if !retried
                            && (!routed || reused)
                            && !error.is::<tokio::time::error::Elapsed>() =>
                    {
                        retried = true;
                        observation.record(honk_outbound::runtime::flow_observation::SessionEvent::DnsSessionReadyFailed);
                        observation.record(honk_outbound::runtime::flow_observation::SessionEvent::DnsSessionRetryStarted);
                        debug!(error = %error, transport = "doh", "DoH session is dead; rebuilding");
                        self.retire_session(&session).await;
                    }
                    Err(error) => {
                        return Err(SessionFailure::new(session, error).into());
                    }
                }
            }
        }
        .await;
        observation.finish(
            result,
            honk_outbound::runtime::flow_observation::SessionEvent::DnsSessionReadySucceeded,
        )
    }

    fn handshake(
        &self,
        routed: bool,
    ) -> impl Future<Output = anyhow::Result<H2Session>> + Send + use<> {
        let dial = self.dial.clone();
        let connector = self.connector.clone();
        let tasks = self.active_tasks.clone();
        async move {
            let via_proxy = dial.proxy.is_some();
            let deadline = tokio::time::Instant::now() + dial.dial_timeout;
            let tcp = dial.dial_tcp_boxed_until(deadline).await?;
            let (tcp, carrier_failure) = CarrierIo::capture(tcp, routed);
            tokio::time::timeout_at(deadline, async {
                let tls = connector
                    .connect(&dial.endpoint.sni, tcp)
                    .await
                    .map_err(|error| {
                        let route = if via_proxy { " (via proxy)" } else { "" };
                        let context = format!("DoH TLS handshake{route}: {error}");
                        if routed {
                            error.context(context)
                        } else {
                            anyhow::Error::msg(context)
                        }
                    })?;
                spawn_h2(tls, tasks, carrier_failure).await
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "DoH TCP, TLS, and HTTP/2 setup timed out after {:?}",
                    dial.dial_timeout
                )
            })?
        }
    }

    async fn retire_session(&self, session: &Arc<H2Session>) {
        let timeout = self.dial.query_timeout;
        self.session
            .retire(session, move |session| session.close(timeout))
            .await;
    }

    pub(crate) fn stop_builder(&self, idle: bool, grace: Duration) -> Option<super::Teardown> {
        let timeout = grace.min(self.dial.query_timeout);
        self.session
            .stop_build(idle, move |session| session.close(timeout))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.session
            .is_inactive(|session| session.driver.is_finished())
    }

    pub(crate) async fn close(&self, grace: Duration) {
        let timeout = grace.min(self.dial.query_timeout);
        self.session
            .close(move |session| session.close(timeout))
            .await;
    }
}

fn h2_error(
    stage: &str,
    error: h2::Error,
    carrier_failure: Option<&OnceLock<SharedError>>,
) -> anyhow::Error {
    let context = format!("{stage}: {error}");
    if let Some(carrier_failure) = carrier_failure
        && error.is_io()
    {
        if let Some(cause) = carrier_failure.get() {
            return anyhow::Error::new(cause.clone()).context(context);
        }
        return anyhow::Error::new(error).context(context);
    }
    anyhow::Error::msg(context)
}

/// [honk-android] Periodic HTTP/2 PING keepalive while active so cellular CGNAT
/// idle drops are detected proactively, plus an idle close ceiling so standby
/// devices do not wake Wi-Fi/5G radios every 25s all night.
const DOH_H2_PING_INTERVAL: Duration = Duration::from_secs(25);
const DOH_H2_PING_TIMEOUT: Duration = Duration::from_secs(5);
const DOH_H2_IDLE_CLOSE: Duration = Duration::from_secs(90);

async fn spawn_h2<S>(
    tls: S,
    active_tasks: Arc<AtomicUsize>,
    carrier_failure: Option<Arc<OnceLock<SharedError>>>,
) -> anyhow::Result<H2Session>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, mut conn) = handshake(tls)
        .await
        .map_err(|error| h2_error("HTTP/2 handshake", error, carrier_failure.as_deref()))?;
    let mut ping_pong = conn
        .ping_pong()
        .expect("a new HTTP/2 connection owns its PING handle");
    let idle_deadline = Instant::now() + DOH_H2_IDLE_CLOSE;
    let state = Arc::new(Mutex::new(H2State {
        sender: Some(sender),
        in_flight: 0,
        idle_deadline,
    }));
    let idle_state = Arc::clone(&state);
    let driver = OwnedTask::spawn(
        async move {
            let idle_close = async {
                let mut deadline = idle_deadline;
                loop {
                    tokio::time::sleep_until(deadline).await;
                    // Claim closure under the same lock that admits a stream.
                    let mut state = idle_state.lock();
                    let now = Instant::now();
                    if state.in_flight != 0 {
                        deadline = now + DOH_H2_IDLE_CLOSE;
                    } else if state.idle_deadline > now {
                        deadline = state.idle_deadline;
                    } else {
                        state.sender.take();
                        break;
                    }
                }
            };
            let keepalive = async {
                let mut interval = tokio::time::interval_at(
                    tokio::time::Instant::now() + DOH_H2_PING_INTERVAL,
                    DOH_H2_PING_INTERVAL,
                );
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    interval.tick().await;
                    match tokio::time::timeout(
                        DOH_H2_PING_TIMEOUT,
                        ping_pong.ping(h2::Ping::opaque()),
                    )
                    .await
                    {
                        Ok(Ok(_pong)) => {}
                        Ok(Err(error)) => {
                            debug!(
                                error = %error,
                                transport = "doh",
                                "DoH HTTP/2 keepalive PING failed; closing session"
                            );
                            break;
                        }
                        Err(_) => {
                            debug!(
                                timeout_secs = DOH_H2_PING_TIMEOUT.as_secs(),
                                transport = "doh",
                                "DoH HTTP/2 keepalive PING timed out; closing stale session"
                            );
                            break;
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                () = idle_close => {
                    debug!(transport = "doh", "closing idle DoH HTTP/2 session");
                }
                result = conn => {
                    if let Err(error) = result {
                        debug!(
                            error = %error,
                            transport = "doh",
                            "dns transport driver stopped"
                        );
                    }
                }
                () = keepalive => {}
            }
        },
        active_tasks,
    );
    Ok(H2Session {
        state,
        driver,
        carrier_failure,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        DnsMessageBody, DnsMessageTooLarge, MAX_DNS_MESSAGE_SIZE, doh_content_length,
    };
    use super::{CarrierIo, spawn_h2};
    use honk_outbound::group::ScoreOutcome;
    use honk_outbound::proxy::{DialFailureScope, NodeFailure, dial_failure_scope};
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll, ready};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::{TcpListener, TcpStream};

    impl super::DohClient {
        pub(in crate::dns) fn loopback_pair(
            dial: super::DialContext,
            tasks: Arc<AtomicUsize>,
            gate: Arc<crate::dns::upstream_pool::admission::AdmissionGate>,
        ) -> (Arc<Self>, tokio_rustls::TlsAcceptor) {
            let (mut tls, _) = super::super::tests_proto::self_signed_server_config();
            tls.alpn_protocols = vec![b"h2".to_vec()];
            let mut client = Self::new_tracked(dial, tasks, gate).unwrap();
            Arc::get_mut(&mut client).unwrap().connector =
                honk_outbound::tls::build_dns_connector(true, super::DOH_ALPN_WIRE).unwrap();
            (client, tokio_rustls::TlsAcceptor::from(Arc::new(tls)))
        }
    }
    // Drive real H2 multiplexing with the error a proxy codec would emit on read.
    struct FailedCarrier(TcpStream);

    impl AsyncRead for FailedCarrier {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let was = buf.filled().len();
            let cause = match ready!(Pin::new(&mut self.0).poll_read(cx, buf)) {
                Ok(()) if buf.filled().len() != was => return Poll::Ready(Ok(())),
                Ok(()) => io::Error::from(io::ErrorKind::UnexpectedEof),
                Err(error) => error,
            };
            Poll::Ready(Err(io::Error::new(cause.kind(), NodeFailure(cause.into()))))
        }
    }

    impl AsyncWrite for FailedCarrier {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, bytes)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn h2_streams_retain_one_typed_carrier_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let peer = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut connection = h2::server::handshake(socket).await.unwrap();
                let first = connection.accept().await.unwrap().unwrap();
                let second = connection.accept().await.unwrap().unwrap();
                drop(connection);
                drop((first, second));
            };
            let exchange = async {
                let socket = TcpStream::connect(address).await.unwrap();
                let (io, failure) = CarrierIo::capture(FailedCarrier(socket), true);
                let session = spawn_h2(io, Arc::new(AtomicUsize::new(0)), failure)
                    .await
                    .unwrap();
                let session = Arc::new(session);
                let sender = session.state.lock().sender.clone().unwrap();
                let mut pending = Vec::new();
                for _ in 0..2 {
                    let request = http::Request::post("https://example.test/dns-query")
                        .body(())
                        .unwrap();
                    let mut ready = sender.clone().ready().await.unwrap();
                    pending.push(ready.send_request(request, true).unwrap().0);
                }
                let mut previous = None;
                for response in pending {
                    let error = session.h2_error("DoH response error", response.await.unwrap_err());
                    assert_eq!(
                        dial_failure_scope(error.as_ref()),
                        DialFailureScope::Unattributed
                    );
                    let outcome = ScoreOutcome::from_error(&error);
                    assert!(
                        matches!(outcome, ScoreOutcome::SharedNodeFailure(_)),
                        "{error:#}"
                    );
                    assert_eq!(*previous.get_or_insert(outcome), outcome);
                }
                session.close(Duration::from_secs(1)).await;
            };
            tokio::join!(peer, exchange);
        })
        .await
        .expect("both H2 streams must retain the same carrier cause");
    }

    #[tokio::test]
    async fn native_h2_reuse_and_stale_readiness_keep_inner_retry_evidence() {
        use super::*;
        use crate::dns::endpoint::DnsEndpoint;
        use crate::observe::flows::FlowStore;
        use crate::observe::test_support::EventCounts;
        use honk_config::types::DnsProtocol;
        use honk_dns::wire::build_dns_query;
        use uuid::Uuid;

        let (mut config, _) = super::super::tests_proto::self_signed_server_config();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for count in [2, 1] {
                let (tcp, _) = listener.accept().await.unwrap();
                let tls = acceptor.accept(tcp).await.unwrap();
                let mut connection = h2::server::handshake(tls).await.unwrap();
                let mut responses = tokio::task::JoinSet::new();
                for _ in 0..count {
                    let (request, mut respond) = connection.accept().await.unwrap().unwrap();
                    responses.spawn(async move {
                        let mut request = request.into_body();
                        let mut answer = Vec::new();
                        while let Some(chunk) = request.data().await {
                            let chunk = chunk.unwrap();
                            answer.extend_from_slice(&chunk);
                            request
                                .flow_control()
                                .release_capacity(chunk.len())
                                .unwrap();
                        }
                        answer[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
                        let response = http::Response::builder().status(200).body(()).unwrap();
                        respond
                            .send_response(response, false)
                            .unwrap()
                            .send_data(Bytes::from(answer), true)
                            .unwrap();
                    });
                }
                if let Some(Ok(_)) = connection.accept().await {
                    panic!("unexpected query replay");
                }
                while let Some(result) = responses.join_next().await {
                    result.unwrap();
                }
            }
        });
        let mut client = DohClient::new(DialContext {
            endpoint: DnsEndpoint::parse(
                &format!("{address}/dns-query"),
                DnsProtocol::Https,
                Some("localhost"),
            )
            .unwrap(),
            query_timeout: Duration::from_secs(2),
            dial_timeout: Duration::from_secs(2),
            socket_budget: Default::default(),
            proxy: None,
        })
        .unwrap();
        Arc::get_mut(&mut client).unwrap().connector =
            honk_outbound::tls::build_dns_connector(true, DOH_ALPN_WIRE).unwrap();
        let instance = Uuid::new_v4().to_string();
        let store = Arc::new(FlowStore::new(
            instance.clone(),
            Arc::new(EventCounts::default()),
        ));
        for (index, name) in ["cold.example", "warm.example", "recovered.example"]
            .into_iter()
            .enumerate()
        {
            if index == 2 {
                let (session, _) = client
                    .session
                    .acquire(|| async { panic!("warm session") })
                    .await
                    .unwrap();
                session.driver.shutdown(Duration::ZERO).await;
            }
            let flow = Arc::new(
                store
                    .begin(
                        crate::observe::vocab::Network::Udp,
                        "127.0.0.1:31000".parse().unwrap(),
                        address,
                    )
                    .unwrap(),
            );
            let observer = flow.observer(11, None, "intercepted_query").unwrap();
            let query = build_dns_query(name, 1);
            let response = tokio::time::timeout(
                Duration::from_secs(3),
                observer.scope(client.exchange(&query, None)),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(super::super::is_valid_response(&query, &response));
            let view = store.test_detail(flow.id());
            assert_eq!(view["trace"]["status"], "complete", "{view:#}");
            let steps = view["trace"]["steps"].as_array().unwrap();
            let lookup = steps
                .iter()
                .find(|step| step["stage"] == "dns" && step["data"]["status"] == "succeeded")
                .unwrap();
            let physical: Vec<_> = steps
                .iter()
                .filter(|step| step["stage"] == "outbound" && step["data"]["kind"] == "transport")
                .collect();
            assert_eq!(physical.len(), if index == 1 { 0 } else { 2 }, "{view:#}");
            let attached: Vec<_> = steps
                .iter()
                .filter(|step| step["data"]["reason"] == "dns_transport_attached")
                .collect();
            assert_eq!(attached.len(), usize::from(index == 1), "{view:#}");
            let session: Vec<_> = steps
                .iter()
                .filter(|step| {
                    step["data"]["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.starts_with("dns_session_"))
                })
                .collect();
            let reasons: Vec<_> = session
                .iter()
                .map(|step| step["data"]["reason"].as_str().unwrap())
                .collect();
            assert_eq!(
                reasons,
                if index == 2 {
                    vec![
                        "dns_session_ready_failed",
                        "dns_session_retry_started",
                        "dns_session_ready_succeeded",
                    ]
                } else {
                    vec!["dns_session_ready_succeeded"]
                },
                "{view:#}"
            );
            assert!(session.iter().chain(attached.iter()).all(|step| {
                step["data"]["attempt_id"].is_null()
                    && step["data"]["lookup_id"] == lookup["data"]["lookup_id"]
                    && step["generation_id"] == lookup["generation_id"]
            }));
            assert!(
                session
                    .iter()
                    .all(|step| step["data"]["milestone"] == "unknown")
            );
            if index == 2 {
                assert!(session[0]["seq"].as_u64().unwrap() < physical[0]["seq"].as_u64().unwrap());
            }
            assert!(
                !steps
                    .iter()
                    .any(|step| step["data"]["reason"] == "target_confirmed"
                        || step["data"]["milestone"] == "first_reply")
            );
        }
        client.close(Duration::MAX).await;
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn deterministic_responses_preserve_the_live_session() {
        use super::super::DnsSocketBudget;
        use super::*;
        use crate::dns::endpoint::DnsEndpoint;
        use honk_config::types::DnsProtocol;
        use honk_dns::wire::build_dns_query;
        use std::sync::atomic::Ordering;

        let query = build_dns_query("example.com", 1);
        let mut answer = query.clone();
        answer[..2].fill(0);
        answer[2..4].copy_from_slice(&0x8180_u16.to_be_bytes());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let active_tasks = Arc::new(AtomicUsize::new(0));
        let budget = DnsSocketBudget::new(1);
        let (client, acceptor) = DohClient::loopback_pair(
            DialContext {
                endpoint: DnsEndpoint::parse(
                    &format!("{address}/dns-query"),
                    DnsProtocol::Https,
                    Some("localhost"),
                )
                .unwrap(),
                query_timeout: Duration::from_secs(1),
                dial_timeout: Duration::from_secs(2),
                socket_budget: budget.clone(),
                proxy: None,
            },
            active_tasks.clone(),
            Arc::new(crate::dns::upstream_pool::admission::AdmissionGate::new()),
        );
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut connection = h2::server::handshake(tls).await.unwrap();
            let mut responses = tokio::task::JoinSet::new();
            for (status, body) in [(400, Vec::new()), (200, vec![0; 3]), (200, answer)] {
                let (request, mut respond) = connection.accept().await.unwrap().unwrap();
                responses.spawn(async move {
                    let mut request = request.into_body();
                    while let Some(chunk) = request.data().await {
                        let chunk = chunk.unwrap();
                        request
                            .flow_control()
                            .release_capacity(chunk.len())
                            .unwrap();
                    }
                    let response = http::Response::builder().status(status).body(()).unwrap();
                    let mut stream = respond.send_response(response, body.is_empty()).unwrap();
                    if !body.is_empty() {
                        stream.send_data(Bytes::from(body), true).unwrap();
                    }
                });
            }
            assert!(
                !matches!(connection.accept().await, Some(Ok(_))),
                "unexpected query replay"
            );
            while let Some(result) = responses.join_next().await {
                result.unwrap();
            }
        });
        assert_eq!(budget.available_sockets(), 1);
        for _ in 0..2 {
            let error = client.exchange(&query, None).await.unwrap_err();
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<super::super::doh_message::DeterministicResponse>())
            );
            assert_eq!(
                budget.available_sockets(),
                0,
                "live H2 lost its socket credit"
            );
            assert_eq!(active_tasks.load(Ordering::SeqCst), 1);
        }
        let response = client.exchange(&query, None).await.unwrap();
        assert!(super::super::is_valid_response(&query, &response));
        assert_eq!(&response[..2], &query[..2]);
        assert_eq!(client.session.init_count(), 1);
        assert_eq!(budget.available_sockets(), 0);
        assert_eq!(active_tasks.load(Ordering::SeqCst), 1);
        client.close(Duration::MAX).await;
        assert_eq!(active_tasks.load(Ordering::SeqCst), 0);
        assert_eq!(budget.available_sockets(), 1);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn h2_body_rejects_hostile_multichunk_response_before_append() {
        // Given
        let mut body = DnsMessageBody::new("DoH", None).expect("body");
        body.push(&vec![0; 32_768]).expect("first chunk");

        // When
        let error = body
            .push(&vec![0; 32_768])
            .expect_err("oversized second chunk");

        // Then
        assert_eq!(body.len(), 32_768);
        assert!(error.downcast_ref::<DnsMessageTooLarge>().is_some());
    }

    #[test]
    fn h2_body_accepts_exact_protocol_boundary() {
        // Given
        let mut body =
            DnsMessageBody::new("DoH", Some(MAX_DNS_MESSAGE_SIZE)).expect("bounded body");

        // When
        body.push(&vec![0; MAX_DNS_MESSAGE_SIZE])
            .expect("exact boundary");

        // Then
        assert_eq!(body.len(), MAX_DNS_MESSAGE_SIZE);
    }

    #[test]
    fn h2_body_rejects_oversized_content_length_before_allocation() {
        // Given
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from_static("65536"),
        );

        // When
        let error = doh_content_length("DoH", &headers).expect_err("oversized content length");

        // Then
        assert!(error.downcast_ref::<DnsMessageTooLarge>().is_some());
    }
}
