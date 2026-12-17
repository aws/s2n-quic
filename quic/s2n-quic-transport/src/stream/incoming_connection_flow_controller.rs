// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Manages the per-connection flow-control window

use crate::{
    contexts::{OnTransmitError, WriteContext},
    sync::{IncrementalValueSync, ValueToFrameWriter},
    transmission,
};
use alloc::rc::Rc;
use core::cell::RefCell;
use s2n_quic_core::{
    ack, frame::max_data::MaxData, packet::number::PacketNumber, stream::StreamId, transport,
    varint::VarInt,
};

/// Writes `MAX_DATA` frames based on the connection's flow control window.
#[derive(Default, Debug)]
pub(super) struct MaxDataToFrameWriter {}

impl ValueToFrameWriter<VarInt> for MaxDataToFrameWriter {
    fn write_value_as_frame<W: WriteContext>(
        &self,
        value: VarInt,
        _stream_id: StreamId,
        context: &mut W,
    ) -> Option<PacketNumber> {
        context.write_frame(&MaxData {
            maximum_data: value,
        })
    }
}

/// The number of reassembly slots a connection will track for gaps in stream data.
///
/// Each receive buffer already caps its own slot count, but that cap is multiplied by the stream
/// limit while the peer pays from one connection window, so the same allowance is applied again
/// across all of a connection's streams. Keep this equal to the buffer's `MAX_SLOTS` in
/// `s2n_quic_core::buffer::reassembler`: at that value the connection cap is never looser than
/// a single buffer's.
//= https://www.rfc-editor.org/rfc/rfc9000#section-21.7
//# QUIC deployments SHOULD provide mitigations for stream fragmentation
//# attacks.
const MAX_SLOTS: usize = 4096;

/// The allocation granularity of the reassembler, which is what a slot of held data costs
///
/// Mirrors `MIN_BUFFER_ALLOCATION_SIZE` in `s2n_quic_core::buffer::reassembler`.
const MIN_BUFFER_ALLOCATION_SIZE: u64 = 4096;

/// The actual implementation/state of the per Connection flow controller for
/// incoming data
#[derive(Debug)]
struct IncomingConnectionFlowControllerImpl {
    /// Synchronizes the read window to the remote peer
    pub(super) read_window_sync: IncrementalValueSync<VarInt, MaxDataToFrameWriter>,
    /// The relative flow control window we want to maintain
    pub(super) desired_flow_control_window: u32,
    /// The amount of flow control credits which already have been acquired by
    /// Streams.
    pub(super) acquired_window: VarInt,
    /// The amount of flow control credits which had been acquired and where the
    /// data had already been consumed by the application
    pub(super) consumed_window: VarInt,
    /// The reassembly slots currently held across all of the connection's streams
    pub(super) held_slots: usize,
}

impl IncomingConnectionFlowControllerImpl {
    pub fn new(initial_window_size: VarInt, desired_flow_control_window: u32) -> Self {
        Self {
            read_window_sync: IncrementalValueSync::new(
                VarInt::from_u32(desired_flow_control_window),
                initial_window_size,
                VarInt::from_u32(desired_flow_control_window / 10),
            ),
            desired_flow_control_window,
            acquired_window: VarInt::from_u32(0),
            consumed_window: VarInt::from_u32(0),
            held_slots: 0,
        }
    }

    /// Replaces a stream's previously reported slot count with its current one
    pub fn update_slots(&mut self, previous: usize, current: usize) {
        self.held_slots = self
            .held_slots
            .saturating_sub(previous)
            .saturating_add(current);
    }

    /// Returns true once the connection holds more slots than it will track
    ///
    /// Holding data costs a slot per allocation region whether or not anything is fragmented, so
    /// the limit grows with the span the streams are holding and contiguous data can't reach it.
    /// `MAX_SLOTS` is then the allowance for gaps alone.
    pub fn slots_exceeded(&self) -> bool {
        let span = self
            .acquired_window
            .as_u64()
            .saturating_sub(self.consumed_window.as_u64());
        let regions = usize::try_from(span / MIN_BUFFER_ALLOCATION_SIZE).unwrap_or(usize::MAX);
        self.held_slots > MAX_SLOTS.saturating_add(regions)
    }

    pub fn remaining_window(&self) -> VarInt {
        self.read_window_sync.latest_value() - self.acquired_window
    }

    #[cfg(test)]
    pub(super) fn current_receive_window(&self) -> VarInt {
        self.read_window_sync.latest_value()
    }

    pub fn release_window(&mut self, amount: VarInt) {
        self.consumed_window += amount;
        debug_assert!(
            self.consumed_window <= self.acquired_window,
            "Can not consume more window than previously acquired"
        );

        self.read_window_sync.update_latest_value(
            self.consumed_window
                .saturating_add(VarInt::from_u32(self.desired_flow_control_window)),
        );
    }

