// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Contains the implementation of the `Connection`

use crate::{
    connection::{
        self,
        close_sender::CloseSender,
        id::{ConnectionInfo, Interest},
        limits::Limits,
        local_id_registry::LocalIdRegistrationError,
        ConnectionIdMapper, ConnectionInterests, ConnectionTimers, ConnectionTransmission,
        ConnectionTransmissionContext, InternalConnectionId, Parameters as ConnectionParameters,
        ProcessingError, Trait,
    },
    contexts::{ConnectionApiCallContext, ConnectionOnTransmitError},
    endpoint,
    path::{self, path_event},
    processed_packet::ProcessedPacket,
    recovery::{recovery_event, RttEstimator},
    space::{PacketSpace, PacketSpaceManager},
    stream::{self, Manager as _},
    transmission::{self, interest::Provider as _},
    wakeup_queue::WakeupHandle,
};
use alloc::sync::Arc;
use bytes::Bytes;
use core::{
    fmt,
    task::{Context, Poll, Waker},
    time::Duration,
};
use s2n_codec::DecoderBufferMut;
use s2n_quic_core::{
    application::ServerName,
    connection::{
        error::Error,
        id::{Classification, Generator as _},
        InitialId, PeerId,
    },
    crypto::{tls, CryptoSuite},
    datagram::{Receiver, Sender},
    event::{
        self,
        builder::{DatagramDropReason, MtuUpdatedCause, RxStreamProgress, TxStreamProgress},
        supervisor, ConnectionPublisher as _, IntoEvent as _, Subscriber,
    },
    inet::{DatagramInfo, ExplicitCongestionNotification, SocketAddress},
    io::tx,
    packet::{
        handshake::ProtectedHandshake,
        initial::{CleartextInitial, ProtectedInitial},
        number::PacketNumberSpace,
        retry::ProtectedRetry,
        short::ProtectedShort,
        version_negotiation::ProtectedVersionNegotiation,
        zero_rtt::ProtectedZeroRtt,
    },
    path::{mtu, Handle as _},
    query,
    recovery::CongestionController,
    stateless_reset::token::Generator as _,
    time::{timer, Timestamp},
    transport,
};

use core::any::Any;

/// Possible states for handing over a connection from the endpoint to the
/// application.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum AcceptState {
    /// The connection is handshaking on the server side and not yet visible
    /// to the application.
    Handshaking,
    /// The connection has completed the handshake but hasn't been handed over
    /// to the application yet.
    HandshakeCompleted,
    /// The connection has been handed over to the application and can be
    /// actively utilized from there.
    Active,
}

/// Possible states of a connection
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ConnectionState {
    /// The connection is performing the handshake
    Handshaking,
    /// The connection is active
    Active,
    /// The connection was dropped by the application but still has stream data to transmit to the peer.
    ///
    /// Once all of the data is transmitted, the connection will be closed.
    Flushing,
    /// The connection is closing, as described in
    /// https://www.rfc-editor.org/rfc/rfc9000#section-10.1
    Closing,
    /// The connection is draining, as described in
    /// https://www.rfc-editor.org/rfc/rfc9000#section-10.1
    Draining,
    /// The connection was drained, and is in its terminal state.
    /// The connection will be removed from the endpoint when it reached this state.
    Finished,
}

impl From<connection::Error> for ConnectionState {
    fn from(error: connection::Error) -> Self {
        match error {
            connection::Error::IdleTimerExpired { .. } => {
                // If the idle timer expired we directly move into the final state
                ConnectionState::Finished
            }
            connection::Error::NoValidPath { .. } => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-9
                //# When an endpoint has no validated path on which to send packets, it
                //# MAY discard connection state.

                //= https://www.rfc-editor.org/rfc/rfc9000#section-9.3.2
                //# If an endpoint has no state about the last validated peer address, it
                //# MUST close the connection silently by discarding all connection
                //# state.
                ConnectionState::Finished
            }
            connection::Error::Closed { initiator, .. }
            | connection::Error::Transport { initiator, .. }
            | connection::Error::Application { initiator, .. }
                if initiator.is_local() =>
            {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
                //# An endpoint enters the closing state after initiating an immediate
                //# close.
                ConnectionState::Closing
            }
            connection::Error::Closed { .. }
            | connection::Error::Transport { .. }
            | connection::Error::Application { .. } => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.2
                //# The draining state is entered once an endpoint receives a
                //# CONNECTION_CLOSE frame, which indicates that its peer is closing or
                //# draining.
                ConnectionState::Draining
            }
            connection::Error::StatelessReset { .. } => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3.1
                //# If the last 16 bytes of the datagram are identical in value to a
                //# stateless reset token, the endpoint MUST enter the draining period
                //# and not send any further packets on this connection.
                ConnectionState::Draining
            }
            _ => {
                // catch all
                ConnectionState::Finished
            }
        }
    }
}

#[derive(Debug)]
pub struct ConnectionImpl<Config: endpoint::Config> {
    /// The local ID registry which should be utilized by the connection
    local_id_registry: connection::LocalIdRegistry,
    /// The open registry (only used for its Drop impl)
    open_registry: Option<connection::OpenRegistry>,
    /// The timers which are used within the connection
    timers: ConnectionTimers,
    /// Describes whether the connection is known to be accepted by the application
    accept_state: AcceptState,
    /// The current state of the connection
    state: ConnectionState,
    /// Manage the paths that the connection could use
    path_manager: path::Manager<Config>,
    /// The limits applied to the current connection
    limits: Limits,
    /// The error set on the connection
    ///
    /// This is stored so future calls from the application return the same error
    error: Result<(), connection::Error>,
    /// Sends CONNECTION_CLOSE close frames after the connection is closed
    close_sender: CloseSender,
    /// Manages all of the different packet spaces and their respective components
    space_manager: PacketSpaceManager<Config>,
    /// Holds the handle for waking up the endpoint from a application call
    wakeup_handle: Arc<WakeupHandle<InternalConnectionId>>,
    /// A Waker to the connection.
    waker: Waker,
    event_context: EventContext<Config>,
    /// Stores packets that arrive before we have generated the next packet space
    packet_buffer: Vec<u8>,
    /// Tracks which type of packet is currently stored in packet_buffer
    stored_packet_type: Option<PacketNumberSpace>,
    /// Timestamp at which the first (oldest) packet currently sitting in
    /// `packet_buffer` was buffered. Cleared when the buffer is drained.
    first_buffered_at: Option<Timestamp>,
}

struct EventContext<Config: endpoint::Config> {
    /// The [`Connection`]s internal identifier
    internal_connection_id: InternalConnectionId,

    /// The QUIC protocol version which is used for this particular connection
    quic_version: u32,

    /// Holds the event context associated with the connection
    context: <Config::EventSubscriber as event::Subscriber>::ConnectionContext,
}

impl<Config: endpoint::Config> fmt::Debug for EventContext<Config> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("EventContext")
            .field("internal_connection_id", &self.internal_connection_id)
            .field("quic_version", &self.quic_version)
            .finish()
    }
}

impl<Config: endpoint::Config> EventContext<Config> {
    #[inline]
    fn publisher<'a>(
        &'a mut self,
        timestamp: Timestamp,
        subscriber: &'a mut Config::EventSubscriber,
    ) -> event::ConnectionPublisherSubscriber<'a, Config::EventSubscriber> {
        event::ConnectionPublisherSubscriber::new(
            event::builder::ConnectionMeta {
                endpoint_type: Config::ENDPOINT_TYPE,
                id: self.internal_connection_id.into(),
                timestamp,
            },
            self.quic_version,
            subscriber,
            &mut self.context,
        )
    }
}

#[cfg(s2n_quic_dump_on_panic)]
impl<Config: endpoint::Config> Drop for ConnectionImpl<Config> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("\nLast known connection state: \n {:#?}", self);
        }
    }
}

/// Creates a transmission context for the given connection
///
/// This is a macro rather than a function to get around borrowing limitations
macro_rules! transmission_context {
    (
        $self:ident,
        $outcome:expr,
        $path_id:expr,
        $timestamp:expr,
        $transmission_mode:expr,
        $random_generator:expr,
        $subscriber:expr,
        $packet_interceptor:expr,
        $(,)?
    ) => {{
        let ecn = $self.path_manager[$path_id]
            .ecn_controller
            .ecn($transmission_mode, $timestamp);

        ConnectionTransmissionContext {
            quic_version: $self.event_context.quic_version,
            timestamp: $timestamp,
            path_id: $path_id,
            path_manager: &mut $self.path_manager,
            local_id_registry: &mut $self.local_id_registry,
            outcome: $outcome,
            ecn,
            min_packet_len: None,
            transmission_mode: $transmission_mode,
            random_generator: $random_generator,
            publisher: &mut $self.event_context.publisher($timestamp, $subscriber),
            packet_interceptor: $packet_interceptor,
        }
    }};
}

