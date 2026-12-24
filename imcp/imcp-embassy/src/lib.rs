#![cfg_attr(not(test), no_std)]

use core::convert::Infallible;

use embassy_sync::{
    blocking_mutex::raw::RawMutex,
    channel::{TryReceiveError, TrySendError},
};
use imcp::{
    channel::{Receiver, Sender, SyncReceiver, SyncSender},
    frame::Frame,
};

pub struct EmbassySender<'ch, M: RawMutex, const N: usize> {
    sender: embassy_sync::channel::Sender<'ch, M, Frame, N>,
}

pub struct EmbassyReceiver<'ch, M: RawMutex, const N: usize> {
    receiver: embassy_sync::channel::Receiver<'ch, M, Frame, N>,
}

pub fn new<'ch, M: RawMutex, const N: usize>(
    sender: embassy_sync::channel::Sender<'ch, M, Frame, N>,
    receiver: embassy_sync::channel::Receiver<'ch, M, Frame, N>,
) -> (EmbassySender<'ch, M, N>, EmbassyReceiver<'ch, M, N>) {
    (EmbassySender { sender }, EmbassyReceiver { receiver })
}

impl<'ch, M: RawMutex, const N: usize> Sender for EmbassySender<'ch, M, N> {
    type Error = Infallible;

    async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
        self.sender.send(frame).await;
        Ok(())
    }
}

impl<'ch, M: RawMutex, const N: usize> Receiver for EmbassyReceiver<'ch, M, N> {
    type Error = Infallible;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        Ok(self.receiver.receive().await)
    }
}

impl<'ch, M: RawMutex, const N: usize> SyncSender<TrySendError<Frame>>
    for EmbassySender<'ch, M, N>
{
    fn send(&mut self, frame: Frame) -> Result<(), TrySendError<Frame>> {
        self.sender.try_send(frame)
    }
}

impl<'ch, M: RawMutex, const N: usize> SyncReceiver<TryReceiveError>
    for EmbassyReceiver<'ch, M, N>
{
    fn receive(&mut self) -> Result<Frame, TryReceiveError> {
        self.receiver.try_receive()
    }
}

#[cfg(test)]
mod tests {
    use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
    use futures::executor::block_on;
    use imcp::{error::*, frame::*, parser::FrameParser, *};

    use crate::{EmbassyReceiver, EmbassySender};

    fn encode(frame: &Frame) -> std::vec::Vec<u8> {
        let mut bytes = [0u8; MAX_ENCODED_FRAME_SIZE];
        let len = frame.encode(&mut bytes).expect("frame fits");
        bytes[..len].to_vec()
    }

    #[test]
    fn test_read_tick_ignore_broadcast_ack() {
        block_on(async {
            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 5> = Channel::new();

            let mut rx_buffer = [0u8; 256];
            let mut parser_frame_buffer = [0u8; 256];
            let frame_parser = FrameParser::new(&mut rx_buffer, &mut parser_frame_buffer);

            let sender = EmbassySender {
                sender: FRAME_CHANNEL.sender(),
            };

            let receiver = EmbassyReceiver {
                receiver: FRAME_CHANNEL.receiver(),
            };

            let mut imcp = Imcp::new(
                receiver,
                sender,
                0x02,
                None,
                frame_parser,
                NodeType::Client(ClientState::Ready(0x22)),
            );

            let data = encode(&Frame::with_seq(
                Address::Unicast(0x02),
                0x01,
                7,
                FramePayload::Ack(9),
            ));
            let frame = imcp.read_tick(&data).await.unwrap().unwrap();
            assert_eq!(frame.payload(), &FramePayload::Ack(9));
        });
    }

