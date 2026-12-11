// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use rand::{
    rand_core::{Rng, SeedableRng, TryRng},
    rngs::ChaCha8Rng,
    RngExt,
};
use s2n_quic::{
    client::Connect,
    provider::{
        event::{self, events},
        io::testing::{primary, spawn, Handle, Model, Result},
    },
    stream::PeerStream,
    Client, Server,
};
use s2n_quic_core::{crypto::tls::testing::certificates, havoc, stream::testing::Data};
use std::{collections::HashSet, net::SocketAddr};

pub mod recorder;
#[cfg(test)]
mod tests;

pub static SERVER_CERTS: (&str, &str) = (certificates::CERT_PEM, certificates::KEY_PEM);

/// A subscriber that panics when a blocklisted event is encountered
pub struct BlocklistSubscriber {
    blocklist_enabled: bool,
    network_env: Model,
    closed_connections: HashSet<u64>,
}

impl BlocklistSubscriber {
    pub fn new(blocklist_enabled: bool, network_env: Model) -> Self {
        Self {
            blocklist_enabled,
            network_env,
            closed_connections: HashSet::default(),
        }
    }

    pub fn max_udp_payload(&self) -> u16 {
        self.network_env.max_udp_payload()
    }
}

impl event::Subscriber for BlocklistSubscriber {
    type ConnectionContext = ();

    fn create_connection_context(
        &mut self,
        _meta: &events::ConnectionMeta,
        _info: &events::ConnectionInfo,
    ) -> Self::ConnectionContext {
    }

    fn on_datagram_dropped(
        &mut self,
        _context: &mut Self::ConnectionContext,
        _meta: &events::ConnectionMeta,
        event: &events::DatagramDropped,
    ) {
        if self.blocklist_enabled {
            panic!(
                "Blacklisted datagram dropped event encountered: {:?}",
                event
            );
        }
    }

    fn on_packet_dropped(
        &mut self,
        _context: &mut Self::ConnectionContext,
        _meta: &events::ConnectionMeta,
        event: &events::PacketDropped,
    ) {
        if matches!(
            event,
            events::PacketDropped {
                reason: events::PacketDropReason::DecryptionFailed { .. }
                    | events::PacketDropReason::UnprotectFailed { .. }
                    | events::PacketDropReason::VersionMismatch { .. }
                    | events::PacketDropReason::UndersizedInitialPacket { .. }
                    | events::PacketDropReason::InitialConnectionIdInvalidSpace { .. },
                ..
            }
        ) && self.blocklist_enabled
        {
            panic!("Blocklisted packet dropped event encountered: {:?}", event);
        }
    }

    fn on_packet_lost(
        &mut self,
        _context: &mut Self::ConnectionContext,
        _meta: &events::ConnectionMeta,
        event: &events::PacketLost,
    ) {
        // packet which is smaller than the MTU should not be lost
        if event.bytes_lost < self.max_udp_payload() && self.blocklist_enabled {
            panic!("Bytes lost is {} and max udp payload is {}\nBlocklisted packet lost event encountered: {:?}", event.bytes_lost, self.max_udp_payload(), event);
        }
    }

    fn on_platform_tx_error(
        &mut self,
        _meta: &events::EndpointMeta,
        event: &events::PlatformTxError,
    ) {
        if self.blocklist_enabled {
            panic!(
                "Blocklisted platform tx error event encountered: {:?}",
                event
            );
        }
    }

    fn on_platform_rx_error(
        &mut self,
        _meta: &events::EndpointMeta,
        event: &events::PlatformRxError,
    ) {
        if self.blocklist_enabled {
            panic!(
                "Blocklisted platform rx error event encountered: {:?}",
                event
            );
        }
    }

    fn on_endpoint_datagram_dropped(
        &mut self,
        _meta: &events::EndpointMeta,
        event: &events::EndpointDatagramDropped,
    ) {
        if self.blocklist_enabled {
            panic!(
                "Blocklisted endpoint datagram dropped event encountered: {:?}",
                event
            );
        }
    }

    fn on_connection_closed(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        _event: &events::ConnectionClosed,
    ) {
        self.closed_connections.insert(meta.id);
    }

    fn on_frame_received(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        _event: &events::FrameReceived,
    ) {
        // Closed connections should not be reading frames
        assert!(!self.closed_connections.contains(&meta.id));
    }
}

pub fn tracing_events(with_blocklist: bool, network_env: Model) -> impl event::Subscriber {
    use std::sync::Once;

    static TRACING: Once = Once::new();

    // make sure this only gets initialized once
    TRACING.call_once(|| {
        let format = tracing_subscriber::fmt::format()
            .with_level(false) // don't include levels in formatted output
            .with_timer(Uptime)
            .with_ansi(false)
            .compact(); // Use a less verbose output format.

        struct Uptime;

        // Generate the timestamp from the testing IO provider rather than wall clock.
        impl tracing_subscriber::fmt::time::FormatTime for Uptime {
            fn format_time(
                &self,
                w: &mut tracing_subscriber::fmt::format::Writer<'_>,
            ) -> std::fmt::Result {
                write!(w, "{}", s2n_quic::provider::io::testing::now())
            }
        }

        let env_filter = tracing_subscriber::EnvFilter::builder()
            .with_default_directive(tracing::Level::DEBUG.into())
            .with_env_var("S2N_LOG")
            .from_env()
            .unwrap();

        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .event_format(format)
            .with_test_writer()
            .init();
    });

    (
        event::tracing::Subscriber::default(),
        BlocklistSubscriber::new(with_blocklist, network_env),
    )
}

