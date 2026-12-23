// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use s2n_codec::DecoderBufferMut;
use s2n_quic::{
    client::{self, ClientProviders},
    connection,
    provider::{
        dc,
        io::testing::Result,
        tls::{
            default::{self as default_tls, security},
            offload::{Executor, ExporterHandler, OffloadBuilder},
        },
    },
    server::{self, ServerProviders},
};
use s2n_quic_core::{
    crypto::tls,
    dc::testing::MockDcEndpoint,
    event::{
        api::{
            ConnectionMeta, DatagramDropReason, DcState, EndpointDatagramDropped, EndpointMeta,
            Frame, MtuUpdated, PacketHeader, Subject, TransmissionMode,
        },
        metrics::aggregate,
        snapshot::Location,
        Timestamp,
    },
    frame::ConnectionClose,
    packet::interceptor::{Datagram, Interceptor, Packet},
    stateless_reset::{
        self,
        token::testing::{TEST_TOKEN_1, TEST_TOKEN_2},
    },
    transport,
    varint::VarInt,
};
use std::sync::atomic::Ordering;

const SERVER_TOKENS: [stateless_reset::Token; 1] = [TEST_TOKEN_1];
const CLIENT_TOKENS: [stateless_reset::Token; 1] = [TEST_TOKEN_2];
const SERVER_CLOSE_ERROR_CODE: VarInt = VarInt::from_u8(111);
const CLIENT_CLOSE_ERROR_CODE: VarInt = VarInt::from_u8(222);

const PACKET_STORAGE_BUFFER: u32 = 1000;

// s2n-tls randomness is not stubbed out to be deterministic, so we need to adjust packet lengths
// to avoid random test failures. We want to avoid stubbing the lengths out entirely because part
// of the goal of the snapshots is to have those lengths in the log, so we avoid redacting the
// length entirely.
const LEN_FACTOR: u16 = 10;

// Client                                                                    Server
//
// Initial[0]: CRYPTO[CH (DC_SUPPORTED_VERSIONS[3,2,1])] ->
//
//                                      # dc_state_changed: state=VersionNegotiated
//                                                    Initial[0]: CRYPTO[SH] ACK[0]
//               Handshake[0]: CRYPTO[EE (DC_SUPPORTED_VERSIONS[3]), CERT, CV, FIN]
//
// # dc_state_changed: state=VersionNegotiated
// # handshake_status_updated: status=Complete
// # dc_state_changed: state=PathSecretsReady
// Initial[1]: ACK[0]
// Handshake[0]: CRYPTO[FIN], ACK[0] ->
// 1-RTT[0]: DC_STATELESS_RESET_TOKENS[..]
//
//                                       # dc_state_changed: state=PathSecretsReady
//                                      # handshake_status_updated: status=Complete
//                                     # handshake_status_updated: status=Confirmed
//                                           # key_space_discarded: space=Handshake
//               <- 1-RTT[1]: HANDSHAKE_DONE, ACK[0], DC_STATELESS_RESET_TOKENS[..]
//
// # handshake_status_updated: status=HandshakeDoneAcked
// # handshake_status_updated: status=Confirmed
// # key_space_discarded: space=Handshake
// # dc_state_changed: state=Complete
// 1-RTT[1]: ACK[1] ->
//                            # handshake_status_updated: status=HandshakeDoneAcked
//                                               # dc_state_changed: state=Complete
#[test]
fn dc_handshake_self_test() -> Result<()> {
    let server = Server::builder()
        .with_tls(SERVER_CERTS)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;
    let client = Client::builder()
        .with_tls(certificates::CERT_PEM)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    self_test(server, client, true, None, None, true)?;

    Ok(())
}

// Client                                                                    Server
//
// Initial[0]: CRYPTO[CH (DC_SUPPORTED_VERSIONS[3,2,1])] ->
//
//                                      # dc_state_changed: state=VersionNegotiated
//                                                    Initial[0]: CRYPTO[SH] ACK[0]
//               Handshake[0]: CRYPTO[EE (DC_SUPPORTED_VERSIONS[3]), CERT, CV, FIN]
//
// # dc_state_changed: state=VersionNegotiated
// # handshake_status_updated: status=Complete
// # dc_state_changed: state=PathSecretsReady
// Initial[1]: ACK[0]
// Handshake[0]: CRYPTO[CERT, CV, FIN], ACK[0] ->
// 1-RTT[0]: DC_STATELESS_RESET_TOKENS[..]
//
//                                       # dc_state_changed: state=PathSecretsReady
//                                      # handshake_status_updated: status=Complete
//                                     # handshake_status_updated: status=Confirmed
//                                           # key_space_discarded: space=Handshake
//               <- 1-RTT[1]: HANDSHAKE_DONE, ACK[0], DC_STATELESS_RESET_TOKENS[..]
//
// # handshake_status_updated: status=HandshakeDoneAcked
// # handshake_status_updated: status=Confirmed
// # key_space_discarded: space=Handshake
// # dc_state_changed: state=Complete
// 1-RTT[1]: ACK[1] ->
//                            # handshake_status_updated: status=HandshakeDoneAcked
//                                               # dc_state_changed: state=Complete
#[test]
fn dc_mtls_handshake_self_test() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    self_test_inner(
        server,
        client,
        true,
        None,
        None,
        true,
        None,
        (
            PacketSnapshot::named_snapshot("dc_mtls_handshake__server"),
            PacketSnapshot::named_snapshot("dc_mtls_handshake__client"),
        ),
    )?;

    Ok(())
}

#[test]
fn dc_mtls_handshake_auth_failure_self_test() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::UNTRUSTED_CERT_PEM)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    // convert from a ConnectionClose frame so the initiator is `Remote`
    let expected_client_error = ConnectionClose {
        error_code: transport::Error::crypto_error(tls::Error::HANDSHAKE_FAILURE.code)
            .code
            .as_u64()
            .try_into()
            .unwrap(),
        frame_type: Some(VarInt::ZERO),
        reason: None,
    }
    .into();

    self_test(
        server,
        client,
        true,
        Some(expected_client_error),
        None,
        true,
    )?;

    Ok(())
}

// Client                                                                    Server
//
// Initial[0]: CRYPTO[CH (DC_SUPPORTED_VERSIONS[3,2,1])] ->
//
//                                                    Initial[0]: CRYPTO[SH] ACK[0]
//                                       <- Handshake[0]: CRYPTO[EE, CERT, CV, FIN]
//
// # dc_state_changed: state=NoVersionNegotiated
// # handshake_status_updated: status=Complete
// Initial[1]: ACK[0]
// 1-RTT[0]: connection_closed: error=Application(222)
#[test]
fn dc_mtls_handshake_server_not_supported_self_test() -> Result<()> {
    // No dc Provider configured on the server
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder().with_tls(server_tls)?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    // convert from a ConnectionClose frame so the initiator is `Remote`
    let expected_server_error = ConnectionClose {
        error_code: CLIENT_CLOSE_ERROR_CODE,
        frame_type: None,
        reason: None,
    }
    .into();

    self_test(
        server,
        client,
        true,
        Some(connection::Error::invalid_configuration(
            "peer does not support specified dc versions",
        )),
        Some(expected_server_error),
        true,
    )?;

    Ok(())
}

// Client                                                                    Server
//
// Initial[0]: CRYPTO[CH] ->
//
//                                    # dc_state_changed: state=NoVersionNegotiated
//                                                    Initial[0]: CRYPTO[SH] ACK[0]
//                                          Handshake[0]: CRYPTO[EE, CERT, CV, FIN]
//
// # handshake_status_updated: status=Complete
// Initial[1]: ACK[0]
// Handshake[0]: CRYPTO[CERT, CV, FIN], ACK[0] ->
//
//                                      # handshake_status_updated: status=Complete
//                                     # handshake_status_updated: status=Confirmed
//                                           # key_space_discarded: space=Handshake
//                           <- 1-RTT[0]: connection_closed: error=Application(111)
#[test]
fn dc_mtls_handshake_client_not_supported_self_test() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    // No dc Provider configured on the client
    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder().with_tls(client_tls)?;

    // convert from a ConnectionClose frame so the initiator is `Remote`
    let expected_client_error = ConnectionClose {
        error_code: SERVER_CLOSE_ERROR_CODE,
        frame_type: None,
        reason: None,
    }
    .into();

    self_test(
        server,
        client,
        false,
        Some(expected_client_error),
        Some(connection::Error::invalid_configuration(
            "peer does not support specified dc versions",
        )),
        true,
    )?;

    Ok(())
}

// Test that verifies MtuProbingComplete frames are exchanged between client and server
// when DC is enabled and MTU probing completes.
//
// Client                                                                    Server
//
// <MTU probing completes locally> ->
// 1-RTT: MTU_PROBING_COMPLETE[mtu=1472]
//                                                  # on_mtu_probing_complete_received
//                                      <- 1-RTT: MTU_PROBING_COMPLETE[mtu=1472]
// # on_mtu_probing_complete_received
#[test]
fn mtu_probing_complete_frame_exchange_test() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let (client_events, server_events) = self_test(server, client, true, None, None, true)?;

    // Verify that client received MtuProbingComplete from server
    let client_mtu_complete_events = client_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(
        1,
        client_mtu_complete_events.len(),
        "Client should receive one MtuProbingComplete frame from server"
    );
    // Verify the MTU value matches the confirmed MTU (1472 = 1500 - headers)
    assert_eq!(
        1472, client_mtu_complete_events[0].mtu,
        "Received MTU should match confirmed MTU"
    );

    // Verify that server received MtuProbingComplete from client
    let server_mtu_complete_events = server_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(
        1,
        server_mtu_complete_events.len(),
        "Server should receive one MtuProbingComplete frame from client"
    );
    assert_eq!(
        1472, server_mtu_complete_events[0].mtu,
        "Received MTU should match confirmed MTU"
    );

    // Verify both sides completed their local MTU probing
    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();

    assert!(
        client_mtu_events
            .iter()
            .any(|event| event.search_complete && event.mtu == 1472),
        "Client should have completed MTU probing at 1472"
    );
    assert!(
        server_mtu_events
            .iter()
            .any(|event| event.search_complete && event.mtu == 1472),
        "Server should have completed MTU probing at 1472"
    );

    // Verify that both sides correctly received mtu_probing_complete_support=true from peer
    // This ensures the transport parameter was correctly encoded and decoded
    let client_received_peer_support = client_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .expect("Client should have received transport parameters");
    assert!(
        client_received_peer_support,
        "Client should receive mtu_probing_complete_support=true from server"
    );

    let server_received_peer_support = server_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .expect("Server should have received transport parameters");
    assert!(
        server_received_peer_support,
        "Server should receive mtu_probing_complete_support=true from client"
    );

    Ok(())
}