    #[test]
    fn test_read_tick_unexpected_ack() {
        block_on(async {
            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 5> = Channel::new();

            let mut rx_buffer = [0u8; 256];
            let mut parser_frame_buffer = [0u8; 256];
            let frame_parser = FrameParser::new(&mut rx_buffer, &mut parser_frame_buffer);

            let sender = EmbassySender {
                sender: FRAME_CHANNEL.sender(),
            };

            let receiver = EmbassyReceiver {
                receiver: FRAME_CHANNEL.receiver(),
            };

            let pending = Frame::with_seq(
                Address::Unicast(0x01),
                0x02,
                42,
                FramePayload::Set(Default::default()),
            );
            let mut imcp = Imcp::new(
                receiver,
                sender,
                0x02,
                Some(pending),
                frame_parser,
                NodeType::Client(ClientState::Ready(0x22)),
            );

            let data = encode(&Frame::with_seq(
                Address::Unicast(0x02),
                0x03,
                43,
                FramePayload::Ack(42),
            ));
            assert_eq!(
                imcp.read_tick(&data).await,
                Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck))
            );
        });
    }

    #[test]
    fn test_read_tick_other_set_address_client() {
        block_on(async {
            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 5> = Channel::new();

            let mut rx_buffer = [0u8; 256];
            let mut parser_frame_buffer = [0u8; 256];
            let frame_parser = FrameParser::new(&mut rx_buffer, &mut parser_frame_buffer);

            let sender = EmbassySender {
                sender: FRAME_CHANNEL.sender(),
            };

            let receiver = EmbassyReceiver {
                receiver: FRAME_CHANNEL.receiver(),
            };

            let mut imcp = Imcp::new(
                receiver,
                sender,
                0x02,
                None,
                frame_parser,
                NodeType::Client(ClientState::NotReady),
            );

            imcp.send_join(11).await.unwrap();
            let data = encode(&Frame::with_seq(
                Address::Unicast(0x00),
                0x01,
                10,
                FramePayload::SetAddress {
                    address: 0x02,
                    id: 12,
                },
            ));
            assert_eq!(imcp.read_tick(&data).await, Ok(None));
        });
    }

    #[test]
    fn test_read_tick_set_address_client() {
        block_on(async {
            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 5> = Channel::new();

            let mut rx_buffer = [0u8; 256];
            let mut parser_frame_buffer = [0u8; 256];
            let frame_parser = FrameParser::new(&mut rx_buffer, &mut parser_frame_buffer);

            let sender = EmbassySender {
                sender: FRAME_CHANNEL.sender(),
            };

            let receiver = EmbassyReceiver {
                receiver: FRAME_CHANNEL.receiver(),
            };

            let mut imcp = Imcp::new(
                receiver,
                sender,
                0x00,
                None,
                frame_parser,
                NodeType::Client(ClientState::NotReady),
            );

            imcp.send_join(12).await.unwrap();
            imcp.write_tick().await.unwrap();

            let data = encode(&Frame::with_seq(
                Address::Unicast(0x00),
                0x01,
                10,
                FramePayload::SetAddress {
                    address: 0x02,
                    id: 12,
                },
            ));
            let frame = imcp.read_tick(&data).await.unwrap().unwrap();
            assert_eq!(frame.payload().frame_type(), FrameType::SetAddress);
            assert_eq!(imcp.address(), 2);
        });
    }

    #[test]
    fn new_adapters_send_and_receive_frames() {
        block_on(async {
            use imcp::channel::{Receiver, Sender};

            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 2> = Channel::new();
            let (mut sender, mut receiver) =
                crate::new(FRAME_CHANNEL.sender(), FRAME_CHANNEL.receiver());
            let frame = Frame::with_seq(Address::Unicast(0x01), 0x02, 7, FramePayload::Ping);

            Sender::send(&mut sender, frame.clone()).await.unwrap();
            let received = Receiver::receive(&mut receiver).await.unwrap();

            assert_eq!(received, frame);
        });
    }

    #[test]
    fn full_channel_reports_full_and_default_try_receive_urgent_is_none() {
        block_on(async {
            use embassy_sync::channel::{TryReceiveError, TrySendError};
            use imcp::channel::{Receiver, SyncReceiver, SyncSender};

            static FRAME_CHANNEL: Channel<CriticalSectionRawMutex, Frame, 1> = Channel::new();
            let (mut sender, mut receiver) =
                crate::new(FRAME_CHANNEL.sender(), FRAME_CHANNEL.receiver());
            let first = Frame::with_seq(Address::Unicast(0x01), 0x02, 8, FramePayload::Ping);
            let second = Frame::with_seq(Address::Unicast(0x01), 0x02, 9, FramePayload::Ack(0xAA));

            SyncSender::send(&mut sender, first.clone()).unwrap();
            assert_eq!(
                SyncSender::send(&mut sender, second.clone()),
                Err(TrySendError::Full(second.clone()))
            );
            // The embassy FIFO has no separate priority lane, so the default
            // Receiver::try_receive_urgent contract reports no urgent frame.
            assert_eq!(Receiver::try_receive_urgent(&mut receiver).unwrap(), None);
            assert_eq!(Receiver::try_receive_urgent(&mut receiver).unwrap(), None);
            assert_eq!(SyncReceiver::receive(&mut receiver), Ok(first));
            assert_eq!(
                SyncReceiver::receive(&mut receiver),
                Err(TryReceiveError::Empty)
            );

            SyncSender::send(&mut sender, second.clone()).unwrap();
            assert_eq!(SyncReceiver::receive(&mut receiver), Ok(second));
            assert_eq!(
                SyncReceiver::receive(&mut receiver),
                Err(TryReceiveError::Empty)
            );
        });
    }
}