    pub fn acquire_window(&mut self, desired: VarInt) -> Result<(), transport::Error> {
        if self.remaining_window() < desired {
            //= https://www.rfc-editor.org/rfc/rfc9000#section-4.1
            //# A receiver MUST close the connection with an error of type
            //# FLOW_CONTROL_ERROR if the sender violates the advertised connection
            //# or stream data limits; see Section 11 for details on error handling.
            return Err(transport::Error::FLOW_CONTROL_ERROR);
        }

        self.acquired_window += desired;
        Ok(())
    }

    pub fn on_packet_ack<A: ack::Set>(&mut self, ack_set: &A) {
        self.read_window_sync.on_packet_ack(ack_set)
    }

    pub fn on_packet_loss<A: ack::Set>(&mut self, ack_set: &A) {
        self.read_window_sync.on_packet_loss(ack_set)
    }

    #[inline]
    pub fn on_transmit<W: WriteContext>(&mut self, context: &mut W) -> Result<(), OnTransmitError> {
        // Stream ID does not matter here, since it does not get transmitted
        self.read_window_sync
            .on_transmit(StreamId::from_varint(VarInt::from_u32(0)), context)
    }
}

/// This component manages the flow control on the reception side.
///
/// It allows to check whether the peer sent more data on a per-connection base
/// then what was allowed through the flow control window.
///
/// It will also signal an increased window once data had been consumed.
#[derive(Clone, Debug)]
pub struct IncomingConnectionFlowController {
    inner: Rc<RefCell<IncomingConnectionFlowControllerImpl>>,
}

impl IncomingConnectionFlowController {
    /// Creates a new `IncomingConnectionFlowController`
    ///
    /// The connection flow controller will allow the peer to send up to
    /// `initial_window_size` bytes initially.
    ///
    /// The flow controller will try to maintain a window of
    /// `desired_flow_control_window`. This means if the window which is indicated
    /// to the peer is lower than this value the new value will be communicated
    /// to the peer.
    pub fn new(initial_window_size: VarInt, desired_flow_control_window: u32) -> Self {
        Self {
            inner: Rc::new(RefCell::new(IncomingConnectionFlowControllerImpl::new(
                initial_window_size,
                desired_flow_control_window,
            ))),
        }
    }

    /// Acquires a part of the window from the `IncomingConnectionFlowController` in
    /// in order to be able to use it for receiving data. `desired` is the window
    /// size that is intended to be borrowed.
    ///
    /// If the requested window size is not available the method will return
    /// an error in form of the `Err` variant.
    pub fn acquire_window(&mut self, desired: VarInt) -> Result<(), transport::Error> {
        self.inner.borrow_mut().acquire_window(desired)
    }

    pub fn release_window(&mut self, amount: VarInt) {
        self.inner.borrow_mut().release_window(amount)
    }

    /// Replaces a stream's previously reported slot count with its current one
    pub fn update_slots(&self, previous: usize, current: usize) {
        self.inner.borrow_mut().update_slots(previous, current)
    }

    /// Returns true once the connection holds more reassembly slots than it will track
    pub fn slots_exceeded(&self) -> bool {
        self.inner.borrow().slots_exceeded()
    }

    #[cfg(test)]
    pub fn held_slots(&self) -> usize {
        self.inner.borrow().held_slots
    }

    /// This method gets called when a packet delivery got acknowledged
    pub fn on_packet_ack<A: ack::Set>(&mut self, ack_set: &A) {
        self.inner.borrow_mut().on_packet_ack(ack_set)
    }

    /// This method gets called when a packet loss is reported
    pub fn on_packet_loss<A: ack::Set>(&mut self, ack_set: &A) {
        self.inner.borrow_mut().on_packet_loss(ack_set)
    }

    /// Queries the component for any outgoing frames that need to get sent
    #[inline]
    pub fn on_transmit<W: WriteContext>(&mut self, context: &mut W) -> Result<(), OnTransmitError> {
        self.inner.borrow_mut().on_transmit(context)
    }

    pub fn acquired_window(&self) -> VarInt {
        self.inner.borrow().acquired_window
    }

    #[cfg(test)]
    pub fn consumed_window(&self) -> VarInt {
        self.inner.borrow().consumed_window
    }

    #[cfg(test)]
    pub fn remaining_window(&self) -> VarInt {
        self.inner.borrow_mut().remaining_window()
    }

    /// Returns the MAX_DATA window that is currently synchronized
    /// towards the peer.
    #[cfg(test)]
    pub(super) fn current_receive_window(&self) -> VarInt {
        self.inner.borrow().current_receive_window()
    }

    #[cfg(test)]
    pub fn desired_flow_control_window(&self) -> u32 {
        self.inner.borrow().desired_flow_control_window
    }

    #[cfg(test)]
    pub fn is_inflight(&self) -> bool {
        self.inner.borrow().read_window_sync.is_inflight()
    }
}

impl transmission::interest::Provider for IncomingConnectionFlowController {
    fn transmission_interest<Q: transmission::interest::Query>(
        &self,
        query: &mut Q,
    ) -> transmission::interest::Result {
        self.inner
            .borrow()
            .read_window_sync
            .transmission_interest(query)
    }
}