pub fn start_server(mut server: Server) -> Result<SocketAddr> {
    let server_addr = server.local_addr()?;

    // accept connections and echo back
    spawn(async move {
        while let Some(mut connection) = server.accept().await {
            tracing::debug!("accepted server connection: {}", connection.id());
            spawn(async move {
                while let Ok(Some(stream)) = connection.accept().await {
                    tracing::debug!("accepted server stream: {}", stream.id());
                    match stream {
                        PeerStream::Receive(mut stream) => {
                            spawn(async move {
                                while let Ok(Some(_)) = stream.receive().await {
                                    // noop
                                }
                            });
                        }
                        PeerStream::Bidirectional(mut stream) => {
                            spawn(async move {
                                while let Ok(Some(chunk)) = stream.receive().await {
                                    let _ = stream.send(chunk).await;
                                }
                            });
                        }
                    }
                }
            });
        }
    });

    Ok(server_addr)
}

pub fn server(handle: &Handle, network_env: Model) -> Result<SocketAddr> {
    let server = build_server(handle, network_env)?;
    start_server(server)
}

pub fn build_server(handle: &Handle, network_env: Model) -> Result<Server> {
    Ok(Server::builder()
        .with_io(handle.builder().build().unwrap())?
        .with_tls(SERVER_CERTS)?
        .with_event(tracing_events(true, network_env))?
        .with_random(Random::with_seed(123))?
        .start()?)
}

pub fn client(
    handle: &Handle,
    server_addr: SocketAddr,
    network_env: Model,
    with_blocklist: bool,
) -> Result {
    let client = build_client(handle, network_env, with_blocklist)?;
    start_client(client, server_addr, Data::new(10_000))
}

pub fn start_client(client: Client, server_addr: SocketAddr, data: Data) -> Result {
    primary::spawn(async move {
        let connect = Connect::new(server_addr).with_server_name("localhost");
        let mut connection = client.connect(connect).await.unwrap();

        tracing::debug!("connected with client connection: {}", connection.id());

        let stream = connection.open_bidirectional_stream().await.unwrap();
        tracing::debug!("opened client stream: {}", stream.id());

        let (mut recv, mut send) = stream.split();

        let mut send_data = data;
        let mut recv_data = data;

        primary::spawn(async move {
            while let Some(chunk) = recv.receive().await.unwrap() {
                recv_data.receive(&[chunk]);
            }
            assert!(recv_data.is_finished());
        });

        while let Some(chunk) = send_data.send_one(usize::MAX) {
            tracing::debug!("client sending {} chunk", chunk.len());
            send.send(chunk).await.unwrap();
        }
    });

    Ok(())
}

pub fn build_client(handle: &Handle, network_env: Model, with_blocklist: bool) -> Result<Client> {
    Ok(Client::builder()
        .with_io(handle.builder().build().unwrap())?
        .with_tls(certificates::CERT_PEM)?
        .with_event(tracing_events(with_blocklist, network_env))?
        .with_random(Random::with_seed(123))?
        .start()?)
}

pub struct Random {
    inner: ChaCha8Rng,
}

impl Random {
    pub fn with_seed(seed: u64) -> Self {
        Self {
            inner: ChaCha8Rng::seed_from_u64(seed),
        }
    }
}

impl havoc::Random for Random {
    fn fill(&mut self, bytes: &mut [u8]) {
        Rng::fill_bytes(&mut self.inner, bytes);
    }

    fn gen_range(&mut self, range: std::ops::Range<u64>) -> u64 {
        self.inner.random_range(range)
    }
}

impl TryRng for Random {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(Rng::next_u32(&mut self.inner))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(Rng::next_u64(&mut self.inner))
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        Rng::fill_bytes(&mut self.inner, dest);
        Ok(())
    }
}

impl s2n_quic::provider::random::Provider for Random {
    type Generator = Self;

    type Error = core::convert::Infallible;

    fn start(self) -> Result<Self::Generator, Self::Error> {
        Ok(self)
    }
}

impl s2n_quic::provider::random::Generator for Random {
    fn public_random_fill(&mut self, dest: &mut [u8]) {
        Rng::fill_bytes(self, dest);
    }

    fn private_random_fill(&mut self, dest: &mut [u8]) {
        Rng::fill_bytes(self, dest);
    }
}

