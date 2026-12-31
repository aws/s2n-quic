// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use s2n_quic::provider::tls::default::{self as tls, security};

fn test_policy(policy: &security::Policy) {
    let model = Model::default();

    test(model.clone(), |handle| {
        let server = tls::Server::from_loader({
            let mut builder = tls::config::Config::builder();
            builder
                .enable_quic()?
                .set_application_protocol_preference(["h3"])?
                .set_security_policy(policy)?
                .load_pem(
                    certificates::ECDSA_P256_CERT_PEM.as_bytes(),
                    certificates::ECDSA_P256_KEY_PEM.as_bytes(),
                )?;

            builder.build()?
        });

        let server = Server::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(server)?
            .with_event(tracing_events(true, model.clone()))?
            .with_random(Random::with_seed(456))?
            .start()?;

        let client = tls::Client::from_loader({
            let mut builder = tls::config::Config::builder();
            builder
                .enable_quic()?
                .set_application_protocol_preference(["h3"])?
                .set_security_policy(policy)?
                .trust_pem(certificates::ECDSA_P256_CERT_PEM.as_bytes())?;

            builder.build()?
        });

        let client = Client::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(client)?
            .with_event(tracing_events(true, model.clone()))?
            .with_random(Random::with_seed(456))?
            .start()?;

        let addr = start_server(server)?;
        start_client(client, addr, Data::new(1000))?;
        Ok(addr)
    })
    .unwrap();
}

#[test]
fn default_fips_test() {
    test_policy(&security::Policy::from_version("default_fips").unwrap());
}

mod retry {
    use super::*;
    use s2n_codec::DecoderBufferMut;
    use s2n_quic::provider::endpoint_limits::{ConnectionAttempt, Limiter, Outcome};
    use s2n_quic_core::{
        event::api::{PacketHeader, Subject},
        packet::interceptor::{Datagram, Interceptor},
    };

    /// Retries every connection attempt.
    struct AlwaysRetry;

    impl Limiter for AlwaysRetry {
        fn on_connection_attempt(&mut self, _info: &ConnectionAttempt) -> Outcome {
            Outcome::retry()
        }
    }

    /// Drops the datagrams the server receives at the given (0-based) positions.
    struct DropDatagrams {
        received: usize,
        drop: core::ops::Range<usize>,
    }

    impl Interceptor for DropDatagrams {
        fn intercept_rx_datagram<'a>(
            &mut self,
            _subject: &Subject,
            _datagram: &Datagram,
            payload: DecoderBufferMut<'a>,
        ) -> DecoderBufferMut<'a> {
            let index = self.received;
            self.received += 1;
            if self.drop.contains(&index) {
                return DecoderBufferMut::new(&mut payload.into_less_safe_slice()[..0]);
            }
            payload
        }
    }

    /// Records the Initial packet numbers the client sends after it receives a Retry.
    #[derive(Clone, Default)]
    struct PostRetryInitials(Arc<Mutex<(bool, Vec<u64>)>>);

    impl PostRetryInitials {
        fn packet_numbers(&self) -> Vec<u64> {
            self.0.lock().unwrap().1.clone()
        }
    }

    impl events::Subscriber for PostRetryInitials {
        type ConnectionContext = ();

        fn create_connection_context(
            &mut self,
            _meta: &events::ConnectionMeta,
            _info: &events::ConnectionInfo,
        ) -> Self::ConnectionContext {
        }

        fn on_packet_received(
            &mut self,
            _context: &mut Self::ConnectionContext,
            _meta: &events::ConnectionMeta,
            event: &events::PacketReceived,
        ) {
            if matches!(event.packet_header, PacketHeader::Retry { .. }) {
                self.0.lock().unwrap().0 = true;
            }
        }

        fn on_packet_sent(
            &mut self,
            _context: &mut Self::ConnectionContext,
            _meta: &events::ConnectionMeta,
            event: &events::PacketSent,
        ) {
            if let PacketHeader::Initial { number, .. } = event.packet_header {
                let mut state = self.0.lock().unwrap();
                if state.0 {
                    state.1.push(number);
                }
            }
        }
    }

    /// A client that receives a Retry regenerates its Initial keys but keeps its packet numbers
    /// (RFC 9000 section 17.2.5.3), so the new key first seals a non-zero packet number. Every
    /// packet sealed under that key must still succeed, including after loss and retransmission.
    #[test]
    fn post_retry_initial_flight() {
        let policy = security::Policy::from_version("default_fips").unwrap();
        let model = Model::default();
        let initials = PostRetryInitials::default();
        let observed = initials.clone();

        test(model.clone(), |handle| {
            let server = tls::Server::from_loader({
                let mut builder = tls::config::Config::builder();
                builder
                    .enable_quic()?
                    .set_application_protocol_preference(["h3"])?
                    .set_security_policy(&policy)?
                    .load_pem(
                        certificates::ECDSA_P256_CERT_PEM.as_bytes(),
                        certificates::ECDSA_P256_KEY_PEM.as_bytes(),
                    )?;

                builder.build()?
            });

            let server = Server::builder()
                .with_io(handle.builder().build()?)?
                .with_tls(server)?
                // dropped datagrams raise decoding-drop and packet-loss events, so the event
                // blocklists are off on both endpoints
                .with_event(tracing_events(false, model.clone()))?
                .with_random(Random::with_seed(456))?
                .with_endpoint_limits(AlwaysRetry)?
                // drop the client's first post-Retry flight so it retransmits under the new key
                .with_packet_interceptor(DropDatagrams {
                    received: 0,
                    drop: 2..4,
                })?
                .start()?;

            let client = tls::Client::from_loader({
                let mut builder = tls::config::Config::builder();
                builder
                    .enable_quic()?
                    .set_application_protocol_preference(["h3"])?
                    .set_security_policy(&policy)?
                    .trust_pem(certificates::ECDSA_P256_CERT_PEM.as_bytes())?;

                builder.build()?
            });

            let client = Client::builder()
                .with_io(handle.builder().build()?)?
                .with_tls(client)?
                .with_event((tracing_events(false, model.clone()), initials))?
                .with_random(Random::with_seed(456))?
                .start()?;

            let addr = start_server(server)?;
            start_client(client, addr, Data::new(1000))?;
            Ok(addr)
        })
        .unwrap();

        let packet_numbers = observed.packet_numbers();
        assert!(
            packet_numbers.first().is_some_and(|first| *first > 0),
            "the post-Retry Initial key should first seal a non-zero packet number: {packet_numbers:?}"
        );
        assert!(
            packet_numbers.iter().any(|number| *number >= 6),
            "the post-Retry Initial key should seal packet number 6 or later: {packet_numbers:?}"
        );
    }
}

