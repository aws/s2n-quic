// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! TLS server support.
//!
//! This implements handling incoming TLS connections. These are accepted on the same TCP port pool as
//! dcQUIC streams, and upon being detected as a TLS connection are forwarded into a separate
//! runtime (via [`TlsServer::spawn`]) for handshaking. Once the handshake completes the stream is
//! built and returned to the application via the normal `accept()`.
//!
//! As of writing, there's no throttling/limiting on accepted connections during handshaking,
//! unlike dcQUIC streams which will limit concurrency in the acceptor and remove slow handshaking
//! streams.
//!
//! All of this is also off by default since the TlsServer isn't built.

use super::accept;
use crate::{
    event,
    event::EndpointPublisher,
    path::secret,
    stream::{
        environment::{tokio::Environment, Environment as _},
        TlsConnectionBuilder,
    },
};
use s2n_quic_core::time::{Clock as _, Timestamp};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;

pub struct Builder {
    rt: Arc<tokio::runtime::Runtime>,
    config: Arc<dyn TlsConnectionBuilder>,
    timeout: Duration,
}

impl Builder {
    pub fn new(rt: Arc<tokio::runtime::Runtime>, config: Arc<dyn TlsConnectionBuilder>) -> Self {
        Self {
            rt,
            config,
            timeout: Duration::from_secs(1),
        }
    }

    /// Set a timeout for negotiating incoming TLS handshakes.
    ///
    /// After this timeout elapses, the stream is closed.
    pub fn with_negotiate_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(crate) fn build<Sub>(
        self,
        sender: accept::Sender<Sub>,
        env: Environment<Sub>,
        map: secret::Map,
        accept_flavor: accept::Flavor,
    ) -> TlsServer<Sub>
    where
        Sub: event::Subscriber + Clone,
    {
        TlsServer::new(
            self.rt,
            self.config,
            sender,
            env,
            map,
            accept_flavor,
            self.timeout,
        )
    }
}

#[derive(Clone)]
pub struct TlsServer<Sub>
where
    Sub: event::Subscriber + Clone,
{
    rt: Option<Arc<tokio::runtime::Runtime>>,
    config: Arc<dyn TlsConnectionBuilder>,
    sender: accept::Sender<Sub>,
    env: Environment<Sub>,
    map: secret::Map,
    accept_flavor: accept::Flavor,
    timeout: std::time::Duration,
}

impl<Sub> Drop for TlsServer<Sub>
where
    Sub: event::Subscriber + Clone,
{
    fn drop(&mut self) {
        #[expect(
            clippy::unwrap_used,
            reason = "rt is always Some until it is taken here during drop"
        )]
        if let Some(rt) = Arc::into_inner(self.rt.take().unwrap()) {
            rt.shutdown_background();
        }
    }
}

impl<Sub> TlsServer<Sub>
where
    Sub: event::Subscriber + Clone,
{
    fn new(
        rt: Arc<tokio::runtime::Runtime>,
        config: Arc<dyn TlsConnectionBuilder>,
        sender: accept::Sender<Sub>,
        env: Environment<Sub>,
        map: secret::Map,
        accept_flavor: accept::Flavor,
        timeout: Duration,
    ) -> Self {
        TlsServer {
            rt: Some(rt),
            sender,
            config,
            env,
            map,
            accept_flavor,
            timeout,
        }
    }

    pub(crate) fn spawn(
        &self,
        socket: super::LazyBoundStream,
        remote_address: s2n_quic_core::inet::SocketAddress,
        local_address: s2n_quic_core::inet::SocketAddress,
        buffer: crate::msg::recv::Message,
        kernel_accept_time: Timestamp,
    ) {
        match self.spawn_inner(
            socket,
            remote_address,
            local_address,
            buffer,
            kernel_accept_time,
        ) {
            Ok(()) => {}
            Err(error) => {
                self.env
                    .endpoint_publisher()
                    .on_acceptor_tcp_tls_stream_rejected(
                        event::builder::AcceptorTcpTlsStreamRejected {
                            remote_address: &remote_address,
                            local_address: &local_address,
                            sojourn_time: self
                                .env
                                .clock()
                                .get_time()
                                .saturating_duration_since(kernel_accept_time),
                            error: &error.into(),
                        },
                    );
            }
        }
    }

    fn spawn_inner(
        &self,
        socket: super::LazyBoundStream,
        remote_addr: s2n_quic_core::inet::SocketAddress,
        local_addr: s2n_quic_core::inet::SocketAddress,
        buffer: crate::msg::recv::Message,
        kernel_accept_time: Timestamp,
    ) -> Result<(), s2n_tls::error::Error> {
        let conn = self.config.build_connection(s2n_tls::enums::Mode::Server)?;

        // FIXME: Rather than cloning we can keep accessing them from `self` if we used poll-like
        // workers. This would also let us constrain concurrency and prioritize handshakes
        // (LIFO/FIFO/etc) more intelligently.
        let sender = self.sender.clone();
        let env = self.env.clone();
        let map = self.map.clone();
        let flavor = self.accept_flavor;
        let timeout = self.timeout;
        #[expect(
            clippy::unwrap_used,
            reason = "rt is always Some until Self is dropped"
        )]
        let rt = self.rt.as_ref().unwrap();
        rt.spawn(async move {
            let fut = accept_conn(
                socket,
                remote_addr,
                buffer,
                conn,
                sender,
                &env,
                map,
                flavor,
                kernel_accept_time,
            );

            let result = tokio::time::timeout(timeout, fut)
                .await
                .unwrap_or_else(|_| Err(std::io::Error::from(std::io::ErrorKind::TimedOut)));

            if let Err(error) = result {
                if error.get_ref().is_some_and(|e| e.is::<Synthetic>()) {
                    env.endpoint_publisher()
                        .on_acceptor_tcp_synthetic_tls_stream_rejected(
                            event::builder::AcceptorTcpSyntheticTlsStreamRejected {
                                remote_address: &remote_addr,
                                local_address: &local_addr,
                                sojourn_time: env
                                    .clock()
                                    .get_time()
                                    .saturating_duration_since(kernel_accept_time),
                                error: &error,
                            },
                        );
                } else {
                    env.endpoint_publisher()
                        .on_acceptor_tcp_tls_stream_rejected(
                            event::builder::AcceptorTcpTlsStreamRejected {
                                remote_address: &remote_addr,
                                local_address: &local_addr,
                                sojourn_time: env
                                    .clock()
                                    .get_time()
                                    .saturating_duration_since(kernel_accept_time),
                                error: &error,
                            },
                        );
                }
            }
        });
        Ok(())
    }
}

