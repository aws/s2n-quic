// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provides support code for TLS streams.
//!
//! TLS is integrated into dcQUIC streams via s2n-tls, with two primary phases:
//!
//! * Handshaking (`poll_negotiate`) is handled with raw socket operations, i.e., s2n-tls directly
//!   reads/writes from the underlying socket.
//! * Dataplane I/O (`poll_send` / `poll_recv`) are handled via s2n-quic-dc owned buffers. s2n-tls
//!   operations read/write from in-memory buffers that are filled / emptied by s2n-quic-dc. This
//!   means that sending/receiving doesn't need to setup async state in s2n-tls since all
//!   operations finish synchronously. (EWOULDBLOCK is still needed when reading, but registering
//!   read interest and refilling the buffer is handled by wrapping s2n-quic-dc code).
//!
//! A future revision is expected to replace the dataplane I/O with a non-s2n-tls backed
//! implementation that will reduce intermediate buffering / copies that the current strategy
//! forces. This will also eliminate the Mutex wrapping the s2n-tls connection.

use s2n_quic_core::{
    buffer::{reader::Incremental, writer::Storage as _, Writer as _},
    event::IntoEvent,
    inet::ExplicitCongestionNotification,
    time::{Clock, Timestamp},
    varint::VarInt,
};
use std::{
    cell::UnsafeCell,
    io,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{io::ReadBuf, net::TcpStream};

use crate::{
    msg,
    stream::{
        environment::{tokio::Environment, Environment as _},
        recv,
        socket::{application::Single, Application},
    },
};

mod callbacks;
mod cert_chain;

use callbacks::CallbackResetGuard;
pub use callbacks::{TlsRead, TlsWrite};
pub use cert_chain::CertificateChain;

pub struct S2nTlsConnection {
    connection: Mutex<(Conn, ReadState)>,
    cert_chain: Option<CertificateChain>,
}

struct ReadState {
    reader: Incremental,
    buffer: bytes::BytesMut,
}

pub type Conn = Box<dyn AsMut<s2n_tls::connection::Connection> + Send>;

pub trait ConnectionBuilder: Send + Sync {
    fn build_connection(&self, mode: s2n_tls::enums::Mode) -> Result<Conn, s2n_tls::error::Error>;
}

impl<B> ConnectionBuilder for B
where
    B: s2n_tls::connection::Builder + Send + Sync,
    B::Output: Send + 'static,
{
    fn build_connection(&self, mode: s2n_tls::enums::Mode) -> Result<Conn, s2n_tls::error::Error> {
        Ok(Box::new(self.build_connection(mode)?))
    }
}

impl S2nTlsConnection {
    pub fn from_connection(mut connection: Conn) -> io::Result<Self> {
        // TODO: With self-service blinding, s2n-tls expects callers to wait out
        // `remaining_blinding_delay` before reporting a failure or closing the connection.
        (*connection)
            .as_mut()
            .set_blinding(s2n_tls::enums::Blinding::SelfService)?;

        Ok(S2nTlsConnection {
            connection: Mutex::new((
                connection,
                ReadState {
                    reader: Incremental::new(VarInt::ZERO),
                    buffer: bytes::BytesMut::with_capacity(8192),
                },
            )),
            cert_chain: None,
        })
    }

    pub fn poll_negotiate<IO: TlsRead + TlsWrite>(
        &mut self,
        io: &mut IO,
        waker: &std::task::Waker,
    ) -> Poll<io::Result<()>> {
        #[expect(
            clippy::unwrap_used,
            reason = "lock is only poisoned if another thread already panicked while holding it"
        )]
        let s2n_connection = &mut self.connection.get_mut().unwrap().0;
        let mut connection = CallbackResetGuard::io((**s2n_connection).as_mut(), io);
        connection.set_waker(Some(waker))?;
        match connection.poll_negotiate() {
            Poll::Ready(Ok(_)) => {
                drop(connection);
                self.cert_chain = match (**s2n_connection).as_mut().peer_cert_chain() {
                    Ok(chain) => Some(CertificateChain::new(chain)?),
                    Err(error) if error.name() == "S2N_ERR_CERT_NOT_VALIDATED" => None,
                    Err(error) => return Poll::Ready(Err(error.into())),
                };
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e.into())),
            Poll::Pending => Poll::Pending,
        }
    }

    pub fn poll_send<W: TlsWrite>(&self, io: &mut W, plaintext: &[u8]) -> Poll<io::Result<usize>> {
        let mut guard = self.lock();
        let mut connection = CallbackResetGuard::write_to((*guard.0).as_mut(), io);
        connection.poll_send(plaintext).map_err(Into::into)
    }

    pub fn poll_recv<R: TlsRead>(
        &self,
        io: &mut R,
        plaintext: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut guard = self.lock();
        let mut connection = CallbackResetGuard::read_from((*guard.0).as_mut(), io);
        connection.poll_recv(plaintext).map_err(Into::into)
    }

    /// Returns `Pending` without doing any I/O while a blinding delay is outstanding, which nothing
    /// wakes. Call again once [`Self::remaining_blinding_delay`] has passed.
    pub fn poll_shutdown_send<W: TlsWrite>(&self, io: &mut W) -> Poll<io::Result<()>> {
        let mut guard = self.lock();
        let mut connection = CallbackResetGuard::write_to((*guard.0).as_mut(), io);
        connection
            .poll_shutdown_send()
            .map_ok(|_| ())
            .map_err(Into::into)
    }

    pub fn remaining_blinding_delay(&self) -> io::Result<Duration> {
        Ok((*self.lock().0).as_mut().remaining_blinding_delay()?)
    }

    pub fn protocol(&self) -> Option<s2n_tls::enums::Version> {
        (*self.lock().0).as_mut().actual_protocol_version().ok()
    }

    pub fn cipher_suite(&self) -> Option<String> {
        (*self.lock().0)
            .as_mut()
            .cipher_suite()
            .ok()
            .map(str::to_string)
    }

    pub fn max_fragment_length(&self) -> Option<u16> {
        (*self.lock().0).as_mut().max_fragment_length().ok()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Conn, ReadState)> {
        #[expect(
            clippy::unwrap_used,
            reason = "lock is only poisoned if another thread already panicked while holding it"
        )]
        self.connection.lock().unwrap()
    }

    pub(crate) async fn negotiate(
        &mut self,
        socket: &Single<TcpStream>,
        mut initial_read_buffer: Option<crate::msg::recv::Message>,
    ) -> io::Result<()> {
        std::future::poll_fn(|cx| -> Poll<io::Result<()>> {
            let mut context = NegotiateContext {
                socket,
                waker: cx.waker(),
                initial_read_buffer: initial_read_buffer.as_mut(),
            };

            let res = match self.poll_negotiate(&mut context, cx.waker()) {
                Poll::Ready(Ok(())) => {
                    // No trailing bytes allowed. The connection when initially accepted shouldn't
                    // have any additional records after the ClientHello -- such records require
                    // the server to have responded with something, which can only happen after
                    // ClientHello is read by s2n-tls here. If there is extra data that is treated
                    // as an error and the connection is closed.
                    if let Some(buffer) = &mut initial_read_buffer {
                        if !buffer.is_empty() {
                            self.cert_chain = None;
                            let e = io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "received data pre-handshake",
                            );
                            return Poll::Ready(Err(e));
                        }
                    }

                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                Poll::Pending => Poll::Pending,
            };

            res
        })
        .await
    }

    #[expect(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        reason = "lock is only poisoned if another thread already panicked while holding it"
    )]
    pub(crate) fn write<M, R>(
        &self,
        message: &mut M,
        reader: &mut R,
        is_fin: bool,
    ) -> Result<(), crate::stream::send::Error>
    where
        M: super::send::application::state::Message,
        R: s2n_quic_core::buffer::reader::storage::Infallible,
    {
        let mut guard = self.connection.lock().unwrap();
        let mut writer = MessageWriter(message);
        let mut conn = CallbackResetGuard::write_to((*guard.0).as_mut(), &mut writer);

        // FIXME: If the application writes a large payload, this loop ends up buffering that
        // payload inside the s2n-quic-dc buffer before we even start transmitting to the network.
        // This ends up using more memory than strictly needed, and likely increasing end-to-end
        // latency. We should consider limiting how much encrypted data we are willing to buffer.
        while !reader.buffer_is_empty() {
            let Ok(chunk) = reader.read_chunk(usize::MAX);
            let mut consumed = 0;
            while consumed < chunk.len() {
                match conn.poll_send(&chunk) {
                    Poll::Ready(Ok(l)) => consumed += l,
                    Poll::Ready(Err(e)) => {
                        tracing::warn!("s2n_tls::poll_send() = Err({:?})", &e);
                        return Err(crate::stream::send::Error::new(
                            crate::stream::send::ErrorKind::FatalError,
                        ));
                    }
                    Poll::Pending => unreachable!(
                        "TODO: verify, but s2n-tls shouldn't block when the network doesn't"
                    ),
                }
            }
        }

        if is_fin {
            match conn.poll_shutdown_send() {
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(e)) => {
                    tracing::warn!("s2n_tls::poll_shutdown_send() = Err({:?})", &e);
                    return Err(crate::stream::send::Error::new(
                        crate::stream::send::ErrorKind::FatalError,
                    ));
                }
                Poll::Pending => unreachable!(
                    "TODO: verify, but s2n-tls shouldn't block when the network doesn't"
                ),
            }
        }

        Ok(())
    }

    /// Process TLS frames in `input` and write decrypted results into `output`.
    #[expect(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        reason = "lock poisoning only occurs if another thread already panicked while holding it; setting a receive callback is effectively infallible in the s2n-tls Rust bindings"
    )]
    pub(crate) fn read(
        &self,
        input: &mut super::recv::shared::RecvBuffer,
        output: &mut s2n_quic_core::buffer::duplex::Interposer<
            '_,
            impl s2n_quic_core::buffer::writer::Storage,
            s2n_quic_core::buffer::Reassembler,
        >,
    ) -> Result<(), super::recv::Error> {
        let mut guard = self.connection.lock().unwrap();
        let (conn, read_state) = &mut *guard;
        let mut conn = CallbackResetGuard::read_from((**conn).as_mut(), input);

        // FIXME: We should be reading directly into `output`, but currently Interposer doesn't
        // expose the spare capacity as a buffer we can write to. That's probably fixable since we
        // have some bound on the size
        // (https://docs.rs/s2n-tls/latest/s2n_tls/connection/struct.Connection.html#method.peek_len)
        // but for now this works if a bit less efficiently than we'd like.
        read_state.buffer.reserve(8192);
        match conn.poll_recv_uninitialized(read_state.buffer.spare_capacity_mut()) {
            Poll::Ready(Ok(len)) => {
                // SAFETY: s2n-tls just informed us it filled the buffer by `len` bytes.
                unsafe {
                    let original = read_state.buffer.len();
                    read_state.buffer.set_len(
                        original
                            .checked_add(len)
                            .expect("single buffer cannot exceed isize::MAX, so cannot overflow"),
                    );
                }

                let is_fin = len == 0;

                let mut reader = match read_state
                    .reader
                    .with_storage(&mut read_state.buffer, is_fin)
                {
                    Ok(r) => r,
                    Err(s2n_quic_core::buffer::Error::OutOfRange) => {
                        return Err(super::recv::Error::new(
                            super::recv::ErrorKind::MaxDataExceeded,
                        ))
                    }
                    Err(s2n_quic_core::buffer::Error::InvalidFin) => {
                        return Err(super::recv::Error::new(super::recv::ErrorKind::InvalidFin))
                    }
                    Err(s2n_quic_core::buffer::Error::TooManySlots) => {
                        return Err(super::recv::Error::new(
                            super::recv::ErrorKind::TooFragmented,
                        ))
                    }
                };

                match output.read_from(&mut reader) {
                    Ok(()) => {}
                    Err(s2n_quic_core::buffer::Error::OutOfRange) => {
                        return Err(super::recv::Error::new(
                            super::recv::ErrorKind::MaxDataExceeded,
                        ))
                    }
                    Err(s2n_quic_core::buffer::Error::InvalidFin) => {
                        return Err(super::recv::Error::new(super::recv::ErrorKind::InvalidFin))
                    }
                    Err(s2n_quic_core::buffer::Error::TooManySlots) => {
                        return Err(super::recv::Error::new(
                            super::recv::ErrorKind::TooFragmented,
                        ))
                    }
                }
            }
            Poll::Ready(Err(e)) => {
                tracing::warn!("s2n_tls::poll_recv() = Err({:?})", &e);
                return Err(super::recv::Error::new(super::recv::ErrorKind::Decode));
            }
            Poll::Pending => {
                // Fall through, we expect to hit this case if we've consumed from recv::Buffer but
                // didn't get enough data to return any to the application.
            }
        }

        Ok(())
    }

    /// Returns the number of decrypted application bytes s2n-tls holds that have not been read yet.
    ///
    /// s2n-tls decrypts a whole record but only copies out as much as `read` offers, so plaintext
    /// can remain after the encrypted input has been fully consumed.
    pub(crate) fn buffered_plaintext_len(&self) -> usize {
        #[expect(
            clippy::unwrap_used,
            reason = "lock is only poisoned if another thread already panicked while holding it"
        )]
        let mut guard = self.connection.lock().unwrap();
        let conn: &mut s2n_tls::connection::Connection = (*guard.0).as_mut();
        conn.peek_len()
    }

    /// Returns the number of ciphertext bytes s2n-tls has taken off the wire but not decrypted yet.
    ///
    /// This is only relevant when s2n-tls is configured for receive buffering. See the notes here:
    /// https://docs.rs/s2n-tls-sys/0.3.45/s2n_tls_sys/fn.s2n_peek_buffered.html
    pub(crate) fn buffered_ciphertext_len(&self) -> usize {
        #[expect(
            clippy::unwrap_used,
            reason = "lock is only poisoned if another thread already panicked while holding it"
        )]
        let mut guard = self.connection.lock().unwrap();
        let conn: &mut s2n_tls::connection::Connection = (*guard.0).as_mut();
        conn.peek_buffered_len()
    }

    pub fn peer_cert_chain(&self) -> Option<&CertificateChain> {
        self.cert_chain.as_ref()
    }

    /// Returns whether this is an inbound connection likely originating from a synthetic caller.
    ///
    /// Returns false if we're not sure.
    pub(crate) fn is_synthetic(&self) -> bool {
        #[expect(
            clippy::unwrap_used,
            reason = "lock is only poisoned if another thread already panicked while holding it"
        )]
        let mut guard = self.connection.lock().unwrap();
        let conn: &mut s2n_tls::connection::Connection = (*guard.0).as_mut();
        let Ok(ch) = conn.client_hello() else {
            return false;
        };
        let Ok(random) = ch.random() else {
            return false;
        };
        random.starts_with(b"s2n-proctor")
    }
}