#[test]
fn mtu_probing_complete_server_only_test() -> Result<()> {
    mtu_probing_complete_asymmetric_support_test(true, false)
}

#[test]
fn mtu_probing_complete_client_only_test() -> Result<()> {
    mtu_probing_complete_asymmetric_support_test(false, true)
}

// Test that verifies when only one side has mtu_probing_complete_support enabled,
// neither side sends MtuProbingComplete frames.
// <MTU probing completes locally>
// (no frame sent because peer doesn't support it) ->
//                                                 (no frame received)
fn mtu_probing_complete_asymmetric_support_test(
    server_support: bool,
    client_support: bool,
) -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder().with_tls(server_tls)?.with_dc(
        MockDcEndpoint::new(&SERVER_TOKENS).with_mtu_probing_complete_support(server_support),
    )?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder().with_tls(client_tls)?.with_dc(
        MockDcEndpoint::new(&CLIENT_TOKENS).with_mtu_probing_complete_support(client_support),
    )?;

    let (client_events, server_events) =
        self_test_with_mtu(server, client, true, None, None, false, None)?;

    // Verify that client did NOT receive MtuProbingComplete from server
    let client_mtu_complete_events = client_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(0, client_mtu_complete_events.len(),);

    // Verify that server did NOT receive MtuProbingComplete from client
    let server_mtu_complete_events = server_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(0, server_mtu_complete_events.len(),);

    // Verify both sides still completed their local MTU probing
    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();

    // Check that both sides complete MTU probing without waiting for each other's frame
    let server_local_complete_time = server_mtu_events
        .iter()
        .find(|event| event.search_complete && event.mtu == 1472)
        .unwrap()
        .timestamp;

    let client_local_complete_time = client_mtu_events
        .iter()
        .find(|event| event.search_complete && event.mtu == 1472)
        .unwrap()
        .timestamp;

    let server_duration = server_local_complete_time.duration_since_start();
    let client_duration = client_local_complete_time.duration_since_start();

    let time_difference = if server_duration > client_duration {
        server_duration.saturating_sub(client_duration)
    } else {
        client_duration.saturating_sub(server_duration)
    };

    // Both sides should complete MTU probing independently around the same time.
    // If either side were waiting for the other's frame, there would be a significant delay.
    assert!(time_difference < Duration::from_millis(100));

    // Verify that the transport parameter was correctly encoded and decoded
    // Server received client's support setting
    let server_received_peer_support = server_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .unwrap();
    assert_eq!(
        client_support, server_received_peer_support,
        "Server should receive client's mtu_probing_complete_support={}",
        client_support
    );

    // Client received server's support setting
    let client_received_peer_support = client_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .expect("Client should have received transport parameters");
    assert_eq!(
        server_support, client_received_peer_support,
        "Client should receive server's mtu_probing_complete_support={}",
        server_support
    );

    Ok(())
}

// Test that verifies MtuProbingComplete frames are exchanged between client and server
// when DC is enabled and MTU probing completes with jumbo frames (9000 byte MTU).
// This specifically tests the scenario where the first probe at max MTU succeeds.
//
// Client                                                                    Server
//
// <MTU probing completes locally with first probe success at 9000 bytes> ->
// 1-RTT: MTU_PROBING_COMPLETE[mtu=8972]
//                                                  # on_mtu_probing_complete_received
//                                      <- 1-RTT: MTU_PROBING_COMPLETE[mtu=8972]
// # on_mtu_probing_complete_received
#[test]
fn mtu_probing_complete_frame_exchange_jumbo_mtu_test() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    // Use 9000 byte MTU for jumbo frames
    let (client_events, server_events) =
        self_test_with_mtu(server, client, true, None, None, true, Some(9000))?;

    let expected_mtu = 8972;

    // Verify that client received MtuProbingComplete from server
    let client_mtu_complete_events = client_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(
        1,
        client_mtu_complete_events.len(),
        "Client should receive one MtuProbingComplete frame from server"
    );
    // Verify the MTU value matches the confirmed MTU (8972 = 9000 - headers)
    assert_eq!(
        expected_mtu, client_mtu_complete_events[0].mtu,
        "Received MTU should match confirmed MTU for jumbo frames"
    );

    // Verify that server received MtuProbingComplete from client
    let server_mtu_complete_events = server_events
        .mtu_probing_complete_received_events()
        .lock()
        .unwrap()
        .clone();
    assert_eq!(
        1,
        server_mtu_complete_events.len(),
        "Server should receive one MtuProbingComplete frame from client"
    );
    assert_eq!(
        expected_mtu, server_mtu_complete_events[0].mtu,
        "Received MTU should match confirmed MTU for jumbo frames"
    );

    // Verify both sides completed their local MTU probing
    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();

    assert!(
        client_mtu_events
            .iter()
            .any(|event| event.search_complete && event.mtu == expected_mtu),
        "Client should have completed MTU probing at {expected_mtu}"
    );
    assert!(
        server_mtu_events
            .iter()
            .any(|event| event.search_complete && event.mtu == expected_mtu),
        "Server should have completed MTU probing at {expected_mtu}"
    );

    // Verify that both sides correctly received mtu_probing_complete_support=true from peer
    let client_received_peer_support = client_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .expect("Client should have received transport parameters");
    assert!(
        client_received_peer_support,
        "Client should receive mtu_probing_complete_support=true from server"
    );

    let server_received_peer_support = server_events
        .peer_mtu_probing_complete_support()
        .lock()
        .unwrap()
        .expect("Server should have received transport parameters");
    assert!(
        server_received_peer_support,
        "Server should receive mtu_probing_complete_support=true from client"
    );

    Ok(())
}

// Verifies the bimodal fallback end-to-end: when the network cannot support the max probe,
// bimodal search falls back to the base MTU and the connection still completes.
#[test]
fn bimodal_jumbo_not_supported() -> Result<()> {
    // Endpoints allow jumbo, but the network only carries base-sized packets
    const BASE_MTU: u16 = 1450;
    const MAX_MTU: u16 = 8940;
    const NETWORK_MAX_UDP_PAYLOAD: u16 = 1500;
    // Base MTU minus IPv4 + UDP headers.
    const EXPECTED_MTU: u16 = BASE_MTU - 28;

    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let model = Model::default();
    let rtt = Duration::from_millis(100);
    model.set_delay(rtt / 2);
    // The network drops anything larger than a base-sized packet, failing the jumbo probe.
    model.set_max_udp_payload(NETWORK_MAX_UDP_PAYLOAD);

    let server_subscriber = DcRecorder::new();
    let server_events = server_subscriber.clone();
    let client_subscriber = DcRecorder::new();
    let client_events = client_subscriber.clone();

    test(model.clone(), |handle| {
        let metrics = aggregate::testing::Registry::snapshot();
        // Jumbo max MTU with base/initial at BASE_MTU so probing is enabled (base < max).
        let mtu_io = |handle: &s2n_quic::provider::io::testing::Handle| {
            handle
                .builder()
                .with_base_mtu(BASE_MTU)
                .with_initial_mtu(BASE_MTU)
                .with_max_mtu(MAX_MTU)
                .build()
        };

        let mut server = server
            .with_io(mtu_io(handle)?)?
            // with_blocklist=false: the failed jumbo probes are dropped on purpose.
            .with_event((
                (
                    (dc::ConfirmComplete, dc::MtuConfirmComplete),
                    metrics.subscriber("server"),
                ),
                (tracing_events(false, model.clone()), server_subscriber),
            ))?
            .with_random(Random::with_seed(456))?
            .start()?;

        let addr = server.local_addr()?;

        spawn(async move {
            if let Some(mut conn) = server.accept().await {
                assert!(dc::ConfirmComplete::wait_ready(&mut conn).await.is_ok());
                dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            }
        });

        let client = client
            .with_io(mtu_io(handle)?)?
            .with_event((
                (
                    (dc::ConfirmComplete, dc::MtuConfirmComplete),
                    metrics.subscriber("client"),
                ),
                (tracing_events(false, model.clone()), client_subscriber),
            ))?
            .with_random(Random::with_seed(456))?
            .start()?;

        primary::spawn(async move {
            let connect = Connect::new(addr)
                .with_server_name("localhost")
                .with_deduplicate(true);
            let mut conn = client.connect(connect).await.unwrap();
            assert!(dc::ConfirmComplete::wait_ready(&mut conn).await.is_ok());
            dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            delay(Duration::from_millis(100)).await;
        });

        Ok(addr)
    })
    .unwrap();

    // Both sides must complete their MTU search at the base MTU after the jumbo probe fails.
    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();
    assert_mtu_probing_completed(&client_mtu_events, EXPECTED_MTU);
    assert_mtu_probing_completed(&server_mtu_events, EXPECTED_MTU);

    // Bimodal retries the max-sized probe MAX_PROBES times before giving up, confirming
    // the path really can't carry it, then drops to base. Each side should send exactly MAX_PROBES probes.
    const MAX_PROBES: usize = 3;
    assert_eq!(MAX_PROBES, client_events.mtu_probe_packets_sent());
    assert_eq!(MAX_PROBES, server_events.mtu_probe_packets_sent());

    Ok(())
}

