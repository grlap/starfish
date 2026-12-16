//! QUIC transport protocol implementation (RFC 9000).
//!
//! Provides a from-scratch QUIC implementation built on `starfish-reactor`'s
//! `UdpSocket` and `rustls` for TLS 1.3 integration (RFC 9001). Includes
//! RFC 9002-compliant loss detection and congestion control (NewReno + Cubic).
//!
//! # Key Types
//!
//! - [`QuicConnection`] — a QUIC connection (client or server side)
//! - [`StreamReceiveSnapshot`] and [`StreamReceiveState`] — read-only receive lifecycle inspection
//! - [`InitialStreamGap`] — pending or resolved wait for byte zero on an unread peer stream
//! - [`QuicStream`] — a single QUIC stream implementing `AsyncRead + AsyncWrite`
//! - [`QuicClient`] — initiates QUIC connections
//! - [`QuicListener`] — accepts incoming QUIC connections (single-connection)
//! - [`QuicEndpoint`] — multi-connection server with DCID routing
//! - [`QuicError`] — typed transport, stream, and local-invariant failures
//! - [`DEFAULT_STREAM_SEND_TIMEOUT`] — default whole-buffer stream-send budget
//!
//! # Modules
//!
//! | Module | Description |
//! |--------|-------------|
//! | `packet` | Wire-format packet parsing and serialization (RFC 9000 §17) |
//! | `frame` | QUIC frame encode/decode (RFC 9000 §19) |
//! | `crypto` | Packet protection, AEAD, header protection (RFC 9001) |
//! | `transport` | Connection IDs, flow control, stream state machines |
//! | `recovery` | Loss detection and congestion control (RFC 9002) |
//! | `deadline` | Requested-deadline capture and timeout classification |
//! | `stream` | `AsyncRead`/`AsyncWrite` adapter and terminal receive classification |
//! | `stream_send` | Whole-buffer stream-send driver and retry accounting |
//! | `unstable_test_hooks` | Feature-and-cfg-gated invalid-state constructors for cross-crate regressions |

#[cfg(all(doctest, not(starfish_quic_unstable_test_hooks)))]
#[doc(hidden)]
#[doc = r#"
The Cargo feature alone must not make the corruption hooks nameable. This
compile-fail probe is deliberately enabled whenever the independent compiler
cfg is absent, including `cargo test --doc --features test-support`:

```compile_fail,E0432
use starfish_quic::unstable_test_hooks;
```
"#]
pub struct __LifecycleFeatureIsolationDoctest;

pub(crate) mod client;
pub(crate) mod connection;
pub(crate) mod crypto;
pub(crate) mod deadline;
pub(crate) mod error;
pub(crate) mod frame;
pub(crate) mod packet;
pub(crate) mod recovery;
pub(crate) mod server;
pub(crate) mod stream;
pub(crate) mod stream_send;
pub(crate) mod transport;

// Reject the compiler cfg unless the independently controlled Cargo feature is
// also enabled. Keep this comment non-rustdoc so the public module owns the API
// documentation below.
#[cfg(all(starfish_quic_unstable_test_hooks, not(feature = "test-support")))]
compile_error!(
    "starfish_quic_unstable_test_hooks is reserved for lifecycle tests and requires test-support"
);
/// Unstable protocol-corruption hooks for cross-crate lifecycle regressions.
///
/// This module exists only when the explicit `test-support` feature and the
/// `starfish_quic_unstable_test_hooks` compiler cfg are both enabled. Its name
/// is intentionally noisy: these functions manufacture invalid transport state
/// and are not supported application APIs. Additive Cargo feature unification
/// alone cannot expose the module in a production artifact. The compiler cfg is
/// reserved for this workspace's lifecycle-test lanes; downstream builds must
/// not set it.
#[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
pub mod unstable_test_hooks {
    use std::time::Instant;

    use crate::connection::QuicConnection;
    use crate::error::QuicError;
    use crate::server::{ConnectionHandle, QuicEndpoint};
    use crate::transport::stream_manager::StreamId;