/// `NegotiateContext` for poll_negotiate.
///
/// This is registered with s2n-tls during poll_negotiate for the callbacks to call, used with
/// [`TlsRead`] and [`TlsWrite`].
struct NegotiateContext<'a> {
    socket: &'a Single<TcpStream>,
    waker: &'a std::task::Waker,
    initial_read_buffer: Option<&'a mut crate::msg::recv::Message>,
}

impl TlsRead for NegotiateContext<'_> {
    fn read(&mut self, buf: &mut ReadBuf<'_>) -> io::Result<()> {
        let mut cx = std::task::Context::from_waker(self.waker);

        // Consume from the initial read buffer before we read from the socket.
        if let Some(initial_read_buffer) = self.initial_read_buffer.as_mut() {
            let peeked = initial_read_buffer.peek();

            let consumed = std::cmp::min(buf.remaining(), peeked.len());
            buf.put_slice(&peeked[..consumed]);
            initial_read_buffer.consume(consumed);

            if consumed > 0 {
                return Ok(());
            }
        }

        // FIXME: The output is not necessarily initialized, but we don't currently have an
        // uninit-compatible socket read API. In practice the buffer isn't read from but this is
        // potential undefined behavior.
        let unfilled = unsafe { &mut *(std::ptr::from_mut(buf.unfilled_mut()) as *mut [u8]) };

        let unfilled = std::io::IoSliceMut::new(unfilled);
        let mut addr = Default::default();
        let mut cmsg = Default::default();

        match self.socket.read_application().poll_recv(
            &mut cx,
            &mut addr,
            &mut cmsg,
            &mut [unfilled],
        ) {
            Poll::Ready(Ok(len)) => {
                // SAFETY: The socket wrote `len` bytes.
                unsafe { buf.assume_init(len) };
                buf.advance(len);
                Ok(())
            }
            Poll::Ready(Err(e)) => Err(e),
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
}

impl TlsWrite for NegotiateContext<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut cx = std::task::Context::from_waker(self.waker);

        let buf = std::io::IoSlice::new(buf);

        let addr = Default::default();
        let ecn = Default::default();

        match self
            .socket
            .write_application()
            .poll_send(&mut cx, &addr, ecn, &[buf])
        {
            Poll::Ready(result) => result,
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
}

/// Writes what s2n-tls sends into the stream's send buffer.
struct MessageWriter<'a, M>(&'a mut M);

