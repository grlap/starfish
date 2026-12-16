//! Weighted service for competing HTTP/3 responses and bounded peer priority hints.

use super::*;
use crate::h3::H3Priority;

const QUANTUM: usize = 4096;

// While application writes are progressing, sample feedback by elapsed time.
// An exhausted batch can wait for credit immediately. Neither cadence depends
// on the number of bytes or bursts that fit in the peer's current window.
fn feedback_wait(all_blocked: bool, next: Instant, now: Instant) -> Option<Duration> {
    if all_blocked {
        Some(ENDPOINT_SEND_DRIVE_SLICE)
    } else if now >= next {
        Some(ENDPOINT_ZERO_PROGRESS_DELAY)
    } else {
        None
    }
}

fn priority_field(bytes: &[u8]) -> Option<H3Priority> {
    let fields: sfv::Dictionary = sfv::Parser::new(bytes).parse().ok()?;
    let item = |name: &str| match fields.get(name)? {
        sfv::ListEntry::Item(item) => Some(&item.bare_item),
        _ => None,
    };
    let urgency = item("u")
        .and_then(|v| v.as_integer())
        .map(i64::from)
        .filter(|v| (0..=7).contains(v))
        .unwrap_or(3) as u8;
    let incremental = item("i").and_then(|v| v.as_boolean()).unwrap_or(false);
    Some(H3Priority::new(urgency, incremental))
}

struct Response {
    id: u64,
    wire: Vec<u8>,
    pos: usize,
    service: u128,
    urgency: u8,
    blocked: bool,
}

impl Response {
    fn end_of_burst(&self, priority: H3Priority) -> usize {
        let bytes = if priority.incremental {
            QUANTUM
        } else {
            4 * QUANTUM
        };
        self.pos.saturating_add(bytes).min(self.wire.len())
    }

    fn advance(&mut self, written: usize, priority: H3Priority) {
        self.pos += written;
        self.service += (written as u128) << priority.urgency;
    }

    fn priority(&self, priorities: &HashMap<u64, H3Priority>) -> H3Priority {
        priorities
            .get(&self.id)
            .copied()
            .unwrap_or_else(|| H3Priority::new(3, false))
    }
}

fn next_send(
    responses: &mut [Response],
    priorities: &HashMap<u64, H3Priority>,
    retry_blocked: bool,
) -> Option<(usize, H3Priority)> {
    // Measure debt relative to runnable competitors. A blocked stream cannot
    // accumulate credit for bytes another stream sent while it was alone.
    let floor = responses
        .iter()
        .filter(|r| !r.blocked)
        .map(|r| r.service)
        .min()
        .unwrap_or(0);
    for r in responses.iter_mut() {
        r.service = r.service.saturating_sub(floor);
        let urgency = r.priority(priorities).urgency;
        if urgency != r.urgency {
            // Only outstanding service debt changes weight on a live update.
            r.service = (r.service >> r.urgency) << urgency;
            r.urgency = urgency;
        }
        if retry_blocked {
            r.blocked = false;
        }
    }
    responses
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.blocked)
        .map(|(i, r)| (i, r.priority(priorities)))
        .min_by_key(|(i, p)| (responses[*i].service, p.urgency, responses[*i].id))
}

impl H3ServerConnection {
    pub(super) fn record_request_priority(&mut self, stream_id: u64, headers: &http::HeaderMap) {
        let mut fields = headers.get_all("priority").iter();
        if let Some(first) = fields.next() {
            let mut value = first.as_bytes().to_vec();
            for field in fields {
                value.push(b',');
                value.extend_from_slice(field.as_bytes());
            }
            self.record_peer_priority(stream_id, &value);
        }
    }

    pub(super) fn record_peer_priority(&mut self, id: u64, bytes: &[u8]) {
        let Some(priority) = priority_field(bytes) else {
            return;
        };
        if self.priorities.len() >= crate::MAX_TRACKED_REQUEST_METHODS
            && !self.priorities.contains_key(&id)
        {
            // Speculative hints for future streams must yield space to accepted requests.
            let Some(victim) = self
                .priorities
                .keys()
                .copied()
                .find(|key| !self.request_methods.contains_key(key))
            else {
                return;
            };
            self.priorities.remove(&victim);
        }
        self.priorities.insert(id, priority);
    }

