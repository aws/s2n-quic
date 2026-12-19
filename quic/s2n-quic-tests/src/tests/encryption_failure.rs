// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A packet that fails to encrypt must close only the connection it belongs to, with
//! `INTERNAL_ERROR`, instead of panicking and taking down every connection on the endpoint.

use super::*;
use s2n_quic::{connection::Error, provider::tls::Provider};
use s2n_quic_core::{
    application,
    crypto::{
        packet_protection, scatter,
        tls::{self, null},
        CryptoSuite, Key, OneRttKey,
    },
    transport,
};
use std::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
};

/// The 1-RTT encryption of the first server connection that fails
const FAILING_ENCRYPTION: usize = 5;

#[derive(Debug, Default)]
struct FailureState {
    server_sessions: AtomicUsize,
    encryptions: AtomicUsize,
    failed: AtomicBool,
}

/// Wraps the null TLS provider so the first server connection fails a single 1-RTT encryption
struct FailingEncryptionProvider {
    state: Arc<FailureState>,
}

impl Provider for FailingEncryptionProvider {
    type Server = FailingEndpoint;
    type Client = FailingEndpoint;
    type Error = String;

    fn start_server(self) -> Result<Self::Server, Self::Error> {
        Ok(FailingEndpoint {
            inner: null::Endpoint::default(),
            state: self.state,
        })
    }

    fn start_client(self) -> Result<Self::Client, Self::Error> {
        unimplemented!("only used by the server")
    }
}

struct FailingEndpoint {
    inner: null::Endpoint,
    state: Arc<FailureState>,
}

impl tls::Endpoint for FailingEndpoint {
    type Session = FailingSession;

    fn new_server_session<Params: s2n_codec::EncoderValue>(
        &mut self,
        transport_parameters: &Params,
        connection_info: tls::ConnectionInfo,
    ) -> Self::Session {
        let index = self.state.server_sessions.fetch_add(1, Ordering::SeqCst);
        FailingSession {
            inner: self
                .inner
                .new_server_session(transport_parameters, connection_info),
            // only the first connection gets a key that fails
            state: (index == 0).then(|| self.state.clone()),
        }
    }

    fn new_client_session<Params: s2n_codec::EncoderValue>(
        &mut self,
        transport_parameters: &Params,
        server_name: application::ServerName,
    ) -> Self::Session {
        FailingSession {
            inner: self
                .inner
                .new_client_session(transport_parameters, server_name),
            state: None,
        }
    }

    fn max_tag_length(&self) -> usize {
        self.inner.max_tag_length()
    }
}

type Inner = <null::Endpoint as tls::Endpoint>::Session;

#[derive(Debug)]
struct FailingSession {
    inner: Inner,
    state: Option<Arc<FailureState>>,
}

impl CryptoSuite for FailingSession {
    type HandshakeKey = <Inner as CryptoSuite>::HandshakeKey;
    type HandshakeHeaderKey = <Inner as CryptoSuite>::HandshakeHeaderKey;
    type InitialKey = <Inner as CryptoSuite>::InitialKey;
    type InitialHeaderKey = <Inner as CryptoSuite>::InitialHeaderKey;
    type ZeroRttKey = <Inner as CryptoSuite>::ZeroRttKey;
    type ZeroRttHeaderKey = <Inner as CryptoSuite>::ZeroRttHeaderKey;
    type OneRttKey = FailingKey<<Inner as CryptoSuite>::OneRttKey>;
    type OneRttHeaderKey = <Inner as CryptoSuite>::OneRttHeaderKey;
    type RetryKey = <Inner as CryptoSuite>::RetryKey;
}

impl tls::Session for FailingSession {
    fn poll<C: tls::Context<Self>>(
        &mut self,
        context: &mut C,
    ) -> Poll<Result<(), transport::Error>> {
        self.inner.poll(&mut FailingContext {
            inner: context,
            state: self.state.clone(),
        })
    }

    fn should_discard_session(&self) -> bool {
        self.inner.should_discard_session()
    }

    fn parse_hello(
        msg_type: tls::HandshakeType,
        header_chunk: &[u8],
        total_received_len: u64,
        max_hello_size: u64,
    ) -> Result<Option<tls::HelloOffsets>, transport::Error> {
        Inner::parse_hello(msg_type, header_chunk, total_received_len, max_hello_size)
    }
}

#[derive(Debug)]
struct FailingKey<K> {
    inner: K,
    state: Option<Arc<FailureState>>,
}