// Verifies the bimodal success path end-to-end: when the network supports jumbo frames,
// the single max-sized probe is acked and both sides confirm the MTU at the max (no
// fallback, and only that one probe is sent).
#[test]
fn bimodal_jumbo_supported() -> Result<()> {
    // Endpoints allow jumbo and the network carries it, so the max probe succeeds.
    const BASE_MTU: u16 = 1450;
    const MAX_MTU: u16 = 9000;
    const NETWORK_MAX_UDP_PAYLOAD: u16 = 9000;
    // Max MTU minus IPv4 + UDP headers.
    const EXPECTED_MTU: u16 = MAX_MTU - 28;

    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let model = Model::default();
    let rtt = Duration::from_millis(100);
    model.set_delay(rtt / 2);
    // The network carries the full jumbo probe, so it is acked and confirmed.
    model.set_max_udp_payload(NETWORK_MAX_UDP_PAYLOAD);

    let server_subscriber = DcRecorder::new();
    let server_events = server_subscriber.clone();
    let client_subscriber = DcRecorder::new();
    let client_events = client_subscriber.clone();

    test(model.clone(), |handle| {
        let metrics = aggregate::testing::Registry::snapshot();
        // Jumbo max MTU with base/initial at BASE_MTU so probing is enabled (base < max).
        let mtu_io = |handle: &s2n_quic::provider::io::testing::Handle| {
            handle
                .builder()
                .with_base_mtu(BASE_MTU)
                .with_initial_mtu(BASE_MTU)
                .with_max_mtu(MAX_MTU)
                .build()
        };

        let mut server = server
            .with_io(mtu_io(handle)?)?
            .with_event((
                (
                    (dc::ConfirmComplete, dc::MtuConfirmComplete),
                    metrics.subscriber("server"),
                ),
                (tracing_events(true, model.clone()), server_subscriber),
            ))?
            .with_random(Random::with_seed(456))?
            .start()?;

        let addr = server.local_addr()?;

        spawn(async move {
            if let Some(mut conn) = server.accept().await {
                assert!(dc::ConfirmComplete::wait_ready(&mut conn).await.is_ok());
                dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            }
        });

        let client = client
            .with_io(mtu_io(handle)?)?
            .with_event((
                (
                    (dc::ConfirmComplete, dc::MtuConfirmComplete),
                    metrics.subscriber("client"),
                ),
                (tracing_events(true, model.clone()), client_subscriber),
            ))?
            .with_random(Random::with_seed(456))?
            .start()?;

        primary::spawn(async move {
            let connect = Connect::new(addr)
                .with_server_name("localhost")
                .with_deduplicate(true);
            let mut conn = client.connect(connect).await.unwrap();
            assert!(dc::ConfirmComplete::wait_ready(&mut conn).await.is_ok());
            dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            delay(Duration::from_millis(100)).await;
        });

        Ok(addr)
    })
    .unwrap();

    // Both sides must complete their MTU search at the jumbo max, not the base.
    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();
    assert_mtu_probing_completed(&client_mtu_events, EXPECTED_MTU);
    assert_mtu_probing_completed(&server_mtu_events, EXPECTED_MTU);

    // The max size is the only size probed and it is acked on the first try, so each side
    // sends exactly one probe - no retries or bisection needed on a supported jumbo path.
    assert_eq!(1, client_events.mtu_probe_packets_sent());
    assert_eq!(1, server_events.mtu_probe_packets_sent());

    Ok(())
}

// Bimodal search runs only after the handshake, so it must not affect handshake latency.
// The DC handshake should still complete at the usual RTT multiples (client 2 RTT, server 2.5 RTT).
#[test]
fn bimodal_no_handshake_delay() -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let (client_events, server_events) = self_test(server, client, true, None, None, true)?;

    // rtt in self_test_inner is 100ms; the DC Complete state is the last dc_state event.
    let rtt = Duration::from_millis(100);
    let client_dc = client_events
        .dc_state_changed_events()
        .lock()
        .unwrap()
        .clone();
    let server_dc = server_events
        .dc_state_changed_events()
        .lock()
        .unwrap()
        .clone();

    let client_complete = client_dc.last().unwrap().timestamp.duration_since_start();
    let server_complete = server_dc.last().unwrap().timestamp.duration_since_start();

    // The dc handshake completes in 2 round trips. The client reaches Complete at 2 RTT.
    // The server is half an RTT behind since the client's Initial takes 0.5 RTT to arrive,
    // so it reaches Complete at 2.5 RTT. These are the same timings a non-bimodal DC
    // connection sees, so matching them shows bimodal adds no handshake latency.
    assert_eq!(
        client_complete,
        rtt * 2,
        "bimodal search should not change client handshake latency"
    );
    assert_eq!(
        server_complete,
        rtt.mul_f32(2.5),
        "bimodal search should not change server handshake latency"
    );

    Ok(())
}