    /// Send competing buffered responses on a single connection. Peer urgency
    /// weights byte service, and incremental responses use shorter bursts. This
    /// weighted policy keeps lower urgency streams progressing under sustained load;
    /// non-incremental responses at equal urgency take turns in larger bursts.
    /// A stream with exhausted QUIC flow-control credit yields to other ready
    /// streams. If congestion holds a burst in the transport queue, drive
    /// feedback before choosing another response. Success means the batch's
    /// STREAM frames have left the send queue. Peer acknowledgments can follow.
    /// A peer-stopped member is skipped and the remaining responses continue.
    /// Dropping the future cancels unfinished members after transmission starts.
    pub async fn send_responses(
        &mut self,
        responses: Vec<(u64, http::Response<Vec<u8>>)>,
    ) -> Result<(), HttpError> {
        let budget = self.enter_deadline(OwnerDeadline {
            at: Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT,
            request: None,
        });
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.open_control_stream().await?;
        self.poll_control().await?;
        if responses.len() > self.request_methods.len() {
            return Err(h3_message_error("batch exceeds outstanding request count"));
        }
        let mut pending = Vec::with_capacity(responses.len());
        let mut ids = HashSet::new();
        for (id, response) in responses {
            if !ids.insert(id) {
                return Err(h3_message_error("duplicate response stream in batch"));
            }
            let wire = self.response_wire(id, &response)?;
            pending.push(Response {
                id,
                wire,
                pos: 0,
                service: 0,
                urgency: 3,
                blocked: false,
            });
        }
        Batch {
            conn: self,
            pending,
            started: false,
        }
        .send(&budget)
        .await?;

        if !ids.is_empty() {
            self.drain_queued_streams(|id| ids.contains(&id)).await?;
        }
        Ok(())
    }
}

struct Batch<'a> {
    conn: &'a mut H3ServerConnection,
    pending: Vec<Response>,
    started: bool,
}

