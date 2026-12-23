#![cfg_attr(all(not(test), not(feature = "test-utils")), no_std)]

use heapless::Vec;

use crate::channel::Receiver;
use crate::channel::Sender;
use crate::error::*;
use crate::frame::*;
use crate::parser::FrameParser;
pub mod channel;
pub mod error;
pub mod frame;
pub mod parser;

pub const SOF: u8 = 0xFE;
pub const EOF: u8 = 0xFF;
pub const ESC: u8 = 0xFD;

pub const ESC_XOR: u8 = 0x20;

const UNASSIGNED_ADDRESS: u8 = 0x00;
const MASTER_ADDRESS: u8 = 0x01;
const CLIENT_ADDRESS_START: u8 = 0x02;
const CLIENT_ADDRESS_END: u8 = 0xFE;
const CLIENT_ADDRESS_COUNT: usize = 253;
const ADDRESS_BITMAP_BYTES: usize = CLIENT_ADDRESS_COUNT.div_ceil(8);

pub const MAX_PENDING_RESPONSES: usize = 8;
pub const MAX_RESPONSE_TRANSMISSIONS: u8 = 3;
/// Retries allowed after the initial transmission of a client's pending `Set`,
/// matching the master LRU limit of three total transmissions. `Join` is not
/// bounded: a client may boot before the master and must keep retrying until
/// the assignment arrives.
pub const MAX_CLIENT_RETRANSMISSIONS: u8 = MAX_RESPONSE_TRANSMISSIONS - 1;
pub type EncodedFrame = Vec<u8, MAX_ENCODED_FRAME_SIZE>;