impl<Config: endpoint::Config> ConnectionImpl<Config> {
    fn process_stored_packets(
        &mut self,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        datagram: &mut Config::DatagramEndpoint,
        dc: &mut Config::DcEndpoint,
        limits: &mut Config::ConnectionLimits,
        random_generator: &mut Config::RandomGenerator,
        packet_interceptor: &mut Config::PacketInterceptor,
        connection_id_validator: &Config::ConnectionIdFormat,
    ) -> Result<(), connection::Error> {
        if !self.packet_buffer.is_empty() {
            let packet_type = match self.stored_packet_type {
                Some(PacketNumberSpace::Handshake) => event::builder::PacketType::Handshake,
                Some(PacketNumberSpace::ApplicationData) => event::builder::PacketType::OneRtt,
                // Initial packets are never buffered here; if we somehow end
                // up in this state, still emit a drain event but with the
                // conservative Handshake label.
                _ => event::builder::PacketType::Handshake,
            };
            let oldest_buffered_duration = self
                .first_buffered_at
                .map(|t| timestamp.saturating_duration_since(t))
                .unwrap_or_default();
            let buffer_len = self.packet_buffer.len();
            let mut publisher = self.event_context.publisher(timestamp, subscriber);
            publisher.on_packet_buffer_drained(event::builder::PacketBufferDrained {
                packet_type,
                buffer_len,
                oldest_buffered_duration,
            });
        }
        self.first_buffered_at = None;

        let mut payload: Vec<u8> = std::mem::take(&mut self.packet_buffer);
        let buffer = DecoderBufferMut::new(payload.as_mut_slice());

        let destination_connection_id = self.path_manager.active_path().local_connection_id;
        let path_handle = self.path_manager.active_path().handle;

        // Fill datagram as much as we can. We don't want to store all this information with the packet.
        let datagram_info = DatagramInfo {
            timestamp,
            payload_len: 0,
            ecn: ExplicitCongestionNotification::default(),
            destination_connection_id,
            destination_connection_id_classification: Classification::Local,
            source_connection_id: None,
        };
        let path_id = self.path_manager.active_path_id();
        let mut check_for_stateless_reset = false;

        match self.handle_remaining_packets(
            &path_handle,
            &datagram_info,
            path_id,
            connection_id_validator,
            buffer,
            random_generator,
            subscriber,
            packet_interceptor,
            datagram,
            dc,
            limits,
            &mut check_for_stateless_reset,
        ) {
            Ok(()) => (),
            Err(err) => {
                let mut publisher = self.event_context.publisher(timestamp, subscriber);
                publisher.on_packet_buffer_error(event::builder::PacketBufferError {});
                return Err(err);
            }
        }
        Ok(())
    }

    fn update_crypto_state(
        &mut self,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        datagram: &mut Config::DatagramEndpoint,
        dc: &mut Config::DcEndpoint,
        limits: &mut Config::ConnectionLimits,
        random_generator: &mut Config::RandomGenerator,
        packet_interceptor: &mut Config::PacketInterceptor,
        connection_id_validator: &Config::ConnectionIdFormat,
    ) -> Result<(), connection::Error> {
        let mut publisher = self.event_context.publisher(timestamp, subscriber);
        let space_manager = &mut self.space_manager;
        match space_manager.poll_crypto(
            &mut self.path_manager,
            &mut self.local_id_registry,
            &mut self.limits,
            timestamp,
            &self.waker,
            &mut publisher,
            datagram,
            dc,
            limits,
            random_generator,
        ) {
            Poll::Ready(Ok(())) => {
                // Process any stored application packets since the application keys should now exist
                if self.space_manager.application().is_some()
                    && self.stored_packet_type == Some(PacketNumberSpace::ApplicationData)
                {
                    self.process_stored_packets(
                        timestamp,
                        subscriber,
                        datagram,
                        dc,
                        limits,
                        random_generator,
                        packet_interceptor,
                        connection_id_validator,
                    )?;
                }
            }
            // use `from` instead of `into` so the location is correctly captured
            Poll::Ready(Err(err)) => return Err(connection::Error::from(err)),
            Poll::Pending => {
                // Process stored handshake packets if the handshake space was recently created
                if self.space_manager.handshake().is_some()
                    && self.stored_packet_type == Some(PacketNumberSpace::Handshake)
                {
                    self.process_stored_packets(
                        timestamp,
                        subscriber,
                        datagram,
                        dc,
                        limits,
                        random_generator,
                        packet_interceptor,
                        connection_id_validator,
                    )?;
                }
            }
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.1
        //#
        //#   Client                                                  Server
        //#
        //#   Initial[0]: CRYPTO[CH] ->
        //#
        //#                                    Initial[0]: CRYPTO[SH] ACK[0]
        //#                          Handshake[0]: CRYPTO[EE, CERT, CV, FIN]
        //#                                    <- 1-RTT[0]: STREAM[1, "..."]
        //#
        //#   Initial[1]: ACK[0]
        //#   Handshake[0]: CRYPTO[FIN], ACK[0]
        //#   1-RTT[0]: STREAM[0, "..."], ACK[0] ->
        //#
        //#                                             Handshake[1]: ACK[0]
        //#            <- 1-RTT[1]: HANDSHAKE_DONE, STREAM[3, "..."], ACK[0]
        //#
        //#                     Figure 5: Example 1-RTT Handshake
        //
        // The application is allowed to send and receive 1-RTT data once the
        // handshake is complete so update the connection state and prepare
        // to hand it over to the application.
        if matches!(self.state, ConnectionState::Handshaking)
            && self.space_manager.is_handshake_complete()
        {
            // Move into the HandshakeCompleted state. This will signal the
            // necessary interest to hand over the connection to the application.
            self.accept_state = AcceptState::HandshakeCompleted;
            // Move the connection into the active state.
            self.state = ConnectionState::Active;

            // Cancel the max handshake duration timer as the handshake has completed in time
            self.timers.max_handshake_duration_timer.cancel();

            // We don't expect any further initial packets on this connection, so start
            // a timer to remove the mapping from the initial ID to the internal connection ID
            // to give time for any delayed initial packets to arrive.
            if Config::ENDPOINT_TYPE.is_server() {
                self.timers
                    .initial_id_expiration_timer
                    .set(timestamp + 3 * self.current_pto())
            }
        }

        Ok(())
    }

    /// Returns the idle timeout based on transport parameters of both peers
    fn get_idle_timer_duration(&self) -> Option<Duration> {
        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.1
        //# Each endpoint advertises a max_idle_timeout, but the effective value
        //# at an endpoint is computed as the minimum of the two advertised
        //# values (or the sole advertised value, if only one endpoint advertises
        //# a non-zero value).  By announcing a max_idle_timeout, an endpoint
        //# commits to initiating an immediate close (Section 10.2) if it
        //# abandons the connection prior to the effective value.

        let mut duration = self.limits.max_idle_timeout()?.as_millis() as u64;

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.1
        //# To avoid excessively small idle timeout periods, endpoints MUST
        //# increase the idle timeout period to be at least three times the
        //# current Probe Timeout (PTO).  This allows for multiple PTOs to
        //# expire, and therefore multiple probes to be sent and lost, prior to
        //# idle timeout.
        duration = duration.max(3 * self.current_pto().as_millis() as u64);

        Some(Duration::from_millis(duration))
    }

    fn on_processed_packet(
        &mut self,
        packet: &ProcessedPacket,
        subscriber: &mut Config::EventSubscriber,
    ) -> Result<(), connection::Error> {
        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.1
        //# An endpoint restarts its idle timer when a packet from its peer is
        //# received and processed successfully.
        if let Some(duration) = self.get_idle_timer_duration() {
            self.timers
                .peer_idle_timer
                .set(packet.datagram.timestamp + duration);
            self.timers.reset_peer_idle_timer_on_send = true;
        }

        let mut publisher = self
            .event_context
            .publisher(packet.datagram.timestamp, subscriber);

        if packet.bytes_progressed > 0 {
            publisher.on_rx_stream_progress(RxStreamProgress {
                bytes: packet.bytes_progressed,
            })
        }

        if self.space_manager.handshake().is_some() && self.space_manager.is_handshake_confirmed() {
            //= https://www.rfc-editor.org/rfc/rfc9001#section-4.9.2
            //# An endpoint MUST discard its handshake keys when the TLS handshake is
            //# confirmed (Section 4.1.2).
            self.space_manager
                .discard_handshake(&mut self.path_manager, &mut publisher);
        }

        // check to see if we're flushing and should now close the connection
        if self.poll_flush().is_ready() {
            self.error?;
        }

        Ok(())
    }

    fn on_ack_eliciting_packet_sent(&mut self, timestamp: Timestamp) {
        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.1
        //# An endpoint also restarts its
        //# idle timer when sending an ack-eliciting packet if no other ack-
        //# eliciting packets have been sent since last receiving and processing
        //# a packet.

        // reset the value back to `false` after reading it
        if core::mem::take(&mut self.timers.reset_peer_idle_timer_on_send) {
            if let Some(duration) = self.get_idle_timer_duration() {
                self.timers.peer_idle_timer.set(timestamp + duration);
            }
        }
    }

    fn current_pto(&self) -> Duration {
        // Return the base PTO period without jitter
        // This is used for idle timeout calculations and other non-timer purposes
        self.path_manager
            .active_path()
            // Incorporate `max_ack_delay` into the timeout
            .pto_period(PacketNumberSpace::ApplicationData)
    }

    /// Send path validation frames for the non-active path.
    ///
    /// Since non-probing frames can only be sent on the active path, a separate
    /// transmission context with Mode::PathValidationOnly is used to send on
    /// other paths.
    fn path_validation_only_transmission<'a, Tx: tx::Queue<Handle = Config::PathHandle>>(
        &mut self,
        queue: &mut Tx,
        timestamp: Timestamp,
        outcome: &'a mut transmission::Outcome,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &'a mut Config::PacketInterceptor,
    ) -> usize {
        let mut count = 0;
        let mut pending_paths = self.path_manager.paths_pending_validation();
        while let Some((path_id, path_manager)) = pending_paths.next_path() {
            // It is more efficient to coalesce path validation and other
            // frames for the active path so we skip PathValidationOnly
            // and handle transmission for the active path separately.
            if path_id == path_manager.active_path_id()
                || !path_manager[path_id].can_transmit(timestamp)
            {
                continue;
            }

            let transmission_mode = transmission::Mode::PathValidationOnly;
            let ecn = path_manager[path_id]
                .ecn_controller
                .ecn(transmission_mode, timestamp);

            if queue
                .push(ConnectionTransmission {
                    context: ConnectionTransmissionContext {
                        quic_version: self.event_context.quic_version,
                        timestamp,
                        path_id,
                        path_manager,
                        local_id_registry: &mut self.local_id_registry,
                        outcome,
                        min_packet_len: None,
                        ecn,
                        transmission_mode,
                        random_generator,
                        publisher: &mut self.event_context.publisher(timestamp, subscriber),
                        packet_interceptor,
                    },
                    space_manager: &mut self.space_manager,
                    ack_only: false,
                })
                .is_ok()
            {
                count += 1;
            }
        }

        count
    }