impl<M> TlsWrite for MessageWriter<'_, M>
where
    M: super::send::application::state::Message,
{
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let len = buf.len();

        while !buf.is_empty() {
            #[expect(
                clippy::unwrap_used,
                reason = "the split point is clamped to at most buf.len(), so split_off is always in range"
            )]
            let part = buf
                .split_off(..buf.len().clamp(0, u16::MAX as usize))
                .unwrap();
            // FIXME: this return whether it allocated or not, we should have the event for that here too.
            self.0.push(part.len(), |mut b| {
                b.put_slice(part);

                crate::stream::send::application::transmission::Event {
                    packet_number: VarInt::ZERO,
                    info: crate::stream::send::application::transmission::Info {
                        // Soundness critical to get this right - it's used to set the segment length we
                        // wrote to the socket.
                        packet_len: part.len() as u16,
                        retransmission: None,
                        stream_offset: VarInt::ZERO,
                        payload_len: 0,
                        included_fin: Default::default(),
                        time_sent: unsafe { Timestamp::from_duration(Duration::from_millis(1)) },
                        ecn: Default::default(),
                    },
                    has_more_app_data: false,
                }
            });
        }

        Ok(len)
    }
}

impl TlsRead for super::recv::shared::RecvBuffer {
    fn read(&mut self, buf: &mut ReadBuf<'_>) -> io::Result<()> {
        // Note that we intentionally aren't assuming unique access, since we intend to call from
        // multiple threads.
        let crate::either::Either::A(a) = self else {
            unreachable!("only local buffer for TLS stream");
        };

        // SAFETY: `copy_into` only writes to the slice, never de-initializing it.
        let output = bytes::buf::UninitSlice::uninit(unsafe { buf.unfilled_mut() });
        let written = a.copy_into(output);
        // SAFETY: `copy_into` wrote `written` bytes.
        unsafe { buf.assume_init(written) };
        buf.advance(written);
        if written == 0 && !a.saw_fin() {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}

#[allow(clippy::unwrap_in_result, reason = "see unwraps below")]
pub(crate) fn build_stream<Sub>(
    kernel_start_time: Timestamp,
    addr: std::net::SocketAddr,
    socket: Arc<Single<TcpStream>>,
    s2n_connection: crate::stream::tls::S2nTlsConnection,
    env: &Environment<Sub>,
    // FIXME: Do we really need the map for this?
    map: &crate::path::secret::Map,
    endpoint_type: s2n_quic_core::endpoint::Type,
) -> io::Result<crate::stream::application::Builder<Sub>>
where
    Sub: crate::event::Subscriber + Clone,
{
    // The handshake is complete at this point, so the stream should be considered open. Eventually
    // at this point we'll want to export the TLS keys from the connection and add those into the
    // state below. Right now though we're continuing to use s2n-tls for maintaining relevant
    // state.

    // if the ip isn't known, then ask the socket to resolve it for us
    let peer_addr = if addr.ip().is_unspecified() {
        socket.0.peer_addr()?
    } else {
        addr
    };

    #[expect(
        clippy::unwrap_used,
        reason = "VarInt::ZERO is a constant that is always a valid normal stream Id"
    )]
    let stream_id = crate::packet::stream::Id::normal(VarInt::ZERO).unwrap();

