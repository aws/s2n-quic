// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! This module defines a QUIC endpoint

use crate::{
    connection::{
        self,
        limits::{ConnectionInfo as LimitsInfo, Limiter as _},
        ConnectionContainer, ConnectionContainerIterationResult, ConnectionIdMapper,
        InternalConnectionId, InternalConnectionIdGenerator, Trait as _,
    },
    contexts::ConnectionOnTransmitError,
    endpoint,
    endpoint::close::CloseHandle,
    recovery::congestion_controller::{self, Endpoint as _},
    space::PacketSpaceManager,
    wakeup_queue::WakeupQueue,
};
use alloc::collections::VecDeque;
use core::{
    convert::TryInto,
    task::{self, Poll},
};
use s2n_codec::{DecoderBuffer, DecoderBufferMut};
use s2n_quic_core::{
    connection::{
        id::{ConnectionInfo, Generator},
        InitialId, LocalId, PeerId,
    },
    crypto::{
        tls::{self, Endpoint as _},
        CryptoSuite, InitialKey,
    },
    datagram::{Endpoint as DatagramEndpoint, PreConnectionInfo},
    dc,
    dc::Endpoint as DcEndpoint,
    endpoint::{limits::Outcome, Limiter as _},
    event::{
        self, supervisor, ConnectionPublisher, EndpointPublisher as _, IntoEvent, Subscriber as _,
    },
    inet::{datagram, DatagramInfo},
    io::{rx, tx},
    packet::{initial::ProtectedInitial, interceptor::Interceptor, ProtectedPacket},
    path::{self, mtu, Handle as _},
    random::Generator as _,
    stateless_reset::token::{Generator as _, LEN as StatelessResetTokenLen},
    time::{Clock, Timestamp},
    token::{self, Format},
    transport::{
        self,
        parameters::{ClientTransportParameters, DcSupportedVersions, MtuProbingCompleteSupport},
    },
};

pub mod close;
mod config;
pub mod connect;
mod connection_close;
pub mod handle;
mod initial;
mod packet_buffer;
mod retry;
mod stateless_reset;
mod version;

// exports
pub use config::{Config, Context};
pub use packet_buffer::Buffer as PacketBuffer;
pub use s2n_quic_core::endpoint::*;

const DEFAULT_MAX_PEERS: usize = 1024;

/// A QUIC `Endpoint`
pub struct Endpoint<Cfg: Config> {
    /// Configuration parameters for the endpoint
    config: Cfg,
    /// Contains all active connections
    connections: ConnectionContainer<Cfg::Connection, Cfg::ConnectionLock>,
    /// Creates internal IDs for new connections
    connection_id_generator: InternalConnectionIdGenerator,
    /// Maps from external to internal connection IDs
    connection_id_mapper: ConnectionIdMapper,
    /// Allows to wakeup the endpoint task which might be blocked on waiting for packets
    /// from application tasks (which e.g. enqueued new data to send).
    wakeup_queue: WakeupQueue<InternalConnectionId>,
    /// Used to receive close attempts and track close state.
    close_handle: CloseHandle,
    /// This queue contains wakeups we retrieved from the [`Self::wakeup_queue`] earlier.
    /// This is not a local variable in order to reuse the allocated queue capacity in between
    /// [`Endpoint`] interactions.
    dequeued_wakeups: VecDeque<InternalConnectionId>,
    version_negotiator: version::Negotiator<Cfg>,
    retry_dispatch: retry::Dispatch<Cfg::PathHandle>,
    stateless_reset_dispatch: stateless_reset::Dispatch<Cfg::PathHandle>,
    connection_close_dispatch: connection_close::Dispatch<Cfg::PathHandle>,
    close_packet_buffer: packet_buffer::Buffer,
}

impl<Cfg: Config> s2n_quic_core::endpoint::Endpoint for Endpoint<Cfg> {
    type PathHandle = Cfg::PathHandle;
    type Subscriber = Cfg::EventSubscriber;

    const ENDPOINT_TYPE: s2n_quic_core::endpoint::Type = Cfg::ENDPOINT_TYPE;

    fn receive<Rx, C>(&mut self, queue: &mut Rx, clock: &C)
    where
        Rx: rx::Queue<Handle = Cfg::PathHandle>,
        C: Clock,
    {
        let mut now: Option<Timestamp> = None;

        queue.for_each(|mut header, payload| {
            let timestamp = match now {
                Some(time) => time,
                None => {
                    now = Some(clock.get_time());
                    now.expect("value should be set")
                }
            };

            self.receive_datagram(&mut header, payload, timestamp)
        });
    }

    fn transmit<Tx, C>(&mut self, queue: &mut Tx, clock: &C)
    where
        Tx: tx::Queue<Handle = Self::PathHandle>,
        C: Clock,
    {
        self.on_timeout(clock.get_time());

        // the queue doesn't have the capacity for transmissions so don't try to push
        if !queue.has_capacity() {
            return;
        }

        // Iterate over all connections which want to transmit data
        let endpoint_context = self.config.context();

        let timestamp = clock.get_time();
        let close_packet_buffer = &mut self.close_packet_buffer;

        self.connections.iterate_transmission_list(|connection| {
            // if we no longer have capacity, then put the connection at the front of the queue for
            // next time
            if !queue.has_capacity() {
                return ConnectionContainerIterationResult::BreakAndInsertAtFront;
            }

            let result = connection.on_transmit(
                queue,
                endpoint_context.random_generator,
                timestamp,
                endpoint_context.event_subscriber,
                endpoint_context.packet_interceptor,
            );

            // Other transmission errors are ignored; the queue capacity is checked instead
            if let Err(ConnectionOnTransmitError::EncryptionFailed) = result {
                // A packet failed to encrypt after its frames were written, so the connection
                // state can no longer be trusted. Close only this connection.
                connection.close(
                    transport::Error::INTERNAL_ERROR
                        .with_reason("packet encryption failed")
                        .into(),
                    endpoint_context.connection_close_formatter,
                    close_packet_buffer,
                    endpoint_context.random_generator,
                    timestamp,
                    endpoint_context.event_subscriber,
                    endpoint_context.packet_interceptor,
                );
            }

            // flush the TX queue between connections
            queue.flush();

            ConnectionContainerIterationResult::Continue
        });

        if queue.has_capacity() {
            let mut publisher = event::EndpointPublisherSubscriber::new(
                event::builder::EndpointMeta {
                    endpoint_type: Cfg::ENDPOINT_TYPE,
                    timestamp,
                },
                None,
                endpoint_context.event_subscriber,
            );
            self.version_negotiator.on_transmit(queue, &mut publisher);
            self.retry_dispatch.on_transmit(queue, &mut publisher);
            self.stateless_reset_dispatch
                .on_transmit(queue, &mut publisher);
            self.connection_close_dispatch
                .on_transmit(queue, &mut publisher);
        }
    }