// Covers DC completion latency across classical/PQ handshakes and default, opt-in, and
// legacy client/server MTU configurations. The receive queue is limited to one packet slot in the
// spaced case and sized to hold a GRO-sized batch in the unspaced case, modeling the receive
// scheduling effects of GRO without aggregating packets in the simulator.
#[test]
fn dc_complete_mtu_configuration_matrix_with_receive_batching() -> Result<()> {
    const BASE_MTU: u16 = 1450;
    const JUMBO_MTU: u16 = 8940;
    const CONSTRAINED_PATH_MTU: u16 = 1500;
    const JUMBO_PATH_MTU: u16 = 9001;
    const RTT: Duration = Duration::from_millis(1);
    const CLASSICAL_POLICY: &str = "20240503";
    const ML_KEM_POLICY: &str = "20250721";
    const PRODUCTION_PTO_JITTER_PERCENTAGE: u8 = 33;
    const SINGLE_PACKET_RECV_BUFFER_SIZE: usize = 1;
    const GRO_BATCH_RECV_BUFFER_SIZE: usize = u16::MAX as usize;

    #[derive(Clone, Copy)]
    struct MtuConfiguration {
        base: u16,
        initial: u16,
        max: u16,
    }

    // Mirrors the default psk/io.rs configuration, which disables MTU discovery.
    const CURRENT: MtuConfiguration = MtuConfiguration {
        base: BASE_MTU,
        initial: BASE_MTU,
        max: BASE_MTU,
    };

    // Mirrors PSK with_mtu(9000) on Linux: the maximum is capped at 8940, while
    // base and initial packets remain small to avoid the PQ first-flight regression.
    const OPT_IN: MtuConfiguration = MtuConfiguration {
        base: BASE_MTU,
        initial: BASE_MTU,
        max: JUMBO_MTU,
    };

    // Mirrors the legacy configuration deployed before MTU discovery was disabled.
    const LEGACY: MtuConfiguration = MtuConfiguration {
        base: BASE_MTU,
        initial: JUMBO_MTU,
        max: JUMBO_MTU,
    };

    #[derive(Clone, Copy, Debug)]
    enum ServerMode {
        Inline,
        Offloaded,
    }

    #[derive(Clone, Copy, Debug)]
    enum PacketDelivery {
        Spaced,
        Unspaced,
    }

    #[derive(Debug)]
    struct Outcome {
        client_complete: Duration,
        server_complete: Duration,
    }

    let run = |policy_version,
               client_mtu: MtuConfiguration,
               server_mtu: MtuConfiguration,
               path_mtu: u16,
               server_mode: ServerMode,
               packet_delivery: PacketDelivery,
               pto_jitter_percentage: u8|
     -> Result<Outcome> {
        let policy = security::Policy::from_version(policy_version).unwrap();

        let mut server_tls = default_tls::Server::builder()
            .with_certificate(
                certificates::MTLS_SERVER_CERT,
                certificates::MTLS_SERVER_KEY,
            )?
            .with_client_authentication()?
            .with_trusted_certificate(certificates::MTLS_CA_CERT)?;
        server_tls.config_mut().set_security_policy(&policy)?;
        let server_tls = server_tls.build()?;

        let mut client_tls = default_tls::Client::builder()
            .with_certificate(certificates::MTLS_CA_CERT)?
            .with_client_identity(
                certificates::MTLS_CLIENT_CERT,
                certificates::MTLS_CLIENT_KEY,
            )?;
        client_tls.config_mut().set_security_policy(&policy)?;
        let client = Client::builder()
            .with_tls(client_tls.build()?)?
            .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

        let model = Model::default();
        model.set_delay(RTT / 2);
        model.set_max_udp_payload(path_mtu);
        // Bach can't produce UDP_GRO aggregates. This approximates the batching opportunity:
        // Unspaced leaves about 65 KiB for multiple MTU-sized slots, standing in for
        // near-simultaneous datagrams from one eligible UDP flow arriving in a GRO receive;
        // Spaced limits RX to one slot so packets are received separately. GRO eligibility
        // depends on UDP flow and packet properties, not QUIC packet order, so this is not an
        // exact reproduction.
        let recv_buffer_size = match packet_delivery {
            PacketDelivery::Spaced => SINGLE_PACKET_RECV_BUFFER_SIZE,
            PacketDelivery::Unspaced => GRO_BATCH_RECV_BUFFER_SIZE,
        };

        let server_subscriber = DcRecorder::new();
        let server_events = server_subscriber.clone();
        let client_subscriber = DcRecorder::new();
        let client_events = client_subscriber.clone();

        test(model.clone(), |handle| {
            let server_io = handle
                .builder()
                .with_internal_recv_buffer_size(recv_buffer_size)?
                .with_base_mtu(server_mtu.base)
                .with_initial_mtu(server_mtu.initial)
                .with_max_mtu(server_mtu.max)
                .build()?;
            let server_limits = provider::limits::Limits::default()
                .with_initial_round_trip_time(RTT)?
                .with_pto_jitter_percentage(pto_jitter_percentage)?;
            let server_event = (
                (dc::ConfirmComplete, dc::MtuConfirmComplete),
                (tracing_events(false, model.clone()), server_subscriber),
            );

            macro_rules! start_server {
                ($tls:expr, $limits:expr) => {
                    Server::builder()
                        .with_io(server_io)?
                        .with_tls($tls)?
                        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?
                        .with_event(server_event)?
                        .with_random(Random::with_seed(456))?
                        .with_limits($limits)?
                        .start()?
                };
            }

            let mut server = match server_mode {
                ServerMode::Inline => start_server!(server_tls, server_limits),
                ServerMode::Offloaded => {
                    let server_tls = OffloadBuilder::new()
                        .with_endpoint(server_tls)
                        .with_executor(BachExecutor)
                        .with_exporter(Exporter {
                            stateless_reset_tokens: SERVER_TOKENS.to_vec(),
                        })
                        .build();
                    let server_limits = server_limits.with_packet_buffer_size(JUMBO_MTU as u32)?;
                    start_server!(server_tls, server_limits)
                }
            };

            let addr = server.local_addr()?;

            spawn(async move {
                let mut conn = server.accept().await.unwrap();
                dc::ConfirmComplete::wait_ready(&mut conn).await.unwrap();
                dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            });

            let client = client
                .with_io(
                    handle
                        .builder()
                        .with_internal_recv_buffer_size(recv_buffer_size)?
                        .with_base_mtu(client_mtu.base)
                        .with_initial_mtu(client_mtu.initial)
                        .with_max_mtu(client_mtu.max)
                        .build()?,
                )?
                .with_event((
                    (dc::ConfirmComplete, dc::MtuConfirmComplete),
                    (tracing_events(false, model.clone()), client_subscriber),
                ))?
                .with_random(Random::with_seed(456))?
                .with_limits(
                    provider::limits::Limits::default()
                        .with_initial_round_trip_time(RTT)?
                        .with_pto_jitter_percentage(pto_jitter_percentage)?
                        .with_packet_buffer_size(JUMBO_MTU as u32)?,
                )?
                .start()?;

            primary::spawn(async move {
                let mut conn = client
                    .connect(
                        Connect::new(addr)
                            .with_server_name("localhost")
                            .with_deduplicate(true),
                    )
                    .await
                    .unwrap();
                dc::ConfirmComplete::wait_ready(&mut conn).await.unwrap();
                dc::MtuConfirmComplete::wait_ready(&mut conn).await;
                // The server reaches DC Complete half an RTT after the client.
                delay(RTT).await;
            });

            Ok(addr)
        })
        .unwrap();

        let server_dc = server_events.dc_state_changed_events.lock().unwrap();
        let client_dc = client_events.dc_state_changed_events.lock().unwrap();
        assert_dc_complete(&server_dc);
        assert_dc_complete(&client_dc);

        for (mtu, peer_mtu, events) in [
            (client_mtu, server_mtu, &client_events),
            (server_mtu, client_mtu, &server_events),
        ] {
            if mtu.max > mtu.initial {
                assert!(events.mtu_probe_packets_sent() > 0);
                if path_mtu == JUMBO_PATH_MTU {
                    // The simulator's receive slots use the peer's configured MTU.
                    // Both jumbo-capable endpoints must reach the jumbo maximum; an
                    // unopted peer instead constrains discovery to the base MTU.
                    assert_mtu_probing_completed(
                        &events.mtu_updated_events.lock().unwrap(),
                        mtu.max.min(peer_mtu.max) - 28,
                    );
                }
            }
        }

        Ok(Outcome {
            client_complete: client_dc.last().unwrap().timestamp.duration_since_start(),
            server_complete: server_dc.last().unwrap().timestamp.duration_since_start(),
        })
    };

    let round_trips = |duration: Duration| duration.as_nanos().div_ceil(RTT.as_nanos());

    #[derive(Clone, Copy)]
    struct CompletionRtts {
        client: u128,
        server: u128,
    }

    #[derive(Clone, Copy)]
    struct ExpectedCompletion {
        classical: CompletionRtts,
        ml_kem: CompletionRtts,
    }

    #[derive(Clone, Copy)]
    struct PathExpectations {
        // Indexed by ServerMode: inline, then offloaded.
        constrained: [ExpectedCompletion; 2],
        jumbo: [ExpectedCompletion; 2],
    }

    #[derive(Clone, Copy)]
    struct Configuration {
        name: &'static str,
        client_mtu: MtuConfiguration,
        server_mtu: MtuConfiguration,
        spaced: PathExpectations,
        unspaced: PathExpectations,
    }

    macro_rules! expected {
        (
            $classical_client:literal /
            $classical_server:literal,
            $ml_kem_client:literal /
            $ml_kem_server:literal
        ) => {
            ExpectedCompletion {
                classical: CompletionRtts {
                    client: $classical_client,
                    server: $classical_server,
                },
                ml_kem: CompletionRtts {
                    client: $ml_kem_client,
                    server: $ml_kem_server,
                },
            }
        };
    }

    let mut configurations = vec![
        Configuration {
            name: "current_client_current_server",
            client_mtu: CURRENT,
            server_mtu: CURRENT,
            spaced: PathExpectations {
                constrained: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
            },
            unspaced: PathExpectations {
                constrained: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
            },
        },
        Configuration {
            name: "current_client_legacy_server",
            client_mtu: CURRENT,
            server_mtu: LEGACY,
            spaced: PathExpectations {
                // These ML-KEM cases complete via jittered PTOs. The jitter is drawn modulo a
                // range derived from the RTT estimate, so a 1µs change in an RTT sample can move
                // completion by several RTTs in either direction.
                constrained: [expected!(6 / 7, 36 / 37), expected!(45 / 45, 43 / 44)],
                jumbo: [expected!(5 / 6, 5 / 6), expected!(31 / 31, 8 / 8)],
            },
            unspaced: PathExpectations {
                constrained: [expected!(6 / 7, 6 / 7), expected!(44 / 44, 38 / 39)],
                jumbo: [expected!(5 / 6, 5 / 6), expected!(45 / 45, 8 / 9)],
            },
        },
        Configuration {
            name: "legacy_client_current_server",
            client_mtu: LEGACY,
            server_mtu: CURRENT,
            spaced: PathExpectations {
                constrained: [expected!(5 / 6, 6 / 7), expected!(5 / 6, 6 / 7)],
                jumbo: [expected!(5 / 6, 6 / 7), expected!(5 / 6, 6 / 7)],
            },
            unspaced: PathExpectations {
                constrained: [expected!(5 / 6, 6 / 7), expected!(5 / 6, 6 / 7)],
                jumbo: [expected!(5 / 6, 6 / 7), expected!(5 / 6, 6 / 7)],
            },
        },
        Configuration {
            name: "legacy_client_legacy_server",
            client_mtu: LEGACY,
            server_mtu: LEGACY,
            spaced: PathExpectations {
                constrained: [expected!(13 / 14, 73 / 74), expected!(46 / 46, 69 / 70)],
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
            },
            unspaced: PathExpectations {
                constrained: [expected!(13 / 14, 195 / 196), expected!(53 / 54, 195 / 196)],
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
            },
        },
    ];

    // Discovery preserves the default configuration's completion latency.
    for (name, client_mtu, server_mtu) in [
        ("opt_in_client_current_server", OPT_IN, CURRENT),
        ("current_client_opt_in_server", CURRENT, OPT_IN),
        ("opt_in_client_opt_in_server", OPT_IN, OPT_IN),
    ] {
        configurations.push(Configuration {
            name,
            client_mtu,
            server_mtu,
            ..configurations[0]
        });
    }

    // Larger receive slots improve completion with legacy peers on jumbo paths.
    // Constrained paths retain the corresponding default/legacy expectations.
    configurations.extend([
        Configuration {
            name: "opt_in_client_legacy_server",
            client_mtu: OPT_IN,
            spaced: PathExpectations {
                jumbo: [expected!(2 / 3, 2 / 3), expected!(6 / 7, 7 / 8)],
                ..configurations[1].spaced
            },
            unspaced: PathExpectations {
                jumbo: [expected!(2 / 3, 2 / 3), expected!(6 / 7, 6 / 7)],
                ..configurations[1].unspaced
            },
            ..configurations[1]
        },
        Configuration {
            name: "legacy_client_opt_in_server",
            server_mtu: OPT_IN,
            spaced: PathExpectations {
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
                ..configurations[2].spaced
            },
            unspaced: PathExpectations {
                jumbo: [expected!(2 / 3, 2 / 3), expected!(2 / 3, 2 / 3)],
                ..configurations[2].unspaced
            },
            ..configurations[2]
        },
    ]);

    // The endpoint RNGs are seeded, so the full matrix remains deterministic while exercising the
    // production PTO jitter configuration. The path dimension includes both the
    // production-relevant constrained path and a jumbo-capable control.
    for packet_delivery in [PacketDelivery::Spaced, PacketDelivery::Unspaced] {
        for (server_mode, server_mode_index) in
            [(ServerMode::Inline, 0), (ServerMode::Offloaded, 1)]
        {
            for configuration in &configurations {
                let path_expectations = match packet_delivery {
                    PacketDelivery::Spaced => configuration.spaced,
                    PacketDelivery::Unspaced => configuration.unspaced,
                };
                for (path_name, path_mtu, expected) in [
                    (
                        "constrained",
                        CONSTRAINED_PATH_MTU,
                        path_expectations.constrained[server_mode_index],
                    ),
                    (
                        "jumbo",
                        JUMBO_PATH_MTU,
                        path_expectations.jumbo[server_mode_index],
                    ),
                ] {
                    for (policy_name, policy, expected) in [
                        ("classical", CLASSICAL_POLICY, expected.classical),
                        ("ML-KEM", ML_KEM_POLICY, expected.ml_kem),
                    ] {
                        let outcome = run(
                            policy,
                            configuration.client_mtu,
                            configuration.server_mtu,
                            path_mtu,
                            server_mode,
                            packet_delivery,
                            PRODUCTION_PTO_JITTER_PERCENTAGE,
                        )?;
                        let client_rtts = round_trips(outcome.client_complete);
                        let server_rtts = round_trips(outcome.server_complete);
                        println!(
                            "{packet_delivery:?} {server_mode:?} {} {path_name} {policy_name}: client={client_rtts} RTT server={server_rtts} RTT",
                            configuration.name,
                        );
                        // s2n-tls randomness is not stubbed, so completion can shift by one RTT at
                        // a scheduling boundary.
                        let tolerance = 1;
                        assert!(
                            expected.client.abs_diff(client_rtts) <= tolerance,
                            "{packet_delivery:?} {server_mode:?} {} {path_name} {policy_name}: unexpected client DC completion latency: {:?} (observed {client_rtts} RTT, expected {} ± {tolerance})",
                            configuration.name,
                            outcome.client_complete,
                            expected.client,
                        );
                        assert!(
                            expected.server.abs_diff(server_rtts) <= tolerance,
                            "{packet_delivery:?} {server_mode:?} {} {path_name} {policy_name}: unexpected server DC completion latency: {:?} (observed {server_rtts} RTT, expected {} ± {tolerance})",
                            configuration.name,
                            outcome.server_complete,
                            expected.server,
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

#[test]
fn dc_secret_control_packet() -> Result<()> {
    dc_possible_secret_control_packet(|| true)
}

#[test]
fn dc_not_secret_control_packet() -> Result<()> {
    dc_possible_secret_control_packet(|| false)
}

fn dc_possible_secret_control_packet(
    on_possible_secret_control_packet: fn() -> bool,
) -> Result<()> {
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server = Server::builder()
        .with_tls(server_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let mut dc_endpoint = MockDcEndpoint::new(&CLIENT_TOKENS);
    dc_endpoint.on_possible_secret_control_packet = on_possible_secret_control_packet;
    let on_possible_secret_control_packet_count =
        dc_endpoint.on_possible_secret_control_packet_count.clone();

    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(dc_endpoint)?
        .with_packet_interceptor(RandomShort::default())?;

    let (client_events, _server_events) = self_test(server, client, true, None, None, false)?;

    assert_eq!(
        1,
        on_possible_secret_control_packet_count.load(Ordering::Relaxed)
    );

    let client_datagram_drops = client_events
        .endpoint_datagram_dropped_events
        .lock()
        .unwrap();

    if on_possible_secret_control_packet() {
        // No datagrams should be recorded as dropped because MockDcEndpoint::on_possible_secret_control_packet
        // returned true, indicating the given datagram was a secret control packet
        assert_eq!(0, client_datagram_drops.len());
    } else {
        // The datagram was not a secret control packet, so it is dropped
        assert_eq!(1, client_datagram_drops.len());
        assert!(matches!(
            client_datagram_drops[0].reason,
            DatagramDropReason::UnknownDestinationConnectionId { .. }
        ));
    }

    Ok(())
}

#[test]
fn dc_mtls_handshake_with_server_offloading_test() -> Result<()> {
    let limits =
        s2n_quic::provider::limits::Limits::new().with_packet_buffer_size(PACKET_STORAGE_BUFFER)?;
    let server_tls = build_server_mtls_provider(certificates::MTLS_CA_CERT)?;
    let server_endpoint = OffloadBuilder::new()
        .with_endpoint(server_tls)
        .with_executor(BachExecutor)
        .with_exporter(Exporter {
            stateless_reset_tokens: CLIENT_TOKENS.to_vec(),
        })
        .build();
    let server = Server::builder()
        .with_limits(limits)?
        .with_tls(server_endpoint)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    self_test(server, client, true, None, None, true)?;

    Ok(())
}

#[test]
fn dc_mtls_handshake_auth_failure_with_server_offloading_test() -> Result<()> {
    let limits =
        s2n_quic::provider::limits::Limits::new().with_packet_buffer_size(PACKET_STORAGE_BUFFER)?;
    let server_tls = build_server_mtls_provider(certificates::UNTRUSTED_CERT_PEM)?;
    let server_endpoint = OffloadBuilder::new()
        .with_endpoint(server_tls)
        .with_executor(BachExecutor)
        .with_exporter(Exporter {
            stateless_reset_tokens: CLIENT_TOKENS.to_vec(),
        })
        .build();
    let server = Server::builder()
        .with_limits(limits)?
        .with_tls(server_endpoint)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let client_tls = build_client_mtls_provider(certificates::MTLS_CA_CERT)?;
    let client = Client::builder()
        .with_tls(client_tls)?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?;

    // convert from a ConnectionClose frame so the initiator is `Remote`
    let expected_client_error = ConnectionClose {
        error_code: transport::Error::crypto_error(tls::Error::HANDSHAKE_FAILURE.code)
            .code
            .as_u64()
            .try_into()
            .unwrap(),
        frame_type: Some(VarInt::ZERO),
        reason: None,
    }
    .into();

    self_test(
        server,
        client,
        true,
        Some(expected_client_error),
        None,
        true,
    )?;

    Ok(())
}

#[track_caller]
fn self_test<S: ServerProviders, C: ClientProviders>(
    server: server::Builder<S>,
    client: client::Builder<C>,
    client_has_dc: bool,
    expected_client_error: Option<connection::Error>,
    expected_server_error: Option<connection::Error>,
    with_blocklist: bool,
) -> Result<(DcRecorder, DcRecorder)> {
    self_test_inner(
        server,
        client,
        client_has_dc,
        expected_client_error,
        expected_server_error,
        with_blocklist,
        None,
        (PacketSnapshot::new(), PacketSnapshot::new()),
    )
}

#[track_caller]
fn self_test_with_mtu<S: ServerProviders, C: ClientProviders>(
    server: server::Builder<S>,
    client: client::Builder<C>,
    client_has_dc: bool,
    expected_client_error: Option<connection::Error>,
    expected_server_error: Option<connection::Error>,
    with_blocklist: bool,
    max_mtu: Option<u16>,
) -> Result<(DcRecorder, DcRecorder)> {
    self_test_inner(
        server,
        client,
        client_has_dc,
        expected_client_error,
        expected_server_error,
        with_blocklist,
        max_mtu,
        (PacketSnapshot::new(), PacketSnapshot::new()),
    )
}

#[track_caller]
fn self_test_inner<S: ServerProviders, C: ClientProviders>(
    server: server::Builder<S>,
    client: client::Builder<C>,
    client_has_dc: bool,
    expected_client_error: Option<connection::Error>,
    expected_server_error: Option<connection::Error>,
    with_blocklist: bool,
    max_mtu: Option<u16>,
    packet_snapshots: (PacketSnapshot, PacketSnapshot),
) -> Result<(DcRecorder, DcRecorder)> {
    let model = Model::default();
    let rtt = Duration::from_millis(100);
    model.set_delay(rtt / 2);

    if let Some(max_mtu) = max_mtu {
        model.set_max_udp_payload(max_mtu);
    }

    let server_subscriber = DcRecorder::new();
    let server_events = server_subscriber.clone();
    let client_subscriber = DcRecorder::new();
    let client_events = client_subscriber.clone();

    let (server_packet_snapshot, client_packet_snapshot) = packet_snapshots;

    test(model.clone(), |handle| {
        let metrics = aggregate::testing::Registry::snapshot();

        let server_event = (
            (
                (dc::ConfirmComplete, dc::MtuConfirmComplete),
                metrics.subscriber("server"),
            ),
            (
                (
                    tracing_events(with_blocklist, model.clone()),
                    server_packet_snapshot,
                ),
                server_subscriber,
            ),
        );

        let server_io_builder = handle.builder();
        let server_io_builder = if let Some(mtu) = max_mtu {
            server_io_builder
                .with_max_mtu(mtu)
                .with_base_mtu(mtu)
                .with_initial_mtu(mtu)
        } else {
            server_io_builder
        };

        let mut server = server
            .with_io(server_io_builder.build()?)?
            .with_event(server_event)?
            .with_random(Random::with_seed(456))?
            .start()?;

        let addr = server.local_addr()?;

        let expected_count = 1 + client_has_dc as usize;
        spawn(async move {
            for _ in 0..expected_count {
                if let Some(mut conn) = server.accept().await {
                    let result = dc::ConfirmComplete::wait_ready(&mut conn).await;

                    if let Some(error) = expected_server_error {
                        assert_eq!(error, convert_io_result(result).unwrap());

                        if expected_client_error.is_some() {
                            conn.close(SERVER_CLOSE_ERROR_CODE.into());
                        }
                    } else {
                        assert!(result.is_ok());
                        dc::MtuConfirmComplete::wait_ready(&mut conn).await;
                    }
                }
            }
        });

        let client_event = (
            (
                (dc::ConfirmComplete, dc::MtuConfirmComplete),
                metrics.subscriber("client"),
            ),
            (
                (
                    tracing_events(with_blocklist, model.clone()),
                    client_packet_snapshot,
                ),
                client_subscriber,
            ),
        );

        let client_io_builder = handle.builder();
        let client_io_builder = if let Some(mtu) = max_mtu {
            client_io_builder
                .with_max_mtu(mtu)
                .with_base_mtu(mtu)
                .with_initial_mtu(mtu)
        } else {
            client_io_builder
        };

        let client = client
            .with_io(client_io_builder.build().unwrap())?
            .with_event(client_event)?
            .with_random(Random::with_seed(456))?
            .start()?;

        for _ in 0..expected_count {
            primary::spawn({
                let client = client.clone();
                let client_events = client_events.clone();
                async move {
                    let connect = Connect::new(addr)
                        .with_server_name("localhost")
                        .with_deduplicate(client_has_dc);
                    let mut conn = client.connect(connect).await.unwrap();
                    let result = dc::ConfirmComplete::wait_ready(&mut conn).await;

                    if let Some(error) = expected_client_error {
                        assert_eq!(error, convert_io_result(result).unwrap());

                        if expected_server_error.is_some() {
                            conn.close(CLIENT_CLOSE_ERROR_CODE.into());
                            // wait for the server to assert the expected error before dropping
                            delay(Duration::from_millis(100)).await;
                        }
                    } else {
                        assert!(result.is_ok());
                        let client_events = client_events
                            .dc_state_changed_events()
                            .lock()
                            .unwrap()
                            .clone();
                        assert_dc_complete(&client_events);

                        dc::MtuConfirmComplete::wait_ready(&mut conn).await;

                        // wait briefly for MTU probing to complete on the server
                        delay(Duration::from_millis(100)).await;
                    }
                }
            });
        }

        Ok(addr)
    })
    .unwrap();

    if expected_client_error.is_some() || expected_server_error.is_some() {
        return Ok((client_events, server_events));
    }

    let server_dc_state_changed_events = server_events
        .dc_state_changed_events()
        .lock()
        .unwrap()
        .clone();
    let client_dc_state_changed_events = client_events
        .dc_state_changed_events()
        .lock()
        .unwrap()
        .clone();

    assert_dc_complete(&server_dc_state_changed_events);
    assert_dc_complete(&client_dc_state_changed_events);

    // Server path secrets are ready in 1.5 RTTs measured from the start of the test, since it takes
    // .5 RTT for the Initial from the client to reach the server
    assert_eq!(
        // remove floating point division error
        Duration::from_millis(rtt.mul_f32(1.5).as_millis() as u64),
        server_dc_state_changed_events[1]
            .timestamp
            .duration_since_start()
    );
    assert_eq!(
        rtt,
        client_dc_state_changed_events[1]
            .timestamp
            .duration_since_start()
    );

    assert_eq!(
        rtt.mul_f32(2.5),
        server_dc_state_changed_events[2]
            .timestamp
            .duration_since_start()
    );
    assert_eq!(
        rtt * 2,
        client_dc_state_changed_events[2]
            .timestamp
            .duration_since_start()
    );

    let client_mtu_events = client_events.mtu_updated_events.lock().unwrap().clone();
    let server_mtu_events = server_events.mtu_updated_events.lock().unwrap().clone();

    // Expected MTU is max_mtu minus IP/UDP headers (28 bytes for IPv4)
    // Default max_mtu is 1500 bytes
    let expected_mtu = max_mtu.unwrap_or(1500) - 28;
    assert_mtu_probing_completed(&client_mtu_events, expected_mtu);
    assert_mtu_probing_completed(&server_mtu_events, expected_mtu);

    Ok((client_events, server_events))
}

fn assert_dc_complete(events: &[DcStateChangedEvent]) {
    // 3 state transitions (VersionNegotiated -> PathSecretsReady -> Complete)
    assert_eq!(3, events.len());

    if let DcState::VersionNegotiated { version, .. } = events[0].state {
        assert_eq!(version, s2n_quic_core::dc::SUPPORTED_VERSIONS[0]);
    } else {
        panic!("VersionNegotiated should be the first dc state");
    }

    assert!(matches!(events[1].state, DcState::PathSecretsReady { .. }));
    assert!(matches!(events[2].state, DcState::Complete { .. }));
}

fn assert_mtu_probing_completed(events: &[MtuUpdatedEvent], mtu: u16) {
    assert!(!events.is_empty());
    let last_event = events.last().unwrap();
    assert!(last_event.search_complete);
    assert_eq!(mtu, last_event.mtu);
}

fn convert_io_result(io_result: std::io::Result<()>) -> Option<connection::Error> {
    io_result
        .err()?
        .into_inner()?
        .downcast::<connection::Error>()
        .ok()
        .as_deref()
        .copied()
}

#[derive(Clone)]
struct DcStateChangedEvent {
    timestamp: Timestamp,
    state: DcState,
}

#[derive(Clone)]
struct MtuUpdatedEvent {
    timestamp: Timestamp,
    mtu: u16,
    search_complete: bool,
}

#[derive(Clone)]
struct MtuProbingCompleteReceivedEvent {
    mtu: u16,
}

#[derive(Clone, Default)]
struct DcRecorder {
    pub dc_state_changed_events: Arc<Mutex<Vec<DcStateChangedEvent>>>,
    pub mtu_updated_events: Arc<Mutex<Vec<MtuUpdatedEvent>>>,
    pub mtu_probing_complete_received_events: Arc<Mutex<Vec<MtuProbingCompleteReceivedEvent>>>,
    pub endpoint_datagram_dropped_events: Arc<Mutex<Vec<EndpointDatagramDropped>>>,
    pub peer_mtu_probing_complete_support: Arc<Mutex<Option<bool>>>,
    pub mtu_probe_packets_sent: Arc<Mutex<usize>>,
}
impl DcRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dc_state_changed_events(&self) -> Arc<Mutex<Vec<DcStateChangedEvent>>> {
        self.dc_state_changed_events.clone()
    }

    pub fn mtu_probing_complete_received_events(
        &self,
    ) -> Arc<Mutex<Vec<MtuProbingCompleteReceivedEvent>>> {
        self.mtu_probing_complete_received_events.clone()
    }

    pub fn peer_mtu_probing_complete_support(&self) -> Arc<Mutex<Option<bool>>> {
        self.peer_mtu_probing_complete_support.clone()
    }

    pub fn mtu_probe_packets_sent(&self) -> usize {
        *self.mtu_probe_packets_sent.lock().unwrap()
    }
}

impl events::Subscriber for DcRecorder {
    type ConnectionContext = DcRecorder;

    fn create_connection_context(
        &mut self,
        _meta: &events::ConnectionMeta,
        _info: &events::ConnectionInfo,
    ) -> Self::ConnectionContext {
        self.clone()
    }

    fn on_dc_state_changed(
        &mut self,
        context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::DcStateChanged,
    ) {
        let store = |event: &events::DcStateChanged, storage: &mut Vec<DcStateChangedEvent>| {
            storage.push(DcStateChangedEvent {
                timestamp: meta.timestamp,
                state: event.state.clone(),
            });
        };
        let mut buffer = context.dc_state_changed_events.lock().unwrap();
        store(event, &mut buffer);
    }

    fn on_mtu_updated(
        &mut self,
        context: &mut Self::ConnectionContext,
        meta: &ConnectionMeta,
        event: &MtuUpdated,
    ) {
        let store = |meta: &ConnectionMeta,
                     event: &events::MtuUpdated,
                     storage: &mut Vec<MtuUpdatedEvent>| {
            storage.push(MtuUpdatedEvent {
                timestamp: meta.timestamp,
                mtu: event.mtu,
                search_complete: event.search_complete,
            });
        };
        let mut buffer = context.mtu_updated_events.lock().unwrap();
        store(meta, event, &mut buffer);
    }

    fn on_packet_sent(
        &mut self,
        context: &mut Self::ConnectionContext,
        _meta: &ConnectionMeta,
        event: &events::PacketSent,
    ) {
        if matches!(event.transmission_mode, TransmissionMode::MtuProbing { .. }) {
            *context.mtu_probe_packets_sent.lock().unwrap() += 1;
        }
    }

    fn on_mtu_probing_complete_received(
        &mut self,
        context: &mut Self::ConnectionContext,
        _meta: &ConnectionMeta,
        event: &events::MtuProbingCompleteReceived,
    ) {
        let store = |event: &events::MtuProbingCompleteReceived,
                     storage: &mut Vec<MtuProbingCompleteReceivedEvent>| {
            storage.push(MtuProbingCompleteReceivedEvent { mtu: event.mtu });
        };
        let mut buffer = context.mtu_probing_complete_received_events.lock().unwrap();
        store(event, &mut buffer);
    }

    fn on_endpoint_datagram_dropped(
        &mut self,
        _meta: &EndpointMeta,
        event: &EndpointDatagramDropped,
    ) {
        self.endpoint_datagram_dropped_events
            .lock()
            .unwrap()
            .push(event.clone());
    }

    fn on_transport_parameters_received(
        &mut self,
        context: &mut Self::ConnectionContext,
        _meta: &ConnectionMeta,
        event: &events::TransportParametersReceived,
    ) {
        let mut buffer = context.peer_mtu_probing_complete_support.lock().unwrap();
        *buffer = Some(event.transport_parameters.mtu_probing_complete_support);
    }
}

fn fmt_packet_header(h: &PacketHeader) -> String {
    match h {
        PacketHeader::Initial { number, .. } => format!("Initial({})", number),
        PacketHeader::Handshake { number, .. } => format!("Handshake({})", number),
        PacketHeader::ZeroRtt { number, .. } => format!("ZeroRtt({})", number),
        PacketHeader::OneRtt { number, .. } => format!("OneRtt({})", number),
        PacketHeader::Retry { .. } => "Retry".into(),
        PacketHeader::VersionNegotiation { .. } => "VersionNegotiation".into(),
        PacketHeader::StatelessReset { .. } => "StatelessReset".into(),
        _ => format!("{h:?}"),
    }
}

fn snapshot_packet_len(len: usize) -> usize {
    // Round to the nearest bucket (ties down). Variable-length ECDSA signatures can put
    // otherwise identical handshake packets just above or below 80 bytes.
    let step = usize::from(LEN_FACTOR);
    len.saturating_sub(step / 2).next_multiple_of(step)
}

fn fmt_frame(header: &PacketHeader, f: &Frame) -> String {
    // TLS policies and signatures change the final handshake fragments and their padding.
    let len_factor = match header {
        PacketHeader::Initial { number: 1, .. } | PacketHeader::Handshake { number: 1, .. } => 50,
        _ => LEN_FACTOR,
    };
    match f {
        Frame::Padding { len, .. } => format!("PADDING(len={})", len.next_multiple_of(len_factor)),
        Frame::Ping { .. } => "PING".into(),
        Frame::Ack { .. } => "ACK".into(),
        Frame::Crypto { offset, len, .. } => format!(
            "CRYPTO(off={}, len={})",
            // Round crypto frames to avoid s2n-tls randomness from breaking snapshots.
            offset.next_multiple_of(LEN_FACTOR.into()),
            len.next_multiple_of(len_factor)
        ),
        Frame::Stream {
            id, offset, len, ..
        } => format!("STREAM(id={id}, off={offset}, len={len})"),
        Frame::HandshakeDone { .. } => "HANDSHAKE_DONE".into(),
        Frame::DcStatelessResetTokens { .. } => "DC_STATELESS_RESET_TOKENS".into(),
        Frame::MtuProbingComplete { mtu, .. } => format!("MTU_PROBING_COMPLETE(mtu={mtu})"),
        Frame::NewConnectionId { .. } => "NEW_CONNECTION_ID".into(),
        Frame::RetireConnectionId { .. } => "RETIRE_CONNECTION_ID".into(),
        Frame::ConnectionClose { .. } => "CONNECTION_CLOSE".into(),
        Frame::MaxData { value, .. } => format!("MAX_DATA({})", value),
        Frame::MaxStreamData { id, value, .. } => format!("MAX_STREAM_DATA(id={id}, {})", value),
        Frame::MaxStreams { value, .. } => format!("MAX_STREAMS({})", value),
        Frame::ResetStream { id, .. } => format!("RESET_STREAM(id={id})"),
        Frame::StopSending { id, .. } => format!("STOP_SENDING(id={id})"),
        Frame::NewToken { .. } => "NEW_TOKEN".into(),
        Frame::DataBlocked { .. } => "DATA_BLOCKED".into(),
        Frame::StreamDataBlocked { .. } => "STREAM_DATA_BLOCKED".into(),
        Frame::StreamsBlocked { .. } => "STREAMS_BLOCKED".into(),
        Frame::PathChallenge { .. } => "PATH_CHALLENGE".into(),
        Frame::PathResponse { .. } => "PATH_RESPONSE".into(),
        Frame::Datagram { len, .. } => format!("DATAGRAM(len={len})"),
        _ => format!("{f:?}"),
    }
}

/// Subscriber that records packet-level events for snapshot testing.
///
/// Records datagram sent/received, packet sent/received, and frame sent/received
/// events, then writes a snapshot on drop. Send events are buffered so that
/// `datagram_sent` appears above its constituent packets and frames.
struct PacketSnapshot {
    location: Option<Location>,
    output: Vec<String>,
    send_buffer: Vec<String>,
    frame_buffer: Vec<String>,
}

fn snapshot_header() -> Vec<String> {
    vec![
        " milli.micro | datagrams (D) contain packets (P) which contain frames (F)".into(),
        String::new(),
    ]
}

impl PacketSnapshot {
    fn new() -> Self {
        Self {
            location: None,
            output: snapshot_header(),
            send_buffer: Default::default(),
            frame_buffer: Default::default(),
        }
    }

    #[track_caller]
    fn named_snapshot(name: impl core::fmt::Display) -> Self {
        Self {
            location: Some(Location::new(name)),
            output: snapshot_header(),
            send_buffer: Default::default(),
            frame_buffer: Default::default(),
        }
    }

    fn push(&mut self, line: String) {
        self.output.push(line);
    }

    fn flush_packet(&mut self, packet_line: String) {
        self.send_buffer.push(packet_line);
        self.send_buffer.append(&mut self.frame_buffer);
    }

    fn flush_send_buffer(&mut self, datagram_line: String) {
        self.output.push(datagram_line);
        self.output.append(&mut self.send_buffer);
    }
}

impl Drop for PacketSnapshot {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(location) = self.location.as_ref() {
            location.snapshot_log(&self.output);
        }
    }
}

fn fmt_time(d: Duration) -> String {
    let total_micros = d.as_micros() as u64;
    let millis = total_micros / 1000;
    let micros = total_micros % 1000;
    if micros == 0 {
        format!("{millis:>4}.      ")
    } else {
        format!("{millis:>4}.{micros:<3}   ")
    }
}

impl events::Subscriber for PacketSnapshot {
    type ConnectionContext = ();

    fn create_connection_context(
        &mut self,
        _meta: &events::ConnectionMeta,
        _info: &events::ConnectionInfo,
    ) -> Self::ConnectionContext {
    }

    fn on_datagram_sent(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::DatagramSent,
    ) {
        let line = format!(
            "{} > D len={}",
            fmt_time(meta.timestamp.duration_since_start()),
            snapshot_packet_len(event.len.into()),
        );
        self.flush_send_buffer(line);
    }

    fn on_datagram_received(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::DatagramReceived,
    ) {
        self.push(format!(
            "{} < D len={}",
            fmt_time(meta.timestamp.duration_since_start()),
            snapshot_packet_len(event.len.into()),
        ));
    }

    fn on_packet_sent(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::PacketSent,
    ) {
        let line = format!(
            "{} >   P {} len={}",
            fmt_time(meta.timestamp.duration_since_start()),
            fmt_packet_header(&event.packet_header),
            snapshot_packet_len(event.packet_len),
        );
        self.flush_packet(line);
    }

    fn on_packet_received(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::PacketReceived,
    ) {
        self.push(format!(
            "{} <   P {} len={}",
            fmt_time(meta.timestamp.duration_since_start()),
            fmt_packet_header(&event.packet_header),
            snapshot_packet_len(event.packet_len),
        ));
    }

    fn on_frame_sent(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::FrameSent,
    ) {
        self.frame_buffer.push(format!(
            "{} >     F {} {}",
            fmt_time(meta.timestamp.duration_since_start()),
            fmt_packet_header(&event.packet_header),
            fmt_frame(&event.packet_header, &event.frame),
        ));
    }

    fn on_frame_received(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::FrameReceived,
    ) {
        self.push(format!(
            "{} <     F {} {}",
            fmt_time(meta.timestamp.duration_since_start()),
            fmt_packet_header(&event.packet_header),
            fmt_frame(&event.packet_header, &event.frame),
        ));
    }

    fn on_dc_state_changed(
        &mut self,
        _context: &mut Self::ConnectionContext,
        meta: &events::ConnectionMeta,
        event: &events::DcStateChanged,
    ) {
        if matches!(event.state, DcState::Complete { .. }) {
            self.push(format!(
                "{} | dc_state_changed=Complete",
                fmt_time(meta.timestamp.duration_since_start()),
            ));
        }
    }

    fn on_platform_event_loop_sleep(
        &mut self,
        _meta: &events::EndpointMeta,
        _event: &events::PlatformEventLoopSleep,
    ) {
        self.output.push(String::new());
    }
}

/// Replace the first short packet payload with a randomized short packet
#[derive(Default)]
struct RandomShort(bool);

impl Interceptor for RandomShort {
    #[inline]
    fn intercept_rx_datagram<'a>(
        &mut self,
        _subject: &Subject,
        _datagram: &Datagram,
        payload: DecoderBufferMut<'a>,
    ) -> DecoderBufferMut<'a> {
        let payload = payload.into_less_safe_slice();

        if let 0b0100u8..=0b0111u8 = payload[0] >> 4 {
            if !self.0 {
                // randomize everything after the short header tag
                rand::fill_bytes(&mut payload[1..]);
                // only change the first short packet
                self.0 = true;
            }
        }

        DecoderBufferMut::new(payload)
    }
}

struct BachExecutor;
impl Executor for BachExecutor {
    fn spawn(&self, task: impl core::future::Future<Output = ()> + Send + 'static) {
        bach::spawn(task);
    }
}
#[derive(Clone)]
struct Exporter {
    stateless_reset_tokens: Vec<stateless_reset::Token>,
}
impl ExporterHandler for Exporter {
    fn on_tls_exporter_ready(
        &self,
        _session: &impl s2n_quic_core::crypto::tls::TlsSession,
    ) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new((self.stateless_reset_tokens.clone()[0],)))
    }

    fn on_client_application_params(
        &mut self,
        client_params: tls::ApplicationParameters,
        server_params: &mut Vec<u8>,
    ) -> Option<std::result::Result<(), s2n_quic_core::transport::Error>> {
        Some(s2n_quic_core::dc::append_dc_versions(
            client_params,
            server_params,
        ))
    }
}

/// Drives a dc handshake where the client's standalone ACKs are neutralized by a packet interceptor,
/// so the server never sees an acknowledgement of its `DC_STATELESS_RESET_TOKENS`, then has the
/// client close and linger. The server can therefore only reach `Complete` by treating the client's
/// clean `CONNECTION_CLOSE` as proof that the client received those tokens.
///
/// The server's MTU is pinned so it never probes: with the ACKs of its probes dropped it could not
/// drive an MTU search anyway, while the client probes normally.
///
/// Returns the client and server `DcRecorder`s so the caller can assert on dc state.
#[track_caller]
fn dc_completes_through_close<S: ServerProviders, C: ClientProviders>(
    server: server::Builder<S>,
    client: client::Builder<C>,
    client_closing: Arc<std::sync::atomic::AtomicBool>,
    client_linger: Duration,
    packet_snapshots: (PacketSnapshot, PacketSnapshot),
) -> (DcRecorder, DcRecorder) {
    let model = Model::default();
    let rtt = Duration::from_millis(100);
    model.set_delay(rtt / 2);

    // Pin the server's MTU to prevent it from probing. Since we are dropping all ACKs for the
    // server, the server can't perform MTU probing.
    const SERVER_PINNED_MTU: u16 = 1500;

    let (server_packet_snapshot, client_packet_snapshot) = packet_snapshots;

    let server_subscriber = DcRecorder::new();
    let server_events = server_subscriber.clone();
    let client_subscriber = DcRecorder::new();
    let client_events = client_subscriber.clone();

    test(model.clone(), |handle| {
        let server_event = (
            (dc::ConfirmComplete, dc::MtuConfirmComplete),
            (
                (tracing_events(false, model.clone()), server_packet_snapshot),
                server_subscriber,
            ),
        );

        let mut server = server
            .with_io(
                handle
                    .builder()
                    .with_max_mtu(SERVER_PINNED_MTU)
                    .with_base_mtu(SERVER_PINNED_MTU)
                    .with_initial_mtu(SERVER_PINNED_MTU)
                    .build()?,
            )?
            .with_event(server_event)?
            .with_random(Random::with_seed(456))?
            .start()?;

        let addr = server.local_addr()?;

        spawn(async move {
            if let Some(mut conn) = server.accept().await {
                // Mirror the real dc server: wait for the dc handshake, then MTU probing.
                // Under this interception the acknowledgement of the server's tokens never
                // arrives, so `Complete` can only be reached via the client's clean close.
                let result = dc::ConfirmComplete::wait_ready(&mut conn).await;
                assert!(
                    result.is_ok(),
                    "server dc handshake did not complete: {result:?}"
                );
                dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            }
        });

        let client_event = (
            (dc::ConfirmComplete, dc::MtuConfirmComplete),
            (
                (
                    (tracing_events(false, model.clone()), client_packet_snapshot),
                    client_subscriber,
                ),
                // Flips `client_closing` the moment the client begins closing.
                ClientCloseWatcher(client_closing.clone()),
            ),
        );

        let client = client
            .with_io(handle.builder().build().unwrap())?
            .with_event(client_event)?
            .with_random(Random::with_seed(456))?
            .start()?;

        primary::spawn(async move {
            let connect = Connect::new(addr)
                .with_server_name("localhost")
                .with_deduplicate(true);
            let mut conn = client.connect(connect).await.unwrap();
            // Mirror the real dc client: wait for BOTH the dc handshake and MTU probing
            // before closing. The client closes once its own MTU search completes and it
            // has the server's tokens, which is exactly the timing that leaves the server
            // waiting on an acknowledgement it will never receive.
            dc::ConfirmComplete::wait_ready(&mut conn).await.unwrap();
            dc::MtuConfirmComplete::wait_ready(&mut conn).await;
            // Dropping the connection sends a no-error CONNECTION_CLOSE, which is the signal the
            // server completes on. The clean close itself that tells the server the client got its tokens.
            drop(conn);
            // Keep this (primary) task alive so the simulation continues running long
            // enough for the close (or its retransmission) to reach the server.
            delay(client_linger).await;
        });

        Ok(addr)
    })
    .unwrap();

    (client_events, server_events)
}

// dcQUIC endpoints to drop all ACKs to see if dc states will reach complete
#[test]
fn dc_handshake_completes_when_all_acks_are_dropped() -> Result<()> {
    let server = Server::builder()
        .with_tls((certificates::CERT_PKCS1_PEM, certificates::KEY_PKCS1_PEM))?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?
        .with_packet_interceptor(DropClientStandaloneAcks)?;
    let client = Client::builder()
        .with_tls(certificates::CERT_PKCS1_PEM)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    // Even though every standalone ACK is dropped, the server reaches Complete when it processes
    // the client's clean CONNECTION_CLOSE: a no-error close means the client finished the dc
    // handshake, which it only does after receiving the server's tokens. A short linger is enough
    // for that single close to arrive. This test doesn't drop the close, so the close-watcher flag
    // is unused.
    let (client_events, server_events) = dc_completes_through_close(
        server,
        client,
        Default::default(),
        Duration::from_millis(300),
        (
            PacketSnapshot::named_snapshot(
                "dc_handshake_completes_when_all_acks_are_dropped__server",
            ),
            PacketSnapshot::named_snapshot(
                "dc_handshake_completes_when_all_acks_are_dropped__client",
            ),
        ),
    );

    assert_dc_complete(
        &client_events
            .dc_state_changed_events()
            .lock()
            .unwrap()
            .clone(),
    );
    assert_dc_complete(
        &server_events
            .dc_state_changed_events()
            .lock()
            .unwrap()
            .clone(),
    );

    Ok(())
}

/// Server-side interceptor that neutralizes the client's standalone ACKs in the application space.
struct DropClientStandaloneAcks;

impl Interceptor for DropClientStandaloneAcks {
    #[inline]
    fn intercept_rx_payload<'a>(
        &mut self,
        _subject: &Subject,
        packet: &Packet,
        payload: DecoderBufferMut<'a>,
    ) -> DecoderBufferMut<'a> {
        if !packet.number.space().is_application_data() {
            return payload;
        }

        let bytes = payload.into_less_safe_slice();

        if !is_standalone_ack(bytes) {
            return DecoderBufferMut::new(bytes);
        }

        // Neutralize to a single PADDING frame.
        bytes[0] = 0;
        DecoderBufferMut::new(&mut bytes[..1])
    }
}

