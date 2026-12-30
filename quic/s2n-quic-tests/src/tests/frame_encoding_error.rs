// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use s2n_codec::encoder::scatter;
use s2n_quic::connection::Error;
use s2n_quic_core::{
    event::api::Subject,
    packet::interceptor::{Interceptor, Packet},
    transport,
};

const STREAM_COUNT: &str = "maximum streams cannot exceed 2^60";

/// Sends `frame` from the server in a 1-RTT packet and checks how the client closes
fn check(frame: &'static [u8], expected_reason: &str) {
    let closed = recorder::ConnectionClosed::new();
    let errors = closed.events();

    test(Model::default(), |handle| {
        let server = Server::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(SERVER_CERTS)?
            .with_packet_interceptor(InjectFrame(frame))?
            .start()?;
        let addr = start_server(server)?;
        let client = Client::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(certificates::CERT_PEM)?
            .with_event(closed)?
            .start()?;

        primary::spawn(async move {
            let connect = Connect::new(addr).with_server_name("localhost");
            // The invalid packet can arrive during connect or immediately after it.
            if let Ok(mut connection) = client.connect(connect).await {
                connection.accept_bidirectional_stream().await.unwrap_err();
            }
        });
        Ok(())
    })
    .unwrap();

    let errors = errors.lock().unwrap();
    assert_eq!(errors.len(), 1);
    let Error::Transport { code, reason, .. } = errors[0] else {
        panic!("expected a transport error, got {:?}", errors[0]);
    };
    assert_eq!(code, transport::Error::FRAME_ENCODING_ERROR.code);
    assert_eq!(reason, expected_reason);
}

//= https://www.rfc-editor.org/rfc/rfc9000#section-12.4
//= type=test
//# An endpoint MUST treat the receipt of a frame of unknown type as a
//# connection error of type FRAME_ENCODING_ERROR.
#[test]
fn unknown_type() {
    check(&[0x1f], "invalid frame");
    // two-byte frame type
    check(&[0x7f, 0xff], "invalid frame");
}

#[test]
fn truncated_frame() {
    // CRYPTO frame with a length exceeding the packet
    check(&[0x06, 0x00, 0x7f, 0xff], "malformed frame");
}

#[test]
fn new_connection_id() {
    // sequence number = 1, retire prior to = 0, length = 0 and 21
    check(&[0x18, 1, 0, 0], "invalid connection id length");
    check(&[0x18, 1, 0, 21], "invalid connection id length");
    // sequence number = 0, retire prior to = 1
    check(&[0x18, 0, 1, 8], "invalid retire prior to value");
}

#[test]
fn stream_count_limit() {
    // MAX_STREAMS and STREAMS_BLOCKED, bidirectional and unidirectional, with 2^60 + 1
    check(&[0x12, 0xd0, 0, 0, 0, 0, 0, 0, 1], STREAM_COUNT);
    check(&[0x13, 0xd0, 0, 0, 0, 0, 0, 0, 1], STREAM_COUNT);
    check(&[0x16, 0xd0, 0, 0, 0, 0, 0, 0, 1], STREAM_COUNT);
    check(&[0x17, 0xd0, 0, 0, 0, 0, 0, 0, 1], STREAM_COUNT);
}

struct InjectFrame(&'static [u8]);

impl Interceptor for InjectFrame {
    fn intercept_tx_payload(
        &mut self,
        _subject: &Subject,
        packet: &Packet,
        payload: &mut scatter::Buffer,
    ) {
        if !packet.number.space().is_application_data() {
            return;
        }
        let payload = payload.flatten().as_mut_slice();
        if payload.len() < self.0.len() {
            return;
        }
        // Leave the remaining bytes as PADDING to preserve the packet length.
        payload.fill(0);
        payload[..self.0.len()].copy_from_slice(self.0);
    }
}