#[derive(thiserror::Error, Debug)]
#[error("synthetic failure: {0}")]
struct Synthetic(#[source] std::io::Error);

impl From<Synthetic> for std::io::Error {
    fn from(value: Synthetic) -> Self {
        std::io::Error::new(value.0.kind(), value)
    }
}

async fn accept_conn<Sub: event::Subscriber + Clone>(
    socket: super::LazyBoundStream,
    remote_addr: s2n_quic_core::inet::SocketAddress,
    buffer: crate::msg::recv::Message,
    conn: crate::stream::TlsConnection,
    sender: accept::Sender<Sub>,
    env: &Environment<Sub>,
    map: secret::Map,
    flavor: accept::Flavor,
    kernel_accept_time: Timestamp,
) -> std::io::Result<()> {
    let socket = match socket {
        // Rebind the stream into the local runtime. This avoids epoll events on the socket
        // readiness needing to wake the original acceptor runtime and then wake up this runtime.
        super::LazyBoundStream::Tokio(tcp_stream) => TcpStream::from_std(tcp_stream.into_std()?)?,
        super::LazyBoundStream::Std(tcp_stream) => TcpStream::from_std(tcp_stream)?,
        super::LazyBoundStream::TempEmpty => unreachable!(),
    };

    let socket = Arc::new(crate::stream::socket::application::Single(socket));
    let mut connection = crate::stream::tls::S2nTlsConnection::from_connection(conn)?;

    connection
        .negotiate(&socket, Some(buffer))
        .await
        .map_err(|e| {
            if connection.is_synthetic() {
                std::io::Error::from(Synthetic(e))
            } else {
                e
            }
        })?;

    // The handshake is complete at this point, so the stream should be considered open. Eventually
    // at this point we'll want to export the TLS keys from the connection and add those into the
    // state below. Right now though we're continuing to use s2n-tls for maintaining relevant
    // state.

    let max_fragment_length = connection.max_fragment_length().unwrap_or_default().into();

    let mut stream_builder = crate::stream::tls::build_stream(
        kernel_accept_time,
        remote_addr.into(),
        socket,
        connection,
        env,
        &map,
        s2n_quic_core::endpoint::Type::Server,
    )?;

    {
        let remote_address: s2n_quic_core::inet::SocketAddress =
            stream_builder.shared.remote_addr();
        let remote_address = &remote_address;
        stream_builder.app_queue_time = Some(env.clock().get_time());
        env.endpoint_publisher()
            .on_acceptor_tcp_tls_stream_enqueued(event::builder::AcceptorTcpTlsStreamEnqueued {
                remote_address,
                sojourn_time: env
                    .clock()
                    .get_time()
                    .saturating_duration_since(kernel_accept_time),
                max_fragment_length,
            });
    }

    let res = match flavor {
        accept::Flavor::Fifo => sender.send_back(stream_builder),
        accept::Flavor::Lifo => sender.send_front(stream_builder),
    };
    match res {
        Ok(prev) => {
            if let Some(stream) = prev {
                stream
                    .prune(event::builder::AcceptorStreamPruneReason::AcceptQueueCapacityExceeded);
            }
        }
        Err(_err) => {
            // Consider failing to send the stream as OK. This typically means the application is
            // shutting down so there's not much more for us to do here.
        }
    }

    Ok(())
}

/// Is the provided buffer a TLS ClientHello?
///
/// This is intended primarily to distinguish between dcQUIC stream packets and TLS records
/// containing a ClientHello.
///
/// Returns:
///
/// * `None` if we don't know yet
/// * `Some(true)` if we're confident it's not a dcQUIC stream (and probably is a ClientHello record)
/// * `Some(false)` if we're confident it's not a TLS ClientHello
pub fn is_client_hello(buffer: &[u8]) -> Option<bool> {
    //= https://www.rfc-editor.org/rfc/rfc8446#section-5.1
    //# handshake(22),
    const HANDSHAKE_TAG: u8 = 22;

    // The TLS record's ContentType must be handshake for a ClientHello.
    //
    // A dcQUIC stream packet tag with value 22 decodes to be a recovery packet, which can
    // never appear in dcQUIC streams over TCP. This assertion confirms that's the case.
    const _: () = {
        assert!(crate::packet::stream::Tag::IS_RECOVERY_PACKET & HANDSHAKE_TAG != 0);
    };

    match buffer.first().copied() {
        Some(HANDSHAKE_TAG) => Some(true),
        Some(_) => Some(false),
        None => None,
    }
}