/// Returns true if the payload carries an ACK frame and does not carry the client's tokens or a CONNECTION_CLOSE.
/// We only want to drop a standalone ACK.
fn is_standalone_ack(bytes: &mut [u8]) -> bool {
    use s2n_quic_core::frame::{Frame as CoreFrame, FrameMut};

    let mut has_ack = false;
    let mut buffer = DecoderBufferMut::new(bytes);
    while !buffer.is_empty() {
        match buffer.decode::<FrameMut>() {
            Ok((frame, remaining)) => {
                match frame {
                    // Never drop the packets the server needs to make progress or complete.
                    CoreFrame::DcStatelessResetTokens(_) | CoreFrame::ConnectionClose(_) => {
                        return false
                    }
                    CoreFrame::Ack(_) => has_ack = true,
                    _ => {}
                }
                buffer = remaining;
            }
            // If it does not parse cleanly, leave it untouched.
            Err(_) => return false,
        }
    }
    has_ack
}

// Verify if CONNECTION_CLOSE got dropped, dcQUIC endpoints can reach complete
#[test]
fn dc_handshake_completes_when_all_acks_and_first_close_is_dropped() -> Result<()> {
    use std::sync::atomic::AtomicBool;

    // Shared across the client's close watcher and the server's interceptor.
    let client_closing: Arc<AtomicBool> = Default::default();
    let close_dropped: Arc<AtomicBool> = Default::default();

    let server = Server::builder()
        .with_tls((certificates::CERT_PKCS1_PEM, certificates::KEY_PKCS1_PEM))?
        .with_dc(MockDcEndpoint::new(&SERVER_TOKENS))?
        .with_packet_interceptor(DropAcksAndFirstClose {
            client_closing: client_closing.clone(),
            close_dropped: close_dropped.clone(),
            seen_while_closing: Vec::new(),
        })?;
    let client = Client::builder()
        .with_tls(certificates::CERT_PKCS1_PEM)?
        .with_dc(MockDcEndpoint::new(&CLIENT_TOKENS))?;

    let (client_events, server_events) = dc_completes_through_close(
        server,
        client,
        client_closing,
        Duration::from_secs(3),
        (
            PacketSnapshot::named_snapshot(
                "dc_handshake_completes_when_all_acks_and_first_close_is_dropped__server",
            ),
            PacketSnapshot::named_snapshot(
                "dc_handshake_completes_when_all_acks_and_first_close_is_dropped__client",
            ),
        ),
    );

    assert!(
        close_dropped.load(Ordering::Relaxed),
        "no close was dropped and redelivered, so retransmission wasn't exercised"
    );

    assert_dc_complete(
        &client_events
            .dc_state_changed_events()
            .lock()
            .unwrap()
            .clone(),
    );
    assert_dc_complete(
        &server_events
            .dc_state_changed_events()
            .lock()
            .unwrap()
            .clone(),
    );

    Ok(())
}

