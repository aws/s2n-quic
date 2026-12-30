// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use super::io::{self, HandshakeFailed};
use crate::{
    path::secret::{self, map::LocalEndpoint},
    psk::io::HandshakeReason,
};
use s2n_quic::{
    provider::{event::Subscriber as Sub, tls::Provider as Prov},
    server::Name,
};
use std::{
    net::SocketAddr,
    sync::{Arc, OnceLock, Weak},
    thread::JoinHandle,
};
use tokio::runtime::Handle;
use tokio_util::sync::DropGuard;

mod builder;

pub use crate::path::secret::HandshakeKind;
pub use builder::Builder;

#[derive(Clone)]
pub struct Provider {
    state: Arc<State>,
    _shutdown: Arc<Shutdown>,
}

/// Stops the hs-client thread once the last [`Provider`] handle is dropped, and waits for it to
/// drop the runtime.
///
/// Tasks spawned on the runtime may hold `Arc<State>`, so `State` can outlive every `Provider` and
/// is not the right place for this. Without the join, the thread keeps driving in-flight
/// handshakes after its owner is gone, including during process exit. A handshake that makes
/// its first `RAND_bytes` call after AWS-LC's exit destructor has freed the global seed DRBG
/// aborts the process.
struct Shutdown {
    guard: Option<DropGuard>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        // Cancelling makes `block_on` return, after which the thread drops the runtime and with
        // it every task that is still spawned on it.
        drop(self.guard.take());

        if let Some(thread) = self.thread.take() {
            // A thread cannot join itself. Cancellation still stops that thread.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

struct State {
    // This is always present in production, but for testing purposes we sometimes run within the
    // deterministic simulation framework. In that case there's no runtime for us to push work
    // into.
    //
    // Only the hs-client thread owns the runtime, so once that thread starts the runtime is dropped
    // there, outside any runtime context, whichever thread drops the last `State`. Spawning
    // through the handle after that returns a cancelled `JoinHandle`.
    runtime: Option<Handle>,
    map: secret::Map,
    client: io::Client,
    local_addr: SocketAddr,
    _local_endpoint: LocalEndpoint,
}

fn make_runtime() -> std::io::Result<(Handle, Shutdown)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();

    let token = tokio_util::sync::CancellationToken::new();
    let cancelled = token.clone().cancelled_owned();
    let thread = std::thread::Builder::new()
        .name(String::from("hs-client"))
        .spawn(move || {
            runtime.block_on(cancelled);
            drop(runtime);
        })?;

    let shutdown = Shutdown {
        guard: Some(token.drop_guard()),
        thread: Some(thread),
    };
    Ok((handle, shutdown))
}

impl State {
    fn new_runtime<
        Provider: Prov + Send + Sync + 'static,
        Subscriber: Sub + Send + Sync + 'static,
        Event: s2n_quic::provider::event::Subscriber,
    >(
        addr: SocketAddr,
        map: secret::Map,
        local_endpoint: LocalEndpoint,
        tls_materials_provider: Provider,
        subscriber: Subscriber,
        mut builder: Builder<Event>,
    ) -> io::Result<(Self, Shutdown)> {
        builder.local_endpoint = Some(local_endpoint.id());
        let (runtime, shutdown) = make_runtime()?;
        let guard = runtime.enter();
        let client = io::Client::bind::<Provider, Subscriber, Event>(
            addr,
            map.clone(),
            tls_materials_provider,
            subscriber,
            builder,
        )?;
        drop(guard);

        let state = Self {
            map,
            runtime: Some(runtime),
            local_addr: client.local_addr()?,
            client,
            _local_endpoint: local_endpoint,
        };
        Ok((state, shutdown))
    }
}

impl Provider {
    /// Returns a [`Builder`] which is able to configure the [`Provider`]
    pub fn builder() -> Builder<impl s2n_quic::provider::event::Subscriber> {
        Builder::default()
    }

