// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use bach::time::timeout;
use s2n_quic::application;

/// How long the client waits after finishing its request before it stops the response.
const STOP_DELAY: Duration = Duration::from_millis(100);

/// Verifies that the server notices a `STOP_SENDING` while it is not writing to the stream.
#[test]
fn stopped_resolves_on_stop_sending() {
    let model = Model::default();
    let error_code = application::Error::new(0x10c).unwrap();

    test(model.clone(), |handle| {
        let mut server = build_server(handle, model.clone())?;
        let server_addr = server.local_addr()?;
        let client = build_client(handle, model, true)?;

        primary::spawn(async move {
            let mut connection = server.accept().await.unwrap();
            let stream = connection
                .accept_bidirectional_stream()
                .await
                .unwrap()
                .unwrap();
            let (mut recv, mut send) = stream.split();

            // read the whole request
            while recv.receive().await.unwrap().is_some() {}

            // nothing is written while the response is computed
            assert!(timeout(STOP_DELAY / 2, send.stopped()).await.is_err());

            assert_eq!(send.stopped().await.unwrap(), Some(error_code));
            // the result is reported again
            assert_eq!(send.stopped().await.unwrap(), Some(error_code));
        });

        spawn(async move {
            let connect = Connect::new(server_addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let mut stream = connection.open_bidirectional_stream().await.unwrap();

            stream.send(Bytes::from_static(b"request")).await.unwrap();
            stream.finish().unwrap();

            delay(STOP_DELAY).await;
            stream.stop_sending(error_code).unwrap();

            // keep the connection open
            delay(Duration::from_secs(10)).await;
        });

        Ok(())
    })
    .unwrap();
}

/// Verifies that the server is notified once the peer acknowledged the whole response.
#[test]
fn stopped_resolves_once_finished() {
    let model = Model::default();

    test(model.clone(), |handle| {
        let mut server = build_server(handle, model.clone())?;
        let server_addr = server.local_addr()?;
        let client = build_client(handle, model, true)?;

        primary::spawn(async move {
            let mut connection = server.accept().await.unwrap();
            let mut stream = connection
                .accept_bidirectional_stream()
                .await
                .unwrap()
                .unwrap();

            while stream.receive().await.unwrap().is_some() {}

            stream.send(Bytes::from_static(b"response")).await.unwrap();
            stream.finish().unwrap();

            assert_eq!(stream.stopped().await.unwrap(), None);
        });

        spawn(async move {
            let connect = Connect::new(server_addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let mut stream = connection.open_bidirectional_stream().await.unwrap();

            stream.send(Bytes::from_static(b"request")).await.unwrap();
            stream.finish().unwrap();

            while stream.receive().await.unwrap().is_some() {}

            // keep the connection open
            delay(Duration::from_secs(10)).await;
        });

        Ok(())
    })
    .unwrap();
}

/// Verifies that the server is notified when the connection closes.
#[test]
fn stopped_returns_connection_errors() {
    let model = Model::default();

    test(model.clone(), |handle| {
        let mut server = build_server(handle, model.clone())?;
        let server_addr = server.local_addr()?;
        let client = build_client(handle, model, true)?;

        primary::spawn(async move {
            let mut connection = server.accept().await.unwrap();
            let mut stream = connection
                .accept_bidirectional_stream()
                .await
                .unwrap()
                .unwrap();

            while stream.receive().await.unwrap().is_some() {}

            assert!(stream.stopped().await.is_err());
        });

        spawn(async move {
            let connect = Connect::new(server_addr).with_server_name("localhost");
            let mut connection = client.connect(connect).await.unwrap();
            let mut stream = connection.open_bidirectional_stream().await.unwrap();

            stream.send(Bytes::from_static(b"request")).await.unwrap();
            stream.finish().unwrap();

            delay(STOP_DELAY).await;
            connection.close(application::Error::new(1).unwrap());
        });

        Ok(())
    })
    .unwrap();
}