#[cfg(feature = "defmt")]
use defmt::{info, trace}; // Format トレイトもインポート

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    NotReady,
    Joining(u32),
    Ready(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AddressBitmap {
    bits: [u8; ADDRESS_BITMAP_BYTES],
}

impl AddressBitmap {
    fn new() -> Self {
        Self {
            bits: [0; ADDRESS_BITMAP_BYTES],
        }
    }

    fn index(address: u8) -> Option<usize> {
        if (CLIENT_ADDRESS_START..=CLIENT_ADDRESS_END).contains(&address) {
            Some(usize::from(address - CLIENT_ADDRESS_START))
        } else {
            None
        }
    }

    fn contains(&self, address: u8) -> bool {
        let Some(index) = Self::index(address) else {
            return false;
        };
        self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    fn insert(&mut self, address: u8) -> bool {
        let Some(index) = Self::index(address) else {
            return false;
        };
        self.bits[index / 8] |= 1 << (index % 8);
        true
    }

    fn remove(&mut self, address: u8) -> bool {
        let Some(index) = Self::index(address) else {
            return false;
        };
        self.bits[index / 8] &= !(1 << (index % 8));
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseExpectation {
    Ack,
    Pong,
}

#[derive(PartialEq)]
struct PendingResponse {
    frame: Frame,
    expectation: ResponseExpectation,
    transmissions: u8,
}

#[derive(PartialEq)]
pub struct MasterState {
    used_addresses: AddressBitmap,
    releasing_addresses: AddressBitmap,
    pending_assignment: Option<(u32, u8)>,
    pending_responses: Vec<PendingResponse, MAX_PENDING_RESPONSES>,
}

#[derive(PartialEq)]
// The master keeps its response LRU inline so the core remains no_std and
// allocation-free. Clients carry the same fixed-size enum variant.
#[allow(clippy::large_enum_variant)]
pub enum NodeType {
    Client(ClientState),
    Master(MasterState),
}

pub struct Imcp<'rx_buf, 'parser_frame_buffer, R, S> {
    tx_receiver: R,
    tx_sender: S,
    address: u8,
    node_id: Option<u32>,
    pending_frame: Option<Frame>,
    /// Total transmissions of `pending_frame`, including the initial one.
    /// `0` marks a Join queued by `send_join` that has not been sent yet.
    pending_frame_transmissions: u8,
    next_sequence: u32,
    frame_parser: FrameParser<'rx_buf, 'parser_frame_buffer>,
    node_type: NodeType,
}

impl MasterState {
    fn new() -> Self {
        Self {
            used_addresses: AddressBitmap::new(),
            releasing_addresses: AddressBitmap::new(),
            pending_assignment: None,
            pending_responses: Vec::new(),
        }
    }

    fn allocate_address(&mut self) -> Result<u8, ProtocolError> {
        for offset in 0..CLIENT_ADDRESS_COUNT {
            // CLIENT_ADDRESS_COUNT is 253, so every index fits in u8.
            let address = CLIENT_ADDRESS_START
                + u8::try_from(offset).map_err(|_| ProtocolError::AddressPoolExhausted)?;
            if !self.used_addresses.contains(address) {
                self.used_addresses.insert(address);
                return Ok(address);
            }
        }
        Err(ProtocolError::AddressPoolExhausted)
    }

    fn release_address(&mut self, address: u8) {
        self.used_addresses.remove(address);
        self.releasing_addresses.remove(address);
    }

    fn begin_release(&mut self, address: u8) -> Result<(), ProtocolError> {
        if AddressBitmap::index(address).is_none() {
            return Err(ProtocolError::InvalidAddress(address));
        }
        if self.releasing_addresses.contains(address) {
            return Ok(());
        }
        let pending_assignment_uses_address = self
            .pending_assignment
            .is_some_and(|(_, pending_address)| pending_address == address);
        if !self.used_addresses.contains(address) || pending_assignment_uses_address {
            return Err(ProtocolError::AddressNotAssigned);
        }
        self.releasing_addresses.insert(address);
        Ok(())
    }

    fn cancel_release(&mut self, address: u8) {
        self.releasing_addresses.remove(address);
    }

    pub fn address_in_use(&self, address: u8) -> bool {
        self.used_addresses.contains(address)
    }

    fn is_releasing(&self, address: u8) -> bool {
        self.releasing_addresses.contains(address)
    }

    fn track_response(&mut self, frame: &Frame) {
        let Some(expectation) = response_expectation(frame) else {
            return;
        };
        if self.pending_responses.len() == MAX_PENDING_RESPONSES {
            let evicted = self.pending_responses.remove(0);
            self.apply_response_failure(&evicted);
        }
        let _ = self.pending_responses.push(PendingResponse {
            frame: frame.clone(),
            expectation,
            transmissions: 1,
        });
    }

    fn retry_response(&mut self) -> Option<Frame> {
        loop {
            if self.pending_responses.is_empty() {
                return None;
            }
            let mut response = self.pending_responses.remove(0);
            if response.transmissions >= MAX_RESPONSE_TRANSMISSIONS {
                self.apply_response_failure(&response);
                continue;
            }
            response.transmissions = response.transmissions.saturating_add(1);
            let frame = response.frame.clone();
            let _ = self.pending_responses.push(response);
            return Some(frame);
        }
    }

    fn complete_ack(&mut self, from: u8, acked_sequence: u32) -> AckCompletion {
        let Some(index) = self.pending_responses.iter().position(|response| {
            response.expectation == ResponseExpectation::Ack
                && response.frame.sequence() == acked_sequence
        }) else {
            return AckCompletion::Unknown;
        };
        if expected_sender(&self.pending_responses[index].frame) != from {
            return AckCompletion::WrongSender;
        }
        let response = self.pending_responses.remove(index);
        self.apply_response_success(&response);
        AckCompletion::Completed
    }

    fn complete_pong(&mut self, from: u8, ping_sequence: u32) -> PongCompletion {
        let Some(index) = self.pending_responses.iter().position(|response| {
            response.expectation == ResponseExpectation::Pong
                && response.frame.sequence() == ping_sequence
        }) else {
            return PongCompletion::Unknown;
        };
        if expected_sender(&self.pending_responses[index].frame) != from {
            return PongCompletion::WrongSender;
        }
        let _ = self.pending_responses.remove(index);
        PongCompletion::Completed
    }

    fn apply_response_success(&mut self, response: &PendingResponse) {
        match response.frame.payload() {
            FramePayload::SetAddress { address, id } => {
                if self.pending_assignment == Some((*id, *address)) {
                    self.pending_assignment = None;
                }
            }
            FramePayload::ReleaseAddress(address) => {
                self.release_address(*address);
            }
            _ => {}
        }
    }

    fn apply_response_failure(&mut self, response: &PendingResponse) {
        match response.frame.payload() {
            FramePayload::SetAddress { address, id } => {
                if self.pending_assignment == Some((*id, *address)) {
                    self.pending_assignment = None;
                }
            }
            FramePayload::ReleaseAddress(address) => {
                self.cancel_release(*address);
            }
            _ => {}
        }
    }

    fn pending_response_count(&self) -> usize {
        self.pending_responses.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckCompletion {
    Completed,
    WrongSender,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PongCompletion {
    Completed,
    WrongSender,
    Unknown,
}

fn response_expectation(frame: &Frame) -> Option<ResponseExpectation> {
    match frame.payload() {
        FramePayload::Set(_)
        | FramePayload::SetAddress { .. }
        | FramePayload::ReleaseAddress(_)
            if !matches!(frame.to_address(), Address::Broadcast) =>
        {
            Some(ResponseExpectation::Ack)
        }
        FramePayload::Ping if !matches!(frame.to_address(), Address::Broadcast) => {
            Some(ResponseExpectation::Pong)
        }
        _ => None,
    }
}

fn expected_sender(frame: &Frame) -> u8 {
    match frame.payload() {
        FramePayload::SetAddress { address, .. } | FramePayload::ReleaseAddress(address) => {
            *address
        }
        _ => frame.to_address().as_byte(),
    }
}

fn client_addressed_to_self(address: u8, state: &ClientState, frame: &Frame) -> bool {
    match state {
        // A NotReady client ignores every frame, including SetAddress sent
        // to 0x00. On a shared bus another client's assignment must not turn
        // into a NodeNotReady error here.
        ClientState::NotReady => false,
        ClientState::Joining(_) => match frame.to_address() {
            // A client that rejoined without releasing its old address still
            // accepts its new assignment sent to 0x00.
            Address::Unicast(UNASSIGNED_ADDRESS) => {
                matches!(frame.payload(), FramePayload::SetAddress { .. })
            }
            // An unassigned (0x00) client must not answer broadcast or any
            // other traffic from 0x00. A client with a stale old address keeps
            // its previous addressing behavior until the new assignment arrives.
            Address::Broadcast => address != UNASSIGNED_ADDRESS,
            Address::Unicast(target) => address != UNASSIGNED_ADDRESS && target == address,
        },
        ClientState::Ready(_) => match frame.to_address() {
            Address::Broadcast => true,
            // A SetAddress frame is deliberately sent to the unassigned
            // address. Accept it after the first assignment as well so a lost
            // ACK can be recovered by retransmitting the same frame. Ready
            // clients ignore mismatched copies.
            Address::Unicast(UNASSIGNED_ADDRESS) => {
                matches!(frame.payload(), FramePayload::SetAddress { .. })
            }
            Address::Unicast(target) => target == address,
        },
    }
}

fn encode_output(frame: &Frame) -> Result<EncodedFrame, EncodeError> {
    frame.encode_to_encoded_frame()
}

fn is_priority_response(frame: &Frame) -> bool {
    matches!(
        frame.payload(),
        FramePayload::Ack(_) | FramePayload::Pong(_)
    )
}

impl<'rx_buf, 'parser_frame_buffer, R: Receiver, S: Sender>
    Imcp<'rx_buf, 'parser_frame_buffer, R, S>
{
    pub fn new_master(
        tx_receiver: R,
        tx_sender: S,
        rx_buffer: &'rx_buf mut [u8],
        parser_frame_buffer: &'parser_frame_buffer mut [u8],
    ) -> Self {
        let frame_parser = FrameParser::new(rx_buffer, parser_frame_buffer);
        #[cfg(feature = "defmt")]
        info!("new master registered");
        Self {
            address: MASTER_ADDRESS,
            node_id: None,
            pending_frame: None,
            pending_frame_transmissions: 0,
            next_sequence: 0,
            frame_parser,
            node_type: NodeType::Master(MasterState::new()),
            tx_receiver,
            tx_sender,
        }
    }

    pub fn new_client(
        tx_receiver: R,
        tx_sender: S,
        rx_buffer: &'rx_buf mut [u8],
        parser_frame_buffer: &'parser_frame_buffer mut [u8],
    ) -> Self {
        let frame_parser = FrameParser::new(rx_buffer, parser_frame_buffer);
        #[cfg(feature = "defmt")]
        info!("new client registered");
        Self {
            address: UNASSIGNED_ADDRESS,
            node_id: None,
            pending_frame: None,
            pending_frame_transmissions: 0,
            next_sequence: 0,
            frame_parser,
            node_type: NodeType::Client(ClientState::NotReady),
            tx_receiver,
            tx_sender,
        }
    }

    /// Clear client-side transport state before starting a fresh JOIN.
    fn reset_client_session(&mut self) {
        self.address = UNASSIGNED_ADDRESS;
        self.node_id = None;
        self.pending_frame = None;
        self.pending_frame_transmissions = 0;
        self.frame_parser.reset();
        self.node_type = NodeType::Client(ClientState::NotReady);
    }

    /// Start a fresh JOIN handshake. This clears the node's pending frame and
    /// parser state; callers that reuse an external transport/channel queue
    /// must also clear stale queued frames on session reset.
    pub async fn send_join(&mut self, id: u32) -> Result<(), ImcpError<R::Error, S::Error>> {
        if !matches!(self.node_type, NodeType::Client(_)) {
            return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                FrameType::Join,
            )));
        }

        // A new Join replaces any stale pending Set/Join and buffered partial
        // frame so only the latest handshake can be transmitted.
        self.reset_client_session();
        self.node_id = Some(id);
        self.node_type = NodeType::Client(ClientState::Joining(id));
        self.pending_frame = Some(Frame::new(
            Address::Unicast(MASTER_ADDRESS),
            UNASSIGNED_ADDRESS,
            FramePayload::Join(id),
        ));
        self.pending_frame_transmissions = 0;
        Ok(())
    }

    /// Clear client-side transport state and start a fresh JOIN handshake.
    /// External transport/channel queues must be cleared by the caller on
    /// session reset so stale queued frames cannot be transmitted.
    pub async fn restart_client(&mut self, id: u32) -> Result<(), ImcpError<R::Error, S::Error>> {
        self.send_join(id).await
    }

    fn allocate_sequence(&mut self) -> u32 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        sequence
    }

    /// Assign the next sender-local sequence to a frame that is encoded
    /// directly by a transport adapter instead of `write_tick`.
    pub fn assign_frame_sequence(&mut self, frame: &mut Frame) {
        let sequence = self.allocate_sequence();
        frame.assign_sequence(sequence);
    }

    pub async fn write_tick(&mut self) -> Result<EncodedFrame, ImcpError<R::Error, S::Error>> {
        let urgent = self
            .tx_receiver
            .try_receive_urgent()
            .map_err(ImcpError::ReceiveError)?
            // `try_receive_urgent` is reserved for protocol responses. A
            // non-response frame must not silently overwrite an unsent Join
            // or an unacknowledged pending frame.
            .filter(|frame| self.pending_frame.is_none() || is_priority_response(frame));
        let (mut next_frame, is_retry) = if let Some(frame) = urgent {
            (frame, false)
        } else if matches!(self.node_type, NodeType::Client(_)) {
            if let Some(frame) = self.pending_frame.take() {
                let is_retry = self.pending_frame_transmissions != 0;
                if is_retry
                    && matches!(frame.payload(), FramePayload::Set(_))
                    && self.pending_frame_transmissions > MAX_CLIENT_RETRANSMISSIONS
                {
                    self.pending_frame = None;
                    self.pending_frame_transmissions = 0;
                    return Err(ImcpError::ProtocolError(
                        ProtocolError::PendingFrameExhausted,
                    ));
                }
                self.pending_frame_transmissions =
                    self.pending_frame_transmissions.saturating_add(1);
                #[cfg(feature = "defmt")]
                trace!("rewrite pending_frame: {:?}", frame);
                (frame, is_retry)
            } else {
                #[cfg(feature = "defmt")]
                trace!("wait for write new frame");
                let frame = self
                    .tx_receiver
                    .receive()
                    .await
                    .map_err(ImcpError::ReceiveError)?;
                (frame, false)
            }
        } else {
            #[cfg(feature = "defmt")]
            trace!("wait for write new frame");
            let frame = self
                .tx_receiver
                .receive()
                .await
                .map_err(ImcpError::ReceiveError)?;
            (frame, false)
        };

        // A retry keeps its original sequence. Every other transmitted frame
        // receives a fresh sender-local sequence, including manually decoded
        // frames injected into the transmit queue.
        if !is_retry {
            let sequence = self.allocate_sequence();
            next_frame.assign_sequence(sequence);
        }

        match &mut self.node_type {
            NodeType::Master(state) => state.track_response(&next_frame),
            NodeType::Client(_) => {
                if matches!(
                    next_frame.payload(),
                    FramePayload::SetAddress { .. } | FramePayload::Join(_) | FramePayload::Set(_)
                ) {
                    #[cfg(feature = "defmt")]
                    trace!("set pending_frame to {:?}", next_frame);
                    self.pending_frame = Some(next_frame.clone());
                    if !is_retry {
                        self.pending_frame_transmissions = 1;
                    }
                }
            }
        }

        let buf = encode_output(&next_frame).map_err(ImcpError::EncodeError)?;
        Ok(buf)
    }

    /// Abandon an unacknowledged Set.
    pub fn abandon_pending_set(&mut self) -> bool {
        if self
            .pending_frame
            .as_ref()
            .is_some_and(|frame| matches!(frame.payload(), FramePayload::Set(_)))
        {
            self.pending_frame = None;
            self.pending_frame_transmissions = 0;
            true
        } else {
            false
        }
    }

    /// Retransmit the least recently used master response that is still
    /// awaiting an ACK or Pong. Returns `None` when there is no such response.
    pub fn retry_tick(&mut self) -> Result<Option<EncodedFrame>, ImcpError<R::Error, S::Error>> {
        let frame = match &mut self.node_type {
            NodeType::Master(state) => state.retry_response(),
            NodeType::Client(_) => None,
        };
        let Some(frame) = frame else {
            return Ok(None);
        };
        let buf = encode_output(&frame).map_err(ImcpError::EncodeError)?;
        Ok(Some(buf))
    }

    pub fn pending_response_count(&self) -> usize {
        match &self.node_type {
            NodeType::Master(state) => state.pending_response_count(),
            NodeType::Client(_) => usize::from(self.pending_frame.is_some()),
        }
    }

    /// Ask a Ready client to release its address. The address is reused only
    /// after the client acknowledges this frame.
    pub async fn release_address(
        &mut self,
        address: u8,
    ) -> Result<(), ImcpError<R::Error, S::Error>> {
        let NodeType::Master(state) = &mut self.node_type else {
            return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                FrameType::ReleaseAddress,
            )));
        };
        if state.is_releasing(address) {
            return Ok(());
        }
        state
            .begin_release(address)
            .map_err(ImcpError::ProtocolError)?;
        let frame = Frame::new(
            Address::Unicast(address),
            MASTER_ADDRESS,
            FramePayload::ReleaseAddress(address),
        );
        if let Err(error) = self.tx_sender.send(frame).await {
            if let NodeType::Master(state) = &mut self.node_type {
                state.cancel_release(address);
            }
            return Err(ImcpError::SendError(error));
        }
        Ok(())
    }

    pub async fn read_tick<'b>(
        &'b mut self,
        new_data: &[u8],
    ) -> Result<Option<Frame>, error::ImcpError<R::Error, S::Error>>
    where
        'parser_frame_buffer: 'b,
    {
        self.frame_parser
            .write_data(new_data)
            .map_err(ImcpError::DecodeError)?;
        let frame = match self.frame_parser.next_frame() {
            Some(Ok(f)) => f,
            Some(Err(e)) => return Err(ImcpError::DecodeError(e)),
            None => return Ok(None),
        };

        let addressed_to_self = match &self.node_type {
            NodeType::Master(_) => match frame.to_address() {
                Address::Broadcast => true,
                Address::Unicast(address) => address == self.address,
            },
            NodeType::Client(state) => client_addressed_to_self(self.address, state, &frame),
        };
        if !addressed_to_self {
            return Ok(None);
        }

        let from_address = frame.from_address();
        let to_address = frame.to_address();
        let sequence = frame.sequence();

        match frame.payload() {
            FramePayload::Ack(acked_sequence) => {
                let acked_sequence = *acked_sequence;
                match &mut self.node_type {
                    NodeType::Master(state) => {
                        match state.complete_ack(from_address, acked_sequence) {
                            AckCompletion::Completed | AckCompletion::Unknown => {}
                            AckCompletion::WrongSender => {
                                return Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck));
                            }
                        }
                    }
                    NodeType::Client(_) => {
                        if let Some(pending_frame) = self.pending_frame.as_ref() {
                            if pending_frame.sequence() != acked_sequence {
                                return Ok(Some(frame));
                            }
                            if expected_sender(pending_frame) != from_address {
                                return Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck));
                            }
                            if matches!(
                                pending_frame.payload(),
                                FramePayload::Set(_) | FramePayload::SetAddress { .. }
                            ) {
                                self.pending_frame = None;
                                self.pending_frame_transmissions = 0;
                            }
                        }
                    }
                }
            }
            FramePayload::Pong(ping_sequence) => {
                if let NodeType::Master(state) = &mut self.node_type {
                    match state.complete_pong(from_address, *ping_sequence) {
                        PongCompletion::Completed | PongCompletion::Unknown => {}
                        PongCompletion::WrongSender => {
                            return Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck));
                        }
                    }
                }
            }
            FramePayload::SetAddress { address, id } => {
                if let NodeType::Master(_) = self.node_type {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                        FrameType::SetAddress,
                    )));
                }

                if from_address != MASTER_ADDRESS {
                    return Ok(None);
                }

                if to_address != Address::Unicast(UNASSIGNED_ADDRESS) {
                    return Ok(None);
                }

                if AddressBitmap::index(*address).is_none() {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                        *address,
                    )));
                }

                if let NodeType::Client(state) = &self.node_type {
                    match state {
                        ClientState::Joining(own_id) => {
                            if id != own_id {
                                return Ok(None);
                            }
                            let assigned_address = *address;
                            let own_id = *own_id;
                            self.address = assigned_address;
                            self.pending_frame = None;
                            self.pending_frame_transmissions = 0;
                            self.node_type = NodeType::Client(ClientState::Ready(own_id));
                            self.tx_sender
                                .send(Frame::new(
                                    Address::Unicast(from_address),
                                    self.address,
                                    FramePayload::Ack(sequence),
                                ))
                                .await
                                .map_err(ImcpError::SendError)?;
                        }
                        ClientState::Ready(own_id) => {
                            if self.address != *address || own_id != id {
                                // Another client's assignment shares the bus and
                                // the unassigned destination. It is not an error
                                // for this Ready client.
                                return Ok(None);
                            }
                            self.tx_sender
                                .send(Frame::new(
                                    Address::Unicast(from_address),
                                    self.address,
                                    FramePayload::Ack(sequence),
                                ))
                                .await
                                .map_err(ImcpError::SendError)?;
                            return Ok(None);
                        }
                        ClientState::NotReady => {
                            return Ok(None);
                        }
                    }
                }
            }
            FramePayload::ReleaseAddress(address) => {
                if matches!(self.node_type, NodeType::Master(_)) {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                        FrameType::ReleaseAddress,
                    )));
                }
                if from_address != MASTER_ADDRESS {
                    return Ok(None);
                }
                if AddressBitmap::index(*address).is_none() {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                        *address,
                    )));
                }
                let NodeType::Client(ClientState::Ready(_)) = &self.node_type else {
                    return Ok(None);
                };
                if to_address != Address::Unicast(self.address) || *address != self.address {
                    return Ok(None);
                }
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Ack(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
                self.address = UNASSIGNED_ADDRESS;
                self.node_id = None;
                self.pending_frame = None;
                self.pending_frame_transmissions = 0;
                self.node_type = NodeType::Client(ClientState::NotReady);
            }
            FramePayload::Join(id) => {
                if !matches!(self.node_type, NodeType::Master(_)) {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                        FrameType::Join,
                    )));
                }
                if from_address != UNASSIGNED_ADDRESS
                    || to_address != Address::Unicast(MASTER_ADDRESS)
                {
                    return Ok(None);
                }
                let NodeType::Master(state) = &mut self.node_type else {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                        FrameType::Join,
                    )));
                };
                if let Some((pending_id, _)) = state.pending_assignment {
                    if pending_id == *id {
                        return Ok(Some(frame));
                    }
                    return Ok(None);
                }

                let assigned_address =
                    state.allocate_address().map_err(ImcpError::ProtocolError)?;
                let response = Frame::new(
                    Address::Unicast(UNASSIGNED_ADDRESS),
                    self.address,
                    FramePayload::SetAddress {
                        address: assigned_address,
                        id: *id,
                    },
                );
                state.pending_assignment = Some((*id, assigned_address));
                if let Err(error) = self.tx_sender.send(response).await {
                    state.pending_assignment = None;
                    return Err(ImcpError::SendError(error));
                }
            }
            FramePayload::Set(_data) => {
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Ack(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
            }
            FramePayload::Ping => {
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Pong(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
            }
            FramePayload::Data(_) => {}
        };
        Ok(Some(frame))
    }

    /// Returns whether a complete frame is already buffered for processing.
    ///
    /// A transport read may contain multiple frames. Callers should use this
    /// after `read_tick` to drain all complete frames, including frames that
    /// arrived without a subsequent transport read.
    pub fn has_complete_frame(&self) -> bool {
        self.frame_parser.has_complete_frame()
    }
}