    fn poll_wakeups<C: Clock>(
        &mut self,
        cx: &mut task::Context<'_>,
        clock: &C,
    ) -> Poll<Result<usize, s2n_quic_core::endpoint::CloseError>> {
        if self.close_handle.poll_interest().is_ready() // poll for close interest
            && self.connections.is_empty() // wait for all connections to close gracefully
            && self.connections.is_open()
        {
            // transition to close state
            self.close_handle.close();

            // stop accepting new connections and prepare to close the endpoint
            self.connections.close();
        }

        // Drop the endpoint if there is no more progress to be made.
        if !self.connections.is_open() {
            return Poll::Ready(Err(s2n_quic_core::endpoint::CloseError));
        }

        self.wakeup_queue
            .poll_pending_wakeups(&mut self.dequeued_wakeups, cx);

        let mut now: Option<Timestamp> = None;
        let mut wakeup_count = self.dequeued_wakeups.len();
        let close_packet_buffer = &mut self.close_packet_buffer;
        let endpoint_context = self.config.context();

        for internal_id in self.dequeued_wakeups.drain(..) {
            self.connections.with_connection(internal_id, |conn| {
                let timestamp = match now {
                    Some(now) => now,
                    _ => {
                        let time = clock.get_time();
                        now = Some(time);
                        time
                    }
                };

                if let Err(error) = conn.on_wakeup(
                    timestamp,
                    endpoint_context.event_subscriber,
                    endpoint_context.datagram,
                    endpoint_context.dc,
                    endpoint_context.connection_limits,
                    endpoint_context.random_generator,
                    endpoint_context.packet_interceptor,
                    endpoint_context.connection_id_format,
                ) {
                    conn.close(
                        error,
                        endpoint_context.connection_close_formatter,
                        close_packet_buffer,
                        endpoint_context.random_generator,
                        timestamp,
                        endpoint_context.event_subscriber,
                        endpoint_context.packet_interceptor,
                    );
                }
            });
        }

        // try to open connection requests from the application
        if Cfg::ENDPOINT_TYPE.is_client() {
            loop {
                match self.connections.poll_connection_request(cx) {
                    Poll::Pending => break,
                    Poll::Ready(Some(request)) => {
                        wakeup_count += 1;

                        let time = clock.get_time();
                        if let Err(err) = self.create_client_connection(request, time) {
                            // TODO report that the connection was not successfully created
                            // TODO emit event
                            dbg!(err);
                        }
                    }
                    Poll::Ready(None) => {
                        // the client handle has been dropped so break from loop
                        break;
                    }
                }
            }
        }

        if wakeup_count > 0 {
            Poll::Ready(Ok(wakeup_count))
        } else {
            Poll::Pending
        }
    }

    #[inline]
    fn timeout(&self) -> Option<Timestamp> {
        self.connections.next_expiration()
    }

    #[inline]
    fn set_mtu_config(&mut self, mtu_config: mtu::Config) {
        self.config.context().mtu.set_endpoint_config(mtu_config);
    }

    #[inline]
    fn subscriber(&mut self) -> &mut Self::Subscriber {
        self.config.context().event_subscriber
    }
}

impl<Cfg: Config> Endpoint<Cfg> {
    /// Creates a new QUIC server endpoint using the given configuration
    pub fn new_server(config: Cfg) -> (Self, handle::Acceptor) {
        assert!(
            Cfg::ENDPOINT_TYPE.is_server(),
            "only server endpoints can be created with server configurations"
        );
        let (endpoint, handle) = Self::new(config);
        (endpoint, handle.acceptor)
    }

    /// Creates a new QUIC client endpoint using the given configuration
    pub fn new_client(config: Cfg) -> (Self, handle::Connector) {
        assert!(
            Cfg::ENDPOINT_TYPE.is_client(),
            "only client endpoints can be created with client configurations"
        );
        let (endpoint, handle) = Self::new(config);
        (endpoint, handle.connector)
    }

    fn new(mut config: Cfg) -> (Self, handle::Handle) {
        // TODO make this limit configurable
        let max_opening_connections = 1000;
        let (handle, acceptor_sender, connector_receiver, close_handle) =
            handle::Handle::new(max_opening_connections);

        let connection_id_mapper =
            ConnectionIdMapper::new(config.context().random_generator, Cfg::ENDPOINT_TYPE);

        let endpoint = Self {
            config,
            connections: ConnectionContainer::new(acceptor_sender, connector_receiver),
            connection_id_generator: InternalConnectionIdGenerator::new(),
            connection_id_mapper,
            wakeup_queue: WakeupQueue::new(),
            close_handle,
            dequeued_wakeups: VecDeque::new(),
            version_negotiator: version::Negotiator::default(),
            retry_dispatch: retry::Dispatch::default(),
            stateless_reset_dispatch: stateless_reset::Dispatch::default(),
            connection_close_dispatch: connection_close::Dispatch::new(
                DEFAULT_MAX_PEERS,
                Cfg::ENDPOINT_TYPE,
            ),
            close_packet_buffer: Default::default(),
        };

        (endpoint, handle)
    }