    pub fn new<
        Provider: Prov + Send + Sync + 'static,
        Subscriber: Sub + Send + Sync + 'static,
        Event: s2n_quic::provider::event::Subscriber,
    >(
        addr: SocketAddr,
        map: secret::Map,
        tls_materials_provider: Provider,
        subscriber: Subscriber,
        builder: Builder<Event>,
        server_name: Name,
    ) -> io::Result<Self> {
        // The callback is registered before the state it drives is built, so it reaches the state
        // through this cell, filled once the state exists.
        // Avoid holding onto the state unintentionally after it's no longer needed.
        let state_cell = Arc::new(OnceLock::<Weak<State>>::new());
        let local_endpoint = map.register_local_endpoint({
            let state_cell = state_cell.clone();
            Arc::new(move |peer, reason| {
                let state = state_cell.get()?.upgrade()?;
                let runtime = state.runtime.as_ref()?;
                let client = state.client.clone();
                let server_name = server_name.clone();
                Some(runtime.spawn(async move {
                    if let Err(HandshakeFailed { .. }) =
                        client.connect(peer, reason, server_name).await
                    {
                        // failure has already been logged, no further action required.
                    }
                }))
            })
        });

        let (state, shutdown) = State::new_runtime(
            addr,
            map,
            local_endpoint,
            tls_materials_provider,
            subscriber,
            builder,
        )?;
        let state = Arc::new(state);
        let _ = state_cell.set(Arc::downgrade(&state));

        Ok(Self {
            state,
            _shutdown: Arc::new(shutdown),
        })
    }

    /// Handshake asynchronously with a peer.
    ///
    /// This method can be called with any async runtime.
    #[inline]
    pub async fn handshake_with(
        &self,
        peer: SocketAddr,
        server_name: Name,
    ) -> std::io::Result<HandshakeKind> {
        let (_peer, kind) = self.handshake_with_entry(peer, server_name).await?;
        Ok(kind)
    }