/// Client-side event subscriber that flips a shared flag when the client begins closing.
struct ClientCloseWatcher(Arc<std::sync::atomic::AtomicBool>);

impl events::Subscriber for ClientCloseWatcher {
    type ConnectionContext = ();

    fn create_connection_context(
        &mut self,
        _meta: &events::ConnectionMeta,
        _info: &events::ConnectionInfo,
    ) -> Self::ConnectionContext {
    }

    fn on_connection_closed(
        &mut self,
        _context: &mut Self::ConnectionContext,
        _meta: &events::ConnectionMeta,
        _event: &events::ConnectionClosed,
    ) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

struct DropAcksAndFirstClose {
    client_closing: Arc<std::sync::atomic::AtomicBool>,
    /// Set once a byte-identical retransmission is allowed through, i.e. once a dropped close
    /// has been redelivered. Proves the retransmission path was actually exercised.
    close_dropped: Arc<std::sync::atomic::AtomicBool>,
    /// Distinct datagrams already seen while closing, used to tell a first transmission (which
    /// is dropped) from a retransmission (which is allowed).
    seen_while_closing: Vec<Vec<u8>>,
}

impl Interceptor for DropAcksAndFirstClose {
    fn intercept_rx_datagram<'a>(
        &mut self,
        _subject: &Subject,
        _datagram: &Datagram,
        payload: DecoderBufferMut<'a>,
    ) -> DecoderBufferMut<'a> {
        use std::sync::atomic::Ordering::Relaxed;