mod key_update {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use quinn_proto::{Connection, DatagramEvent, ReadError};
    use s2n_quic::provider::io::testing::time;
    use s2n_quic_core::inet::ExplicitCongestionNotification::NotEct;
    use s2n_quic_platform::io::testing::Socket;
    use std::time::{Duration, Instant};

    /// Records the 1-RTT key generations an endpoint reaches.
    #[derive(Clone, Default)]
    struct OneRttGenerations(Arc<Mutex<Vec<u16>>>);

    impl OneRttGenerations {
        fn max(&self) -> Option<u16> {
            self.0.lock().unwrap().iter().copied().max()
        }
    }

    impl events::Subscriber for OneRttGenerations {
        type ConnectionContext = ();

        fn create_connection_context(
            &mut self,
            _meta: &events::ConnectionMeta,
            _info: &events::ConnectionInfo,
        ) -> Self::ConnectionContext {
        }

        fn on_key_update(
            &mut self,
            _context: &mut Self::ConnectionContext,
            _meta: &events::ConnectionMeta,
            event: &events::KeyUpdate,
        ) {
            if let events::KeyType::OneRtt { generation, .. } = event.key_type {
                self.0.lock().unwrap().push(generation);
            }
        }
    }

    /// The longest the test may run, in simulated time. It normally finishes in under a second.
    const DEADLINE: Duration = Duration::from_secs(10);

    /// A quinn-proto client that runs on the simulator's clock and network.
    struct QuinnClient {
        endpoint: quinn_proto::Endpoint,
        handle: quinn_proto::ConnectionHandle,
        conn: Connection,
        socket: Socket,
        out: Vec<u8>,
        // quinn-proto takes the current time as an argument, so map the simulator's clock
        base: Instant,
        start: s2n_quic_core::time::Timestamp,
    }

    impl QuinnClient {
        fn new(socket: Socket, server_addr: SocketAddr) -> Self {
            use rustls::pki_types::{pem::PemObject, CertificateDer};

            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(CertificateDer::from_pem_slice(certificates::CERT_PEM.as_bytes()).unwrap())
                .unwrap();
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![b"h3".to_vec()];
            let config = quinn_proto::ClientConfig::new(Arc::new(
                quinn_proto::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
            ));

            // quinn picks a random point, between 10 and 999 packets, to start its own key
            // updates. A fixed seed makes that point the same on every run.
            let mut endpoint_config = quinn_proto::EndpointConfig::default();
            endpoint_config.rng_seed(Some([0x51; 32]));

            let base = Instant::now();
            let start = time::now();
            let mut endpoint =
                quinn_proto::Endpoint::new(Arc::new(endpoint_config), None, false, None);
            let (handle, conn) = endpoint
                .connect(base, config, server_addr, "localhost")
                .unwrap();

            Self {
                endpoint,
                handle,
                conn,
                socket,
                out: Vec::new(),
                base,
                start,
            }
        }

        fn now(&self) -> Instant {
            self.base + time::now().saturating_duration_since(self.start)
        }

        fn send(&mut self, transmit: quinn_proto::Transmit) {
            let datagram = self.out[..transmit.size].to_vec();
            self.socket
                .send_to(transmit.destination, NotEct, datagram)
                .unwrap();
            self.out.clear();
        }