    fn on_supervisor_timeout(
        &mut self,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        supervisor_context: &supervisor::Context,
    ) -> Result<(), connection::Error> {
        let meta = event::builder::ConnectionMeta {
            endpoint_type: Config::ENDPOINT_TYPE,
            id: self.event_context.internal_connection_id.into(),
            timestamp,
        }
        .into_event();

        //= https://www.rfc-editor.org/rfc/rfc9000#section-21.6
        //# QUIC deployments SHOULD provide mitigations for the Slowloris
        //# attacks, such as increasing the maximum number of clients the server
        //# will allow, limiting the number of connections a single IP address is
        //# allowed to make, imposing restrictions on the minimum transfer speed
        //# a connection is allowed to have, and restricting the length of time
        //# an endpoint is allowed to stay connected.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-21.9
        //# While there are legitimate uses for all messages, implementations
        //# SHOULD track cost of processing relative to progress and treat
        //# excessive quantities of any non-productive packets as indicative of
        //# an attack.  Endpoints MAY respond to this condition with a connection
        //# error or by dropping packets.

        // Applications may implement the `on_supervisor_timeout` trait function to
        // close the connection based on data in the supervisor context and in the
        // connection and endpoint events.
        match subscriber.on_supervisor_timeout(
            &mut self.event_context.context,
            &meta,
            supervisor_context,
        ) {
            supervisor::Outcome::Continue => {}
            supervisor::Outcome::Close { error_code } => {
                return Err(connection::Error::application(error_code))
            }
            supervisor::Outcome::ImmediateClose { reason } => {
                return Err(connection::Error::immediate_close(reason))
            }
            _ => {
                unreachable!()
            }
        }

        if let Some(duration) = subscriber.supervisor_timeout(
            &mut self.event_context.context,
            &meta,
            supervisor_context,
        ) {
            self.timers.supervisor_timer.set(timestamp + duration);
        }

        Ok(())
    }

    /// Polls for the connection to flush all of the outstanding streams
    ///
    /// Once all of the streams are finished, `Poll::Ready` will be returned
    fn poll_flush(&mut self) -> Poll<()> {
        if matches!(self.state, ConnectionState::Flushing) {
            let is_finished = if let Some((space, _)) = self.space_manager.application_mut() {
                space
                    .stream_manager
                    .flush(transport::Error::NO_ERROR.into())
                    .is_ready()
            } else {
                debug_assert!(
                    false,
                    "connection should only be flushing with application space"
                );
                true
            };

            if is_finished {
                self.open_registry = None;
                self.error = Err(transport::Error::NO_ERROR.into());
                return Poll::Ready(());
            }
        }

        Poll::Pending
    }
}

impl<Config: endpoint::Config> connection::Trait for ConnectionImpl<Config> {
    /// Static configuration of a connection
    type Config = Config;

    fn is_handshaking(&self) -> bool {
        self.accept_state == AcceptState::Handshaking
    }

    fn is_accepted(&self) -> bool {
        self.accept_state == AcceptState::Active
    }

    /// Creates a new `Connection` instance with the given configuration
    fn new(parameters: ConnectionParameters<Self::Config>) -> Result<Self, connection::Error> {
        let mut event_context = EventContext {
            context: parameters.event_context,
            internal_connection_id: parameters.internal_connection_id,
            quic_version: parameters.quic_version,
        };

        let rtt_estimator = RttEstimator::new(parameters.limits.initial_round_trip_time());
        // Assume clients validate the server's address implicitly.
        let peer_validated = Self::Config::ENDPOINT_TYPE.is_server();
        // The path manager always starts with a single path containing the known peer and local
        // connection ids.
        let initial_path = path::Path::new(
            parameters.path_handle,
            parameters.peer_connection_id,
            parameters.local_connection_id,
            rtt_estimator,
            parameters.congestion_controller,
            peer_validated,
            parameters.mtu_config,
            parameters.limits.anti_amplification_multiplier(),
            parameters.limits.pto_jitter_percentage(),
        );

        let path_manager = path::Manager::new(initial_path, parameters.peer_id_registry);

        let mut publisher =
            event_context.publisher(parameters.timestamp, parameters.event_subscriber);

        publisher.on_connection_started(event::builder::ConnectionStarted {
            path: event::builder::Path {
                local_addr: parameters.path_handle.local_address().into_event(),
                local_cid: parameters.local_connection_id.into_event(),
                remote_addr: parameters.path_handle.remote_address().into_event(),
                remote_cid: parameters.peer_connection_id.into_event(),
                id: path_manager.active_path_id().into_event(),
                is_active: true,
            },
        });

        publisher.on_mtu_updated(event::builder::MtuUpdated {
            path_id: path_manager.active_path_id().into_event(),
            mtu: path_manager
                .active_path()
                .mtu_controller
                .max_datagram_size() as u16,
            cause: MtuUpdatedCause::NewPath,
            search_complete: path_manager
                .active_path()
                .mtu_controller
                .is_search_completed(),
        });

        let wakeup_handle = Arc::from(parameters.wakeup_handle);
        let waker = Waker::from(wakeup_handle.clone());
        let mut connection = Self {
            local_id_registry: parameters.local_id_registry,
            open_registry: parameters.open_registry,
            timers: Default::default(),
            accept_state: AcceptState::Handshaking,
            state: ConnectionState::Handshaking,
            path_manager,
            limits: parameters.limits,
            error: Ok(()),
            close_sender: CloseSender::default(),
            space_manager: parameters.space_manager,
            wakeup_handle,
            waker,
            event_context,
            packet_buffer: Vec::new(),
            stored_packet_type: None,
            first_buffered_at: None,
        };

        if Config::ENDPOINT_TYPE.is_client() {
            if let Err(error) = connection.update_crypto_state(
                parameters.timestamp,
                parameters.event_subscriber,
                parameters.datagram_endpoint,
                parameters.dc_endpoint,
                parameters.limits_endpoint,
                parameters.random_generator,
                parameters.interceptor_endpoint,
                parameters.connection_id_validator,
            ) {
                connection.with_event_publisher(
                    parameters.timestamp,
                    None,
                    parameters.event_subscriber,
                    |publisher, _path| {
                        use s2n_quic_core::event::{
                            builder::ConnectionClosed, ConnectionPublisher,
                        };
                        publisher.on_connection_closed(ConnectionClosed { error });
                    },
                );
                return Err(error);
            }
        }

        let meta = event::builder::ConnectionMeta {
            endpoint_type: Config::ENDPOINT_TYPE,
            id: connection.internal_connection_id().into(),
            timestamp: parameters.timestamp,
        };

        if let Some(duration) = parameters.event_subscriber.supervisor_timeout(
            &mut connection.event_context.context,
            &meta.into_event(),
            parameters.supervisor_context,
        ) {
            connection
                .timers
                .supervisor_timer
                .set(parameters.timestamp + duration);
        }

        connection
            .timers
            .max_handshake_duration_timer
            .set(parameters.timestamp + connection.limits.max_handshake_duration());

        Ok(connection)
    }

    /// Returns the Connections internal ID
    fn internal_connection_id(&self) -> InternalConnectionId {
        self.event_context.internal_connection_id
    }

    /// Returns the QUIC version selected for the current connection
    fn quic_version(&self) -> u32 {
        self.event_context.quic_version
    }