impl<K: Key> Key for FailingKey<K> {
    fn decrypt(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<(), packet_protection::Error> {
        self.inner.decrypt(packet_number, header, payload)
    }

    fn encrypt(
        &mut self,
        packet_number: u64,
        header: &[u8],
        payload: &mut scatter::Buffer,
    ) -> Result<(), packet_protection::Error> {
        if let Some(state) = self.state.as_ref() {
            let count = state.encryptions.fetch_add(1, Ordering::SeqCst) + 1;
            if count == FAILING_ENCRYPTION {
                state.failed.store(true, Ordering::SeqCst);
                return Err(packet_protection::Error::INTERNAL_ERROR);
            }
        }
        self.inner.encrypt(packet_number, header, payload)
    }

    fn tag_len(&self) -> usize {
        self.inner.tag_len()
    }

    fn aead_confidentiality_limit(&self) -> u64 {
        self.inner.aead_confidentiality_limit()
    }

    fn aead_integrity_limit(&self) -> u64 {
        self.inner.aead_integrity_limit()
    }

    fn cipher_suite(&self) -> tls::CipherSuite {
        self.inner.cipher_suite()
    }
}

impl<K: OneRttKey> OneRttKey for FailingKey<K> {
    fn derive_next_key(&self) -> Self {
        Self {
            inner: self.inner.derive_next_key(),
            state: self.state.clone(),
        }
    }
}

/// Passes every call through, wrapping the 1-RTT key
struct FailingContext<'a, C> {
    inner: &'a mut C,
    state: Option<Arc<FailureState>>,
}

impl<C: tls::Context<FailingSession>> tls::Context<Inner> for FailingContext<'_, C> {
    fn on_client_application_params(
        &mut self,
        client_params: tls::ApplicationParameters,
        server_params: &mut Vec<u8>,
    ) -> Result<(), transport::Error> {
        self.inner
            .on_client_application_params(client_params, server_params)
    }

    fn on_handshake_keys(
        &mut self,
        key: <Inner as CryptoSuite>::HandshakeKey,
        header_key: <Inner as CryptoSuite>::HandshakeHeaderKey,
    ) -> Result<(), transport::Error> {
        self.inner.on_handshake_keys(key, header_key)
    }

    fn on_zero_rtt_keys(
        &mut self,
        key: <Inner as CryptoSuite>::ZeroRttKey,
        header_key: <Inner as CryptoSuite>::ZeroRttHeaderKey,
        application_parameters: tls::ApplicationParameters,
    ) -> Result<(), transport::Error> {
        self.inner
            .on_zero_rtt_keys(key, header_key, application_parameters)
    }

    fn on_one_rtt_keys(
        &mut self,
        key: <Inner as CryptoSuite>::OneRttKey,
        header_key: <Inner as CryptoSuite>::OneRttHeaderKey,
        application_parameters: tls::ApplicationParameters,
    ) -> Result<(), transport::Error> {
        let key = FailingKey {
            inner: key,
            state: self.state.clone(),
        };
        self.inner
            .on_one_rtt_keys(key, header_key, application_parameters)
    }

    fn on_server_name(
        &mut self,
        server_name: application::ServerName,
    ) -> Result<(), transport::Error> {
        self.inner.on_server_name(server_name)
    }

    fn on_application_protocol(
        &mut self,
        application_protocol: tls::Bytes,
    ) -> Result<(), transport::Error> {
        self.inner.on_application_protocol(application_protocol)
    }

    fn on_handshake_complete(&mut self) -> Result<(), transport::Error> {
        self.inner.on_handshake_complete()
    }

    fn on_tls_exporter_ready(
        &mut self,
        session: &impl tls::TlsSession,
    ) -> Result<(), transport::Error> {
        self.inner.on_tls_exporter_ready(session)
    }

    fn on_tls_handshake_failed(
        &mut self,
        session: &impl tls::TlsSession,
        e: Box<dyn std::error::Error + Send + Sync + 'static>,
    ) -> Result<(), transport::Error> {
        self.inner.on_tls_handshake_failed(session, e)
    }

    fn receive_initial(&mut self, max_len: Option<usize>) -> Option<tls::Bytes> {
        self.inner.receive_initial(max_len)
    }

    fn receive_handshake(&mut self, max_len: Option<usize>) -> Option<tls::Bytes> {
        self.inner.receive_handshake(max_len)
    }

    fn receive_application(&mut self, max_len: Option<usize>) -> Option<tls::Bytes> {
        self.inner.receive_application(max_len)
    }

    fn can_send_initial(&self) -> bool {
        self.inner.can_send_initial()
    }

    fn send_initial(&mut self, transmission: tls::Bytes) {
        self.inner.send_initial(transmission);
    }

    fn can_send_handshake(&self) -> bool {
        self.inner.can_send_handshake()
    }

    fn send_handshake(&mut self, transmission: tls::Bytes) {
        self.inner.send_handshake(transmission);
    }

    fn can_send_application(&self) -> bool {
        self.inner.can_send_application()
    }

    fn send_application(&mut self, transmission: tls::Bytes) {
        self.inner.send_application(transmission)
    }

    fn waker(&self) -> &core::task::Waker {
        self.inner.waker()
    }

    fn on_key_exchange_group(
        &mut self,
        named_group: tls::NamedGroup,
    ) -> Result<(), transport::Error> {
        self.inner.on_key_exchange_group(named_group)
    }

    fn on_tls_context(&mut self, context: Box<dyn Any + Send>) {
        self.inner.on_tls_context(context)
    }
}