// mTLS is only wired up for the s2n-tls provider. On the `s2n_tls_provider` targets (unix and
// Windows GNU/MinGW) `tls::default` resolves to s2n-tls, so gate on that cfg and go through the
// default provider.
//
// TODO: https://github.com/aws/s2n-quic/issues/1726
// Build the rustls provider with mTLS enabled so these tests can run against either provider.
#[cfg(s2n_tls_provider)]
mod mtls {
    use super::*;
    use s2n_quic::provider::tls;

    // A longer negotiated ALPN keeps the last server Handshake fragment large enough that
    // ECDSA signature length cannot toggle header-protection padding in the DC snapshots.
    const TEST_ALPN: [&str; 2] = ["s2n-quic-test-mutual-tls-handshake-protocol-v1", "h3"];

    pub fn build_client_mtls_provider(ca_cert: &str) -> Result<tls::default::Client> {
        let tls = tls::default::Client::builder()
            .with_application_protocols(TEST_ALPN)?
            .with_certificate(ca_cert)?
            .with_client_identity(
                certificates::MTLS_CLIENT_CERT,
                certificates::MTLS_CLIENT_KEY,
            )?
            .build()?;
        Ok(tls)
    }

    pub fn build_server_mtls_provider(ca_cert: &str) -> Result<tls::default::Server> {
        let tls = tls::default::Server::builder()
            .with_application_protocols(TEST_ALPN)?
            .with_certificate(
                certificates::MTLS_SERVER_CERT,
                certificates::MTLS_SERVER_KEY,
            )?
            .with_client_authentication()?
            .with_trusted_certificate(ca_cert)?
            .build()?;
        Ok(tls)
    }
}

mod slow_tls {
    use s2n_quic::provider::tls::Provider;
    use s2n_quic_core::crypto::tls::{slow_tls::SlowEndpoint, Endpoint};
    pub struct SlowTlsProvider<E: Endpoint> {
        pub endpoint: E,
    }

    impl<E: Endpoint> Provider for SlowTlsProvider<E> {
        type Server = SlowEndpoint<E>;
        type Client = SlowEndpoint<E>;
        type Error = String;

        fn start_server(self) -> Result<Self::Server, Self::Error> {
            Ok(SlowEndpoint::new(self.endpoint))
        }

        fn start_client(self) -> Result<Self::Client, Self::Error> {
            Ok(SlowEndpoint::new(self.endpoint))
        }
    }
}

// Session resumption is only wired up for the s2n-tls provider.
#[cfg(s2n_tls_provider)]
pub mod resumption {
    use super::*;
    use s2n_quic::provider::tls::{
        self,
        s2n_tls::{
            callbacks::{ConnectionFuture, SessionTicket, SessionTicketCallback},
            config::ConnectionInitializer,
            connection::Connection,
            error::Error,
            Server,
        },
    };
    use std::{
        collections::VecDeque,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    pub static TICKET_KEY: [u8; 16] = [0; 16];
    #[derive(Default, Clone)]
    pub struct SessionTicketHandler {
        ticket_storage: Arc<Mutex<VecDeque<Vec<u8>>>>,
    }

    impl SessionTicketCallback for SessionTicketHandler {
        fn on_session_ticket(&self, _connection: &mut Connection, session_ticket: &SessionTicket) {
            let size = session_ticket.len().unwrap();
            let mut data = vec![0; size];
            session_ticket.data(&mut data).unwrap();
            let mut vec = (*self.ticket_storage).lock().unwrap();
            vec.push_back(data);
        }
    }

    impl ConnectionInitializer for SessionTicketHandler {
        fn initialize_connection(
            &self,
            connection: &mut Connection,
        ) -> Result<Option<Pin<Box<dyn ConnectionFuture>>>, Error> {
            if let Some(ticket) = (*self.ticket_storage).lock().unwrap().pop_back().as_deref() {
                connection.set_session_ticket(ticket)?;
            }
            Ok(None)
        }
    }

    pub fn build_server_resumption_provider(
        cert: &str,
        key: &str,
    ) -> Result<tls::default::Server<Server>> {
        let mut tls = Server::builder().with_certificate(cert, key)?;

        let config = tls.config_mut();
        config.enable_session_tickets(true)?;
        config.add_session_ticket_key(
            "keyname".as_bytes(),
            &TICKET_KEY,
            std::time::SystemTime::now(),
        )?;

        let tls = Server::from_loader(tls.build()?);
        Ok(tls)
    }

    pub fn build_client_resumption_provider(
        cert: &str,
        handler: &SessionTicketHandler,
    ) -> Result<tls::default::Client> {
        let mut tls = tls::s2n_tls::Client::builder().with_certificate(cert)?;
        let config = tls.config_mut();
        config
            .enable_session_tickets(true)?
            .set_session_ticket_callback(handler.clone())?
            .set_connection_initializer(handler.clone())?;
        Ok(tls.build()?)
    }
}

#[cfg(s2n_tls_provider)]
pub use mtls::*;

pub use slow_tls::SlowTlsProvider;