    let params = s2n_quic_core::dc::ApplicationParams::new(
        1 << 14,
        &Default::default(),
        &Default::default(),
    );

    let meta = crate::event::api::ConnectionMeta {
        id: 0, // TODO use an actual connection ID
        timestamp: env.clock().get_time().into_event(),
    };
    let info = crate::event::api::ConnectionInfo {};

    let subscriber = env.subscriber().clone();
    let subscriber_ctx = subscriber.create_connection_context(&meta, &info);

    // Fake up a secret -- this will need some reworking to store the keys in the TLS state
    // probably?
    let mut secret = [0; 32];
    #[expect(clippy::unwrap_used, reason = "entropy failure is unrecoverable")]
    aws_lc_rs::rand::fill(&mut secret).unwrap();
    let secret = crate::path::secret::schedule::Secret::new(
        crate::path::secret::schedule::Ciphersuite::AES_GCM_128_SHA256,
        s2n_quic_core::dc::SUPPORTED_VERSIONS[0],
        endpoint_type,
        &secret,
    );

    let common = {
        let application = crate::stream::send::application::state::State { is_reliable: true };

        let fixed = crate::stream::shared::FixedValues {
            remote_ip: UnsafeCell::new(peer_addr.ip().into()),
            application: UnsafeCell::new(application),
            credentials: UnsafeCell::new(crate::credentials::Credentials {
                id: crate::credentials::Id::from([1; 16]),
                key_id: VarInt::ZERO,
            }),
        };

        crate::stream::shared::Common {
            clock: env.clock().clone(),
            gso: env.gso(),
            remote_port: peer_addr.port().into(),
            remote_queue_id: stream_id.queue_id().as_u64().into(),
            local_queue_id: u64::MAX.into(),
            last_peer_activity: Default::default(),
            fixed,
            closed_halves: 0u8.into(),
            subscriber: crate::stream::shared::Subscriber {
                subscriber,
                context: subscriber_ctx,
            },
            s2n_connection: Some(s2n_connection),
        }
    };