    /// Handshake asynchronously with a peer, returning an entry for secret derivation
    ///
    /// This method can be called with any async runtime.
    #[inline]
    #[doc(hidden)]
    pub async fn handshake_with_entry(
        &self,
        peer: SocketAddr,
        server_name: Name,
    ) -> std::io::Result<(secret::map::Peer, HandshakeKind)> {
        if let Some(peer) = self.state.map.get_tracked(peer) {
            return Ok((peer, HandshakeKind::Cached));
        }

        // Ensure that even if the future is dropped a handshake is driven to completion in the
        // background.
        if self.state.runtime.is_some() {
            let _ = self.background_handshake_with(peer, server_name.clone());
        }

        let state = self.state.clone();
        let kind = if let Some(runtime) = self.state.runtime.as_ref() {
            runtime
                .spawn(async move {
                    state
                        .client
                        .connect(peer, HandshakeReason::User, server_name)
                        .await
                })
                .await??
        } else {
            state
                .client
                .connect(peer, HandshakeReason::User, server_name)
                .await?
        };

        // already recorded a metric above in get_tracked.
        let peer = self.state.map.get_untracked(peer).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("handshake failed to exchange credentials for {peer}"),
            )
        })?;

        Ok((peer, kind))
    }

    /// Handshake with a peer in the background.
    #[inline]
    #[expect(
        clippy::panic,
        clippy::panic_in_result_fn,
        reason = "the panic is only reachable in the deterministic testing configuration where no runtime is present"
    )]
    pub fn background_handshake_with(
        &self,
        peer: SocketAddr,
        server_name: Name,
    ) -> std::io::Result<HandshakeKind> {
        if self.state.map.contains(&peer) {
            return Ok(HandshakeKind::Cached);
        }

        let client = self.state.client.clone();
        if let Some(runtime) = self.state.runtime.as_ref() {
            // Drop the JoinHandle -- we're not actually going to block on the join handle's
            // result. The future will keep running in the background.
            runtime.spawn(async move {
                if let Err(HandshakeFailed { .. }) = client
                    .connect(peer, HandshakeReason::User, server_name)
                    .await
                {
                    // error already logged
                }
            });
        } else {
            panic!("background_handshake_with not supported with deterministic testing");
        }

        // The background task may still find cached credentials or join an existing handshake.
        Ok(HandshakeKind::Fresh)
    }

    /// Handshake synchronously with a peer.
    ///
    /// This method will block the calling thread and will panic if called from within a Tokio
    /// runtime.
    // We duplicate the implementation of this method with handshake_with so that we preserve the fast
    // path (not interacting with the runtime at all) for cached handshakes.
    #[inline]
    #[expect(
        clippy::panic,
        clippy::panic_in_result_fn,
        reason = "the panic is only reachable in the deterministic testing configuration where no runtime is present"
    )]
    pub fn blocking_handshake_with(
        &self,
        peer: SocketAddr,
        server_name: Name,
    ) -> std::io::Result<HandshakeKind> {
        if self.state.map.contains(&peer) {
            return Ok(HandshakeKind::Cached);
        }

        let fut = self
            .state
            .client
            .connect(peer, HandshakeReason::User, server_name);
        let kind = if let Some(runtime) = self.state.runtime.as_ref() {
            // `Handle::block_on` does not drive the IO and timer drivers of a current-thread
            // runtime. The hs-client thread does, inside `Runtime::block_on`, for as long as this
            // `Provider` exists.
            runtime.block_on(fut)?
        } else {
            panic!("blocking_handshake_with not supported with deterministic testing");
        };

        debug_assert!(self.state.map.contains(&peer));

        Ok(kind)
    }

    /// This forces a handshake with the given peer, ignoring whether there's already an entry or
    /// not.
    #[inline]
    #[doc(hidden)]
    pub async fn unconditionally_handshake_with_entry(
        &self,
        peer: SocketAddr,
        server_name: Name,
    ) -> std::io::Result<secret::map::Peer> {
        let state = self.state.clone();
        if let Some(runtime) = self.state.runtime.as_ref() {
            runtime
                .spawn(async move {
                    state
                        .client
                        .connect_unconditionally(peer, server_name)
                        .await
                })
                .await??;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "missing runtime for handshake client",
            ));
        }

        // Don't bother recording metrics on access.
        let peer = self.state.map.get_untracked(peer).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("handshake failed to exchange credentials for {peer}"),
            )
        })?;

        Ok(peer)
    }

    // FIXME: Remove Result (breaking change)
    #[inline]
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.state.local_addr)
    }

    pub fn map(&self) -> &secret::Map {
        &self.state.map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        path::secret::stateless_reset::Signer,
        testing::{NoopSubscriber, TestTlsProvider},
    };
    use s2n_quic_core::time::StdClock;
    use std::{net::UdpSocket, time::Duration};

    fn map() -> secret::Map {
        secret::Map::new(
            Signer::new(b"default"),
            50_000,
            false,
            StdClock::default(),
            NoopSubscriber,
        )
    }

    fn start(addr: SocketAddr) -> Provider {
        Provider::builder()
            .start(
                addr,
                map(),
                TestTlsProvider {},
                NoopSubscriber,
                Name::from_static("localhost"),
            )
            .unwrap()
    }

    #[test]
    fn drop_releases_address() {
        let mut addr = "127.0.0.1:0".parse().unwrap();
        for _ in 0..20 {
            let client = start(addr);
            addr = client.local_addr().unwrap();
            let clone = client.clone();
            drop(client);
            assert_eq!(
                UdpSocket::bind(addr).unwrap_err().kind(),
                std::io::ErrorKind::AddrInUse,
            );
            // The last drop joins the hs-client thread, which drops the runtime and the socket.
            drop(clone);
            drop(UdpSocket::bind(addr).unwrap());
        }
    }

    // A handshake future dropped by the caller leaves its task on the runtime, holding the state.
    // Dropping the last `Provider` must still drop the runtime and that task, and must not panic
    // inside a Tokio runtime.
    #[tokio::test]
    async fn drop_with_abandoned_handshake_releases_address() {
        // A peer that never answers, so the handshake stays in flight.
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = start("127.0.0.1:0".parse().unwrap());
        let addr = client.local_addr().unwrap();

        let handshake =
            client.handshake_with(peer.local_addr().unwrap(), Name::from_static("localhost"));
        assert!(tokio::time::timeout(Duration::from_millis(100), handshake)
            .await
            .is_err());

        drop(client);
        drop(UdpSocket::bind(addr).unwrap());
    }
}
