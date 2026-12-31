// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Regression tests for idle endpoints that were never woken to shut down.
//!
//! These use the tokio IO provider rather than the simulator: the simulator polls every task
//! on each step, which hides lost wakeups, and the tokio IO provider only has a one-shot
//! startup timer, so an endpoint that has idled past it is only woken by explicit wakeups.

use s2n_quic::{Client, Server};
use s2n_quic_core::{
    crypto::tls::testing::certificates,
    event::{self, api},
};
use std::{net::UdpSocket, time::Duration};

/// Long enough for the endpoint to idle past the IO provider's startup timer
const IDLE: Duration = Duration::from_millis(1500);
const BOUND: Duration = Duration::from_secs(5);

/// Drops all events. The default tracing subscriber installed by the simulator tests formats
/// timestamps with bach's clock, which panics on these real-time tokio threads.
struct NoEvents;

impl event::Subscriber for NoEvents {
    type ConnectionContext = ();

    fn create_connection_context(
        &mut self,
        _meta: &api::ConnectionMeta,
        _info: &api::ConnectionInfo,
    ) -> Self::ConnectionContext {
    }
}

/// Builds the real tokio IO provider bound to an ephemeral loopback port.
fn io() -> impl s2n_quic::provider::io::Provider {
    s2n_quic::provider::io::tokio::Builder::default()
        .with_receive_address("127.0.0.1:0".parse().unwrap())
        .unwrap()
        .build()
        .unwrap()
}

fn client() -> Client {
    Client::builder()
        .with_io(io())
        .unwrap()
        .with_event(NoEvents)
        .unwrap()
        .with_tls(certificates::CERT_PEM)
        .unwrap()
        .start()
        .unwrap()
}

#[tokio::test]
async fn idle_client_wait_idle_completes() {
    let mut client = client();
    tokio::time::sleep(IDLE).await;
    let res = tokio::time::timeout(BOUND, client.wait_idle()).await;
    res.expect("wait_idle hung").unwrap();
}

#[tokio::test]
async fn idle_client_drop_releases_socket() {
    let client = client();
    assert_drop_releases(client.local_addr().unwrap().port(), client).await;
}

#[tokio::test]
async fn idle_server_drop_releases_socket() {
    let server = Server::builder()
        .with_io(io())
        .unwrap()
        .with_event(NoEvents)
        .unwrap()
        .with_tls((certificates::CERT_PEM, certificates::KEY_PEM))
        .unwrap()
        .start()
        .unwrap();
    assert_drop_releases(server.local_addr().unwrap().port(), server).await;
}

/// The port can only be bound again once the endpoint has released its socket.
fn port_is_free(port: u16) -> bool {
    UdpSocket::bind(("127.0.0.1", port)).is_ok()
}

async fn assert_drop_releases<T>(port: u16, endpoint: T) {
    assert!(!port_is_free(port), "the live endpoint holds its socket");
    tokio::time::sleep(IDLE).await;
    drop(endpoint);
    let released = async {
        while !port_is_free(port) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let res = tokio::time::timeout(BOUND, released).await;
    res.expect("dropped idle endpoint still holds its socket");
}