/// Slim client-only IMCP node that does not store `MasterState` inline.
///
/// `Imcp::new_client` remains available for compatibility, while RAM-constrained
/// client firmware can use `ImcpClient` to avoid reserving the master response
/// LRU and address bitmaps.
pub struct ImcpClient<'rx_buf, 'parser_frame_buffer, R, S> {
    tx_receiver: R,
    tx_sender: S,
    address: u8,
    node_id: Option<u32>,
    pending_frame: Option<Frame>,
    pending_frame_transmissions: u8,
    next_sequence: u32,
    frame_parser: FrameParser<'rx_buf, 'parser_frame_buffer>,
    state: ClientState,
}

impl<'rx_buf, 'parser_frame_buffer, R: Receiver, S: Sender>
    ImcpClient<'rx_buf, 'parser_frame_buffer, R, S>
{
    pub fn new(
        tx_receiver: R,
        tx_sender: S,
        rx_buffer: &'rx_buf mut [u8],
        parser_frame_buffer: &'parser_frame_buffer mut [u8],
    ) -> Self {
        Self {
            tx_receiver,
            tx_sender,
            address: UNASSIGNED_ADDRESS,
            node_id: None,
            pending_frame: None,
            pending_frame_transmissions: 0,
            next_sequence: 0,
            frame_parser: FrameParser::new(rx_buffer, parser_frame_buffer),
            state: ClientState::NotReady,
        }
    }

    pub fn address(&self) -> u8 {
        self.address
    }

    pub fn state(&self) -> &ClientState {
        &self.state
    }

    pub fn client_state(&self) -> &ClientState {
        &self.state
    }

    fn reset_client_session(&mut self) {
        self.address = UNASSIGNED_ADDRESS;
        self.node_id = None;
        self.pending_frame = None;
        self.pending_frame_transmissions = 0;
        self.frame_parser.reset();
        self.state = ClientState::NotReady;
    }

    /// Start a fresh JOIN handshake. This clears the node's pending frame and
    /// parser state; callers that reuse an external transport/channel queue
    /// must also clear stale queued frames on session reset.
    pub async fn send_join(&mut self, id: u32) -> Result<(), ImcpError<R::Error, S::Error>> {
        self.reset_client_session();
        self.node_id = Some(id);
        self.state = ClientState::Joining(id);
        self.pending_frame = Some(Frame::new(
            Address::Unicast(MASTER_ADDRESS),
            UNASSIGNED_ADDRESS,
            FramePayload::Join(id),
        ));
        self.pending_frame_transmissions = 0;
        Ok(())
    }

    /// Clear client-side transport state and start a fresh JOIN handshake.
    /// External transport/channel queues must be cleared by the caller on
    /// session reset so stale queued frames cannot be transmitted.
    pub async fn restart_client(&mut self, id: u32) -> Result<(), ImcpError<R::Error, S::Error>> {
        self.send_join(id).await
    }

    fn allocate_sequence(&mut self) -> u32 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        sequence
    }

    pub fn assign_frame_sequence(&mut self, frame: &mut Frame) {
        let sequence = self.allocate_sequence();
        frame.assign_sequence(sequence);
    }

    pub async fn write_tick(&mut self) -> Result<EncodedFrame, ImcpError<R::Error, S::Error>> {
        let urgent = self
            .tx_receiver
            .try_receive_urgent()
            .map_err(ImcpError::ReceiveError)?
            // `try_receive_urgent` is reserved for protocol responses. A
            // non-response frame must not silently overwrite an unsent Join
            // or an unacknowledged pending frame.
            .filter(|frame| self.pending_frame.is_none() || is_priority_response(frame));
        let (mut next_frame, is_retry) = if let Some(frame) = urgent {
            (frame, false)
        } else if let Some(frame) = self.pending_frame.take() {
            let is_retry = self.pending_frame_transmissions != 0;
            if is_retry
                && matches!(frame.payload(), FramePayload::Set(_))
                && self.pending_frame_transmissions > MAX_CLIENT_RETRANSMISSIONS
            {
                self.pending_frame = None;
                self.pending_frame_transmissions = 0;
                return Err(ImcpError::ProtocolError(
                    ProtocolError::PendingFrameExhausted,
                ));
            }
            self.pending_frame_transmissions = self.pending_frame_transmissions.saturating_add(1);
            #[cfg(feature = "defmt")]
            trace!("rewrite pending_frame: {:?}", frame);
            (frame, is_retry)
        } else {
            #[cfg(feature = "defmt")]
            trace!("wait for write new frame");
            let frame = self
                .tx_receiver
                .receive()
                .await
                .map_err(ImcpError::ReceiveError)?;
            (frame, false)
        };

        if !is_retry {
            let sequence = self.allocate_sequence();
            next_frame.assign_sequence(sequence);
        }

        if matches!(
            next_frame.payload(),
            FramePayload::SetAddress { .. } | FramePayload::Join(_) | FramePayload::Set(_)
        ) {
            #[cfg(feature = "defmt")]
            trace!("set pending_frame to {:?}", next_frame);
            self.pending_frame = Some(next_frame.clone());
            if !is_retry {
                self.pending_frame_transmissions = 1;
            }
        }

        let buf = encode_output(&next_frame).map_err(ImcpError::EncodeError)?;
        Ok(buf)
    }

    pub fn abandon_pending_set(&mut self) -> bool {
        if self
            .pending_frame
            .as_ref()
            .is_some_and(|frame| matches!(frame.payload(), FramePayload::Set(_)))
        {
            self.pending_frame = None;
            self.pending_frame_transmissions = 0;
            true
        } else {
            false
        }
    }

    pub fn retry_tick(&mut self) -> Result<Option<EncodedFrame>, ImcpError<R::Error, S::Error>> {
        Ok(None)
    }

    pub fn pending_response_count(&self) -> usize {
        usize::from(self.pending_frame.is_some())
    }

    pub fn has_complete_frame(&self) -> bool {
        self.frame_parser.has_complete_frame()
    }

    pub async fn read_tick<'b>(
        &'b mut self,
        new_data: &[u8],
    ) -> Result<Option<Frame>, ImcpError<R::Error, S::Error>>
    where
        'parser_frame_buffer: 'b,
    {
        self.frame_parser
            .write_data(new_data)
            .map_err(ImcpError::DecodeError)?;
        let frame = match self.frame_parser.next_frame() {
            Some(Ok(f)) => f,
            Some(Err(e)) => return Err(ImcpError::DecodeError(e)),
            None => return Ok(None),
        };

        if !client_addressed_to_self(self.address, &self.state, &frame) {
            return Ok(None);
        }

        let from_address = frame.from_address();
        let to_address = frame.to_address();
        let sequence = frame.sequence();

        match frame.payload() {
            FramePayload::Ack(acked_sequence) => {
                let acked_sequence = *acked_sequence;
                if let Some(pending_frame) = self.pending_frame.as_ref() {
                    if pending_frame.sequence() != acked_sequence {
                        return Ok(Some(frame));
                    }
                    if expected_sender(pending_frame) != from_address {
                        return Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck));
                    }
                    if matches!(
                        pending_frame.payload(),
                        FramePayload::Set(_) | FramePayload::SetAddress { .. }
                    ) {
                        self.pending_frame = None;
                        self.pending_frame_transmissions = 0;
                    }
                }
            }
            FramePayload::Pong(_) => {}
            FramePayload::SetAddress { address, id } => {
                if from_address != MASTER_ADDRESS {
                    return Ok(None);
                }
                if to_address != Address::Unicast(UNASSIGNED_ADDRESS) {
                    return Ok(None);
                }
                if AddressBitmap::index(*address).is_none() {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                        *address,
                    )));
                }
                match self.state {
                    ClientState::Joining(own_id) => {
                        if *id != own_id {
                            return Ok(None);
                        }
                        let assigned_address = *address;
                        self.address = assigned_address;
                        self.pending_frame = None;
                        self.pending_frame_transmissions = 0;
                        self.state = ClientState::Ready(own_id);
                        self.tx_sender
                            .send(Frame::new(
                                Address::Unicast(from_address),
                                self.address,
                                FramePayload::Ack(sequence),
                            ))
                            .await
                            .map_err(ImcpError::SendError)?;
                    }
                    ClientState::Ready(own_id) => {
                        if self.address != *address || own_id != *id {
                            return Ok(None);
                        }
                        self.tx_sender
                            .send(Frame::new(
                                Address::Unicast(from_address),
                                self.address,
                                FramePayload::Ack(sequence),
                            ))
                            .await
                            .map_err(ImcpError::SendError)?;
                        return Ok(None);
                    }
                    ClientState::NotReady => {
                        return Ok(None);
                    }
                }
            }
            FramePayload::ReleaseAddress(address) => {
                if from_address != MASTER_ADDRESS {
                    return Ok(None);
                }
                if AddressBitmap::index(*address).is_none() {
                    return Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                        *address,
                    )));
                }
                let ClientState::Ready(_) = self.state else {
                    return Ok(None);
                };
                if to_address != Address::Unicast(self.address) || *address != self.address {
                    return Ok(None);
                }
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Ack(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
                self.address = UNASSIGNED_ADDRESS;
                self.node_id = None;
                self.pending_frame = None;
                self.pending_frame_transmissions = 0;
                self.state = ClientState::NotReady;
            }
            FramePayload::Join(_) => {
                return Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                    FrameType::Join,
                )));
            }
            FramePayload::Set(_data) => {
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Ack(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
            }
            FramePayload::Ping => {
                self.tx_sender
                    .send(Frame::new(
                        Address::Unicast(from_address),
                        self.address,
                        FramePayload::Pong(sequence),
                    ))
                    .await
                    .map_err(ImcpError::SendError)?;
            }
            FramePayload::Data(_) => {}
        }
        Ok(Some(frame))
    }
}