    /// Create a connection receive side in defensive `DataRecvd`-without-final-size state.
    pub fn force_connection_data_received_without_final_size(
        connection: &mut QuicConnection,
        stream_id: StreamId,
    ) -> Result<(), QuicError> {
        connection.force_data_received_without_final_size_for_test(stream_id)
    }

    /// Simulate a peer's MAX_DATA limit during HTTP/3 critical stream setup.
    /// Set the initial limit before writing any stream bytes, then only raise it.
    pub fn set_connection_send_max(connection: &mut QuicConnection, limit: u64) {
        connection.set_send_max_for_test(limit);
    }

    /// Preload a connection's cancelled-receive ledger, leaving `available_slots` free.
    pub fn preload_connection_cancelled_receive_capacity(
        connection: &mut QuicConnection,
        available_slots: usize,
    ) {
        connection.preload_cancelled_receive_capacity_for_test(available_slots);
    }

    /// Feed an empty non-FIN opener or byte one before byte zero at the specified time.
    pub fn receive_connection_initial_gap(
        connection: &mut QuicConnection,
        stream_id: StreamId,
        empty_opener: bool,
        since: Instant,
    ) -> Result<(), QuicError> {
        connection.receive_initial_gap_for_test(stream_id, empty_opener, since)
    }

    /// Feed an empty non-FIN opener or byte one before byte zero on an endpoint.
    pub fn receive_endpoint_initial_gap(
        endpoint: &mut QuicEndpoint,
        handle: ConnectionHandle,
        stream_id: StreamId,
        empty_opener: bool,
        since: Instant,
    ) -> Result<(), QuicError> {
        endpoint.receive_initial_gap_for_test(handle, stream_id, empty_opener, since)
    }

    /// Create an endpoint receive side in defensive `DataRecvd`-without-final-size state.
    pub fn force_endpoint_data_received_without_final_size(
        endpoint: &mut QuicEndpoint,
        handle: ConnectionHandle,
        stream_id: StreamId,
    ) -> Result<(), QuicError> {
        endpoint.force_data_received_without_final_size_for_test(handle, stream_id)
    }

    /// Preload an endpoint connection's cancelled-receive ledger.
    pub fn preload_endpoint_cancelled_receive_capacity(
        endpoint: &mut QuicEndpoint,
        handle: ConnectionHandle,
        available_slots: usize,
    ) -> Result<(), QuicError> {
        endpoint.preload_cancelled_receive_capacity_for_test(handle, available_slots)
    }

    /// Force a managed connection's next send behind a future pacing deadline.
    pub fn set_endpoint_connection_next_paced_send_time(
        endpoint: &mut QuicEndpoint,
        handle: ConnectionHandle,
        deadline: Instant,
    ) -> Result<(), QuicError> {
        endpoint.set_connection_next_paced_send_time_for_test(handle, deadline)
    }

    /// Build a deliberately truncated Initial routed to an endpoint connection.
    ///
    /// The header is parseable and carries the selected connection's DCID, but
    /// its protected payload is absent. Sending it to the endpoint exercises a
    /// focused routing failure without exposing connection IDs to production
    /// APIs.
    pub fn truncated_initial_for_endpoint_connection(
        endpoint: &QuicEndpoint,
        handle: ConnectionHandle,
    ) -> Result<Vec<u8>, QuicError> {
        endpoint.truncated_initial_for_connection_for_test(handle)
    }
}

// Re-export key types at crate root for convenience.
pub use client::{QuicClient, QuicClientConfig};
pub use connection::{
    ConnectionState, QuicConnection, StreamReceiveSnapshot, StreamReceiveState,
    DEFAULT_STREAM_SEND_TIMEOUT,
};
pub use error::{QuicError, TransportErrorCode};
pub use packet::{decode_varint, encode_varint, MAX_VARINT};
pub use server::{
    ConnectionHandle, QuicEndpoint, QuicListener, QuicServerConfig,
    DEFAULT_MAX_ENDPOINT_CONNECTIONS,
};
pub use stream::QuicStream;
pub use transport::stream_manager::{InitialStreamGap, StreamId};