    /// Initiates closing the connection as described in
    /// https://www.rfc-editor.org/rfc/rfc9000#section-10
    fn close(
        &mut self,
        error: connection::Error,
        close_formatter: &Config::ConnectionCloseFormatter,
        packet_buffer: &mut endpoint::PacketBuffer,
        random_generator: &mut Config::RandomGenerator,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
    ) {
        match self.state {
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Finished => {
                // The connection is already closing
                return;
            }
            ConnectionState::Handshaking | ConnectionState::Active | ConnectionState::Flushing => {}
        }

        let mut publisher = self.event_context.publisher(timestamp, subscriber);

        if let Some((space, _)) = self.space_manager.application_mut() {
            let closed_without_error = matches!(error, connection::Error::Closed { .. });
            let peer_initiated = matches!(
                error,
                connection::Error::Closed { initiator, .. } if initiator.is_remote()
            );
            space
                .dc_manager
                .on_close(closed_without_error, peer_initiated, &mut publisher);
        }

        publisher.on_connection_closed(event::builder::ConnectionClosed { error });

        // We don't need any timers anymore
        self.timers.cancel();
        // Update the connection state based on the type of error
        self.state = error.into();
        self.error = Err(error);

        // Disable access to the connection from concurrent open attempts.
        self.open_registry = None;

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.3
        //# An endpoint that wishes to communicate a fatal
        //# connection error MUST use a CONNECTION_CLOSE frame if it is able.

        let remote_address = self.path_manager.active_path().remote_address();
        let close_context = s2n_quic_core::connection::close::Context::new(&remote_address);
        let active_path_id = self.path_manager.active_path_id();

        if let Some((early_connection_close, connection_close)) =
            s2n_quic_core::connection::error::as_frame(error, close_formatter, &close_context)
        {
            let mut outcome = transmission::Outcome::default();
            let mut context = transmission_context!(
                self,
                &mut outcome,
                active_path_id,
                timestamp,
                transmission::Mode::Normal,
                random_generator,
                subscriber,
                packet_interceptor,
            );

            if let Some(packet) = self.space_manager.on_transmit_close(
                &early_connection_close,
                &connection_close,
                &mut context,
                packet_buffer,
            ) {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2
                //# The closing and draining connection states exist to ensure that
                //# connections close cleanly and that delayed or reordered packets are
                //# properly discarded.  These states SHOULD persist for at least three
                //# times the current PTO interval as defined in [QUIC-RECOVERY].
                let timeout = 3 * self.current_pto();

                self.close_sender.close(packet, timeout, timestamp);
            } else if cfg!(debug_assertions) {
                panic!("missing packet spaces before sending connection close frame");
            }
        }

        if self.close_sender.has_transmission_interest() {
            debug_assert_eq!(
                self.state,
                ConnectionState::Closing,
                "Closing state expected with transmission interest"
            );
            self.state = ConnectionState::Closing;
        } else if !matches!(
            self.state,
            ConnectionState::Draining | ConnectionState::Finished
        ) {
            debug_assert!(
                false,
                "Draining or Finished state expected without transmission interest; got {:?}",
                self.state,
            );
            self.state = ConnectionState::Finished;
        }

        // Notify the datagram manager that the connection has closed
        if let Some((space, _)) = self.space_manager.application_mut() {
            space.datagram_manager.sender.on_connection_error(error);
            space.datagram_manager.receiver.on_connection_error(error);
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
        //# In the closing state, an endpoint retains only enough information to
        //# generate a packet containing a CONNECTION_CLOSE frame and to identify
        //# packets as belonging to the connection.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
        //# An endpoint's selected connection ID and the QUIC version are
        //# sufficient information to identify packets for a closing connection;
        //# the endpoint MAY discard all other connection state.
        let mut publisher = self.event_context.publisher(timestamp, subscriber);
        self.space_manager.close(
            error,
            &mut self.path_manager,
            random_generator,
            timestamp,
            &mut publisher,
        );
    }

    /// Generates and registers new connection IDs using the given `ConnectionIdFormat`
    fn on_new_connection_id(
        &mut self,
        connection_id_format: &mut Config::ConnectionIdFormat,
        stateless_reset_token_generator: &mut Config::StatelessResetTokenGenerator,
        timestamp: Timestamp,
    ) -> Result<(), LocalIdRegistrationError> {
        match self.local_id_registry.connection_id_interest() {
            Interest::New(mut count) => {
                let remote_address = self.path_manager.active_path().remote_address();
                let connection_info = ConnectionInfo::new(&remote_address);

                while count > 0 {
                    let id = connection_id_format.generate(&connection_info);
                    let expiration = connection_id_format
                        .lifetime()
                        .map(|duration| timestamp + duration);
                    let stateless_reset_token =
                        stateless_reset_token_generator.generate(id.as_bytes());
                    self.local_id_registry.register_connection_id(
                        &id,
                        expiration,
                        stateless_reset_token,
                    )?;
                    count -= 1;
                }
                Ok(())
            }
            Interest::None => Ok(()),
        }
    }

    /// Queries the connection for outgoing packets
    fn on_transmit<Tx: tx::Queue<Handle = Config::PathHandle>>(
        &mut self,
        queue: &mut Tx,
        random_generator: &mut Config::RandomGenerator,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
    ) -> Result<(), ConnectionOnTransmitError> {
        let mut count = 0;

        debug_assert!(
            !self.path_manager.is_amplification_limited(),
            "connection should not express transmission interest if amplification limited"
        );

        match self.state {
            ConnectionState::Handshaking | ConnectionState::Active | ConnectionState::Flushing => {
                let mut outcome = transmission::Outcome::default();
                let path_id = self.path_manager.active_path_id();

                // Send an MTU probe if necessary and the handshake has been confirmed
                // MTU probes are prioritized over other data so they are not blocked by the
                // congestion controller, as they are critical to achieving maximum throughput.
                if self.state == ConnectionState::Active
                    && self.path_manager.active_path().can_transmit(timestamp)
                    && self.space_manager.is_handshake_confirmed()
                    && self
                        .path_manager
                        .active_path()
                        .mtu_controller
                        .probe_needed()
                    && queue
                        .push(ConnectionTransmission {
                            context: transmission_context!(
                                self,
                                &mut outcome,
                                path_id,
                                timestamp,
                                transmission::Mode::MtuProbing,
                                random_generator,
                                subscriber,
                                packet_interceptor,
                            ),
                            space_manager: &mut self.space_manager,
                            ack_only: false,
                        })
                        .is_ok()
                {
                    count += 1;
                }

                // Send all other data for the active path
                while self.path_manager.active_path().can_transmit(timestamp)
                    && queue
                        .push(ConnectionTransmission {
                            context: transmission_context!(
                                self,
                                &mut outcome,
                                path_id,
                                timestamp,
                                transmission::Mode::Normal,
                                random_generator,
                                subscriber,
                                packet_interceptor,
                            ),
                            space_manager: &mut self.space_manager,
                            ack_only: false,
                        })
                        .is_ok()
                {
                    count += 1;
                }

                //= https://www.rfc-editor.org/rfc/rfc9002#section-7.7
                //# To avoid delaying their delivery to the peer, packets
                //# containing only ACK frames SHOULD therefore not be paced.
                let active_path = self.path_manager.active_path();
                if !active_path.can_transmit(timestamp)
                    && !active_path.at_amplification_limit()
                    && self.space_manager.requires_ack()
                    && queue
                        .push(ConnectionTransmission {
                            context: transmission_context!(
                                self,
                                &mut outcome,
                                path_id,
                                timestamp,
                                transmission::Mode::Normal,
                                random_generator,
                                subscriber,
                                packet_interceptor,
                            ),
                            space_manager: &mut self.space_manager,
                            ack_only: true,
                        })
                        .is_ok()
                {
                    count += 1;
                }

                if outcome.ack_elicitation.is_ack_eliciting() {
                    self.on_ack_eliciting_packet_sent(timestamp);
                }

                if let Some(edt) = self
                    .path_manager
                    .active_path()
                    .congestion_controller
                    .earliest_departure_time()
                {
                    if !edt.has_elapsed(timestamp) {
                        // We can't transmit more until a future time, so arm the pacing
                        // timer to pause transmission until the earliest departure time.

                        //= https://www.rfc-editor.org/rfc/rfc9002#section-7.7
                        //# A sender SHOULD pace sending of all in-flight packets based on input
                        //# from the congestion controller.

                        //= https://www.rfc-editor.org/rfc/rfc9002#section-7.7
                        //# Senders MUST either use pacing or limit such bursts.
                        self.timers.pacing_timer.set(edt);
                    }
                }

                let meta = event::builder::ConnectionMeta {
                    endpoint_type: Config::ENDPOINT_TYPE,
                    id: self.internal_connection_id().into(),
                    timestamp,
                };
                let path_id = self.path_manager.active_path_id().as_u8();
                let path = self.path_manager.active_path();
                subscriber.on_recovery_metrics(
                    &mut self.event_context.context,
                    &meta.into_event(),
                    &recovery_event!(path_id, path).into_event(),
                );

                // PathValidationOnly handles transmission on non-active paths. Transmission
                // on the active path should be handled prior to this.
                count += self.path_validation_only_transmission(
                    queue,
                    timestamp,
                    &mut outcome,
                    random_generator,
                    subscriber,
                    packet_interceptor,
                );

                // If anything was transmitted, notify the space manager
                // that a burst of packets has completed transmission
                if count > 0 {
                    self.space_manager.on_transmit_burst_complete(
                        self.path_manager.active_path(),
                        random_generator,
                        timestamp,
                    );
                }

                let mut publisher = self.event_context.publisher(timestamp, subscriber);
                if outcome.bytes_progressed > 0 {
                    publisher.on_tx_stream_progress(TxStreamProgress {
                        bytes: outcome.bytes_progressed,
                    })
                }

                // check to see if we are flushing and should close
                if self.poll_flush().is_ready() {
                    // trigger a wake up so we can close
                    self.wakeup_handle.wakeup();
                }
            }
            ConnectionState::Closing => {
                let mut publisher = self.event_context.publisher(timestamp, subscriber);
                let path = self.path_manager.active_path_mut();

                if queue
                    .push(
                        self.close_sender
                            .transmission(path, timestamp, &mut publisher),
                    )
                    .is_ok()
                {
                    count += 1;
                }
            }
            ConnectionState::Draining | ConnectionState::Finished => {
                // We are not allowed to send any data in this states
            }
        }

        if count == 0 {
            Err(ConnectionOnTransmitError::NoDatagram)
        } else {
            Ok(())
        }
    }

    /// Handles all timeouts on the `Connection`.
    ///
    /// `timestamp` passes the current time.
    fn on_timeout(
        &mut self,
        connection_id_mapper: &mut ConnectionIdMapper,
        timestamp: Timestamp,
        supervisor_context: &supervisor::Context,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
    ) -> Result<(), connection::Error> {
        if self.close_sender.on_timeout(timestamp).is_ready() {
            //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2
            //# Once its closing or draining state ends, an endpoint SHOULD discard
            //# all connection state.
            self.state = ConnectionState::Finished;
        }

        // Poll the pacing timer to cancel it if it is ready and unblock transmission interest
        let _ = self.timers.pacing_timer.poll_expiration(timestamp);

        if self
            .timers
            .initial_id_expiration_timer
            .poll_expiration(timestamp)
            .is_ready()
        {
            connection_id_mapper.remove_initial_id(&self.event_context.internal_connection_id);
        }

        let mut publisher = self.event_context.publisher(timestamp, subscriber);

        let amplification_outcome =
            self.path_manager
                .on_timeout(timestamp, random_generator, &mut publisher)?;
        if amplification_outcome.is_active_path_unblocked() {
            self.space_manager.on_amplification_unblocked(
                &self.path_manager,
                random_generator,
                timestamp,
            );
        }
        self.local_id_registry.on_timeout(timestamp);
        self.space_manager.on_timeout(
            &mut self.local_id_registry,
            &mut self.path_manager,
            random_generator,
            timestamp,
            &mut publisher,
        )?;

        if self
            .timers
            .max_handshake_duration_timer
            .poll_expiration(timestamp)
            .is_ready()
        {
            debug_assert_eq!(ConnectionState::Handshaking, self.state);
            return Err(connection::Error::max_handshake_duration_exceeded(
                self.limits.max_handshake_duration(),
            ));
        }

        if self
            .timers
            .peer_idle_timer
            .poll_expiration(timestamp)
            .is_ready()
        {
            return Err(connection::Error::idle_timer_expired());
        }

        if self
            .timers
            .supervisor_timer
            .poll_expiration(timestamp)
            .is_ready()
        {
            self.on_supervisor_timeout(timestamp, subscriber, supervisor_context)?;
        }

        // check to see if we're flushing the connection
        if self.poll_flush().is_ready() {
            return self.error;
        }

        // TODO: enable this check once all of the component timers are fixed
        /*
        if cfg!(debug_assertions) {
            use timer::Provider;

            // make sure that all of the components have been updated and no longer expire
            // with the current timestamp

            (&self, &shared_state).for_each_timer(|timer| {
                assert!(
                    !timer.is_expired(timestamp),
                    "timer has not been reset on timeout; now: {}, timer: {:?}",
                    timestamp,
                    timer,
                );
                Ok(())
            });
        }
        */

        Ok(())
    }

    /// Handles all external wakeups on the [`Connection`].
    fn on_wakeup(
        &mut self,
        timestamp: Timestamp,
        subscriber: &mut Config::EventSubscriber,
        datagram: &mut Config::DatagramEndpoint,
        dc: &mut Config::DcEndpoint,
        conn_limits: &mut Config::ConnectionLimits,
        random_generator: &mut Config::RandomGenerator,
        packet_interceptor: &mut Config::PacketInterceptor,
        connection_id_validator: &mut Config::ConnectionIdFormat,
    ) -> Result<(), connection::Error> {
        // reset the queued state first so that new wakeup request are not missed
        self.wakeup_handle.wakeup_handled();

        // check if crypto progress can be made
        self.update_crypto_state(
            timestamp,
            subscriber,
            datagram,
            dc,
            conn_limits,
            random_generator,
            packet_interceptor,
            connection_id_validator,
        )?;

        if self.space_manager.handshake().is_some() && self.space_manager.is_handshake_confirmed() {
            let mut publisher = self.event_context.publisher(timestamp, subscriber);

            //= https://www.rfc-editor.org/rfc/rfc9001#section-4.9.2
            //# An endpoint MUST discard its handshake keys when the TLS handshake is
            //# confirmed (Section 4.1.2).
            self.space_manager
                .discard_handshake(&mut self.path_manager, &mut publisher);
        }

        // return an error if the application set one
        self.error?;

        Ok(())
    }

    // Packet handling
    fn on_datagram_received(
        &mut self,
        path_handle: &Config::PathHandle,
        datagram: &DatagramInfo,
        congestion_controller_endpoint: &mut Config::CongestionControllerEndpoint,
        path_migration: &mut Config::PathMigrationValidator,
        mtu: &mut mtu::Manager<Config::Mtu>,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
    ) -> Result<path::Id, DatagramDropReason> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        //= https://www.rfc-editor.org/rfc/rfc9000#section-9
        //# The design of QUIC relies on endpoints retaining a stable address
        //# for the duration of the handshake.  An endpoint MUST NOT initiate
        //# connection migration before the handshake is confirmed, as defined
        //# in section 4.1.2 of [QUIC-TLS].

        //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
        //# An endpoint in the closing state MUST either discard
        //# packets received from an unvalidated address or limit the cumulative
        //# size of packets it sends to an unvalidated address to three times the
        //# size of packets it receives from that address.
        let handshake_confirmed = self.space_manager.is_handshake_confirmed();

        let (id, amplification_outcome) = self.path_manager.on_datagram_received(
            path_handle,
            datagram,
            handshake_confirmed,
            congestion_controller_endpoint,
            path_migration,
            mtu,
            &self.limits,
            &mut publisher,
        )?;

        publisher.on_datagram_received(event::builder::DatagramReceived {
            len: datagram.payload_len as u16,
        });

        if amplification_outcome.is_active_path_unblocked() {
            //= https://www.rfc-editor.org/rfc/rfc9002#appendix-A.6
            //# When a server is blocked by anti-amplification limits, receiving a
            //# datagram unblocks it, even if none of the packets in the datagram are
            //# successfully processed.  In such a case, the PTO timer will need to
            //# be re-armed.
            self.space_manager.on_amplification_unblocked(
                &self.path_manager,
                random_generator,
                datagram.timestamp,
            );
        }

        if matches!(self.state, ConnectionState::Closing) {
            //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.1
            //# An endpoint in the closing
            //# state sends a packet containing a CONNECTION_CLOSE frame in response
            //# to any incoming packet that it attributes to the connection.

            // The connection is in the closing state so notify the close sender
            // that it may need to retransmit the close frame
            if id == self.path_manager.active_path_id() {
                let rtt = self.path_manager[id].rtt_estimator.latest_rtt();
                self.close_sender
                    .on_datagram_received(rtt, datagram.timestamp);
            }
        }

        Ok(id)
    }