#[test]
fn encryption_failure_closes_only_affected_connection() {
    let model = Model::default();
    let state = Arc::new(FailureState::default());

    let server_closed = recorder::ConnectionClosed::new();
    let server_closed_events = server_closed.events();
    let client_closed = recorder::ConnectionClosed::new();
    let client_closed_events = client_closed.events();
    let second_finished = Arc::new(AtomicBool::new(false));

    test(model.clone(), |handle| {
        let server = Server::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(FailingEncryptionProvider {
                state: state.clone(),
            })?
            .with_event((tracing_events(true, model.clone()), server_closed))?
            .with_random(Random::with_seed(456))?
            .start()?;
        let client = Client::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(super::no_tls::NoTlsProvider::default())?
            .with_event((tracing_events(true, model.clone()), client_closed))?
            .with_random(Random::with_seed(456))?
            .start()?;
        let addr = start_server(server)?;

        let second_finished = second_finished.clone();
        primary::spawn(async move {
            // The server fails to encrypt one packet for this connection
            let connect = Connect::new(addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let stream = connection.open_bidirectional_stream().await.unwrap();
            let (mut recv, mut send) = stream.split();

            let mut send_data = Data::new(10_000);
            while let Some(chunk) = send_data.send_one(usize::MAX) {
                if send.send(chunk).await.is_err() {
                    break;
                }
            }
            // The server closes the connection before echoing all of the data back
            while let Ok(Some(_)) = recv.receive().await {}

            // A new connection on the same server is not affected
            let connect = Connect::new(addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let stream = connection.open_bidirectional_stream().await.unwrap();
            let (mut recv, mut send) = stream.split();

            let mut send_data = Data::new(10_000);
            let mut recv_data = Data::new(10_000);
            while let Some(chunk) = send_data.send_one(usize::MAX) {
                send.send(chunk).await.unwrap();
            }
            send.finish().unwrap();
            while let Some(chunk) = recv.receive().await.unwrap() {
                recv_data.receive(&[chunk]);
            }
            assert!(recv_data.is_finished());
            second_finished.store(true, Ordering::SeqCst);
        });

        Ok(addr)
    })
    .unwrap();

    assert!(
        state.failed.load(Ordering::SeqCst),
        "encryption never failed"
    );
    assert_eq!(state.server_sessions.load(Ordering::SeqCst), 2);
    assert!(second_finished.load(Ordering::SeqCst));

    let is_internal_error = |error: &Error| matches!(error, Error::Transport { code, .. } if *code == transport::Error::INTERNAL_ERROR.code);

    // The server closed only the first connection, with INTERNAL_ERROR
    let server_closed = server_closed_events.lock().unwrap();
    assert!(is_internal_error(&server_closed[0]), "{server_closed:?}");
    for error in server_closed.iter().skip(1) {
        assert!(!is_internal_error(error), "{error:?}");
    }

    // The client received the CONNECTION_CLOSE for the first connection. The default close
    // formatter sends INTERNAL_ERROR to the peer as PROTOCOL_VIOLATION.
    let client_closed = client_closed_events.lock().unwrap();
    assert!(
        matches!(
            client_closed[0],
            Error::Transport { code, initiator, .. }
                if code == transport::Error::PROTOCOL_VIOLATION.code && initiator.is_remote()
        ),
        "{client_closed:?}"
    );
    // The second connection was closed by the client once it finished
    assert!(
        matches!(client_closed[1], Error::Closed { initiator, .. } if initiator.is_local()),
        "{client_closed:?}"
    );
}