    /// Determine the next step when a peer attempts a connection
    fn connection_allowed(
        &mut self,
        header: &datagram::Header<Cfg::PathHandle>,
        packet: &ProtectedInitial,
        payload_len: usize,
        address_validated: bool,
        timestamp: Timestamp,
    ) -> Option<()> {
        if !self.connections.can_accept() {
            return None;
        }

        let remote_address = header.path.remote_address();

        let attempt = s2n_quic_core::endpoint::limits::ConnectionAttempt::new(
            self.connections.handshake_connections(),
            self.connections.len(),
            &remote_address,
            address_validated,
            timestamp.into_event(),
        );

        let context = self.config.context();
        let outcome = context.endpoint_limits.on_connection_attempt(&attempt);
        let mut publisher = event::EndpointPublisherSubscriber::new(
            event::builder::EndpointMeta {
                endpoint_type: Cfg::ENDPOINT_TYPE,
                timestamp,
            },
            None,
            context.event_subscriber,
        );

        match outcome {
            Outcome::Allow { .. } => Some(()),
            //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.2
            //# In response to processing an Initial packet containing a token that
            //# was provided in a Retry packet, a server cannot send another Retry
            //# packet; it can only refuse the connection or permit it to proceed.

            // The address has already been validated, so a Retry is not an option that
            // is available to us. Permit the connection to proceed; a limiter that needs
            // to refuse these attempts must return `Close` or `Drop`.
            Outcome::Retry { .. } if address_validated => Some(()),
            Outcome::Retry { .. } => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.2
                //# A server can also use a Retry packet to defer the state and
                //# processing costs of connection establishment.  Requiring the server
                //# to provide a different connection ID, along with the
                //# original_destination_connection_id transport parameter defined in
                //# Section 18.2, forces the server to demonstrate that it, or an entity
                //# it cooperates with, received the original Initial packet from the
                //# client.

                let connection_info = ConnectionInfo::new(&remote_address);

                let local_connection_id = context.connection_id_format.generate(&connection_info);

                self.retry_dispatch.queue::<
                    _,
                    <<<Cfg as Config>::TLSEndpoint as tls::Endpoint>::Session as CryptoSuite>::RetryKey,
                >(
                    header.path,
                    packet,
                    local_connection_id,
                    context.random_generator,
                    context.token
                );

                None
            }
            Outcome::Close { .. } => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
                //# If a server refuses to accept a new connection, it SHOULD send an
                //# Initial packet containing a CONNECTION_CLOSE frame with error code
                //# CONNECTION_REFUSED.

                let connection_info = ConnectionInfo::new(&remote_address);

                let local_connection_id = context.connection_id_format.generate(&connection_info);

                self.connection_close_dispatch.queue::<
                    <<<Cfg as Config>::TLSEndpoint as tls::Endpoint>::Session as CryptoSuite>::InitialKey,
                >(
                    header.path,
                    packet,
                    local_connection_id,
                );

                publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                    len: payload_len as u16,
                    reason: event::builder::DatagramDropReason::RejectedConnectionAttempt,
                });

                None
            }
            Outcome::Drop { .. } => {
                publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                    len: payload_len as u16,
                    reason: event::builder::DatagramDropReason::RejectedConnectionAttempt,
                });
                None
            }
            _ => {
                publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                    len: payload_len as u16,
                    reason: event::builder::DatagramDropReason::RejectedConnectionAttempt,
                });
                // Outcome is non_exhaustive so drop on things we don't understand
                None
            }
        }
    }

    /// Ingests a single datagram
    fn receive_datagram(
        &mut self,
        header: &mut datagram::Header<Cfg::PathHandle>,
        payload: &mut [u8],
        timestamp: Timestamp,
    ) {
        let endpoint_context = self.config.context();

        // Try to decode the first packet in the datagram
        let payload_len = payload.len();
        let buffer = DecoderBufferMut::new(payload);

        let buffer = {
            let subject = event::builder::Subject::Endpoint {}.into_event();

            let mut remote_address = header.path.remote_address();
            {
                endpoint_context
                    .packet_interceptor
                    .intercept_rx_remote_address(&subject, &mut remote_address);
                header.path.set_remote_address(remote_address);
            }

            let mut local_address = header.path.local_address();
            {
                endpoint_context
                    .packet_interceptor
                    .intercept_rx_local_address(&subject, &mut local_address);
                header.path.set_local_address(local_address);
            }

            let datagram = s2n_quic_core::packet::interceptor::Datagram {
                remote_address: remote_address.into_event(),
                local_address: local_address.into_event(),
                timestamp,
            };

            endpoint_context
                .packet_interceptor
                .intercept_rx_datagram(&subject, &datagram, buffer)
        };

        let remote_address = header.path.remote_address();
        let connection_info = ConnectionInfo::new(&remote_address);
        let buffer_len = buffer.len();
        let (packet, remaining) = if let Ok((packet, remaining)) = ProtectedPacket::decode(
            buffer,
            &connection_info,
            endpoint_context.connection_id_format,
        ) {
            (packet, remaining)
        } else {
            //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
            //# Servers MUST drop incoming packets under all other circumstances.

            //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
            //# However, endpoints MUST treat any packet ending in a
            //# valid stateless reset token as a Stateless Reset, as other QUIC
            //# versions might allow the use of a long header.

            // The packet may be a stateless reset, check before returning.
            let internal_connection_id = self.close_on_matching_stateless_reset(payload, timestamp);

            if internal_connection_id.is_none() {
                // The packet didn't contain a valid stateless token
                let mut publisher = event::EndpointPublisherSubscriber::new(
                    event::builder::EndpointMeta {
                        endpoint_type: Cfg::ENDPOINT_TYPE,
                        timestamp,
                    },
                    None,
                    self.config.context().event_subscriber,
                );
                publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                    len: payload_len as u16,
                    reason: event::builder::DatagramDropReason::DecodingFailed,
                });
            };

            return;
        };

        let mut publisher = event::EndpointPublisherSubscriber::new(
            event::builder::EndpointMeta {
                endpoint_type: Cfg::ENDPOINT_TYPE,
                timestamp,
            },
            packet.version(),
            endpoint_context.event_subscriber,
        );

        // Ensure the version is supported. This check occurs before the destination
        // connection ID is parsed since future versions of QUIC could have different
        // length requirements for connection IDs.
        if self
            .version_negotiator
            .on_packet(&header.path, payload_len, &packet, &mut publisher)
            .is_err()
        {
            publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                len: payload_len as u16,
                reason: event::builder::DatagramDropReason::UnsupportedVersion,
            });
            return;
        }

        let destination_connection_id =
            match connection::LocalId::try_from_bytes(packet.destination_connection_id()) {
                Some(connection_id) => connection_id,
                None => {
                    // Ignore the datagram
                    publisher.on_endpoint_datagram_dropped(
                        event::builder::EndpointDatagramDropped {
                            len: payload_len as u16,
                            reason:
                                event::builder::DatagramDropReason::InvalidDestinationConnectionId,
                        },
                    );
                    return;
                }
            };

        let source_connection_id = packet
            .source_connection_id()
            .and_then(PeerId::try_from_bytes);

        let mut datagram = DatagramInfo {
            timestamp,
            payload_len,
            ecn: header.ecn,
            destination_connection_id,
            destination_connection_id_classification: connection::id::Classification::Initial,
            source_connection_id,
        };

        // TODO validate the connection ID before looking up the connection in the map
        let close_packet_buffer = &mut self.close_packet_buffer;

        // Try to lookup the internal connection ID and dispatch the packet
        // to the Connection
        if let Some((internal_id, dcid_classification)) = self
            .connection_id_mapper
            .lookup_internal_connection_id(&destination_connection_id)
        {
            let mut check_for_stateless_reset = false;
            datagram.destination_connection_id_classification = dcid_classification;

            let _ = self.connections.with_connection(internal_id, |conn| {
                // The path `Id` needs to be passed around instead of the path to get around `&mut self` and
                // `&mut self.path_manager` being borrowed at the same time
                let path_id = conn
                    .on_datagram_received(
                        &header.path,
                        &datagram,
                        endpoint_context.congestion_controller,
                        endpoint_context.path_migration,
                        endpoint_context.mtu,
                        endpoint_context.random_generator,
                        endpoint_context.event_subscriber,
                    )
                    .map_err(|datagram_drop_reason| {
                        // An error received at this point was caused by a datagram that has not
                        // been authenticated yet, and thus the connection should not be closed.
                        conn.with_event_publisher(
                            datagram.timestamp,
                            None,
                            endpoint_context.event_subscriber,
                            |publisher, _path| {
                                publisher.on_datagram_dropped(event::builder::DatagramDropped {
                                    local_addr: header.path.local_address().into_event(),
                                    remote_addr: header.path.remote_address().into_event(),
                                    destination_cid: datagram
                                        .destination_connection_id
                                        .into_event(),
                                    source_cid: datagram
                                        .source_connection_id
                                        .as_ref()
                                        .map(|cid| cid.into_event()),
                                    len: datagram.payload_len as u16,
                                    reason: datagram_drop_reason,
                                });
                            },
                        );
                    })?;

                if let Err(err) = conn.handle_packet(
                    &datagram,
                    path_id,
                    packet,
                    buffer_len - remaining.len(),
                    endpoint_context.random_generator,
                    endpoint_context.event_subscriber,
                    endpoint_context.packet_interceptor,
                    endpoint_context.datagram,
                    endpoint_context.dc,
                    endpoint_context.connection_limits,
                    endpoint_context.connection_id_format,
                    &mut check_for_stateless_reset,
                ) {
                    //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
                    //# An endpoint
                    //# that is closing is not required to process any received frame.
                    conn.close(
                        err,
                        endpoint_context.connection_close_formatter,
                        close_packet_buffer,
                        endpoint_context.random_generator,
                        datagram.timestamp,
                        endpoint_context.event_subscriber,
                        endpoint_context.packet_interceptor,
                    );
                    return Err(());
                }

                if let Err(err) = conn.handle_remaining_packets(
                    &header.path,
                    &datagram,
                    path_id,
                    endpoint_context.connection_id_format,
                    remaining,
                    endpoint_context.random_generator,
                    endpoint_context.event_subscriber,
                    endpoint_context.packet_interceptor,
                    endpoint_context.datagram,
                    endpoint_context.dc,
                    endpoint_context.connection_limits,
                    &mut check_for_stateless_reset,
                ) {
                    //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
                    //# An endpoint
                    //# that is closing is not required to process any received frame.
                    conn.close(
                        err,
                        endpoint_context.connection_close_formatter,
                        close_packet_buffer,
                        endpoint_context.random_generator,
                        datagram.timestamp,
                        endpoint_context.event_subscriber,
                        endpoint_context.packet_interceptor,
                    );
                    return Err(());
                }

                Ok(())
            });

            if check_for_stateless_reset {
                self.close_on_matching_stateless_reset(payload, timestamp);
            }

            return;
        }

        match (Cfg::ENDPOINT_TYPE, packet) {
            (s2n_quic_core::endpoint::Type::Server, ProtectedPacket::Initial(packet)) => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-14.1
                //# A client MUST expand the payload of all UDP datagrams carrying
                //# Initial packets to at least the smallest allowed maximum datagram
                //# size of 1200 bytes

                //= https://www.rfc-editor.org/rfc/rfc9000#section-14.1
                //# A server MUST discard an Initial packet that is carried in a UDP
                //# datagram with a payload that is smaller than the smallest allowed
                //# maximum datagram size of 1200 bytes.

                //= https://www.rfc-editor.org/rfc/rfc9001#section-9.3
                //# First, the packet
                //# containing a ClientHello MUST be padded to a minimum size.

                //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1
                //# Prior to validating the client address, servers MUST NOT send more
                //# than three times as many bytes as the number of bytes they have
                //# received.

                // Check that the datagram carrying the incoming Initial packet is at least the minimum size.
                if payload_len < path::MINIMUM_MAX_DATAGRAM_SIZE as usize {
                    publisher.on_endpoint_datagram_dropped(
                        event::builder::EndpointDatagramDropped {
                            len: payload_len as u16,
                            reason: event::builder::DatagramDropReason::UndersizedInitialPacket,
                        },
                    );
                    return;
                }

                let source_connection_id =
                    match connection::PeerId::try_from_bytes(packet.source_connection_id()) {
                        Some(connection_id) => connection_id,
                        None => {
                            publisher.on_endpoint_datagram_dropped(
                           event::builder::EndpointDatagramDropped {
                               len: payload_len as u16,
                               reason:
                                   event::builder::DatagramDropReason::InvalidSourceConnectionId,
                           },
                       );
                            return;
                        }
                    };

                //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1
                //= type=TODO
                //= tracking-issue=140
                //# Additionally, an endpoint MAY consider the peer address validated if
                //# the peer uses a connection ID chosen by the endpoint and the
                //# connection ID contains at least 64 bits of entropy

                // An Initial packet carrying a token asserts that the peer's address was
                // already validated. Admission control should still take place regardless
                // of whether the address is validated.
                let address_validated = !packet.token().is_empty();

                let retry_token_dcid = if address_validated {
                    let mut context = token::Context::new(
                        &remote_address,
                        &source_connection_id,
                        endpoint_context.random_generator,
                    );

                    let outcome = endpoint_context
                        .token
                        .validate_token(&mut context, packet.token());

                    if outcome.is_none() {
                        //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.3
                        //= type=TODO
                        //= tracking-issue=344
                        //# If the token is invalid, then the
                        //# server SHOULD proceed as if the client did not have a validated
                        //# address, including potentially sending a Retry packet.

                        //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.2
                        //= type=TODO
                        //= tracking-issue=344
                        //# Instead, the
                        //# server SHOULD immediately close (Section 10.2) the connection with an
                        //# INVALID_TOKEN error.
                        publisher.on_endpoint_datagram_dropped(
                            event::builder::EndpointDatagramDropped {
                                len: payload_len as u16,
                                reason: event::builder::DatagramDropReason::InvalidRetryToken,
                            },
                        );

                        //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.3
                        //# Servers MAY
                        //# discard any Initial packet that does not carry the expected token.
                        return;
                    }

                    //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.3
                    //# If the validation succeeds, the server SHOULD then allow
                    //# the handshake to proceed.
                    outcome
                } else {
                    //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
                    //# When an Initial packet is sent by a client that has not previously
                    //# received an Initial or Retry packet from the server, the client
                    //# populates the Destination Connection ID field with an unpredictable
                    //# value.  This Destination Connection ID MUST be at least 8 bytes in
                    //# length.

                    //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
                    //# If the packet is an Initial packet fully conforming with the
                    //# specification, the server proceeds with the handshake (Section 7).

                    //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
                    //# Servers MUST drop incoming packets under all other circumstances.
                    // No token, so this is the client's first Initial and it chose the
                    // destination connection ID itself.
                    if connection::InitialId::try_from_bytes(packet.destination_connection_id())
                        .is_none()
                    {
                        let reason =
                            event::builder::DatagramDropReason::InvalidDestinationConnectionId;
                        publisher.on_endpoint_datagram_dropped(
                            event::builder::EndpointDatagramDropped {
                                len: payload_len as u16,
                                reason,
                            },
                        );
                        return;
                    }

                    None
                };

                //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.2
                //# Upon receiving the client's Initial packet, the server can request
                //# address validation by sending a Retry packet (Section 17.2.5)
                //# containing a token.
                // Both the token bearing and tokenless paths pass through admission control
                // before any connection state is allocated. `connection_allowed` will not
                // request a Retry when the address has already been validated.
                if self
                    .connection_allowed(header, &packet, payload_len, address_validated, timestamp)
                    .is_none()
                {
                    //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.1
                    //# A server MUST NOT send more than one Retry
                    //# packet in response to a single UDP datagram.
                    return;
                }

                if let Err(err) = self.handle_initial_packet(
                    header,
                    &datagram,
                    packet,
                    remaining,
                    retry_token_dcid,
                ) {
                    // TODO send a minimal connection close frame
                    let mut publisher = event::EndpointPublisherSubscriber::new(
                        event::builder::EndpointMeta {
                            endpoint_type: Cfg::ENDPOINT_TYPE,
                            timestamp,
                        },
                        None,
                        self.config.context().event_subscriber,
                    );
                    publisher.on_endpoint_connection_attempt_failed(
                        event::builder::EndpointConnectionAttemptFailed { error: err },
                    );
                }
            }
            (_, packet) => {
                let is_short_header_packet = matches!(packet, ProtectedPacket::Short(_));

                if Cfg::DcEndpoint::ENABLED
                    && is_short_header_packet // dc packets are short header packets
                    && endpoint_context.dc.on_possible_secret_control_packet(
                        &dc::DatagramInfo::new(&remote_address),
                        payload,
                    )
                {
                    // This was a DC secret control packet, so we don't need to proceed
                    // with checking for a stateless reset
                    return;
                }

                publisher.on_endpoint_datagram_dropped(event::builder::EndpointDatagramDropped {
                    len: payload_len as u16,
                    reason: event::builder::DatagramDropReason::UnknownDestinationConnectionId,
                });

                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3.1
                //# Endpoints MAY skip this check if any packet from a datagram is
                //# successfully processed.  However, the comparison MUST be performed
                //# when the first packet in an incoming datagram either cannot be
                //# associated with a connection, or cannot be decrypted.

                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
                //# However, endpoints MUST treat any packet ending in a
                //# valid stateless reset token as a Stateless Reset, as other QUIC
                //# versions might allow the use of a long header.
                let is_stateless_reset = self
                    .close_on_matching_stateless_reset(payload, timestamp)
                    .is_some();

                //= https://www.rfc-editor.org/rfc/rfc9000#section-9.3.2
                //# For instance, an endpoint MAY send a Stateless Reset in
                //# response to any further incoming packets.

                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
                //# An endpoint MAY send a Stateless Reset in response to receiving a packet
                //# that it cannot associate with an active connection.

                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
                //# Because the stateless reset token is not available
                //# until connection establishment is complete or near completion,
                //# ignoring an unknown packet with a long header might be as effective
                //# as sending a Stateless Reset.
                if !is_stateless_reset
                    && Cfg::StatelessResetTokenGenerator::ENABLED
                    && is_short_header_packet
                {
                    self.enqueue_stateless_reset(header, &datagram, &destination_connection_id);
                }
            }
        }
    }

    /// Enqueues sending a stateless reset to a peer.
    ///
    /// Sending the reset was caused through the passed `datagram`.
    fn enqueue_stateless_reset(
        &mut self,
        header: &datagram::Header<Cfg::PathHandle>,
        datagram: &DatagramInfo,
        destination_connection_id: &LocalId,
    ) {
        let token = self
            .config
            .context()
            .stateless_reset_token_generator
            .generate(destination_connection_id.as_bytes());
        let max_tag_length = self.config.context().tls.max_tag_length();
        // The datagram payload length is used as the packet length since
        // a stateless reset is only sent if the first packet in a datagram is
        // a short header packet and a short header packet must be the last packet
        // in a datagram; thus the entire datagram is one packet.
        let triggering_packet_len = datagram.payload_len;
        self.stateless_reset_dispatch.queue(
            header.path,
            token,
            max_tag_length,
            triggering_packet_len,
            self.config.context().random_generator,
        );
    }

    /// Checks if the given payload contains a stateless reset token matching a known token.
    /// If there is a match, the matching connection will be closed and the `InternalConnectionId`
    /// will be returned.
    fn close_on_matching_stateless_reset(
        &mut self,
        payload: &[u8],
        timestamp: Timestamp,
    ) -> Option<InternalConnectionId> {
        let buffer = DecoderBuffer::new(payload);

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3.1
        //# The endpoint
        //# identifies a received datagram as a Stateless Reset by comparing the
        //# last 16 bytes of the datagram with all stateless reset tokens
        //# associated with the remote address on which the datagram was
        //# received.
        let token_index = payload.len().checked_sub(StatelessResetTokenLen)?;
        let buffer = buffer.skip(token_index).ok()?;
        let (token, _) = buffer.decode().ok()?;
        let endpoint_context = self.config.context();
        let internal_id = self
            .connection_id_mapper
            .remove_internal_connection_id_by_stateless_reset_token(&token)?;

        let mut publisher = event::EndpointPublisherSubscriber::new(
            event::builder::EndpointMeta {
                endpoint_type: Cfg::ENDPOINT_TYPE,
                timestamp,
            },
            None,
            endpoint_context.event_subscriber,
        );

        publisher.on_endpoint_packet_received(event::builder::EndpointPacketReceived {
            packet_header: event::builder::PacketHeader::StatelessReset {},
        });

        let close_packet_buffer = &mut self.close_packet_buffer;

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3.1
        //# If the last 16 bytes of the datagram are identical in value to a
        //# stateless reset token, the endpoint MUST enter the draining period
        //# and not send any further packets on this connection.
        self.connections.with_connection(internal_id, |conn| {
            conn.close(
                connection::Error::stateless_reset(),
                endpoint_context.connection_close_formatter,
                close_packet_buffer,
                endpoint_context.random_generator,
                timestamp,
                endpoint_context.event_subscriber,
                endpoint_context.packet_interceptor,
            );
        });

        Some(internal_id)
    }

    fn on_timeout(&mut self, timestamp: Timestamp) {
        let connection_id_mapper = &mut self.connection_id_mapper;
        let close_packet_buffer = &mut self.close_packet_buffer;
        let endpoint_context = self.config.context();

        self.connections
            .iterate_timeout_list(timestamp, |conn, supervisor_context| {
                if let Err(error) = conn.on_timeout(
                    connection_id_mapper,
                    timestamp,
                    supervisor_context,
                    endpoint_context.random_generator,
                    endpoint_context.event_subscriber,
                ) {
                    conn.close(
                        error,
                        endpoint_context.connection_close_formatter,
                        close_packet_buffer,
                        endpoint_context.random_generator,
                        timestamp,
                        endpoint_context.event_subscriber,
                        endpoint_context.packet_interceptor,
                    );
                }
            });

        // allow connections to generate a new connection id
        self.connections
            .iterate_new_connection_id_list(|connection| {
                let result = connection.on_new_connection_id(
                    endpoint_context.connection_id_format,
                    endpoint_context.stateless_reset_token_generator,
                    timestamp,
                );
                if result.is_ok() {
                    ConnectionContainerIterationResult::Continue
                } else {
                    // The provided Connection ID generator must never generate the same connection
                    // ID twice. If this happens, it is unlikely we could recover from it.
                    panic!("Generated connection ID was already in use");
                }
            });
    }

    fn create_client_connection(
        &mut self,
        request: endpoint::connect::Request,
        timestamp: Timestamp,
    ) -> Result<(), connection::Error> {
        assert!(
            Cfg::ENDPOINT_TYPE.is_client(),
            "only client endpoints can be created with client configurations"
        );

        let endpoint::connect::Request {
            connect:
                endpoint::connect::Connect {
                    remote_address,
                    server_name: hostname,
                    deduplicate,
                },
            sender,
            context: application_context,
        } = request;

        let internal_connection_id = self.connection_id_generator.generate_id();

        if deduplicate && !Cfg::DcEndpoint::ENABLED {
            // FIXME: Deduplication causes us to return full `Connection` handles to application
            // via the `sender`. Currently though only a single Connection is supported, only
            // multiple `Handle`s are allowed (largely because we only store one waker in various
            // places internally).
            //
            // Just prevent that configuration for now.
            return Err(connection::Error::invalid_configuration(
                "Requested connection deduplication which is not supported without (unstable) dc provider configured",
            ));
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-15
        //# This version of the specification is identified by the number
        //# 0x00000001.
        let quic_version = 0x00000001;
        let endpoint_context = self.config.context();
        let mut endpoint_publisher = event::EndpointPublisherSubscriber::new(
            event::builder::EndpointMeta {
                endpoint_type: Cfg::ENDPOINT_TYPE,
                timestamp,
            },
            Some(quic_version),
            endpoint_context.event_subscriber,
        );

        let open_registry = if deduplicate {
            match self.connection_id_mapper.lazy_open(
                internal_connection_id,
                endpoint::connect::Connect {
                    remote_address,
                    server_name: hostname.clone(),
                    deduplicate,
                },
            ) {
                Ok(existing) => {
                    if let Err(sender) = self
                        .connections
                        .register_sender_for_client_connection(&existing, sender)
                    {
                        endpoint_publisher.on_endpoint_connection_attempt_deduplicated(
                            event::builder::EndpointConnectionAttemptDeduplicated {
                                connection_id: existing.into(),
                                already_open: true,
                            },
                        );

                        // If we are in the Ok branch of lazy_open, then the connection already exists
                        // in open_request_map (i.e., it is currently open). If we failed to register
                        // the sender, then the connection is already fully open. So, we need to lookup
                        // the connection handle and send it.
                        let handle = self
                            .connections
                            .get_connection_handle(&existing)
                            .expect("handle exists for active connection");
                        let _ = sender.send(Ok(handle));
                        return Ok(());
                    } else {
                        endpoint_publisher.on_endpoint_connection_attempt_deduplicated(
                            event::builder::EndpointConnectionAttemptDeduplicated {
                                connection_id: existing.into(),
                                already_open: false,
                            },
                        );

                        // Done, will get notified with a Result<handle> once the connection opens.
                        return Ok(());
                    }
                }
                Err(registry) => Some(registry),
            }
        } else {
            None
        };

        let local_connection_id = self
            .config
            .context()
            .connection_id_format
            .generate(&ConnectionInfo::new(&remote_address));

        let local_connection_id_expiration_time = self
            .config
            .context()
            .connection_id_format
            .lifetime()
            .map(|duration| timestamp + duration);

        let rotate_handshake_connection_id = self
            .config
            .context()
            .connection_id_format
            .rotate_handshake_connection_id();

        let local_id_registry = {
            // TODO: the client currently generates a random stateless_reset_token but doesnt
            // transmit it. Refactor `create_local_id_registry` to instead accept None for
            // stateless_reset_token.
            let stateless_reset_token = self
                .config
                .context()
                .stateless_reset_token_generator
                .generate(local_connection_id.as_bytes());
            self.connection_id_mapper.create_local_id_registry(
                internal_connection_id,
                &local_connection_id,
                local_connection_id_expiration_time,
                stateless_reset_token,
                rotate_handshake_connection_id,
            )
        };

        let endpoint_context = self.config.context();

        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
        //# When an Initial packet is sent by a client that has not previously
        //# received an Initial or Retry packet from the server, the client
        //# populates the Destination Connection ID field with an unpredictable
        //# value.
        let original_destination_connection_id = {
            let mut data = [0u8; InitialId::MIN_LEN];
            endpoint_context
                .random_generator
                .public_random_fill(&mut data);
            InitialId::try_from_bytes(&data).expect("InitialId creation failed.")
        };

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
        //# Note that clients cannot use the
        //# stateless_reset_token transport parameter because their transport
        //# parameters do not have confidentiality protection.
        //
        // The original_destination_connection_id is a random value used to establish the
        // connection. Since the connection is not yet secured, the client must not set a
        // stateless_reset_token.
        let peer_id_registry = self
            .connection_id_mapper
            .create_client_peer_id_registry(internal_connection_id, rotate_handshake_connection_id);

        let meta = event::builder::ConnectionMeta {
            endpoint_type: Cfg::ENDPOINT_TYPE,
            id: internal_connection_id.into(),
            timestamp,
        };
        let supervisor_context = supervisor::Context::new(
            self.connections.handshake_connections(),
            self.connections.len(),
            &remote_address,
            true,
        );

        let mut event_context = endpoint_context.event_subscriber.create_connection_context(
            &meta.clone().into_event(),
            &event::builder::ConnectionInfo {
                application: application_context.as_deref(),
            }
            .into_event(),
        );

        let mut transport_parameters = ClientTransportParameters {
            initial_source_connection_id: Some(local_connection_id.into()),
            ..Default::default()
        };
        let limits = endpoint_context
            .connection_limits
            .on_connection(&LimitsInfo::new(&remote_address));

        let mut endpoint_publisher = event::EndpointPublisherSubscriber::new(
            event::builder::EndpointMeta {
                endpoint_type: Cfg::ENDPOINT_TYPE,
                timestamp,
            },
            Some(quic_version),
            endpoint_context.event_subscriber,
        );

        let mtu_config = endpoint_context
            .mtu
            .config(&remote_address)
            .map_err(|_err| {
                let error = connection::Error::invalid_configuration(
                    "MTU provider produced an invalid MTU configuration",
                );
                endpoint_publisher.on_endpoint_connection_attempt_failed(
                    event::builder::EndpointConnectionAttemptFailed { error },
                );
                error
            })?;

        let mut publisher = event::ConnectionPublisherSubscriber::new(
            meta,
            quic_version,
            endpoint_context.event_subscriber,
            &mut event_context,
        );

        let congestion_controller = {
            let path_info = congestion_controller::PathInfo::new(&mtu_config, &remote_address);
            endpoint_context
                .congestion_controller
                .new_congestion_controller(path_info)
        };

        transport_parameters.load_limits(&limits);

        transport_parameters.max_datagram_frame_size = endpoint_context
            .datagram
            .max_datagram_frame_size(&PreConnectionInfo::new())
            .try_into()
            .expect("Failed to convert max_datagram_frame_size");

        transport_parameters.active_connection_id_limit = s2n_quic_core::varint::VarInt::from(
            connection::peer_id_registry::ACTIVE_CONNECTION_ID_LIMIT,
        )
        .try_into()
        .unwrap();

        if Cfg::DcEndpoint::ENABLED {
            transport_parameters.dc_supported_versions =
                DcSupportedVersions::for_client(dc::SUPPORTED_VERSIONS);

            transport_parameters.mtu_probing_complete_support =
                if endpoint_context.dc.mtu_probing_complete_support() {
                    MtuProbingCompleteSupport::Enabled
                } else {
                    MtuProbingCompleteSupport::Disabled
                };
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
        //# The Destination Connection ID field from the first Initial packet
        //# sent by a client is used to determine packet protection keys for
        //# Initial packets.
        //
        // Use the randomly generated `original_destination_connection_id` to generate the packet
        // protection keys.
        let (initial_key, initial_header_key) =
            <<Cfg::TLSEndpoint as tls::Endpoint>::Session as CryptoSuite>::InitialKey::new_client(
                original_destination_connection_id.as_bytes(),
            );
        let tls_session = endpoint_context
            .tls
            // TODO should SNI be optional? rustls expects a SNI but other tls providers dont seem
            // to require this value.
            .new_client_session(
                &transport_parameters,
                hostname.expect("application should provide a valid server name"),
            );
        let space_manager = PacketSpaceManager::new(
            original_destination_connection_id,
            tls_session,
            initial_key,
            initial_header_key,
            timestamp,
            &mut publisher,
        );

        let wakeup_handle = self
            .wakeup_queue
            .create_wakeup_handle(internal_connection_id);

        let path_handle =
            <<Cfg as endpoint::Config>::PathHandle as path::Handle>::from_remote_address(
                remote_address,
            );

        let connection_parameters = connection::Parameters {
            internal_connection_id,
            local_id_registry,
            peer_id_registry,
            space_manager,
            wakeup_handle,
            peer_connection_id: original_destination_connection_id.into(),
            local_connection_id,
            path_handle,
            congestion_controller,
            timestamp,
            quic_version,
            limits,
            mtu_config,
            event_context,
            supervisor_context: &supervisor_context,
            event_subscriber: endpoint_context.event_subscriber,
            datagram_endpoint: endpoint_context.datagram,
            dc_endpoint: endpoint_context.dc,
            open_registry,
            limits_endpoint: endpoint_context.connection_limits,
            random_generator: endpoint_context.random_generator,
            interceptor_endpoint: endpoint_context.packet_interceptor,
            connection_id_validator: endpoint_context.connection_id_format,
        };
        let connection = <Cfg as crate::endpoint::Config>::Connection::new(connection_parameters)?;
        self.connections
            .insert_client_connection(connection, internal_connection_id, sender);
        Ok(())
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;
    use s2n_quic_core::{endpoint, event::testing::Subscriber, path, random, stateless_reset};

    #[derive(Debug)]
    pub struct Server;

    impl Config for Server {
        type CongestionControllerEndpoint =
            crate::recovery::congestion_controller::testing::mock::Endpoint;
        type TLSEndpoint = s2n_quic_core::crypto::tls::testing::Endpoint;
        type PathHandle = path::RemoteAddress;
        type Connection = connection::Implementation<Self>;
        type ConnectionLock = std::sync::Mutex<Self::Connection>;
        type EndpointLimits = Limits;
        type ConnectionIdFormat = connection::id::testing::Format;
        type StatelessResetTokenGenerator = stateless_reset::token::testing::Generator;
        type RandomGenerator = random::testing::Generator;
        type TokenFormat = s2n_quic_core::token::testing::Format;
        type ConnectionLimits = s2n_quic_core::connection::limits::Limits;
        type Mtu = s2n_quic_core::path::mtu::Config;
        type StreamManager = crate::stream::DefaultStreamManager;
        type ConnectionCloseFormatter = s2n_quic_core::connection::close::Development;
        type EventSubscriber = Subscriber;
        type PathMigrationValidator = path::migration::allow_all::Validator;
        type PacketInterceptor = s2n_quic_core::packet::interceptor::Disabled;
        type DatagramEndpoint = s2n_quic_core::datagram::Disabled;
        type DcEndpoint = s2n_quic_core::dc::testing::MockDcEndpoint;

        fn context(&mut self) -> super::Context<'_, Self> {
            todo!()
        }

        const ENDPOINT_TYPE: endpoint::Type = endpoint::Type::Server;
    }

    #[derive(Debug)]
    pub struct Client;

    impl Config for Client {
        type CongestionControllerEndpoint =
            crate::recovery::congestion_controller::testing::mock::Endpoint;
        type TLSEndpoint = s2n_quic_core::crypto::tls::testing::Endpoint;
        type PathHandle = path::RemoteAddress;
        type Connection = connection::Implementation<Self>;
        type ConnectionLock = std::sync::Mutex<Self::Connection>;
        type EndpointLimits = Limits;
        type ConnectionIdFormat = connection::id::testing::Format;
        type StatelessResetTokenGenerator = stateless_reset::token::testing::Generator;
        type RandomGenerator = random::testing::Generator;
        type TokenFormat = s2n_quic_core::token::testing::Format;
        type ConnectionLimits = s2n_quic_core::connection::limits::Limits;
        type Mtu = s2n_quic_core::path::mtu::Config;
        type StreamManager = crate::stream::DefaultStreamManager;
        type ConnectionCloseFormatter = s2n_quic_core::connection::close::Development;
        type EventSubscriber = Subscriber;
        type PathMigrationValidator = path::migration::allow_all::Validator;
        type PacketInterceptor = s2n_quic_core::packet::interceptor::Disabled;
        type DatagramEndpoint = s2n_quic_core::datagram::Disabled;
        type DcEndpoint = s2n_quic_core::dc::testing::MockDcEndpoint;

        fn context(&mut self) -> super::Context<'_, Self> {
            todo!()
        }

        const ENDPOINT_TYPE: endpoint::Type = endpoint::Type::Client;
    }

    #[derive(Debug)]
    pub struct Limits;

    impl endpoint::Limiter for Limits {
        fn on_connection_attempt(
            &mut self,
            _attempt: &endpoint::limits::ConnectionAttempt,
        ) -> endpoint::limits::Outcome {
            endpoint::limits::Outcome::allow()
        }
    }

    /// Encodes an unencrypted client Initial packet into `buffer` and decodes it back as a
    /// `ProtectedInitial`, the form the endpoint dispatchers receive.
    ///
    /// No packet or header protection is applied, so this is only suitable for tests that read
    /// the packet's header fields without decrypting its payload.
    pub fn protected_initial(buffer: &mut [u8]) -> ProtectedInitial<'_> {
        use s2n_codec::{Encoder, EncoderBuffer};
        use s2n_quic_core::{
            inet::SocketAddress,
            packet::{initial::Initial, number::PacketNumberSpace},
            varint::VarInt,
        };

        let packet_number = PacketNumberSpace::Initial.new_packet_number(VarInt::default());
        let mut encoder = EncoderBuffer::new(buffer);
        encoder.encode(&Initial {
            version: 1,
            destination_connection_id: &[1u8; 8][..],
            source_connection_id: &[2u8; 8][..],
            token: &[0u8; 0][..],
            packet_number: packet_number.truncate(packet_number).unwrap(),
            payload: &[0u8; 32][..],
        });
        let len = encoder.len();

        let remote_address = SocketAddress::default();
        let connection_info = ConnectionInfo::new(&remote_address);
        let decoder = DecoderBufferMut::new(&mut buffer[..len]);
        // The connection ID validator only applies to short header packets, so it is unused here
        let (packet, _remaining) = ProtectedPacket::decode(decoder, &connection_info, &8).unwrap();
        match packet {
            ProtectedPacket::Initial(packet) => packet,
            _ => panic!("expected an Initial packet"),
        }
    }
}