impl<'rx_buf, 'parser_frame_buffer, R, S> From<ImcpClient<'rx_buf, 'parser_frame_buffer, R, S>>
    for Imcp<'rx_buf, 'parser_frame_buffer, R, S>
{
    fn from(client: ImcpClient<'rx_buf, 'parser_frame_buffer, R, S>) -> Self {
        let ImcpClient {
            tx_receiver,
            tx_sender,
            address,
            node_id,
            pending_frame,
            pending_frame_transmissions,
            next_sequence,
            frame_parser,
            state,
        } = client;
        Self {
            tx_receiver,
            tx_sender,
            address,
            node_id,
            pending_frame,
            pending_frame_transmissions,
            next_sequence,
            frame_parser,
            node_type: NodeType::Client(state),
        }
    }
}

#[cfg(feature = "test-utils")]
pub mod imcp_test {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use crate::{
        DecodeError, Imcp, NodeType,
        channel::*,
        frame::{Frame, MAX_ENCODED_FRAME_SIZE},
        parser::FrameParser,
    };

    #[derive(Clone)]
    pub struct MemorySender {
        frames: Arc<Mutex<VecDeque<Frame>>>,
    }

    pub struct MemoryReceiver {
        frames: Arc<Mutex<VecDeque<Frame>>>,
    }

