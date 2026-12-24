use core::fmt;

use imcp::frame::Frame;
use tokio::sync::mpsc::{Receiver, Sender};

pub struct TokioSender {
    sender: Sender<Frame>,
}

pub struct TokioReceiver {
    receiver: Receiver<Frame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokioChannelError {
    Closed,
}

impl fmt::Display for TokioChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokioChannelError::Closed => write!(f, "channel closed"),
        }
    }
}

impl TokioSender {
    pub fn new(sender: Sender<Frame>) -> Self {
        Self { sender }
    }

    /// Queue a frame, waiting for capacity if the channel is full.
    pub async fn send(&mut self, frame: Frame) -> Result<(), TokioChannelError> {
        self.sender
            .send(frame)
            .await
            .map_err(|_| TokioChannelError::Closed)
    }
}

impl imcp::channel::Sender for TokioSender {
    type Error = TokioChannelError;

    async fn send(&mut self, frame: Frame) -> Result<(), Self::Error> {
        TokioSender::send(self, frame).await
    }
}

impl TokioReceiver {
    pub fn new(receiver: Receiver<Frame>) -> Self {
        Self { receiver }
    }

    /// Wait for the next frame, or report that all senders were dropped.
    pub async fn receive(&mut self) -> Result<Frame, TokioChannelError> {
        self.receiver.recv().await.ok_or(TokioChannelError::Closed)
    }
}

impl imcp::channel::Receiver for TokioReceiver {
    type Error = TokioChannelError;

    async fn receive(&mut self) -> Result<Frame, Self::Error> {
        TokioReceiver::receive(self).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use futures::executor::block_on;
    use imcp::frame::{Address, Frame, FramePayload};
    use tokio::sync::mpsc::channel;

    use super::{TokioChannelError, TokioReceiver, TokioSender};

    #[test]
    fn closed_channel_has_a_stable_display_message() {
        assert_eq!(TokioChannelError::Closed.to_string(), "channel closed");
    }

    #[test]
    fn new_constructs_channel_adapters_that_send_and_receive() {
        block_on(async {
            let (sender, receiver) = channel(1);
            let mut sender = TokioSender::new(sender);
            let mut receiver = TokioReceiver::new(receiver);
            let frame = Frame::with_seq(Address::Unicast(0x01), 0x02, 7, FramePayload::Ping);

            sender.send(frame.clone()).await.unwrap();
            let received = receiver.receive().await.unwrap();

            assert_eq!(received, frame);
        });
    }

    #[test]
    fn channel_trait_implementations_share_the_async_behavior() {
        block_on(async {
            let (sender, receiver) = channel(1);
            let mut sender = TokioSender::new(sender);
            let mut receiver = TokioReceiver::new(receiver);
            let frame = Frame::with_seq(Address::Unicast(0x01), 0x02, 8, FramePayload::Ack(0x55));

            imcp::channel::Sender::send(&mut sender, frame.clone())
                .await
                .unwrap();
            let received = imcp::channel::Receiver::receive(&mut receiver)
                .await
                .unwrap();

            assert_eq!(received, frame);
        });
    }

    #[test]
    fn dropped_peer_reports_closed_for_send_and_receive() {
        block_on(async {
            let (sender, receiver) = channel::<Frame>(1);
            let mut sender = TokioSender::new(sender);
            drop(receiver);
            let frame = Frame::with_seq(Address::Unicast(0x01), 0x02, 9, FramePayload::Ping);
            assert_eq!(sender.send(frame).await, Err(TokioChannelError::Closed));

            let (sender, receiver) = channel::<Frame>(1);
            let mut receiver = TokioReceiver::new(receiver);
            drop(sender);
            assert_eq!(receiver.receive().await, Err(TokioChannelError::Closed));
        });
    }
}