    let pair = crate::path::secret::map::ApplicationPair::new(
        &secret,
        VarInt::ZERO,
        crate::path::secret::schedule::Initiator::Local,
        // Not currently actually using these credentials.
        crate::path::secret::map::Dedup::disabled(),
    );
    let shared = Arc::new(crate::stream::shared::Shared {
        receiver: crate::stream::recv::shared::State::new(
            stream_id,
            &params,
            crate::stream::TransportFeatures::TCP,
            crate::stream::recv::shared::RecvBuffer::A(recv::buffer::Local::new(
                // FIXME: Maybe use a larger buffer fitting the TLS record size (14kb)?
                msg::recv::Message::new(9000),
                None,
            )),
            endpoint_type,
            &env.clock(),
        ),
        sender: crate::stream::send::shared::State::new(
            crate::stream::send::flow::non_blocking::State::new(VarInt::MAX),
            crate::stream::send::path::Info {
                max_datagram_size: params.max_datagram_size(),
                send_quantum: 10,
                ecn: ExplicitCongestionNotification::Ect0,
                next_expected_control_packet: VarInt::ZERO,
            },
            None,
        ),
        crypto: crate::stream::shared::Crypto::new(pair.sealer, pair.opener, None, map),
        application_data: None,
        common,
    });

    let read = crate::stream::recv::application::Builder::new(endpoint_type, env.reader_rt());
    let write = crate::stream::send::application::Builder::new(env.writer_rt());

    Ok(crate::stream::application::Builder {
        read,
        write,
        shared,
        sockets: Box::new(socket),
        kernel_start_time,
        app_queue_time: None,
    })
}

#[cfg(test)]
mod test;
