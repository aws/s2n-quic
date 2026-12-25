// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use s2n_quic_core::ack;

/// Ensures ACKs are still sent on time while the data on the same connection is being paced
#[test]
fn ack_only_packets_are_not_paced() {
    //= https://www.rfc-editor.org/rfc/rfc9002#section-7.7
    //= type=test
    //# To avoid delaying their delivery to the peer, packets
    //# containing only ACK frames SHOULD therefore not be paced.
    let model = Model::default();
    // Packets are not paced on low RTT networks
    model.set_delay(Duration::from_millis(100));

    let ack_delay_subscriber = recorder::AckDelay::new();
    let ack_delays = ack_delay_subscriber.events();

    test(model.clone(), |handle| {
        let mut server = Server::builder()
            .with_io(handle.builder().build()?)?
            .with_tls(SERVER_CERTS)?
            .with_event((tracing_events(true, model.clone()), ack_delay_subscriber))?
            .with_random(Random::with_seed(456))?
            .start()?;
        let server_addr = server.local_addr()?;

        spawn(async move {
            let mut connection = server.accept().await.unwrap();
            let stream = connection.accept_bidirectional_stream().await;
            let (mut recv, mut send) = stream.unwrap().unwrap().split();

            // send enough data to keep the pacing timer armed
            spawn(async move {
                let mut data = Data::new(1_000_000);
                while let Some(chunk) = data.send_one(usize::MAX) {
                    send.send(chunk).await.unwrap();
                }
            });

            while recv.receive().await.unwrap().is_some() {}
        });

        let client = build_client(handle, model.clone(), true)?;

        primary::spawn(async move {
            let connect = Connect::new(server_addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let stream = connection.open_bidirectional_stream().await.unwrap();
            let (mut recv, mut send) = stream.split();

            // regularly send small packets that the server needs to acknowledge
            primary::spawn(async move {
                for _ in 0..200 {
                    send.send(Bytes::from_static(b"ping")).await.unwrap();
                    delay(Duration::from_millis(5)).await;
                }
            });

            while recv.receive().await.unwrap().is_some() {}
        });

        Ok(server_addr)
    })
    .unwrap();

    let ack_delays = ack_delays.lock().unwrap();
    let max_delay = ack_delays.iter().max().unwrap();
    assert!(
        *max_delay <= ack::Settings::RECOMMENDED.max_ack_delay,
        "ACKs were delayed by up to {max_delay:?}"
    );
}