        /// Receives datagrams, runs timers and transmits whatever the connection has to send.
        fn step(&mut self) {
            let now = self.now();
            assert!(
                now.duration_since(self.base) < DEADLINE,
                "the test did not finish within {DEADLINE:?} of simulated time"
            );

            while let Some((from, _ecn, datagram)) = self.socket.try_recv_from().unwrap() {
                let data = BytesMut::from(&datagram[..]);
                match self
                    .endpoint
                    .handle(now, from, None, None, data, &mut self.out)
                {
                    Some(DatagramEvent::ConnectionEvent(_, event)) => self.conn.handle_event(event),
                    Some(DatagramEvent::Response(transmit)) => self.send(transmit),
                    _ => {}
                }
            }

            // this only runs the timers that have expired
            self.conn.handle_timeout(now);

            // quinn-proto documents this polling order: `poll_transmit`, `poll_timeout`,
            // `poll_endpoint_events`, then `poll`. `poll_timeout` is skipped because
            // `handle_timeout` runs on every step. An endpoint event can hand the connection
            // another event, so transmit again after each one.
            loop {
                while let Some(transmit) = self.conn.poll_transmit(now, 1, &mut self.out) {
                    self.send(transmit);
                }

                let Some(event) = self.conn.poll_endpoint_events() else {
                    break;
                };
                if let Some(event) = self.endpoint.handle_event(self.handle, event) {
                    self.conn.handle_event(event);
                }
            }
            while self.conn.poll().is_some() {}

            assert!(!self.conn.is_closed(), "the server closed the connection");
        }

        /// Steps the connection until `done` is true.
        async fn run_until(&mut self, mut done: impl FnMut(&mut Connection) -> bool) {
            while !done(&mut self.conn) {
                self.step();
                time::delay(Duration::from_millis(1)).await;
            }
        }
    }

    /// Returns the bytes the server has echoed back on `stream` since the last call.
    fn read_echo(conn: &mut Connection, stream: quinn_proto::StreamId) -> usize {
        let mut recv = conn.recv_stream(stream);
        let mut chunks = recv.read(true).unwrap();
        let mut len = 0;
        loop {
            match chunks.next(usize::MAX) {
                Ok(Some(chunk)) => len += chunk.bytes.len(),
                // nothing more to read right now
                Err(ReadError::Blocked) => break,
                Ok(None) => panic!("the server finished the stream"),
                Err(error) => panic!("reading the echo failed: {error}"),
            }
        }
        let _ = chunks.finalize();
        len
    }

    /// A quinn client forces a 1-RTT key update, and the s2n-quic FIPS server has to respond by
    /// sealing its next packets under the new key, which is the first seal of that key at a
    /// non-zero packet number. The server runs with its default limits and real keys.
    #[test]
    fn peer_initiated_key_update() {
        use quinn_proto::{Dir, VarInt};

        const BEFORE_UPDATE: usize = 20_000;
        const AFTER_UPDATE: usize = 20_000;

        let server_generations = OneRttGenerations::default();
        let server_observed = server_generations.clone();
        let server_before_update = server_generations.clone();

        test(Model::default(), |handle| {
            let server = Server::builder()
                .with_io(handle.builder().build()?)?
                .with_tls(SERVER_CERTS)?
                .with_event(server_generations)?
                .with_random(Random::with_seed(456))?
                .start()?;
            let server_addr = start_server(server)?;

            let socket = handle.builder().build()?.socket();

            primary::spawn(async move {
                let mut client = QuinnClient::new(socket, server_addr);
                client.run_until(|conn| !conn.is_handshaking()).await;

                // the server echoes the data back
                let stream = client.conn.streams().open(Dir::Bi).unwrap();
                let mut echoed = 0;
                let sent = client
                    .conn
                    .send_stream(stream)
                    .write(&[0x5a; BEFORE_UPDATE])
                    .unwrap();
                assert_eq!(sent, BEFORE_UPDATE);
                client
                    .run_until(|conn| {
                        echoed += read_echo(conn, stream);
                        echoed >= BEFORE_UPDATE
                    })
                    .await;

                // the server must still be on its first key, so the update below is the one that
                // makes it seal under a new key
                assert_eq!(
                    server_before_update.max(),
                    Some(0),
                    "the server updated its keys before the forced key update"
                );

                // the server has to seal its echo of this data under the new key
                client.conn.force_key_update();
                let sent = client
                    .conn
                    .send_stream(stream)
                    .write(&[0x5a; AFTER_UPDATE])
                    .unwrap();
                assert_eq!(sent, AFTER_UPDATE);
                client
                    .run_until(|conn| {
                        echoed += read_echo(conn, stream);
                        echoed >= BEFORE_UPDATE + AFTER_UPDATE
                    })
                    .await;

                client
                    .conn
                    .close(client.now(), VarInt::from_u32(0), Bytes::new());
            });

            Ok(server_addr)
        })
        .unwrap();

        assert!(
            server_observed
                .max()
                .is_some_and(|generation| generation >= 1),
            "the server should have performed a 1-RTT key update"
        );
    }
}