    /// Is called when a initial packet had been received
    fn handle_initial_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        packet: ProtectedInitial,
        packet_len: usize,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
        datagram_endpoint: &mut Config::DatagramEndpoint,
        dc_endpoint: &mut Config::DcEndpoint,
        connection_limits_endpoint: &mut Config::ConnectionLimits,
        connection_id_format: &Config::ConnectionIdFormat,
    ) -> Result<(), ProcessingError> {
        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
        //= type=TODO
        //# Once a
        //# client has received a valid Initial packet from the server, it MUST
        //# discard any subsequent packet it receives on that connection with a
        //# different Source Connection ID.
        //
        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
        //= type=TODO
        //# Any further changes to the Destination Connection ID are only
        //# permitted if the values are taken from NEW_CONNECTION_ID frames; if
        //# subsequent Initial packets include a different Source Connection ID,
        //# they MUST be discarded.

        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        if let Some((space, _status)) = self.space_manager.initial_mut() {
            debug_assert!(
                !matches!(self.state, ConnectionState::Closing),
                "The packet space should be discarded as soon as the Closing state is entered"
            );
            let packet = space.validate_and_decrypt_packet(
                packet,
                path_id,
                &self.path_manager[path_id],
                &mut publisher,
            )?;

            publisher.on_packet_received(event::builder::PacketReceived {
                packet_header: event::builder::PacketHeader::new(
                    packet.packet_number,
                    packet.version,
                ),
                packet_len,
            });

            self.handle_cleartext_initial_packet(
                datagram,
                path_id,
                packet,
                random_generator,
                subscriber,
                packet_interceptor,
                datagram_endpoint,
                dc_endpoint,
                connection_limits_endpoint,
                connection_id_format,
            )?;
        } else {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::PacketSpaceDoesNotExist {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::Initial,
                },
            });
        }

        Ok(())
    }

    /// Is called when an unprotected initial packet had been received
    fn handle_cleartext_initial_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        packet: CleartextInitial,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
        datagram_endpoint: &mut Config::DatagramEndpoint,
        dc_endpoint: &mut Config::DcEndpoint,
        connection_limits_endpoint: &mut Config::ConnectionLimits,
        connection_id_format: &Config::ConnectionIdFormat,
    ) -> Result<(), ProcessingError> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);
        if let Some((space, handshake_status)) = self.space_manager.initial_mut() {
            debug_assert!(
                !matches!(self.state, ConnectionState::Closing),
                "The packet space should be discarded as soon as the Closing state is entered"
            );

            //= https://www.rfc-editor.org/rfc/rfc9000#section-14.1
            //# A server MUST discard an Initial packet that is carried
            //# in a UDP datagram with a payload that is smaller than the
            //# smallest allowed maximum datagram size of 1200 bytes.
            if Config::ENDPOINT_TYPE.is_server() && datagram.payload_len < 1200 {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-14.1
                //= type=exception
                //= reason=A client may coalesce packets in a single datagram, which could be unintentionally split on path
                //# A server MAY also immediately close the connection by
                //# sending a CONNECTION_CLOSE frame with an error code of
                //# PROTOCOL_VIOLATION; see Section 10.2.3.
                let path = &self.path_manager[path_id];
                publisher.on_packet_dropped(event::builder::PacketDropped {
                    reason: event::builder::PacketDropReason::UndersizedInitialPacket {
                        path: path_event!(path, path_id),
                    },
                });

                return Err(ProcessingError::Other);
            }

            //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2
            //= type=TODO
            //= tracking-issue=336
            //# Invalid packets that lack strong integrity protection, such as
            //# Initial, Retry, or Version Negotiation, MAY be discarded.

            //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1.2
            //= type=TODO
            //= tracking-issue=385
            //# This token MUST be repeated by the client in all
            //# Initial packets it sends for that connection after it receives the
            //# Retry packet.
            // This can be checked on the server side by setting a value in the connection if a
            // token is received in the first Initial Packet. If that value is set, it should be
            // verified in all subsequent packets.

            let processed_packet = space.handle_cleartext_payload(
                packet.packet_number,
                packet.payload,
                datagram,
                path_id,
                &mut self.path_manager,
                handshake_status,
                &mut self.local_id_registry,
                random_generator,
                &mut publisher,
                packet_interceptor,
            )?;

            // try to move the crypto state machine forward
            self.update_crypto_state(
                datagram.timestamp,
                subscriber,
                datagram_endpoint,
                dc_endpoint,
                connection_limits_endpoint,
                random_generator,
                packet_interceptor,
                connection_id_format,
            )?;

            // notify the connection a packet was processed
            self.on_processed_packet(&processed_packet, subscriber)?;
        } else {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::PacketSpaceDoesNotExist {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::Initial,
                },
            });
        }

        Ok(())
    }

    /// Is called when a handshake packet had been received
    fn handle_handshake_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        packet: ProtectedHandshake,
        packet_len: usize,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
        datagram_endpoint: &mut Config::DatagramEndpoint,
        dc_endpoint: &mut Config::DcEndpoint,
        connection_limits_endpoint: &mut Config::ConnectionLimits,
        connection_id_validator: &Config::ConnectionIdFormat,
    ) -> Result<(), ProcessingError> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.1
        //= type=TODO
        //= tracking-issue=337
        //# The client MAY drop these packets, or it MAY buffer them in
        //# anticipation of later packets that allow it to compute the key.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
        //= type=TODO
        //= tracking-issue=340
        //# Clients are not able to send Handshake packets prior to
        //# receiving a server response, so servers SHOULD ignore any such
        //# packets.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-21.2
        //# Except for Initial and Stateless Resets, an endpoint only accepts
        //# packets that include a Destination Connection ID field that matches
        //# a value the endpoint previously chose.
        if datagram
            .destination_connection_id_classification
            .is_initial()
        {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::InitialConnectionIdInvalidSpace {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::Handshake,
                },
            });
            return Err(ProcessingError::Other);
        }

        if let Some((space, handshake_status)) = self.space_manager.handshake_mut() {
            debug_assert!(
                !matches!(self.state, ConnectionState::Closing),
                "The packet space should be discarded as soon as the Closing state is entered"
            );
            let packet = space.validate_and_decrypt_packet(
                packet,
                path_id,
                &self.path_manager[path_id],
                &mut publisher,
            )?;

            publisher.on_packet_received(event::builder::PacketReceived {
                packet_header: event::builder::PacketHeader::new(
                    packet.packet_number,
                    packet.version,
                ),
                packet_len,
            });

            let processed_packet = space.handle_cleartext_payload(
                packet.packet_number,
                packet.payload,
                datagram,
                path_id,
                &mut self.path_manager,
                handshake_status,
                &mut self.local_id_registry,
                random_generator,
                &mut publisher,
                packet_interceptor,
            )?;

            if Self::Config::ENDPOINT_TYPE.is_server() {
                //= https://www.rfc-editor.org/rfc/rfc9001#section-4.9.1
                //# a server MUST discard Initial keys when it first
                //# successfully processes a Handshake packet.
                self.space_manager.discard_initial(
                    &mut self.path_manager,
                    random_generator,
                    datagram.timestamp,
                    &mut publisher,
                );
            }

            //= https://www.rfc-editor.org/rfc/rfc9000#section-8.1
            //# Once an endpoint has successfully processed a
            //# Handshake packet from the peer, it can consider the peer address to
            //# have been validated.
            self.path_manager[path_id].on_handshake_packet();

            // try to move the crypto state machine forward
            self.update_crypto_state(
                datagram.timestamp,
                subscriber,
                datagram_endpoint,
                dc_endpoint,
                connection_limits_endpoint,
                random_generator,
                packet_interceptor,
                connection_id_validator,
            )?;

            // notify the connection a packet was processed
            self.on_processed_packet(&processed_packet, subscriber)?;
        } else if (self.stored_packet_type.is_none()
            || self.stored_packet_type == Some(PacketNumberSpace::Handshake))
            && !self.space_manager.is_handshake_confirmed()
        {
            //= https://www.rfc-editor.org/rfc/rfc9001#section-4.1.4
            //# However, a TLS implementation could perform some of its processing
            //# asynchronously.  In particular, the process of validating a
            //# certificate can take some time.  While waiting for TLS processing to
            //# complete, an endpoint SHOULD buffer received packets if they might be
            //# processed using keys that are not yet available.  These packets can
            //# be processed once keys are provided by TLS.  An endpoint SHOULD
            //# continue to respond to packets that can be processed during this
            //# time.

            // https://www.rfc-editor.org/rfc/rfc9000#section-5.2.1
            //# Due to packet reordering or loss, a client might receive packets
            //# for a connection that are encrypted with a key it has not yet computed.
            //# The client MAY drop these packets, or it MAY buffer them in anticipation
            //# of later packets that allow it to compute the key.

            let packet_bytes = packet.get_wire_bytes();
            if packet_bytes.len() + self.packet_buffer.len() <= self.limits.packet_buffer_size() {
                let packet_len = packet_bytes.len();
                self.packet_buffer.extend(packet_bytes);
                self.stored_packet_type = Some(PacketNumberSpace::Handshake);
                if self.first_buffered_at.is_none() {
                    self.first_buffered_at = Some(datagram.timestamp);
                }
                publisher.on_packet_buffered(event::builder::PacketBuffered {
                    packet_type: event::builder::PacketType::Handshake,
                    packet_len,
                    buffer_len: self.packet_buffer.len(),
                });
            } else {
                let path = &self.path_manager[path_id];
                publisher.on_packet_dropped(event::builder::PacketDropped {
                    reason: event::builder::PacketDropReason::PacketBufferOutOfSpace {
                        path: path_event!(path, path_id),
                        packet_type: event::builder::PacketType::Handshake,
                    },
                });
            }
        } else {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::PacketSpaceDoesNotExist {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::Handshake,
                },
            });
        }

        Ok(())
    }

    /// Is called when a short packet had been received
    fn handle_short_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        packet: ProtectedShort,
        packet_len: usize,
        random_generator: &mut Config::RandomGenerator,
        subscriber: &mut Config::EventSubscriber,
        packet_interceptor: &mut Config::PacketInterceptor,
        datagram_endpoint: &mut <Self::Config as endpoint::Config>::DatagramEndpoint,
        dc_endpoint: &mut Config::DcEndpoint,
        limits_endpoint: &mut Config::ConnectionLimits,
    ) -> Result<(), ProcessingError> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        //= https://www.rfc-editor.org/rfc/rfc9000#10.2.1
        //# An endpoint that is closing is not required to process any received frame.
        if matches!(self.state, ConnectionState::Closing) {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::ConnectionClosed {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::OneRtt,
                },
            });
            return Ok(());
        }

        //= https://www.rfc-editor.org/rfc/rfc9001#section-5.7
        //# Endpoints in either role MUST NOT decrypt 1-RTT packets from
        //# their peer prior to completing the handshake.

        //= https://www.rfc-editor.org/rfc/rfc9001#section-5.7
        //# A server MUST NOT process
        //# incoming 1-RTT protected packets before the TLS handshake is
        //# complete.

        //= https://www.rfc-editor.org/rfc/rfc9001#section-5.7
        //# Even if it has 1-RTT secrets, a client MUST NOT
        //# process incoming 1-RTT protected packets before the TLS handshake is
        //# complete.

        if !self.space_manager.is_handshake_complete() {
            if self.stored_packet_type.is_none() {
                //= https://www.rfc-editor.org/rfc/rfc9001#section-4.1.4
                //# However, a TLS implementation could perform some of its processing
                //# asynchronously.  In particular, the process of validating a
                //# certificate can take some time.  While waiting for TLS processing to
                //# complete, an endpoint SHOULD buffer received packets if they might be
                //# processed using keys that are not yet available.  These packets can
                //# be processed once keys are provided by TLS.  An endpoint SHOULD
                //# continue to respond to packets that can be processed during this
                //# time.

                // https://www.rfc-editor.org/rfc/rfc9000#section-5.2.1
                //# Due to packet reordering or loss, a client might receive packets
                //# for a connection that are encrypted with a key it has not yet computed.
                //# The client MAY drop these packets, or it MAY buffer them in anticipation
                //# of later packets that allow it to compute the key.

                let packet_bytes = packet.get_wire_bytes();
                if packet_bytes.len() <= self.limits.packet_buffer_size() {
                    // We only store one packet of application data for now. This is due to the fact that
                    // short packets do not contain a length prefix, therefore, we would have to store additional
                    // length info per packet to properly parse them once the application space is created.
                    let packet_len = packet_bytes.len();
                    self.packet_buffer = packet_bytes;
                    self.stored_packet_type = Some(PacketNumberSpace::ApplicationData);
                    if self.first_buffered_at.is_none() {
                        self.first_buffered_at = Some(datagram.timestamp);
                    }
                    publisher.on_packet_buffered(event::builder::PacketBuffered {
                        packet_type: event::builder::PacketType::OneRtt,
                        packet_len,
                        buffer_len: self.packet_buffer.len(),
                    });
                } else {
                    let path = &self.path_manager[path_id];
                    publisher.on_packet_dropped(event::builder::PacketDropped {
                        reason: event::builder::PacketDropReason::PacketBufferOutOfSpace {
                            path: path_event!(path, path_id),
                            packet_type: event::builder::PacketType::OneRtt,
                        },
                    });
                }
            } else {
                let path = &self.path_manager[path_id];
                publisher.on_packet_dropped(event::builder::PacketDropped {
                    reason: event::builder::PacketDropReason::HandshakeNotComplete {
                        path: path_event!(path, path_id),
                    },
                });
            }

            return Ok(());
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-21.2
        //# Except for Initial and Stateless Resets, an endpoint only accepts
        //# packets that include a Destination Connection ID field that matches
        //# a value the endpoint previously chose.
        if datagram
            .destination_connection_id_classification
            .is_initial()
        {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::InitialConnectionIdInvalidSpace {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::OneRtt,
                },
            });
            return Err(ProcessingError::Other);
        }

        if let Some((space, handshake_status)) = self.space_manager.application_mut() {
            let packet = space.validate_and_decrypt_packet(
                packet,
                datagram,
                path_id,
                &self.path_manager[path_id],
                &mut publisher,
            )?;

            publisher.on_packet_received(event::builder::PacketReceived {
                packet_header: event::builder::PacketHeader::new(
                    packet.packet_number,
                    publisher.quic_version(),
                ),
                packet_len,
            });

            // Connection Ids are issued to the peer after the handshake is
            // confirmed and the handshake space is discarded. Therefore only
            // short packets need to be processed for local_connection_id changes.
            self.path_manager[path_id].on_process_local_connection_id(
                path_id,
                &packet,
                &datagram.destination_connection_id,
                &mut publisher,
            );

            let processed_packet = space.handle_cleartext_payload(
                packet.packet_number,
                packet.payload,
                datagram,
                path_id,
                &mut self.path_manager,
                handshake_status,
                &mut self.local_id_registry,
                random_generator,
                &mut publisher,
                packet_interceptor,
            )?;

            // try to process any post-handshake messages
            if Config::ENDPOINT_TYPE.is_client() && processed_packet.contains_crypto {
                let space_manager = &mut self.space_manager;
                space_manager.post_handshake_crypto(
                    &mut self.path_manager,
                    &mut self.local_id_registry,
                    &mut self.limits,
                    datagram.timestamp,
                    &self.waker,
                    &mut publisher,
                    datagram_endpoint,
                    dc_endpoint,
                    limits_endpoint,
                    random_generator,
                )?;
            }
            // notify the connection a packet was processed
            self.on_processed_packet(&processed_packet, subscriber)?;
        } else {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::PacketSpaceDoesNotExist {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::OneRtt,
                },
            });
        }

        Ok(())
    }

    /// Is called when a version negotiation packet had been received
    fn handle_version_negotiation_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        _packet: ProtectedVersionNegotiation,
        packet_len: usize,
        subscriber: &mut Config::EventSubscriber,
        _packet_interceptor: &mut Config::PacketInterceptor,
    ) -> Result<(), ProcessingError> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        publisher.on_packet_received(event::builder::PacketReceived {
            packet_header: event::builder::PacketHeader::VersionNegotiation {},
            packet_len,
        });
        //= https://www.rfc-editor.org/rfc/rfc9000#section-6.2
        //= type=TODO
        //= feature=Version negotiation handler
        //= tracking-issue=349
        //# A client that supports only this version of QUIC MUST abandon the
        //# current connection attempt if it receives a Version Negotiation
        //# packet, with the following two exceptions.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-6.2
        //= type=TODO
        //= feature=Version negotiation handler
        //= tracking-issue=349
        //# A client MUST discard any
        //# Version Negotiation packet if it has received and successfully
        //# processed any other packet, including an earlier Version Negotiation
        //# packet.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-6.2
        //= type=TODO
        //= feature=Version negotiation handler
        //= tracking-issue=349
        //# A client MUST discard a Version Negotiation packet that
        //# lists the QUIC version selected by the client.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-21.2
        //# Except for Initial and Stateless Resets, an endpoint only accepts
        //# packets that include a Destination Connection ID field that matches
        //# a value the endpoint previously chose.
        if datagram
            .destination_connection_id_classification
            .is_initial()
        {
            let path = &self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::InitialConnectionIdInvalidSpace {
                    path: path_event!(path, path_id),
                    packet_type: event::builder::PacketType::VersionNegotiation,
                },
            });
            return Err(ProcessingError::Other);
        }

        Ok(())
    }

    /// Is called when a zero rtt packet had been received
    fn handle_zero_rtt_packet(
        &mut self,
        datagram: &DatagramInfo,
        _path_id: path::Id,
        _packet: ProtectedZeroRtt,
        packet_len: usize,
        subscriber: &mut Config::EventSubscriber,
        _packet_interceptor: &mut Config::PacketInterceptor,
    ) -> Result<(), ProcessingError> {
        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);

        publisher.on_packet_received(event::builder::PacketReceived {
            packet_header: event::builder::PacketHeader::ZeroRtt {
                // FIXME: replace with PacketHeader::new when we support zero-rtt.
                number: 0,
                version: publisher.quic_version(),
            },
            packet_len,
        });
        //= https://www.rfc-editor.org/rfc/rfc9000#section-5.2.2
        //= type=TODO
        //= tracking-issue=339
        //# If the packet is a 0-RTT packet, the server MAY buffer a limited
        //# number of these packets in anticipation of a late-arriving Initial
        //# packet.

        Ok(())
    }

    /// Is called when a retry packet had been received
    fn handle_retry_packet(
        &mut self,
        datagram: &DatagramInfo,
        path_id: path::Id,
        packet: ProtectedRetry,
        packet_len: usize,
        subscriber: &mut Config::EventSubscriber,
        _packet_interceptor: &mut Config::PacketInterceptor,
    ) -> Result<(), ProcessingError> {
        // Only the client is supposed to receive retry packets
        if Self::Config::ENDPOINT_TYPE.is_server() {
            return Ok(());
        }

        debug_assert!(
            !packet.retry_token.is_empty(),
            "A non-empty token field is verified by the decoder"
        );

        let mut publisher = self.event_context.publisher(datagram.timestamp, subscriber);
        publisher.on_packet_received(event::builder::PacketReceived {
            packet_header: event::builder::PacketHeader::Retry {
                version: publisher.quic_version(),
            },
            packet_len,
        });

        //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.2
        //# A client MUST accept and process at most one Retry packet for each
        //# connection attempt.
        if self.space_manager.retry_cid().is_some() {
            let path = &mut self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::RetryDiscarded {
                    reason: event::builder::RetryDiscardReason::RetryAlreadyProcessed,
                    path: path_event!(path, path_id),
                },
            });
            return Ok(());
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.2
        //# After the client has received and processed an
        //# Initial or Retry packet from the server, it MUST discard any
        //# subsequent Retry packets that it receives.
        if self.path_manager.valid_initial_received() {
            let path = &mut self.path_manager[path_id];
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::RetryDiscarded {
                    reason: event::builder::RetryDiscardReason::InitialAlreadyProcessed,
                    path: path_event!(path, path_id),
                },
            });
            return Ok(());
        }

        //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.1
        //# A client MUST
        //# discard a Retry packet that contains a Source Connection ID field
        //# that is identical to the Destination Connection ID field of its
        //# Initial packet.
        let path = &mut self.path_manager[path_id];
        if packet.source_connection_id() == path.peer_connection_id.as_bytes() {
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::RetryDiscarded {
                    reason: event::builder::RetryDiscardReason::ScidEqualsDcid {
                        cid: packet.source_connection_id(),
                    },
                    path: path_event!(path, path_id),
                },
            });
            return Err(ProcessingError::Other);
        }

        let initial_cid = InitialId::try_from_bytes(path.peer_connection_id.as_ref())
            .expect("initial ID length already validated locally");

        //= https://www.rfc-editor.org/rfc/rfc9001#section-5.8
        //# Retry packets (see Section 17.2.5 of [QUIC-TRANSPORT]) carry a Retry
        //# Integrity Tag that provides two properties: it allows the discarding
        //# of packets that have accidentally been corrupted by the network, and
        //# only an entity that observes an Initial packet can send a valid Retry
        //# packet.

        //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.2
        //# Clients MUST discard Retry packets that have a Retry Integrity Tag
        //# that cannot be validated; see Section 5.8 of [QUIC-TLS].
        if let Err(error) = packet
            .validate::<<<Config::TLSEndpoint as tls::Endpoint>::Session as CryptoSuite>::RetryKey, _, _>(
                &initial_cid,
                |len| vec![0u8; len],
            )
        {
            publisher.on_packet_dropped(event::builder::PacketDropped {
                reason: event::builder::PacketDropReason::RetryDiscarded {
                    reason: event::builder::RetryDiscardReason::InvalidIntegrityTag,
                    path: path_event!(path, path_id),
                },
            });
            return Err(error.into());
        }

        let retry_source_connection_id = PeerId::try_from_bytes(packet.source_connection_id())
            .expect("SCID bytes have been validated");

        //= https://www.rfc-editor.org/rfc/rfc9000#section-17.2.5.1
        //# The client MUST use the value from the Source
        //# Connection ID field of the Retry packet in the Destination Connection
        //# ID field of subsequent packets that it sends.
        //
        //= https://www.rfc-editor.org/rfc/rfc9000#section-7.2
        //# A client MUST change the Destination Connection ID it uses for
        //# sending packets in response to only the first received Initial or
        //# Retry packet.
        path.peer_connection_id = retry_source_connection_id;

        self.space_manager
            .on_retry_packet(retry_source_connection_id);

        if let Some((space, _handshake_status)) = self.space_manager.initial_mut() {
            debug_assert!(
                !matches!(self.state, ConnectionState::Closing),
                "The packet space should be discarded as soon as the Closing state is entered"
            );

            space.on_retry_packet(
                path,
                path_id,
                &retry_source_connection_id,
                packet.retry_token,
                &mut publisher,
            );
        }

        Ok(())
    }

    fn mark_as_accepted(&mut self) {
        debug_assert!(
            self.accept_state == AcceptState::HandshakeCompleted,
            "mark_accepted() should only be called on connections which have finished the handshake");
        self.accept_state = AcceptState::Active;
    }

    fn interests(&self) -> ConnectionInterests {
        use crate::connection::finalization::Provider as _;
        use timer::Provider as _;
        use transmission::interest::Provider as _;

        let mut interests = ConnectionInterests::default();

        if self.accept_state == AcceptState::HandshakeCompleted {
            interests.accept = true;
        }

        match self.state {
            ConnectionState::Active | ConnectionState::Handshaking | ConnectionState::Flushing => {
                let constraint = self.path_manager.transmission_constraint();

                interests.transmission = self.can_transmit(constraint);

                interests.new_connection_id =
                    // Only issue new Connection Ids to the peer when we know they won't be used
                    // for Initial or Handshake packets.
                    // This is important so that Connection Ids can't be linked to the
                    // Application space.
                    self.space_manager.initial().is_none()
                    && self.space_manager.handshake().is_none()
                    && self.local_id_registry.connection_id_interest()
                        != connection::id::Interest::None;
            }
            ConnectionState::Closing => {
                let constraint = self.path_manager.active_path().transmission_constraint();
                interests.closing = true;
                interests.transmission = self.close_sender.can_transmit(constraint);
                interests.finalization = self.close_sender.finalization_status().is_final();
            }
            ConnectionState::Draining | ConnectionState::Finished => {
                //= https://www.rfc-editor.org/rfc/rfc9000#section-10.2.2
                //# While otherwise identical to the closing state, an
                //# endpoint in the draining state MUST NOT send any packets.
                interests.transmission = false;

                // Remove the connection from the endpoint
                interests.finalization = true;
            }
        }

        if interests.finalization {
            // clear all of the other interests if we're finalizing
            interests = ConnectionInterests {
                finalization: true,
                ..Default::default()
            };
        } else {
            interests.timeout = self.next_expiration();
        }

        interests
    }

    // public API methods

    fn poll_stream_request(
        &mut self,
        stream_id: stream::StreamId,
        request: &mut stream::ops::Request,
        context: Option<&Context>,
    ) -> Result<stream::ops::Response, stream::StreamError> {
        // Don't check the `self.error` here so streams can handle errors individually. This is especially
        // important for receive streams that may have buffered stream data that haven't been
        // consumed by the application.

        let (space, _) = self
            .space_manager
            .application_mut()
            .ok_or_else(connection::Error::unspecified)?;

        let mut api_context = ConnectionApiCallContext::from_wakeup_handle(&self.wakeup_handle);

        space
            .stream_manager
            .poll_request(stream_id, &mut api_context, request, context)
    }

    fn poll_accept_stream(
        &mut self,
        stream_type: Option<stream::StreamType>,
        context: &Context,
    ) -> Poll<Result<Option<stream::StreamId>, connection::Error>> {
        if let Err(error) = self.error {
            match Error::into_accept_error(error) {
                Ok(_) => return Ok(None).into(),
                Err(err) => return Err(err).into(),
            };
        }

        let (space, _) = self
            .space_manager
            .application_mut()
            .ok_or_else(connection::Error::unspecified)?;

        space.stream_manager.poll_accept(stream_type, context)
    }

    fn poll_open_stream(
        &mut self,
        stream_type: stream::StreamType,
        open_token: &mut connection::OpenToken,
        context: &Context,
    ) -> Poll<Result<stream::StreamId, connection::Error>> {
        self.error?;

        let (space, _) = self
            .space_manager
            .application_mut()
            .ok_or_else(connection::Error::unspecified)?;

        let mut api_context = ConnectionApiCallContext::from_wakeup_handle(&self.wakeup_handle);

        space.stream_manager.poll_open_local_stream(
            stream_type,
            open_token,
            &mut api_context,
            context,
        )
    }

    fn application_close(&mut self, error: Option<connection::Error>) {
        if self.error.is_err() {
            return;
        }

        // Disable access to the connection from concurrent open attempts.
        self.open_registry = None;

        if let Some(error) = error {
            self.error = Err(error);
            // This will put all streams into Reset state and wake all tasks
            if let Some((space, _)) = self.space_manager.application_mut() {
                space.stream_manager.close(error);
            }
        } else {
            // give the connection some time to flush all outstanding streams
            self.state = ConnectionState::Flushing;

            let _ = self.poll_flush();
        }

        self.wakeup_handle.wakeup();
    }

    fn server_name(&self) -> Option<ServerName> {
        self.space_manager.server_name.clone()
    }

    fn application_protocol(&self) -> Bytes {
        self.space_manager.application_protocol.clone()
    }

    fn take_tls_context(&mut self) -> Option<Box<dyn Any + Send>> {
        self.space_manager.tls_context.take()
    }

    fn ping(&mut self) -> Result<(), connection::Error> {
        self.error?;

        if let Some((space, _)) = self.space_manager.application_mut() {
            space.ping();

            self.wakeup_handle.wakeup();
        } else {
            debug_assert!(
                false,
                "applications can't interact with the connection until the application space is available"
            );
            return Err(connection::Error::unspecified());
        }

        Ok(())
    }

    fn keep_alive(&mut self, enabled: bool) -> Result<(), connection::Error> {
        self.error?;

        if let Some((space, _)) = self.space_manager.application_mut() {
            space.keep_alive(enabled);

            self.wakeup_handle.wakeup();
        } else {
            debug_assert!(
                false,
                "applications can't interact with the connection until the application space is available"
            );
            return Err(connection::Error::unspecified());
        }

        Ok(())
    }

    fn local_address(&self) -> Result<SocketAddress, connection::Error> {
        Ok(*self.path_manager.active_path().handle.local_address())
    }

    fn remote_address(&self) -> Result<SocketAddress, connection::Error> {
        Ok(*self.path_manager.active_path().handle.remote_address())
    }

    fn error(&self) -> Option<connection::Error> {
        self.error.err()
    }

    #[inline]
    fn query_event_context(&self, query: &mut dyn query::Query) {
        <Config::EventSubscriber as event::Subscriber>::query(&self.event_context.context, query);
    }

    #[inline]
    fn query_event_context_mut(&mut self, query: &mut dyn query::QueryMut) {
        <Config::EventSubscriber as event::Subscriber>::query_mut(
            &mut self.event_context.context,
            query,
        );
    }

    #[inline]
    fn datagram_mut(&mut self, query: &mut dyn query::QueryMut) {
        if let Some((space, _)) = self.space_manager.application_mut() {
            if space.datagram_manager.datagram_mut(query).is_ready() {
                self.wakeup_handle.wakeup();
            }
        }
    }

    fn with_event_publisher<F>(
        &mut self,
        timestamp: Timestamp,
        path_id: Option<path::Id>,
        subscriber: &mut <Self::Config as endpoint::Config>::EventSubscriber,
        f: F,
    ) where
        F: FnOnce(
            &mut event::ConnectionPublisherSubscriber<
                <Self::Config as endpoint::Config>::EventSubscriber,
            >,
            &path::Path<Self::Config>,
        ),
    {
        let mut publisher = self.event_context.publisher(timestamp, subscriber);
        let path = if let Some(path_id) = path_id {
            &self.path_manager[path_id]
        } else {
            self.path_manager.active_path()
        };
        f(&mut publisher, path);
    }
}

impl<Config: endpoint::Config> timer::Provider for ConnectionImpl<Config> {
    #[inline]
    fn timers<Q: timer::Query>(&self, query: &mut Q) -> timer::Result {
        // find the earliest armed timer
        self.timers.timers(query)?;
        self.close_sender.timers(query)?;
        self.local_id_registry.timers(query)?;
        self.path_manager.timers(query)?;
        self.space_manager.timers(query)?;

        Ok(())
    }
}

impl<Config: endpoint::Config> transmission::interest::Provider for ConnectionImpl<Config> {
    #[inline]
    fn transmission_interest<Q: transmission::interest::Query>(
        &self,
        query: &mut Q,
    ) -> transmission::interest::Result {
        if self.timers.pacing_timer.is_armed() {
            // If the pacing timer is armed, it is too early to transmit anything other than ACKs
            if self.space_manager.requires_ack() {
                query.on_forced()?;
            }

            return Ok(());
        }

        self.path_manager.transmission_interest(query)?;

        self.space_manager.transmission_interest(query)?;

        self.local_id_registry.transmission_interest(query)?;
        self.path_manager
            .active_path()
            .mtu_controller
            .transmission_interest(query)?;

        Ok(())
    }
}