    pub fn memory_channel() -> (MemorySender, MemoryReceiver) {
        let frames = Arc::new(Mutex::new(VecDeque::new()));
        (
            MemorySender {
                frames: Arc::clone(&frames),
            },
            MemoryReceiver { frames },
        )
    }

    impl Sender for MemorySender {
        type Error = std::convert::Infallible;

        async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
            self.frames.lock().unwrap().push_back(frame);
            Ok(())
        }
    }

    impl Receiver for MemoryReceiver {
        type Error = std::convert::Infallible;

        async fn receive(&mut self) -> Result<Frame, Self::Error> {
            Ok(self
                .frames
                .lock()
                .unwrap()
                .pop_front()
                .expect("memory receiver should have a frame"))
        }
    }

    pub fn decode_single_encoded_frame(bytes: &[u8]) -> Result<Frame, DecodeError> {
        let mut rx_buf = [0u8; MAX_ENCODED_FRAME_SIZE];
        let mut frame_buf = [0u8; MAX_ENCODED_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx_buf, &mut frame_buf);
        parser.write_data(bytes)?;
        parser
            .next_frame()
            .expect("encoded frame should contain a complete frame")
    }

    impl<'rx_buf, 'parser_frame_buffer, R: Receiver, S: Sender>
        Imcp<'rx_buf, 'parser_frame_buffer, R, S>
    {
        pub fn new(
            tx_receiver: R,
            tx_sender: S,
            address: u8,
            pending_frame: Option<Frame>,
            frame_parser: FrameParser<'rx_buf, 'parser_frame_buffer>,
            node_type: NodeType,
        ) -> Imcp<'rx_buf, 'parser_frame_buffer, R, S> {
            let pending_frame_transmissions = u8::from(pending_frame.is_some());
            Imcp {
                tx_receiver,
                tx_sender,
                address,
                node_id: None,
                pending_frame,
                pending_frame_transmissions,
                next_sequence: 0,
                frame_parser,
                node_type,
            }
        }

        pub fn address(&self) -> u8 {
            self.address
        }

        pub fn node_type(&self) -> &NodeType {
            &self.node_type
        }

        pub fn master_address_in_use(&self, address: u8) -> bool {
            match &self.node_type {
                NodeType::Master(state) => state.address_in_use(address),
                NodeType::Client(_) => false,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use core::convert::Infallible;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use heapless::Vec as HeaplessVec;

    use super::*;
    use crate::parser::FrameParser;

    #[derive(Default)]
    struct TestSender {
        sent: std::vec::Vec<Frame>,
    }

    impl Sender for TestSender {
        type Error = Infallible;

        async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
            self.sent.push(frame);
            Ok(())
        }
    }

    #[derive(Clone)]
    struct QueueSender {
        frames: Arc<Mutex<VecDeque<Frame>>>,
    }

    impl QueueSender {
        fn push(&self, frame: Frame) {
            self.frames.lock().unwrap().push_back(frame);
        }
    }

    impl Sender for QueueSender {
        type Error = Infallible;

        async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
            self.push(frame);
            Ok(())
        }
    }

    struct QueueReceiver {
        frames: Arc<Mutex<VecDeque<Frame>>>,
    }

    impl Receiver for QueueReceiver {
        type Error = Infallible;

        async fn receive(&mut self) -> Result<Frame, Self::Error> {
            Ok(self
                .frames
                .lock()
                .unwrap()
                .pop_front()
                .expect("queue receiver should have a frame"))
        }
    }

    fn queue() -> (QueueSender, QueueReceiver) {
        let frames = Arc::new(Mutex::new(VecDeque::new()));
        (
            QueueSender {
                frames: Arc::clone(&frames),
            },
            QueueReceiver { frames },
        )
    }

    struct PriorityReceiver {
        urgent: VecDeque<Frame>,
        application: VecDeque<Frame>,
    }

    impl Receiver for PriorityReceiver {
        type Error = Infallible;

        async fn receive(&mut self) -> Result<Frame, Self::Error> {
            Ok(self
                .urgent
                .pop_front()
                .or_else(|| self.application.pop_front())
                .expect("priority receiver should have a frame"))
        }

        fn try_receive_urgent(&mut self) -> Result<Option<Frame>, Self::Error> {
            Ok(self.urgent.pop_front())
        }
    }

    fn encode_frame(frame: &Frame) -> std::vec::Vec<u8> {
        let mut raw = [0u8; MAX_ENCODED_FRAME_SIZE];
        let len = frame.encode(&mut raw).unwrap();
        raw[..len].to_vec()
    }

    fn decode_frame(bytes: &[u8]) -> Frame {
        let mut rx = [0u8; MAX_ENCODED_FRAME_SIZE * 2];
        let mut frame_buf = [0u8; MAX_FRAME_SIZE];
        let mut parser = FrameParser::new(&mut rx, &mut frame_buf);
        parser.write_data(bytes).unwrap();
        parser.next_frame().unwrap().unwrap()
    }

    type Node = Imcp<'static, 'static, QueueReceiver, QueueSender>;

    struct Harness {
        master: Node,
        client: Node,
        master_injector: QueueSender,
        client_injector: QueueSender,
    }

    fn new_harness() -> Harness {
        let (master_sender, master_receiver) = queue();
        let master_injector = master_sender.clone();
        let (client_sender, client_receiver) = queue();
        let client_injector = client_sender.clone();

        let master = Imcp::new_master(
            master_receiver,
            master_sender,
            Box::leak(Box::new([0u8; 256])),
            Box::leak(Box::new([0u8; 256])),
        );
        let client = Imcp::new_client(
            client_receiver,
            client_sender,
            Box::leak(Box::new([0u8; 256])),
            Box::leak(Box::new([0u8; 256])),
        );

        Harness {
            master,
            client,
            master_injector,
            client_injector,
        }
    }

    fn fresh_client() -> (Node, QueueSender) {
        let (sender, receiver) = queue();
        let injector = sender.clone();
        (
            Imcp::new_client(
                receiver,
                sender,
                Box::leak(Box::new([0u8; 256])),
                Box::leak(Box::new([0u8; 256])),
            ),
            injector,
        )
    }

    async fn join_with(master: &mut Node, client: &mut Node, id: u32) -> u8 {
        client.send_join(id).await.unwrap();
        let join_bytes = client.write_tick().await.unwrap();
        master.read_tick(&join_bytes).await.unwrap();
        let set_address_bytes = master.write_tick().await.unwrap();
        let set_address = decode_frame(&set_address_bytes);
        let FramePayload::SetAddress { address, .. } = set_address.payload() else {
            panic!("expected SetAddress");
        };
        let assigned = *address;
        client.read_tick(&set_address_bytes).await.unwrap();
        let ack_bytes = client.write_tick().await.unwrap();
        master.read_tick(&ack_bytes).await.unwrap();
        assert_eq!(master.pending_response_count(), 0);
        assigned
    }

    async fn join_client(harness: &mut Harness, id: u32) -> u8 {
        join_with(&mut harness.master, &mut harness.client, id).await
    }

    #[test]
    fn write_tick_assigns_a_new_sequence_and_retries_reuse_it() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            harness.client.send_join(0x1234_5678).await.unwrap();

            let first = decode_frame(&harness.client.write_tick().await.unwrap());
            let second = decode_frame(&harness.client.write_tick().await.unwrap());

            assert_eq!(first.payload(), &FramePayload::Join(0x1234_5678));
            assert_eq!(second.payload(), &FramePayload::Join(0x1234_5678));
            assert_eq!(first.sequence(), second.sequence());
            assert_eq!(harness.client.pending_frame.as_ref(), Some(&second));
        });
    }

    #[test]
    fn join_set_address_and_ack_use_sequence_numbers() {
        futures::executor::block_on(async {
            let mut harness = new_harness();

            harness.client.send_join(0xCAFE_BABE).await.unwrap();
            let join = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(join.payload(), &FramePayload::Join(0xCAFE_BABE));
            let join_sequence = join.sequence();

            harness
                .master
                .read_tick(&encode_frame(&join))
                .await
                .unwrap();
            let set_address = decode_frame(&harness.master.write_tick().await.unwrap());
            assert!(matches!(
                set_address.payload(),
                FramePayload::SetAddress {
                    address: 0x02,
                    id: 0xCAFE_BABE
                }
            ));
            assert_eq!(join.sequence(), join_sequence);

            harness
                .client
                .read_tick(&encode_frame(&set_address))
                .await
                .unwrap();
            let ack = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(ack.payload(), &FramePayload::Ack(set_address.sequence()));
            assert_eq!(ack.to_address(), Address::Unicast(MASTER_ADDRESS));

            harness.master.read_tick(&encode_frame(&ack)).await.unwrap();
            assert_eq!(harness.master.pending_response_count(), 0);
            assert!(matches!(
                &harness.master.node_type,
                NodeType::Master(state) if state.address_in_use(0x02)
            ));
        });
    }

    #[test]
    fn master_release_address_frees_it_for_the_next_join() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            assert_eq!(join_client(&mut harness, 0x1111_1111).await, 0x02);

            harness.master.release_address(0x02).await.unwrap();
            let release = decode_frame(&harness.master.write_tick().await.unwrap());
            assert_eq!(release.payload(), &FramePayload::ReleaseAddress(0x02));
            assert_eq!(release.to_address(), Address::Unicast(0x02));

            harness
                .client
                .read_tick(&encode_frame(&release))
                .await
                .unwrap();
            assert_eq!(harness.client.address, UNASSIGNED_ADDRESS);
            assert!(matches!(
                harness.client.node_type,
                NodeType::Client(ClientState::NotReady)
            ));

            let ack = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(ack.payload(), &FramePayload::Ack(release.sequence()));
            harness.master.read_tick(&encode_frame(&ack)).await.unwrap();

            let NodeType::Master(master_state) = &harness.master.node_type else {
                panic!("expected master");
            };
            assert!(!master_state.address_in_use(0x02));

            let (mut next_client, _injector) = fresh_client();
            assert_eq!(
                join_with(&mut harness.master, &mut next_client, 0x2222_2222).await,
                0x02
            );
        });
    }

    #[test]
    fn release_without_ack_keeps_the_address_reserved() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            assert_eq!(join_client(&mut harness, 0x1111_1111).await, 0x02);
            harness.master.release_address(0x02).await.unwrap();
            let release = decode_frame(&harness.master.write_tick().await.unwrap());

            assert_eq!(harness.master.pending_response_count(), 1);
            assert_eq!(
                harness
                    .master
                    .retry_tick()
                    .unwrap()
                    .map(|bytes| decode_frame(&bytes).sequence()),
                Some(release.sequence())
            );
            assert_eq!(
                harness
                    .master
                    .retry_tick()
                    .unwrap()
                    .map(|bytes| decode_frame(&bytes).sequence()),
                Some(release.sequence())
            );
            assert!(harness.master.retry_tick().unwrap().is_none());
            assert_eq!(harness.master.pending_response_count(), 0);

            let NodeType::Master(master_state) = &harness.master.node_type else {
                panic!("expected master");
            };
            assert!(master_state.address_in_use(0x02));

            let (mut next_client, _injector) = fresh_client();
            assert_eq!(
                join_with(&mut harness.master, &mut next_client, 0x3333_3333).await,
                0x03
            );
        });
    }

    #[test]
    fn client_ignores_release_address_with_wrong_payload_or_state() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1111_1111).await;

            let wrong_payload = Frame::with_seq(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                100,
                FramePayload::ReleaseAddress(0x03),
            );
            assert_eq!(
                harness
                    .client
                    .read_tick(&encode_frame(&wrong_payload))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(harness.client.address, 0x02);

            let mut joining = new_harness();
            joining.client.send_join(0x2222_2222).await.unwrap();
            let release = Frame::with_seq(
                Address::Unicast(UNASSIGNED_ADDRESS),
                MASTER_ADDRESS,
                101,
                FramePayload::ReleaseAddress(0x02),
            );
            assert_eq!(
                joining
                    .client
                    .read_tick(&encode_frame(&release))
                    .await
                    .unwrap(),
                None
            );
            assert!(matches!(
                joining.client.node_type,
                NodeType::Client(ClientState::Joining(0x2222_2222))
            ));
        });
    }

    #[test]
    fn duplicate_release_address_is_ignored_after_release() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1111_1111).await;
            harness.master.release_address(0x02).await.unwrap();
            let release = decode_frame(&harness.master.write_tick().await.unwrap());
            harness
                .client
                .read_tick(&encode_frame(&release))
                .await
                .unwrap();
            let ack = decode_frame(&harness.client.write_tick().await.unwrap());
            harness.master.read_tick(&encode_frame(&ack)).await.unwrap();

            assert_eq!(harness.client.address, UNASSIGNED_ADDRESS);
            assert_eq!(
                harness
                    .client
                    .read_tick(&encode_frame(&release))
                    .await
                    .unwrap(),
                None
            );
            assert!(harness.client.pending_frame.is_none());
        });
    }

    #[test]
    fn master_ack_with_wrong_sender_is_rejected_and_keeps_the_response_pending() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let address = join_client(&mut harness, 0x1111_1111).await;
            harness.master_injector.push(Frame::new(
                Address::Unicast(address),
                MASTER_ADDRESS,
                FramePayload::Set(HeaplessVec::from_slice(&[0x10]).unwrap()),
            ));
            let set = decode_frame(&harness.master.write_tick().await.unwrap());

            let wrong_ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x77,
                200,
                FramePayload::Ack(set.sequence()),
            );
            assert_eq!(
                harness.master.read_tick(&encode_frame(&wrong_ack)).await,
                Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck))
            );
            assert_eq!(harness.master.pending_response_count(), 1);
        });
    }

    #[test]
    fn unknown_ack_is_ignored_silently() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x42,
                300,
                FramePayload::Ack(0xDEAD_BEEF),
            );
            assert!(
                harness
                    .master
                    .read_tick(&encode_frame(&ack))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(harness.master.pending_response_count(), 0);
        });
    }

    #[test]
    fn master_ack_removes_only_the_matching_response() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let address = join_client(&mut harness, 0x1111_1111).await;
            for value in [0x10, 0x20] {
                harness.master_injector.push(Frame::new(
                    Address::Unicast(address),
                    MASTER_ADDRESS,
                    FramePayload::Set(HeaplessVec::from_slice(&[value]).unwrap()),
                ));
            }
            let first = decode_frame(&harness.master.write_tick().await.unwrap());
            let second = decode_frame(&harness.master.write_tick().await.unwrap());
            assert_eq!(harness.master.pending_response_count(), 2);

            let ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                address,
                301,
                FramePayload::Ack(second.sequence()),
            );
            harness.master.read_tick(&encode_frame(&ack)).await.unwrap();
            assert_eq!(harness.master.pending_response_count(), 1);

            let retry = decode_frame(&harness.master.retry_tick().unwrap().unwrap());
            assert_eq!(retry.sequence(), first.sequence());
        });
    }

    #[test]
    fn master_lru_retries_least_recently_used_first_and_evicts_oldest() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let address = join_client(&mut harness, 0x1111_1111).await;
            let mut sequences = HeaplessVec::<u32, MAX_PENDING_RESPONSES>::new();
            for value in 0..MAX_PENDING_RESPONSES {
                harness.master_injector.push(Frame::new(
                    Address::Unicast(address),
                    MASTER_ADDRESS,
                    FramePayload::Set(HeaplessVec::from_slice(&[value as u8]).unwrap()),
                ));
                let sent = decode_frame(&harness.master.write_tick().await.unwrap());
                sequences.push(sent.sequence()).unwrap();
            }
            assert_eq!(
                harness.master.pending_response_count(),
                MAX_PENDING_RESPONSES
            );

            harness.master_injector.push(Frame::new(
                Address::Unicast(address),
                MASTER_ADDRESS,
                FramePayload::Set(HeaplessVec::from_slice(&[0xFF]).unwrap()),
            ));
            let extra = decode_frame(&harness.master.write_tick().await.unwrap());
            assert_eq!(
                harness.master.pending_response_count(),
                MAX_PENDING_RESPONSES
            );

            let evicted_ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                address,
                400,
                FramePayload::Ack(sequences[0]),
            );
            harness
                .master
                .read_tick(&encode_frame(&evicted_ack))
                .await
                .unwrap();
            assert_eq!(
                harness.master.pending_response_count(),
                MAX_PENDING_RESPONSES
            );

            let newest_ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                address,
                401,
                FramePayload::Ack(extra.sequence()),
            );
            harness
                .master
                .read_tick(&encode_frame(&newest_ack))
                .await
                .unwrap();
            assert_eq!(
                harness.master.pending_response_count(),
                MAX_PENDING_RESPONSES - 1
            );
        });
    }

    #[test]
    fn client_set_gets_ack_with_the_set_sequence() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1111_1111).await;
            harness.master_injector.push(Frame::new(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                FramePayload::Set(HeaplessVec::from_slice(&[0xAA]).unwrap()),
            ));
            let set = decode_frame(&harness.master.write_tick().await.unwrap());
            harness.client.read_tick(&encode_frame(&set)).await.unwrap();
            let ack = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(ack.payload(), &FramePayload::Ack(set.sequence()));
            assert_eq!(ack.from_address(), 0x02);
            assert_eq!(ack.to_address(), Address::Unicast(MASTER_ADDRESS));
        });
    }

    #[test]
    fn ping_and_pong_use_the_ping_sequence() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1111_1111).await;
            harness.master_injector.push(Frame::new(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                FramePayload::Ping,
            ));
            let ping = decode_frame(&harness.master.write_tick().await.unwrap());
            harness
                .client
                .read_tick(&encode_frame(&ping))
                .await
                .unwrap();
            let pong = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(pong.payload(), &FramePayload::Pong(ping.sequence()));
            harness
                .master
                .read_tick(&encode_frame(&pong))
                .await
                .unwrap();
            assert_eq!(harness.master.pending_response_count(), 0);
        });
    }

    #[test]
    fn client_ignores_ack_for_a_different_sequence() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1111_1111).await;
            harness.client_injector.push(Frame::new(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                FramePayload::Set(HeaplessVec::from_slice(&[0x10]).unwrap()),
            ));
            let set = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(harness.client.pending_response_count(), 1);

            let stale_ack = Frame::with_seq(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                500,
                FramePayload::Ack(set.sequence().wrapping_add(1)),
            );
            assert!(
                harness
                    .client
                    .read_tick(&encode_frame(&stale_ack))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(harness.client.pending_frame.is_some());

            let ack = Frame::with_seq(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                501,
                FramePayload::Ack(set.sequence()),
            );
            harness.client.read_tick(&encode_frame(&ack)).await.unwrap();
            assert!(harness.client.pending_frame.is_none());
        });
    }

    #[test]
    fn duplicate_set_address_is_acknowledged_again() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            join_client(&mut harness, 0x1234_ABCD).await;
            let duplicate = Frame::with_seq(
                Address::Unicast(UNASSIGNED_ADDRESS),
                MASTER_ADDRESS,
                600,
                FramePayload::SetAddress {
                    address: 0x02,
                    id: 0x1234_ABCD,
                },
            );
            assert_eq!(
                harness
                    .client
                    .read_tick(&encode_frame(&duplicate))
                    .await
                    .unwrap(),
                None
            );
            let ack = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(ack.payload(), &FramePayload::Ack(600));
            assert_eq!(ack.from_address(), 0x02);
        });
    }

    #[test]
    fn master_and_client_reject_wrong_direction_frames() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let set_address = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                700,
                FramePayload::SetAddress {
                    address: 0x03,
                    id: 0x1111_2222,
                },
            );
            assert_eq!(
                harness.master.read_tick(&encode_frame(&set_address)).await,
                Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                    FrameType::SetAddress
                )))
            );

            let release = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                701,
                FramePayload::ReleaseAddress(0x02),
            );
            assert_eq!(
                harness.master.read_tick(&encode_frame(&release)).await,
                Err(ImcpError::ProtocolError(ProtocolError::InvalidFrameType(
                    FrameType::ReleaseAddress
                )))
            );

            let join = Frame::with_seq(
                Address::Unicast(UNASSIGNED_ADDRESS),
                MASTER_ADDRESS,
                702,
                FramePayload::Join(0x1111_2222),
            );
            // An unassigned client ignores non-SetAddress frames to 0x00
            // rather than responding from address 0x00.
            assert_eq!(
                harness.client.read_tick(&encode_frame(&join)).await,
                Ok(None)
            );
        });
    }

    #[test]
    fn master_release_requires_an_assigned_address() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            assert_eq!(
                harness.master.release_address(0x02).await,
                Err(ImcpError::ProtocolError(ProtocolError::AddressNotAssigned))
            );
            assert_eq!(
                harness.master.release_address(MASTER_ADDRESS).await,
                Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                    MASTER_ADDRESS
                )))
            );
        });
    }

    #[test]
    fn address_allocation_scans_for_the_lowest_free_address() {
        let mut state = MasterState::new();
        assert_eq!(state.allocate_address(), Ok(0x02));
        assert_eq!(state.allocate_address(), Ok(0x03));
        state.release_address(0x02);
        assert_eq!(state.allocate_address(), Ok(0x02));
    }

    #[test]
    fn address_pool_exhausts_after_every_client_address() {
        let mut state = MasterState::new();
        for _ in 0..CLIENT_ADDRESS_COUNT {
            state.allocate_address().unwrap();
        }
        assert_eq!(
            state.allocate_address(),
            Err(ProtocolError::AddressPoolExhausted)
        );
    }

    #[test]
    fn restart_client_starts_a_new_join_sequence_without_reusing_the_old_one() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            harness.client.send_join(0x1111_1111).await.unwrap();
            let first = decode_frame(&harness.client.write_tick().await.unwrap());
            harness.client.restart_client(0x2222_2222).await.unwrap();
            let second = decode_frame(&harness.client.write_tick().await.unwrap());
            assert_eq!(second.payload(), &FramePayload::Join(0x2222_2222));
            assert_ne!(first.sequence(), second.sequence());
        });
    }

    #[test]
    fn urgent_response_is_sent_before_a_pending_set_retry() {
        futures::executor::block_on(async {
            let pending_set = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                10,
                FramePayload::Set(HeaplessVec::from_slice(&[0x10]).unwrap()),
            );
            let urgent_ack = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                11,
                FramePayload::Ack(0x1234),
            );
            let queued_data = Frame::new(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                FramePayload::Data(HeaplessVec::new()),
            );
            let receiver = PriorityReceiver {
                urgent: VecDeque::from([urgent_ack.clone()]),
                application: VecDeque::from([queued_data.clone()]),
            };
            let mut imcp = Imcp {
                tx_receiver: receiver,
                tx_sender: TestSender::default(),
                address: 0x02,
                node_id: Some(0x1234),
                pending_frame: Some(pending_set.clone()),
                pending_frame_transmissions: 1,
                next_sequence: 0,
                frame_parser: FrameParser::new(
                    Box::leak(Box::new([0u8; 64])),
                    Box::leak(Box::new([0u8; 64])),
                ),
                node_type: NodeType::Client(ClientState::Ready(0x1234)),
            };

            let sent = decode_frame(&imcp.write_tick().await.unwrap());
            assert_eq!(sent.payload(), urgent_ack.payload());
            assert_eq!(imcp.pending_frame, Some(pending_set.clone()));

            let retry = decode_frame(&imcp.write_tick().await.unwrap());
            assert_eq!(retry.payload(), pending_set.payload());
            assert_eq!(retry.sequence(), pending_set.sequence());

            let ack = Frame::with_seq(
                Address::Unicast(0x02),
                MASTER_ADDRESS,
                12,
                FramePayload::Ack(pending_set.sequence()),
            );
            imcp.read_tick(&encode_frame(&ack)).await.unwrap();
            assert!(imcp.pending_frame.is_none());

            let data = decode_frame(&imcp.write_tick().await.unwrap());
            assert_eq!(data.payload(), queued_data.payload());
        });
    }

    #[test]
    fn urgent_non_response_does_not_overwrite_a_pending_join() {
        futures::executor::block_on(async {
            let pending_join = Frame::new(
                Address::Unicast(MASTER_ADDRESS),
                UNASSIGNED_ADDRESS,
                FramePayload::Join(0x1234),
            );
            let urgent_set = Frame::new(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                FramePayload::Set(HeaplessVec::from_slice(&[0x10]).unwrap()),
            );
            let receiver = PriorityReceiver {
                urgent: VecDeque::from([urgent_set]),
                application: VecDeque::new(),
            };
            let mut imcp = Imcp {
                tx_receiver: receiver,
                tx_sender: TestSender::default(),
                address: UNASSIGNED_ADDRESS,
                node_id: Some(0x1234),
                pending_frame: Some(pending_join.clone()),
                pending_frame_transmissions: 0,
                next_sequence: 0,
                frame_parser: FrameParser::new(
                    Box::leak(Box::new([0u8; 64])),
                    Box::leak(Box::new([0u8; 64])),
                ),
                node_type: NodeType::Client(ClientState::Joining(0x1234)),
            };

            let sent = decode_frame(&imcp.write_tick().await.unwrap());
            assert_eq!(sent.payload(), pending_join.payload());
            assert!(matches!(sent.payload(), FramePayload::Join(0x1234)));
            assert_eq!(imcp.pending_response_count(), 1);
            assert_eq!(imcp.pending_frame_transmissions, 1);
            assert!(matches!(
                imcp.pending_frame.as_ref().map(Frame::payload),
                Some(FramePayload::Join(0x1234))
            ));
        });
    }

    #[test]
    fn complete_frames_buffered_after_read_tick_are_reported() {
        futures::executor::block_on(async {
            let frame1 = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                1,
                FramePayload::Ping,
            );
            let frame2 = Frame::with_seq(
                Address::Unicast(MASTER_ADDRESS),
                0x02,
                2,
                FramePayload::Pong(1),
            );
            let mut encoded = encode_frame(&frame1);
            encoded.extend(encode_frame(&frame2));
            let mut harness = new_harness();

            assert!(!harness.master.has_complete_frame());
            assert_eq!(
                harness
                    .master
                    .read_tick(&encoded)
                    .await
                    .unwrap()
                    .unwrap()
                    .payload(),
                &FramePayload::Ping
            );
            assert!(harness.master.has_complete_frame());
            assert_eq!(
                harness
                    .master
                    .read_tick(&[])
                    .await
                    .unwrap()
                    .unwrap()
                    .payload(),
                &FramePayload::Pong(1)
            );
            assert!(!harness.master.has_complete_frame());
        });
    }
    #[test]
    fn address_bitmap_remove_clears_the_requested_bit() {
        let mut bitmap = AddressBitmap::new();
        assert!(bitmap.insert(0x13));
        assert!(bitmap.contains(0x13));
        assert!(bitmap.remove(0x13));
        assert!(!bitmap.contains(0x13));
    }

    #[test]
    fn release_rejects_an_address_with_a_pending_assignment() {
        let mut state = MasterState::new();
        let address = state.allocate_address().unwrap();
        state.pending_assignment = Some((7, address));
        assert_eq!(
            state.begin_release(address),
            Err(ProtocolError::AddressNotAssigned)
        );
        state.pending_assignment = None;
        assert_eq!(state.begin_release(address), Ok(()));
    }

    #[test]
    fn release_state_is_visible_and_cancellable() {
        let mut state = MasterState::new();
        let address = state.allocate_address().unwrap();
        assert_eq!(state.begin_release(address), Ok(()));
        assert!(state.is_releasing(address));
        state.cancel_release(address);
        assert!(!state.is_releasing(address));
        assert!(state.address_in_use(address));
    }

    #[test]
    fn response_expectation_only_tracks_unicast_reliable_frames() {
        let unicast = Address::Unicast(0x02);
        let broadcast = Address::Broadcast;
        assert_eq!(
            response_expectation(&Frame::with_seq(
                broadcast,
                0x01,
                1,
                FramePayload::Set(HeaplessVec::new())
            )),
            None
        );
        assert_eq!(
            response_expectation(&Frame::with_seq(broadcast, 0x01, 2, FramePayload::Ping)),
            None
        );
        assert_eq!(
            response_expectation(&Frame::with_seq(
                unicast,
                0x01,
                3,
                FramePayload::Set(HeaplessVec::new())
            )),
            Some(ResponseExpectation::Ack)
        );
        assert_eq!(
            response_expectation(&Frame::with_seq(unicast, 0x01, 4, FramePayload::Ping)),
            Some(ResponseExpectation::Pong)
        );
    }

    #[test]
    fn complete_pong_does_not_match_an_ack_expectation_with_the_same_sequence() {
        let mut state = MasterState::new();
        let to = Address::Unicast(0x02);
        state.track_response(&Frame::with_seq(
            to,
            0x01,
            10,
            FramePayload::Set(HeaplessVec::new()),
        ));
        state.track_response(&Frame::with_seq(to, 0x01, 11, FramePayload::Ping));
        assert_eq!(state.complete_pong(0x02, 10), PongCompletion::Unknown);
        assert_eq!(state.pending_response_count(), 2);
        assert_eq!(state.complete_pong(0x02, 11), PongCompletion::Completed);
        assert_eq!(state.pending_response_count(), 1);
    }

    #[test]
    fn apply_response_failure_clears_a_pending_assignment() {
        let mut state = MasterState::new();
        let address = state.allocate_address().unwrap();
        state.pending_assignment = Some((7, address));
        let response = PendingResponse {
            frame: Frame::with_seq(
                Address::Unicast(UNASSIGNED_ADDRESS),
                MASTER_ADDRESS,
                9,
                FramePayload::SetAddress { address, id: 7 },
            ),
            expectation: ResponseExpectation::Ack,
            transmissions: MAX_RESPONSE_TRANSMISSIONS,
        };
        state.apply_response_failure(&response);
        assert_eq!(state.pending_assignment, None);
        assert!(state.address_in_use(address));
    }

    #[test]
    fn apply_response_failure_cancels_a_release_but_keeps_the_address() {
        let mut state = MasterState::new();
        let address = state.allocate_address().unwrap();
        assert_eq!(state.begin_release(address), Ok(()));
        let response = PendingResponse {
            frame: Frame::with_seq(
                Address::Unicast(address),
                MASTER_ADDRESS,
                10,
                FramePayload::ReleaseAddress(address),
            ),
            expectation: ResponseExpectation::Ack,
            transmissions: MAX_RESPONSE_TRANSMISSIONS,
        };
        state.apply_response_failure(&response);
        assert!(!state.is_releasing(address));
        assert!(state.address_in_use(address));
    }

    #[test]
    fn assign_frame_sequence_increments_for_direct_encoding() {
        futures::executor::block_on(async {
            let mut harness = new_harness();
            let mut frame = Frame::new(Address::Unicast(MASTER_ADDRESS), 0x02, FramePayload::Ping);
            harness.master.assign_frame_sequence(&mut frame);
            assert_eq!(frame.sequence(), 0);
            harness.master.assign_frame_sequence(&mut frame);
            assert_eq!(frame.sequence(), 1);
        });
    }

    #[test]
    fn slim_client_storage_avoids_master_state() {
        type SlimClient = ImcpClient<'static, 'static, QueueReceiver, QueueSender>;
        type FullNode = Imcp<'static, 'static, QueueReceiver, QueueSender>;

        let client_size = core::mem::size_of::<SlimClient>();
        let full_size = core::mem::size_of::<FullNode>();
        let master_size = core::mem::size_of::<MasterState>();
        let client_state_size = core::mem::size_of::<ClientState>();

        assert!(
            client_size + master_size <= full_size + client_state_size,
            "slim client {client_size} bytes should avoid sending MasterState {master_size} bytes (full node {full_size} bytes)"
        );
        assert!(full_size - client_size >= 1024);
    }
}