        // Before the client starts closing, everything is ordinary handshake/data traffic that
        // must be delivered untouched.
        if !self.client_closing.load(Relaxed) {
            return payload;
        }

        let bytes = payload.into_less_safe_slice();

        if self
            .seen_while_closing
            .iter()
            .any(|seen| seen[..] == *bytes)
        {
            // A byte-identical repeat: this is a retransmitted close. Let it through and record
            // that a dropped close was successfully redelivered.
            self.close_dropped.store(true, Relaxed);
            return DecoderBufferMut::new(bytes);
        }

        // First time we've seen this datagram while closing (a pre-close straggler or the first
        // CONNECTION_CLOSE). Drop it at the datagram level so its packet number is never recorded
        // and the retransmission is processed rather than discarded as a duplicate.
        self.seen_while_closing.push(bytes.to_vec());
        DecoderBufferMut::new(&mut bytes[..0])
    }

    #[inline]
    fn intercept_rx_payload<'a>(
        &mut self,
        _subject: &Subject,
        packet: &Packet,
        payload: DecoderBufferMut<'a>,
    ) -> DecoderBufferMut<'a> {
        if !packet.number.space().is_application_data() {
            return payload;
        }

        let bytes = payload.into_less_safe_slice();
        if !is_standalone_ack(bytes) {
            return DecoderBufferMut::new(bytes);
        }

        bytes[0] = 0;
        DecoderBufferMut::new(&mut bytes[..1])
    }
}
