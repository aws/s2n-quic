// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use bach::time::timeout;
use s2n_quic::{connection, provider::limits::Limits};

const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long to wait for accept to return before it's considered hanging.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

fn assert_idle_timer_expired<T: core::fmt::Debug>(result: connection::Result<T>) {
    assert!(
        matches!(result, Err(connection::Error::IdleTimerExpired { .. })),
        "expected IdleTimerExpired, got {result:?}"
    );
}

/// Verifies that the stream accept APIs report an idle timeout as
/// `IdleTimerExpired`, the same error that opening a stream returns, rather than
/// as a connection closed without an error.
///
/// See https://github.com/aws/s2n-quic/issues/3439
#[test]
fn accept_returns_error_on_idle_timeout() {
    let model = Model::default();
    test(model.clone(), |handle| {
        let mut server = Server::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(SERVER_CERTS)?
            .with_event(tracing_events(true, model.clone()))?
            .with_random(Random::with_seed(456))?
            .with_limits(Limits::new().with_max_idle_timeout(IDLE_TIMEOUT)?)?
            .start()?;
        let server_addr = server.local_addr()?;

        let client = build_client(handle, model, true)?;

        // Server: accept the connection and wait for peer streams that never come
        primary::spawn(async move {
            let connection = server.accept().await.unwrap();
            let (mut handle, acceptor) = connection.split();
            let (mut bidi, mut recv) = acceptor.split();

            let result = timeout(ACCEPT_TIMEOUT, bidi.accept_bidirectional_stream())
                .await
                .expect("accept should not hang after the idle timer expires");
            assert_idle_timer_expired(result);

            let result = timeout(ACCEPT_TIMEOUT, recv.accept_receive_stream())
                .await
                .expect("accept should not hang after the idle timer expires");
            assert_idle_timer_expired(result);

            // Opening a stream reports the same error
            assert_idle_timer_expired(handle.open_bidirectional_stream().await);
        });

        // Client: connect and go idle, waiting for streams from the server
        primary::spawn(async move {
            let connect = Connect::new(server_addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();

            let result = timeout(ACCEPT_TIMEOUT, connection.accept())
                .await
                .expect("accept should not hang after the idle timer expires");
            assert_idle_timer_expired(result);
        });

        Ok(())
    })
    .unwrap();
}