impl Batch<'_> {
    async fn send(&mut self, budget: &DeadlineScope) -> Result<(), HttpError> {
        self.conn.flush_qpack_stream_data().await?;
        let handle = self.conn.handle;
        let mut next_feedback = Instant::now() + ENDPOINT_SEND_DRIVE_SLICE;
        while !self.pending.is_empty() {
            let all_blocked = self.pending.iter().all(|r| r.blocked);
            let wait = feedback_wait(all_blocked, next_feedback, Instant::now());
            if let Some(slice) = wait {
                let result = {
                    let mut endpoint = self.conn.acquire_endpoint().await?;
                    let remaining = budget.remaining()?;
                    classify_owner_poll_drive_result(
                        endpoint
                            .drive_connection_with_timeout(
                                handle,
                                &Some(IOTimeout::Duration(remaining.min(slice))),
                            )
                            .await,
                    )
                };
                self.conn.terminalize_connection_result(result).await?;
                next_feedback = Instant::now() + ENDPOINT_SEND_DRIVE_SLICE;
            }
            self.conn.poll_control().await?;
            let (index, priority) =
                next_send(&mut self.pending, &self.conn.priorities, wait.is_some())
                    .expect("nonempty batch with credit retried after a blocked drive");
            let r = &mut self.pending[index];
            let end = r.end_of_burst(priority);
            let n = {
                let mut endpoint = self.conn.acquire_endpoint().await?;
                if endpoint.has_queued_stream_data(handle)? {
                    // Flow-control credit can far exceed cwnd. Leave the next
                    // burst with the scheduler until the previous one can go on
                    // the wire. The drive also receives fresh PRIORITY_UPDATEs.
                    drop(endpoint);
                    self.conn.poll().await?;
                    self.conn.flush_endpoint_connection().await?;
                    continue;
                }
                match endpoint.stream_send(handle, r.id, &r.wire[r.pos..end], end == r.wire.len()) {
                    Ok(n) => Some(n),
                    Err(QuicError::Transport(
                        starfish_quic::TransportErrorCode::StreamStateError,
                        _,
                    )) if endpoint.connection_state(handle)?
                        == starfish_quic::ConnectionState::Connected
                        && endpoint.stream_send_closed(handle, r.id)? =>
                    {
                        None
                    }
                    Err(e) => return Err(HttpError::Quic(e)),
                }
            };
            let Some(n) = n else {
                self.conn.finish_failed_request(r.id);
                self.pending.swap_remove(index);
                continue;
            };
            if n == 0 {
                r.blocked = true;
                continue;
            }
            self.started = true;
            r.advance(n, priority);
            budget.set(OwnerDeadline {
                at: Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT,
                request: None,
            });
            // QUIC owns a complete response and its FIN once stream_send accepts
            // the final bytes. A cancelled flush can still retry that datagram.
            if r.pos == r.wire.len() {
                self.conn.request_methods.remove(&r.id);
                self.conn.priorities.remove(&r.id);
                self.pending.swap_remove(index);
            }
            self.conn.flush_endpoint_connection().await?;
        }
        Ok(())
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if !self.started {
            return;
        }
        for response in &self.pending {
            self.conn.finish_failed_request(response.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dropping_batch_before_quic_accepts_response_bytes_preserves_request_slots() {
        use crate::h3::test_support::make_configs;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let (config, _) = make_configs();
            let listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            let mut conn = H3ServerConnection::new(
                listener.endpoint.clone(),
                listener.deferred_abandons.clone(),
                22,
            );
            conn.request_methods.insert(0, http::Method::GET);
            let _held = listener.endpoint.acquire().await;
            {
                let budget = conn.enter_deadline(OwnerDeadline {at: Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT, request: None});
                let mut batch = Batch {
                    conn: &mut conn,
                    pending: vec![Response {
                        id: 0,
                        wire: vec![1],
                        pos: 0,
                        service: 0,
                        urgency: 3,
                        blocked: false,
                    }],
                    started: false,
                };
                let mut send = Box::pin(batch.send(&budget));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            // The endpoint stays locked as the no-progress budget expires.
            {
                let budget = conn.enter_deadline(OwnerDeadline {at: Instant::now() + Duration::from_millis(10), request: None});
                let mut batch = Batch { conn: &mut conn, started: false, pending: vec![Response {
                    id: 0, wire: vec![1], pos: 0, service: 0, urgency: 3, blocked: true
                }] };
                let error = batch.send(&budget).await.unwrap_err();
                drop(batch);
                assert!(matches!(error, HttpError::Quic(QuicError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
                // A nested final drain must inherit the exhausted budget, even
                // if it is still waiting for its first endpoint acquisition.
                let error = conn.flush_finished_stream(0).await.unwrap_err();
                assert!(matches!(error, HttpError::Quic(QuicError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
            }
            assert!(conn.operation_deadline.get().is_none());
            assert_eq!(conn.request_methods.get(&0), Some(&http::Method::GET));
            assert!(!conn.deferred_cleanup.borrow().scheduled);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn final_batch_burst_leaves_the_queue_before_return() {
        check_final_burst(ResponseMode::Batch);
    }

    #[test]
    fn buffered_response_drains_data_and_fin_before_return() {
        check_final_burst(ResponseMode::Buffered);
    }

    #[test]
    fn endpoint_response_services_control_before_receiving_more_stream_credit() {
        use crate::h3::test_support::{
            make_configs, read_response_after_control_burst, test_phase_timeout,
        };
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let (mut sc, cc) = make_configs();
            sc.initial_max_stream_data = 64;
            let mut listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), sc)
                .await
                .unwrap();
            let addr = listener.local_addr();
            let body = vec![42; 600 * 1024];
            let expected = body.clone();
            let complete = Rc::new(Cell::new(false));
            let done = crate::h3::test_support::CompletionFlagOnDrop::new(complete.clone());
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let _done = done;
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let request = http::Request::get("https://localhost/")
                        .body(vec![])
                        .unwrap();
                    let id = client.send_request(request).await.unwrap();
                    read_response_after_control_burst(
                        &mut client,
                        id,
                        &expected,
                        Instant::now() + test_phase_timeout(),
                    )
                    .await;
                })
            });
            let mut conn = listener.accept().await.unwrap();
            let (id, _) = conn.recv_request().await.unwrap().unwrap();
            conn.send_response(id, http::Response::new(body))
                .await
                .unwrap();
            assert!(!conn.request_methods.contains_key(&id));
            assert!(!conn
                .endpoint
                .acquire()
                .await
                .has_queued_stream_data(conn.handle)
                .unwrap());
            // Under a control burst, loopback may still need loss recovery.
            let deadline = Instant::now() + test_phase_timeout();
            while !complete.get() {
                assert!(Instant::now() < deadline, "response recovery");
                conn.poll().await.unwrap();
            }
            client.await;
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn focused_receive_activity_cannot_restart_a_stalled_send_deadline() {
        crate::h3::test_support::prepare_clock_history(starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
        use crate::h3::test_support::{late_send_start, make_configs, test_phase_timeout};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::cooperative_yield;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = make_configs();
            let mut listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
            let addr = listener.local_addr();
            let start = Rc::new(Cell::new(false));
            let stop = Rc::new(Cell::new(false));
            let (ready, done) = (start.clone(), stop.clone());
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| r.spawn_with_result(async move {
                let mut client = crate::H3Client::connect(addr, "localhost", cc).await.unwrap();
                let request = http::Request::get("https://localhost/").body(vec![]).unwrap();
                let id = client.send_request(request).await.unwrap();
                while !ready.get() {
                    assert!(Instant::now() < deadline);
                    cooperative_yield().await;
                }
                // Supply authenticated traffic but never read response bytes.
                while !done.get() {
                    assert!(Instant::now() < deadline, "traffic extended the send deadline");
                    client.connection_mut().send_priority_update(id, b"u=2").await.unwrap();
                    wait_for_endpoint_retry(Duration::from_millis(5)).await.unwrap();
                }
            }));
            let mut conn = listener.accept().await.unwrap();
            let (id, _) = conn.recv_request().await.unwrap().unwrap();
            start.set(true);
            let timeout = Some(IOTimeout::Duration(ENDPOINT_SEND_DRIVE_SLICE));
            while !conn.endpoint.acquire().await.drive_connection_with_timeout_progress(conn.handle, &timeout).await.unwrap() {
                assert!(Instant::now() < deadline, "no focused receive activity");
            }
            let response = http::Response::new(vec![1; 300 * 1024]);
            let wire = conn.response_wire(id, &response).unwrap();
            let error = conn.send_response_wire(id, &wire, late_send_start()).await.unwrap_err();
            stop.set(true);
            assert!(matches!(error, HttpError::Quic(QuicError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
            assert!(Instant::now() < deadline);
            assert!(!conn.request_methods.contains_key(&id));
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn endpoint_response_drain_uses_remaining_send_time() {
        crate::h3::test_support::prepare_clock_history(starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
        check_final_burst(ResponseMode::LateFin);
    }

    #[test]
    fn streaming_response_drains_data_and_fin_before_return() {
        check_final_burst(ResponseMode::Streaming);
    }

    #[test]
    fn endpoint_peer_stop_after_fin_acceptance_completes_drain() {
        check_final_burst(ResponseMode::StopBuffered);
        check_final_burst(ResponseMode::StopStreaming);
    }

    #[derive(Clone, Copy)]
    enum ResponseMode {
        StopBuffered,
        StopStreaming,
        Batch,
        Buffered,
        LateFin,
        Streaming,
    }

    fn check_final_burst(mode: ResponseMode) {
        use crate::h3::test_support::{make_configs, test_phase_timeout};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::cooperative_yield;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (config, client_config) = make_configs();
            let mut listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            let address = listener.local_addr();
            let allow_feedback = Rc::new(Cell::new(false));
            let client_gate = allow_feedback.clone();
            let late_fin = matches!(mode, ResponseMode::LateFin);
            let stop = matches!(mode, ResponseMode::StopBuffered | ResponseMode::StopStreaming);
            let resume = allow_feedback.clone();
            // Non-incremental service accepts this complete response in one burst.
            let body = vec![0x61; 15 * 1024];
            let expected = body.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(address, "localhost", client_config)
                        .await
                        .unwrap();
                    let request = || {
                        http::Request::get("https://localhost/")
                            .body(vec![])
                            .unwrap()
                    };
                    client.send_request(request()).await.unwrap();
                    let id = client.send_request(request()).await.unwrap();
                    let deadline = Instant::now() + test_phase_timeout();
                    while !client_gate.get() {
                        assert!(
                            Instant::now() < deadline,
                            "final burst never blocked in QUIC"
                        );
                        cooperative_yield().await;
                    }
                    if stop {
                        crate::h3::test_support::stop_queued_response(&mut client, id).await;
                        return;
                    }
                    crate::h3::test_support::wait_for_response_fin(&mut client, id).await;
                    assert_eq!(client.recv_response(id).await.unwrap().body(), &expected);
                })
            });
            let mut conn = listener.accept().await.unwrap();
            let (filler, _) = conn.recv_request().await.unwrap().unwrap();
            conn.open_control_stream().await.unwrap();
            conn.flush_endpoint_connection().await.unwrap();
            let handle = conn.handle;
            let lock = conn.endpoint.clone();
            let (id, stream) = match mode {
                ResponseMode::Streaming | ResponseMode::StopStreaming => {
                    let (_, mut exchange) = conn.accept_exchange().await.unwrap();
                    assert!(exchange.recv().await.unwrap().is_none());
                    (exchange.stream_id(), Some(exchange))
                }
                _ => (conn.recv_request().await.unwrap().unwrap().0, None),
            };
            {
                let mut ep = lock.acquire().await;
                let filler_bytes = vec![0; 64 * 1024];
                assert_eq!(
                    ep.stream_send(handle, filler, &filler_bytes, false)
                        .unwrap(),
                    filler_bytes.len()
                );
                ep.flush_connection_with_timeout(
                    handle,
                    &Some(IOTimeout::Duration(test_phase_timeout())),
                )
                .await
                .unwrap();
                assert!(ep.has_queued_stream_data(handle).unwrap());
                // Drop the unsent filler. Its transmitted packets still occupy cwnd.
                ep.abandon_stream(handle, filler, error::H3_REQUEST_CANCELLED)
                    .unwrap();
                assert!(!ep.has_queued_stream_data(handle).unwrap());
            }
            let observer_lock = lock.clone();
            let observer = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let deadline = Instant::now() + test_phase_timeout();
                    loop {
                        assert!(
                            Instant::now() < deadline,
                            "final FIN never reached the congested queue"
                        );
                        {
                            let mut ep = observer_lock.acquire().await;
                            if ep.stream_send_closed(handle, id).unwrap() {
                                ep.flush_connection_with_timeout(
                                    handle,
                                    &Some(IOTimeout::Duration(test_phase_timeout())),
                                )
                                .await
                                .unwrap();
                                assert!(
                                    ep.has_queued_stream_data(handle).unwrap(),
                                    "final flush must leave STREAM data queued"
                                );
                                if !late_fin {
                                    allow_feedback.set(true);
                                }
                                return;
                            }
                        }
                        cooperative_yield().await;
                    }
                })
            });
            if let Some(mut exchange) = stream {
                exchange
                    .send_response_headers(&crate::h3::connection::text_fields(&[(
                        ":status", "200",
                    )]))
                    .await
                    .unwrap();
                exchange.send_data(&body).await.unwrap();
                exchange.finish_send().await.unwrap();
            } else {
                drop(stream);
                let response = http::Response::new(body);
                if matches!(mode, ResponseMode::Batch) {
                    conn.send_responses(vec![(id, response)]).await.unwrap();
                } else if late_fin {
                    let wire = conn.response_wire(id, &response).unwrap();
                    let started = crate::h3::test_support::late_send_start();
                    let waiting = Instant::now();
                    let error = conn.send_response_wire(id, &wire, started).await.unwrap_err();
                    assert!(waiting.elapsed() < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT, "drain restarted the send deadline");
                    assert!(matches!(error, HttpError::Quic(QuicError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
                    assert!(conn.operation_deadline.get().is_none());
                    assert!(!conn.request_methods.contains_key(&id));
                    assert!(lock.acquire().await.stream_send_closed(handle, id).unwrap());
                    // FIN was committed. Subsequent driving must send the
                    // original tail without retrying the whole response.
                    resume.set(true);
                    conn.flush_finished_stream(id).await.unwrap();
                } else {
                    conn.send_response(id, response).await.unwrap();
                }
            }
            assert!(
                !lock.acquire().await.has_queued_stream_data(handle).unwrap(),
                "sender returned with queued response data"
            );
            if stop {
                assert_eq!(
                    lock.acquire().await.connection_state(handle).unwrap(),
                    starfish_quic::ConnectionState::Connected
                );
            }
            observer.await;
            // No further owner drive: the client must already be able to receive FIN.
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    // Exercise the public batch sender on loopback. The server-side observer
    // releases the client only when a real flush leaves STREAM frames queued.
    #[test]
    fn live_priority_update_changes_service_under_congestion() {
        use crate::h3::test_support::{make_configs, test_phase_timeout};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::cooperative_yield;

        const BODY: usize = 320 * 1024;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (server_config, client_config) = make_configs();
        let reactor = Reactor::new();
        let congested = Rc::new(Cell::new(false));
        let peer_ready = congested.clone();
        let server = reactor.spawn_with_result(async move {
            let mut listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .unwrap();
            let address = listener.local_addr();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(address, "localhost", client_config)
                        .await
                        .unwrap();
                    let request = || {
                        http::Request::get("https://localhost/batch")
                            .body(vec![])
                            .unwrap()
                    };
                    let conn = client.connection_mut();
                    for (id, field) in [(0, b"u=6, i"), (4, b"u=0, i"), (8, b"u=7, i")] {
                        conn.send_priority_update(id, field).await.unwrap();
                    }
                    let promoted = client.send_request(request()).await.unwrap();
                    let stopped = client.send_request(request()).await.unwrap();
                    let sibling = client.send_request(request()).await.unwrap();
                    let ready = client.send_request(request()).await.unwrap();
                    client.recv_response(ready).await.unwrap();
                    let deadline = Instant::now() + test_phase_timeout();
                    while !peer_ready.get() {
                        assert!(Instant::now() < deadline, "server did not report a queued burst");
                        starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep(
                            Duration::from_millis(1),
                        ).await;
                    }
                    let conn = client.connection_mut();
                    conn.send_priority_update(stopped, b"u=7, i").await.unwrap();
                    conn.send_priority_update(promoted, b"u=0, i")
                        .await
                        .unwrap();

                    assert_eq!(
                        client.recv_response(promoted).await.unwrap().body(),
                        &vec![promoted as u8; BODY]
                    );
                    // Count both the wire prefix already prefetched by the
                    // buffered reader and any contiguous bytes still in QUIC.
                    // With the old urgency this stream would have received at
                    // least its initial 256 KiB before the promoted one finished.
                    let quic = client.connection_mut().quic_mut();
                    let mut old_service = quic.inspect_stream_receive(stopped).unwrap().read_offset() as usize;
                    let mut buf = [0; 4096];
                    loop {
                        let (n, fin) = quic.stream_recv(stopped, &mut buf).unwrap();
                        assert!(!fin);
                        old_service += n;
                        if n == 0 {
                            break;
                        }
                    }
                    assert!(
                        (1..128 * 1024).contains(&old_service),
                        "old-priority bytes: {old_service}"
                    );
                    assert!(client.connection_mut().abandon_request(stopped).unwrap());
                    assert_eq!(
                        client.recv_response(sibling).await.unwrap().body(),
                        &vec![sibling as u8; BODY]
                    );
                    client.send(request()).await.unwrap();
                })
            });
            let mut conn = listener.accept().await.unwrap();
            let mut responses = Vec::new();
            for _ in 0..3 {
                let (id, _) = conn.recv_request().await.unwrap().unwrap();
                responses.push((id, http::Response::new(vec![id as u8; BODY])));
            }
            let (ready, _) = conn.recv_request().await.unwrap().unwrap();
            conn.send_response(ready, http::Response::new(vec![]))
                .await
                .unwrap();
            let first = responses[0].0;
            assert!(conn
                .send_responses(vec![
                    (first, http::Response::new(vec![])),
                    (first, http::Response::new(vec![]))
                ])
                .await
                .is_err());
            assert!(conn
                .send_responses(vec![(ready, http::Response::new(vec![]))])
                .await
                .is_err());

            let handle = conn.handle;
            let lock = conn.endpoint.clone();
            let observer = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let deadline = Instant::now() + test_phase_timeout();
                    loop {
                        assert!(
                            Instant::now() < deadline,
                            "batch never reached congestion backpressure"
                        );
                        {
                            let mut endpoint = lock.acquire().await;
                            endpoint
                                .flush_connection_with_timeout(
                                    handle,
                                    &Some(IOTimeout::Duration(test_phase_timeout())),
                                )
                                .await
                                .unwrap();
                            if endpoint.has_queued_stream_data(handle).unwrap() {
                                congested.set(true);
                                return;
                            }
                        }
                        cooperative_yield().await;
                    }
                })
            });
            conn.send_responses(responses).await.unwrap();
            observer.await;
            assert!(conn.request_methods.is_empty());
            assert!(conn.priorities.is_empty());
            let (done, _) = conn.recv_request().await.unwrap().unwrap();
            conn.send_response(done, http::Response::new(vec![]))
                .await
                .unwrap();
            client.await;
        });
        reactor.run();
        server.unwrap_result();
    }

    #[test]
    fn feedback_waits_for_a_due_timer_or_a_fully_blocked_batch() {
        let now = Instant::now();
        let due = now + ENDPOINT_SEND_DRIVE_SLICE;
        assert_eq!(feedback_wait(false, due, now), None);
        assert_eq!(
            feedback_wait(false, due, due),
            Some(ENDPOINT_ZERO_PROGRESS_DELAY)
        );
        assert_eq!(
            feedback_wait(true, due, now),
            Some(ENDPOINT_SEND_DRIVE_SLICE)
        );
    }

    #[test]
    fn peer_urgency_weights_service_and_incremental_shortens_bursts() {
        let mut priorities = HashMap::new();
        priorities.insert(0, priority_field(b"u=3, i=?0").unwrap());
        priorities.insert(4, priority_field(b"u=1, i, ignored=4").unwrap());
        assert!(priority_field(b"u=\"").is_none());
        let mut streams: Vec<_> = [0, 4]
            .into_iter()
            .map(|id| Response {
                id,
                wire: vec![0; QUANTUM * 128],
                pos: 0,
                service: 0,
                urgency: 3,
                blocked: false,
            })
            .collect();
        let (first, priority) = next_send(&mut streams, &priorities, false).unwrap();
        assert_eq!(streams[first].id, 4);
        assert_eq!(streams[first].end_of_burst(priority), QUANTUM);
        for _ in 0..32 {
            let (i, p) = next_send(&mut streams, &priorities, false).unwrap();
            let bytes = streams[i].end_of_burst(p) - streams[i].pos;
            streams[i].advance(bytes, p);
        }
        assert!(streams[0].pos >= QUANTUM * 4);
        assert!(streams[1].pos >= 3 * streams[0].pos);
        streams[1].blocked = true;
        for _ in 0..8 {
            let (i, p) = next_send(&mut streams, &priorities, false).unwrap();
            assert_eq!(i, 0);
            streams[i].advance(QUANTUM, p);
        }
        // Both streams have sent bytes. Promote the one that kept sending
        // during its competitor's flow-control stall, then restore credit.
        priorities.insert(0, H3Priority::new(0, true));
        priorities.insert(4, H3Priority::new(6, true));
        assert_eq!(next_send(&mut streams, &priorities, true).unwrap().0, 0);
    }
}
