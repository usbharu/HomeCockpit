#![cfg(feature = "test-utils")]

use futures::executor::block_on;
use imcp::{
    ClientState, Imcp, ImcpClient, MAX_CLIENT_RETRANSMISSIONS, MAX_PENDING_RESPONSES, MasterState,
    NodeType,
    channel::Sender,
    error::{ImcpError, ProtocolError},
    frame::{Address, Frame, FramePayload, FrameType, MAX_ENCODED_FRAME_SIZE, MAX_FRAME_SIZE},
    imcp_test::{MemoryReceiver, MemorySender, memory_channel},
    parser::FrameParser,
};

struct MasterHarness {
    master: Imcp<'static, 'static, MemoryReceiver, MemorySender>,
    injector: MemorySender,
}

type Client = Imcp<'static, 'static, MemoryReceiver, MemorySender>;
type SlimClient = ImcpClient<'static, 'static, MemoryReceiver, MemorySender>;

fn new_master() -> MasterHarness {
    let (sender, receiver) = memory_channel();
    let injector = sender.clone();
    let master = Imcp::new_master(
        receiver,
        sender,
        Box::leak(Box::new([0u8; 256])),
        Box::leak(Box::new([0u8; 256])),
    );
    MasterHarness { master, injector }
}

fn new_client() -> (Client, MemorySender) {
    let (sender, receiver) = memory_channel();
    let injector = sender.clone();
    let client = Imcp::new_client(
        receiver,
        sender,
        Box::leak(Box::new([0u8; 256])),
        Box::leak(Box::new([0u8; 256])),
    );
    (client, injector)
}

fn new_slim_client() -> (SlimClient, MemorySender) {
    let (sender, receiver) = memory_channel();
    let injector = sender.clone();
    let client = ImcpClient::new(
        receiver,
        sender,
        Box::leak(Box::new([0u8; 256])),
        Box::leak(Box::new([0u8; 256])),
    );
    (client, injector)
}

fn decode_frame(bytes: &[u8]) -> Frame {
    let mut rx = [0u8; 512];
    let mut frame_buf = [0u8; MAX_FRAME_SIZE];
    let mut parser = FrameParser::new(&mut rx, &mut frame_buf);
    parser.write_data(bytes).unwrap();
    parser.next_frame().unwrap().unwrap()
}

fn encode_frame(frame: &Frame) -> Vec<u8> {
    let mut bytes = [0u8; MAX_ENCODED_FRAME_SIZE];
    let len = frame.encode(&mut bytes).unwrap();
    bytes[..len].to_vec()
}

async fn join(
    master: &mut Imcp<'static, 'static, MemoryReceiver, MemorySender>,
    client: &mut Client,
    id: u32,
) -> u8 {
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
    let ack = decode_frame(&ack_bytes);
    assert_eq!(ack.payload(), &FramePayload::Ack(set_address.sequence()));
    master.read_tick(&ack_bytes).await.unwrap();
    assert_eq!(master.pending_response_count(), 0);
    assigned
}

async fn join_slim(master: &mut MasterHarness, client: &mut SlimClient, id: u32) -> u8 {
    client.send_join(id).await.unwrap();
    let join_bytes = client.write_tick().await.unwrap();
    master.master.read_tick(&join_bytes).await.unwrap();
    let set_address_bytes = master.master.write_tick().await.unwrap();
    let set_address = decode_frame(&set_address_bytes);
    let FramePayload::SetAddress { address, .. } = set_address.payload() else {
        panic!("expected SetAddress");
    };
    let assigned = *address;
    client.read_tick(&set_address_bytes).await.unwrap();
    let ack_bytes = client.write_tick().await.unwrap();
    let ack = decode_frame(&ack_bytes);
    assert_eq!(ack.payload(), &FramePayload::Ack(set_address.sequence()));
    master.master.read_tick(&ack_bytes).await.unwrap();
    assert_eq!(master.master.pending_response_count(), 0);
    assigned
}

#[test]
fn join_release_and_reuse_work_end_to_end() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();

        assert_eq!(
            join(&mut master.master, &mut client, 0x1111_1111).await,
            0x02
        );
        assert!(master.master.master_address_in_use(0x02));

        master.master.release_address(0x02).await.unwrap();
        let release_bytes = master.master.write_tick().await.unwrap();
        let release = decode_frame(&release_bytes);
        assert_eq!(release.payload(), &FramePayload::ReleaseAddress(0x02));

        client.read_tick(&release_bytes).await.unwrap();
        assert_eq!(client.address(), 0x00);
        assert!(matches!(
            client.node_type(),
            NodeType::Client(ClientState::NotReady)
        ));
        let ack_bytes = client.write_tick().await.unwrap();
        let ack = decode_frame(&ack_bytes);
        assert_eq!(ack.payload(), &FramePayload::Ack(release.sequence()));
        master.master.read_tick(&ack_bytes).await.unwrap();
        assert!(!master.master.master_address_in_use(0x02));

        let (mut next_client, _injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut next_client, 0x2222_2222).await,
            0x02
        );
    });
}

#[test]
fn release_without_ack_keeps_the_address_reserved() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut client, 0x1111_1111).await,
            0x02
        );

        master.master.release_address(0x02).await.unwrap();
        let release = decode_frame(&master.master.write_tick().await.unwrap());
        assert_eq!(master.master.pending_response_count(), 1);

        for _ in 0..2 {
            let retry = decode_frame(&master.master.retry_tick().unwrap().unwrap());
            assert_eq!(retry.sequence(), release.sequence());
        }
        assert!(master.master.retry_tick().unwrap().is_none());
        assert_eq!(master.master.pending_response_count(), 0);
        assert!(master.master.master_address_in_use(0x02));

        let (mut next_client, _injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut next_client, 0x2222_2222).await,
            0x03
        );
    });
}

#[test]
fn master_lru_tracks_multiple_sets_out_of_order() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let address = join(&mut master.master, &mut client, 0x1111_1111).await;

        for payload in [&[0x10][..], &[0x20][..]] {
            master
                .injector
                .send(Frame::new(
                    Address::Unicast(address),
                    0x01,
                    FramePayload::Set(heapless::Vec::from_slice(payload).unwrap()),
                ))
                .await
                .unwrap();
        }
        let first = decode_frame(&master.master.write_tick().await.unwrap());
        let second = decode_frame(&master.master.write_tick().await.unwrap());
        assert_eq!(master.master.pending_response_count(), 2);

        let ack = Frame::with_seq(
            Address::Unicast(0x01),
            address,
            100,
            FramePayload::Ack(second.sequence()),
        );
        let mut raw = [0u8; 64];
        let len = ack.encode(&mut raw).unwrap();
        master.master.read_tick(&raw[..len]).await.unwrap();
        assert_eq!(master.master.pending_response_count(), 1);

        let retry = decode_frame(&master.master.retry_tick().unwrap().unwrap());
        assert_eq!(retry.sequence(), first.sequence());
    });
}

#[test]
fn lru_evicts_the_oldest_response() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let address = join(&mut master.master, &mut client, 0x1111_1111).await;

        let mut first_sequence = None;
        for value in 0..=MAX_PENDING_RESPONSES {
            master
                .injector
                .send(Frame::new(
                    Address::Unicast(address),
                    0x01,
                    FramePayload::Set(
                        heapless::Vec::from_slice(&[u8::try_from(value).unwrap()]).unwrap(),
                    ),
                ))
                .await
                .unwrap();
            let sent = decode_frame(&master.master.write_tick().await.unwrap());
            if first_sequence.is_none() {
                first_sequence = Some(sent.sequence());
            }
        }
        assert_eq!(
            master.master.pending_response_count(),
            MAX_PENDING_RESPONSES
        );

        let stale_ack = Frame::with_seq(
            Address::Unicast(0x01),
            address,
            200,
            FramePayload::Ack(first_sequence.unwrap()),
        );
        let mut raw = [0u8; 64];
        let len = stale_ack.encode(&mut raw).unwrap();
        master.master.read_tick(&raw[..len]).await.unwrap();
        assert_eq!(
            master.master.pending_response_count(),
            MAX_PENDING_RESPONSES
        );
    });
}

#[test]
fn release_address_rejects_unassigned_and_non_client_addresses() {
    block_on(async {
        let mut master = new_master();
        assert_eq!(
            master.master.release_address(0x02).await,
            Err(ImcpError::ProtocolError(ProtocolError::AddressNotAssigned))
        );
        assert_eq!(
            master.master.release_address(0x01).await,
            Err(ImcpError::ProtocolError(ProtocolError::InvalidAddress(
                0x01
            )))
        );
    });
}

#[test]
fn client_release_acknowledges_and_stops_answering_the_old_address() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut client, 0xAAAA_0001).await,
            0x02
        );

        master.master.release_address(0x02).await.unwrap();
        let release_bytes = master.master.write_tick().await.unwrap();
        let release = decode_frame(&release_bytes);
        let seen = client.read_tick(&release_bytes).await.unwrap().unwrap();
        assert_eq!(seen.payload(), &FramePayload::ReleaseAddress(0x02));
        let ack_bytes = client.write_tick().await.unwrap();
        let ack = decode_frame(&ack_bytes);
        assert_eq!(ack.from_address(), 0x02);
        assert_eq!(ack.payload(), &FramePayload::Ack(release.sequence()));

        let old_address_ping =
            Frame::with_seq(Address::Unicast(0x02), 0x01, 999, FramePayload::Ping);
        let mut raw = [0u8; 64];
        let len = old_address_ping.encode(&mut raw).unwrap();
        assert_eq!(client.read_tick(&raw[..len]).await.unwrap(), None);

        assert_eq!(client.read_tick(&release_bytes).await.unwrap(), None);
        assert_eq!(client.pending_response_count(), 0);
    });
}

#[test]
fn wrong_ack_sender_is_rejected_but_unknown_ack_is_ignored() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let address = join(&mut master.master, &mut client, 0x1111_1111).await;

        master
            .injector
            .send(Frame::new(
                Address::Unicast(address),
                0x01,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let set = decode_frame(&master.master.write_tick().await.unwrap());

        let wrong = Frame::with_seq(
            Address::Unicast(0x01),
            0x77,
            300,
            FramePayload::Ack(set.sequence()),
        );
        let mut raw = [0u8; 64];
        let len = wrong.encode(&mut raw).unwrap();
        assert_eq!(
            master.master.read_tick(&raw[..len]).await,
            Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck))
        );
        assert_eq!(master.master.pending_response_count(), 1);

        let unknown = Frame::with_seq(
            Address::Unicast(0x01),
            address,
            301,
            FramePayload::Ack(0xDEAD_BEEF),
        );
        let len = unknown.encode(&mut raw).unwrap();
        assert!(
            master
                .master
                .read_tick(&raw[..len])
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(master.master.pending_response_count(), 1);
    });
}

#[test]
fn ping_pong_carries_the_ping_sequence() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        join(&mut master.master, &mut client, 0x1111_1111).await;

        master
            .injector
            .send(Frame::new(Address::Unicast(0x02), 0x01, FramePayload::Ping))
            .await
            .unwrap();
        let ping_bytes = master.master.write_tick().await.unwrap();
        let ping = decode_frame(&ping_bytes);
        client.read_tick(&ping_bytes).await.unwrap();
        let pong_bytes = client.write_tick().await.unwrap();
        let pong = decode_frame(&pong_bytes);
        assert_eq!(pong.payload(), &FramePayload::Pong(ping.sequence()));
        master.master.read_tick(&pong_bytes).await.unwrap();
        assert_eq!(master.master.pending_response_count(), 0);
    });
}

#[test]
fn client_acknowledges_a_broadcast_set() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let address = join(&mut master.master, &mut client, 0x1111_1111).await;

        let broadcast = Frame::with_seq(
            Address::Broadcast,
            0x01,
            77,
            FramePayload::Set(heapless::Vec::from_slice(&[0xAA]).unwrap()),
        );
        let seen = client
            .read_tick(&encode_frame(&broadcast))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen.payload(), broadcast.payload());

        let ack = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(ack.to_address(), Address::Unicast(0x01));
        assert_eq!(ack.from_address(), address);
        assert_eq!(ack.payload(), &FramePayload::Ack(77));
    });
}

#[test]
fn client_pongs_a_broadcast_ping_with_the_ping_sequence() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let address = join(&mut master.master, &mut client, 0x2222_2222).await;

        let ping = Frame::with_seq(Address::Broadcast, 0x01, 78, FramePayload::Ping);
        client.read_tick(&encode_frame(&ping)).await.unwrap();

        let pong = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(pong.to_address(), Address::Unicast(0x01));
        assert_eq!(pong.from_address(), address);
        assert_eq!(pong.payload(), &FramePayload::Pong(78));
    });
}

#[test]
fn ready_client_ignores_another_clients_set_address_on_the_shared_bus() {
    block_on(async {
        let mut master = new_master();
        let (mut first, mut first_injector) = new_client();
        let (mut second, _second_injector) = new_client();
        let first_id = 0x1111_1111;
        let second_id = 0x2222_2222;
        assert_eq!(join(&mut master.master, &mut first, first_id).await, 0x02);
        assert_eq!(join(&mut master.master, &mut second, second_id).await, 0x03);

        let other_assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            900,
            FramePayload::SetAddress {
                address: 0x03,
                id: second_id,
            },
        );
        assert_eq!(
            first
                .read_tick(&encode_frame(&other_assignment))
                .await
                .unwrap(),
            None
        );
        assert_eq!(first.address(), 0x02);
        assert!(matches!(
            first.node_type(),
            NodeType::Client(ClientState::Ready(id)) if *id == first_id
        ));
        assert_eq!(first.pending_response_count(), 0);

        // No ACK was queued for the other client's SetAddress.
        first_injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Data(heapless::Vec::new()),
            ))
            .await
            .unwrap();
        let sent = decode_frame(&first.write_tick().await.unwrap());
        assert_eq!(sent.payload(), &FramePayload::Data(heapless::Vec::new()));

        // The client's own duplicate SetAddress is still acknowledged.
        let own_assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            901,
            FramePayload::SetAddress {
                address: 0x02,
                id: first_id,
            },
        );
        assert_eq!(
            first
                .read_tick(&encode_frame(&own_assignment))
                .await
                .unwrap(),
            None
        );
        let ack = decode_frame(&first.write_tick().await.unwrap());
        assert_eq!(ack.payload(), &FramePayload::Ack(901));
    });
}

#[test]
fn broadcast_set_address_is_ignored_in_joining_and_ready() {
    block_on(async {
        let (mut client, _injector) = new_client();
        let id = 0x3333_3333;
        client.send_join(id).await.unwrap();
        let join_bytes = client.write_tick().await.unwrap();
        let join = decode_frame(&join_bytes);
        assert_eq!(join.payload(), &FramePayload::Join(id));

        let broadcast_assignment = Frame::with_seq(
            Address::Broadcast,
            0x01,
            910,
            FramePayload::SetAddress { address: 0x02, id },
        );
        assert_eq!(
            client
                .read_tick(&encode_frame(&broadcast_assignment))
                .await
                .unwrap(),
            None
        );
        assert_eq!(client.address(), 0x00);
        assert!(matches!(
            client.node_type(),
            NodeType::Client(ClientState::Joining(own_id)) if *own_id == id
        ));

        let assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            911,
            FramePayload::SetAddress { address: 0x02, id },
        );
        let accepted = client
            .read_tick(&encode_frame(&assignment))
            .await
            .unwrap()
            .expect("joining client should accept its SetAddress");
        assert_eq!(accepted.payload(), assignment.payload());
        assert_eq!(client.address(), 0x02);
        let ack = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(ack.payload(), &FramePayload::Ack(911));

        let broadcast_duplicate = Frame::with_seq(
            Address::Broadcast,
            0x01,
            912,
            FramePayload::SetAddress { address: 0x02, id },
        );
        assert_eq!(
            client
                .read_tick(&encode_frame(&broadcast_duplicate))
                .await
                .unwrap(),
            None
        );
    });
}

#[test]
fn unassigned_client_ignores_frames_to_zero_and_broadcast() {
    block_on(async {
        let (mut client, mut injector) = new_client();
        let payloads = [
            FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            FramePayload::Ping,
            FramePayload::Data(heapless::Vec::from_slice(&[0x20]).unwrap()),
            FramePayload::Ack(7),
            FramePayload::Pong(8),
        ];
        for payload in payloads {
            let to_zero = Frame::with_seq(Address::Unicast(0x00), 0x01, 950, payload.clone());
            let broadcast = Frame::with_seq(Address::Broadcast, 0x01, 951, payload);
            assert_eq!(
                client.read_tick(&encode_frame(&to_zero)).await.unwrap(),
                None
            );
            assert_eq!(
                client.read_tick(&encode_frame(&broadcast)).await.unwrap(),
                None
            );
        }
        let not_ready_frames = [
            Frame::with_seq(
                Address::Unicast(0x00),
                0x01,
                952,
                FramePayload::SetAddress {
                    address: 0x02,
                    id: 1,
                },
            ),
            Frame::with_seq(
                Address::Unicast(0x00),
                0x01,
                953,
                FramePayload::ReleaseAddress(0x02),
            ),
            Frame::with_seq(Address::Unicast(0x01), 0x00, 954, FramePayload::Join(1)),
            Frame::with_seq(Address::Unicast(0x00), 0x00, 955, FramePayload::Join(1)),
        ];
        for frame in &not_ready_frames {
            assert_eq!(client.read_tick(&encode_frame(frame)).await.unwrap(), None);
        }

        assert_eq!(client.address(), 0x00);
        assert!(matches!(
            client.node_type(),
            NodeType::Client(ClientState::NotReady)
        ));
        assert_eq!(client.pending_response_count(), 0);

        // No ACK or Pong was queued from address 0x00.
        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x01,
                FramePayload::Data(heapless::Vec::new()),
            ))
            .await
            .unwrap();
        let sent = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(sent.payload(), &FramePayload::Data(heapless::Vec::new()));
    });
}

#[test]
fn joining_client_ignores_unassigned_and_broadcast_non_set_address_frames() {
    block_on(async {
        let (mut client, _injector) = new_client();
        let id = 0x6666_6666;
        client.send_join(id).await.unwrap();
        client.write_tick().await.unwrap();

        let ping = Frame::with_seq(Address::Unicast(0x00), 0x01, 960, FramePayload::Ping);
        let broadcast_ping = Frame::with_seq(Address::Broadcast, 0x01, 961, FramePayload::Ping);
        let broadcast_set = Frame::with_seq(
            Address::Broadcast,
            0x01,
            962,
            FramePayload::Set(heapless::Vec::from_slice(&[0xAA]).unwrap()),
        );
        for frame in [&ping, &broadcast_ping, &broadcast_set] {
            assert_eq!(client.read_tick(&encode_frame(frame)).await.unwrap(), None);
        }

        let assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            963,
            FramePayload::SetAddress { address: 0x02, id },
        );
        let accepted = client
            .read_tick(&encode_frame(&assignment))
            .await
            .unwrap()
            .expect("joining client should accept its SetAddress");
        assert_eq!(accepted.payload(), assignment.payload());
        let ack = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(ack.payload(), &FramePayload::Ack(963));
    });
}

#[test]
fn master_ignores_join_not_addressed_to_or_from_the_expected_node() {
    block_on(async {
        let mut master = new_master();
        let broadcast_join = Frame::with_seq(
            Address::Broadcast,
            0x00,
            20,
            FramePayload::Join(0x4444_4444),
        );
        assert_eq!(
            master
                .master
                .read_tick(&encode_frame(&broadcast_join))
                .await
                .unwrap(),
            None
        );
        assert_eq!(master.master.pending_response_count(), 0);
        assert!(!master.master.master_address_in_use(0x02));

        let wrong_source = Frame::with_seq(
            Address::Unicast(0x01),
            0x03,
            21,
            FramePayload::Join(0x4444_4444),
        );
        assert_eq!(
            master
                .master
                .read_tick(&encode_frame(&wrong_source))
                .await
                .unwrap(),
            None
        );
        assert_eq!(master.master.pending_response_count(), 0);
        assert!(!master.master.master_address_in_use(0x02));

        let (mut client, _injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut client, 0x5555_5555).await,
            0x02
        );
    });
}

#[test]
fn client_pending_set_retry_limit_clears_frame_and_recovers() {
    block_on(async {
        let (mut client, mut injector) = new_client();
        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let initial = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(initial.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);

        for _ in 0..MAX_CLIENT_RETRANSMISSIONS {
            let retry = decode_frame(&client.write_tick().await.unwrap());
            assert_eq!(retry.sequence(), initial.sequence());
            assert_eq!(retry.payload(), initial.payload());
            assert_eq!(client.pending_response_count(), 1);
        }

        assert_eq!(
            client.write_tick().await,
            Err(ImcpError::ProtocolError(
                ProtocolError::PendingFrameExhausted
            ))
        );
        assert_eq!(client.pending_response_count(), 0);

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Data(heapless::Vec::from_slice(&[0x20]).unwrap()),
            ))
            .await
            .unwrap();
        let recovered = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(
            recovered.payload(),
            &FramePayload::Data(heapless::Vec::from_slice(&[0x20]).unwrap())
        );
        assert_ne!(recovered.sequence(), initial.sequence());
    });
}

#[test]
fn send_join_replaces_pending_set_and_stale_join() {
    block_on(async {
        let mut master = new_master();
        let (mut client, mut injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut client, 0xAAAA_0001).await,
            0x02
        );

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let set = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(set.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);

        client.send_join(0xBBBB_0002).await.unwrap();
        assert_eq!(client.address(), 0x00);
        assert_eq!(client.pending_response_count(), 1);
        let join_frame = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(join_frame.payload(), &FramePayload::Join(0xBBBB_0002));
        assert_ne!(join_frame.sequence(), set.sequence());

        client.send_join(0xCCCC_0003).await.unwrap();
        let replaced = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(replaced.payload(), &FramePayload::Join(0xCCCC_0003));
        assert_ne!(replaced.sequence(), join_frame.sequence());
    });
}

#[test]
fn double_send_join_before_write_uses_only_the_latest_id() {
    block_on(async {
        let (mut client, _injector) = new_client();
        client.send_join(0x1111_1111).await.unwrap();
        client.send_join(0x2222_2222).await.unwrap();

        let sent = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(sent.payload(), &FramePayload::Join(0x2222_2222));
        let retry = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(retry.payload(), &FramePayload::Join(0x2222_2222));
        assert_eq!(retry.sequence(), sent.sequence());
    });
}

#[test]
fn client_join_keeps_retrying_beyond_set_retry_limit_until_assigned() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_client();
        let id = 0x8888_9999;
        client.send_join(id).await.unwrap();
        let initial = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(initial.payload(), &FramePayload::Join(id));

        for _ in 0..u32::from(MAX_CLIENT_RETRANSMISSIONS) + 3 {
            let retry = decode_frame(&client.write_tick().await.unwrap());
            assert_eq!(retry.payload(), &FramePayload::Join(id));
            assert_eq!(retry.sequence(), initial.sequence());
        }

        master
            .master
            .read_tick(&encode_frame(&initial))
            .await
            .unwrap();
        let set_address_bytes = master.master.write_tick().await.unwrap();
        let set_address = decode_frame(&set_address_bytes);
        let accepted = client.read_tick(&set_address_bytes).await.unwrap().unwrap();
        assert_eq!(accepted.payload(), set_address.payload());
        assert_eq!(client.address(), 0x02);
        assert!(matches!(
            client.node_type(),
            NodeType::Client(ClientState::Ready(own_id)) if *own_id == id
        ));
        assert_eq!(client.pending_response_count(), 0);
    });
}

#[test]
fn set_ack_resets_the_retry_counter_for_the_next_set() {
    block_on(async {
        let mut master = new_master();
        let (mut client, mut injector) = new_client();
        assert_eq!(
            join(&mut master.master, &mut client, 0xAAAA_0001).await,
            0x02
        );

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let first = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(first.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);

        let retry = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(retry.sequence(), first.sequence());
        let ack = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            800,
            FramePayload::Ack(first.sequence()),
        );
        client.read_tick(&encode_frame(&ack)).await.unwrap();
        assert_eq!(client.pending_response_count(), 0);

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x20]).unwrap()),
            ))
            .await
            .unwrap();
        let second = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(second.payload().frame_type(), FrameType::Set);
        assert_ne!(second.sequence(), first.sequence());
        for _ in 0..MAX_CLIENT_RETRANSMISSIONS {
            let retry = decode_frame(&client.write_tick().await.unwrap());
            assert_eq!(retry.payload(), second.payload());
            assert_eq!(retry.sequence(), second.sequence());
        }
        assert_eq!(
            client.write_tick().await,
            Err(ImcpError::ProtocolError(
                ProtocolError::PendingFrameExhausted
            ))
        );
        assert_eq!(client.pending_response_count(), 0);
    });
}

#[test]
fn slim_client_completes_join_set_and_ping_with_existing_master() {
    block_on(async {
        let mut master = new_master();
        let (sender, receiver) = memory_channel();
        let mut injector = sender.clone();
        let mut client = ImcpClient::<MemoryReceiver, MemorySender>::new(
            receiver,
            sender,
            Box::leak(Box::new([0u8; 256])),
            Box::leak(Box::new([0u8; 256])),
        );

        let id = 0x7777_8888;
        client.send_join(id).await.unwrap();
        let join_bytes = client.write_tick().await.unwrap();
        master.master.read_tick(&join_bytes).await.unwrap();
        let set_address_bytes = master.master.write_tick().await.unwrap();
        let set_address = decode_frame(&set_address_bytes);
        let FramePayload::SetAddress { address, .. } = set_address.payload() else {
            panic!("expected SetAddress");
        };
        let assigned = *address;
        let seen = client.read_tick(&set_address_bytes).await.unwrap().unwrap();
        assert_eq!(seen.payload(), set_address.payload());
        assert_eq!(client.address(), assigned);
        assert!(matches!(client.state(), ClientState::Ready(own_id) if *own_id == id));

        let ack_bytes = client.write_tick().await.unwrap();
        let ack = decode_frame(&ack_bytes);
        assert_eq!(ack.payload(), &FramePayload::Ack(set_address.sequence()));
        master.master.read_tick(&ack_bytes).await.unwrap();
        assert_eq!(master.master.pending_response_count(), 0);

        master
            .injector
            .send(Frame::new(
                Address::Unicast(assigned),
                0x01,
                FramePayload::Ping,
            ))
            .await
            .unwrap();
        let ping_bytes = master.master.write_tick().await.unwrap();
        let ping = decode_frame(&ping_bytes);
        client.read_tick(&ping_bytes).await.unwrap();
        let pong_bytes = client.write_tick().await.unwrap();
        let pong = decode_frame(&pong_bytes);
        assert_eq!(pong.payload(), &FramePayload::Pong(ping.sequence()));

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let set_bytes = client.write_tick().await.unwrap();
        let set = decode_frame(&set_bytes);
        assert_eq!(set.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);
        assert!(client.abandon_pending_set());
        assert_eq!(client.pending_response_count(), 0);
    });
}

#[test]
fn slim_client_storage_is_smaller_than_imcp_by_master_state() {
    let client_size = core::mem::size_of::<SlimClient>();
    let full_size = core::mem::size_of::<Client>();
    let master_size = core::mem::size_of::<MasterState>();
    let client_state_size = core::mem::size_of::<ClientState>();

    assert!(client_size + master_size <= full_size + client_state_size);
    assert!(full_size - client_size >= 1024);
}

#[test]
fn slim_client_bounds_set_retries_and_recovers() {
    block_on(async {
        let (mut client, mut injector) = new_slim_client();
        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let initial = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(initial.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);
        for _ in 0..MAX_CLIENT_RETRANSMISSIONS {
            let retry = decode_frame(&client.write_tick().await.unwrap());
            assert_eq!(retry.sequence(), initial.sequence());
            assert_eq!(retry.payload(), initial.payload());
        }
        assert_eq!(
            client.write_tick().await,
            Err(ImcpError::ProtocolError(
                ProtocolError::PendingFrameExhausted
            ))
        );
        assert_eq!(client.pending_response_count(), 0);

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Data(heapless::Vec::from_slice(&[0x20]).unwrap()),
            ))
            .await
            .unwrap();
        let recovered = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(
            recovered.payload(),
            &FramePayload::Data(heapless::Vec::from_slice(&[0x20]).unwrap())
        );
    });
}

#[test]
fn slim_client_join_retries_beyond_set_limit_and_completes() {
    block_on(async {
        let mut master = new_master();
        let (mut client, _injector) = new_slim_client();
        let id = 0x9999_AAAA;
        client.send_join(id).await.unwrap();
        let initial = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(initial.payload(), &FramePayload::Join(id));
        for _ in 0..u32::from(MAX_CLIENT_RETRANSMISSIONS) + 3 {
            let retry = decode_frame(&client.write_tick().await.unwrap());
            assert_eq!(retry.payload(), &FramePayload::Join(id));
            assert_eq!(retry.sequence(), initial.sequence());
        }
        master
            .master
            .read_tick(&encode_frame(&initial))
            .await
            .unwrap();
        let set_address_bytes = master.master.write_tick().await.unwrap();
        let set_address = decode_frame(&set_address_bytes);
        let seen = client
            .read_tick(&set_address_bytes)
            .await
            .unwrap()
            .expect("SetAddress accepted");
        assert_eq!(seen.payload(), set_address.payload());
        assert_eq!(client.address(), 0x02);
        assert!(matches!(
            client.state(),
            ClientState::Ready(own_id) if *own_id == id
        ));
        assert_eq!(client.pending_response_count(), 0);
    });
}

#[test]
fn slim_client_send_join_and_restart_clear_pending_frames() {
    block_on(async {
        let mut master = new_master();
        let (mut client, mut injector) = new_slim_client();
        assert_eq!(join_slim(&mut master, &mut client, 0x1010_0001).await, 0x02);
        assert!(matches!(client.state(), ClientState::Ready(id) if *id == 0x1010_0001));

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let set = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(set.payload().frame_type(), FrameType::Set);
        assert_eq!(client.pending_response_count(), 1);

        client.send_join(0x2020_0002).await.unwrap();
        assert_eq!(client.address(), 0x00);
        assert!(matches!(client.state(), ClientState::Joining(id) if *id == 0x2020_0002));
        let first_join = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(first_join.payload(), &FramePayload::Join(0x2020_0002));
        assert_ne!(first_join.sequence(), set.sequence());

        client.restart_client(0x3030_0003).await.unwrap();
        let restarted = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(restarted.payload(), &FramePayload::Join(0x3030_0003));
        assert_ne!(restarted.sequence(), first_join.sequence());

        client.send_join(0x4040_0004).await.unwrap();
        client.send_join(0x5050_0005).await.unwrap();
        let latest = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(latest.payload(), &FramePayload::Join(0x5050_0005));
        let retry = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(retry.payload(), &FramePayload::Join(0x5050_0005));
        assert_eq!(retry.sequence(), latest.sequence());
    });
}

#[test]
fn slim_client_filters_not_ready_and_joining_and_ready_set_address_duplicates() {
    block_on(async {
        let (mut not_ready, mut not_ready_injector) = new_slim_client();
        let not_ready_set = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            910,
            FramePayload::SetAddress {
                address: 0x02,
                id: 1,
            },
        );
        let broadcast_set = Frame::with_seq(
            Address::Broadcast,
            0x01,
            911,
            FramePayload::Set(heapless::Vec::from_slice(&[0xAA]).unwrap()),
        );
        let ping_and_zero_set = [
            Frame::with_seq(Address::Unicast(0x00), 0x01, 912, FramePayload::Ping),
            Frame::with_seq(
                Address::Unicast(0x00),
                0x01,
                913,
                FramePayload::ReleaseAddress(0x02),
            ),
            Frame::with_seq(Address::Unicast(0x01), 0x00, 914, FramePayload::Join(1)),
        ];
        for frame in [&not_ready_set, &broadcast_set] {
            assert_eq!(
                not_ready.read_tick(&encode_frame(frame)).await.unwrap(),
                None
            );
        }
        for frame in &ping_and_zero_set {
            assert_eq!(
                not_ready.read_tick(&encode_frame(frame)).await.unwrap(),
                None
            );
        }
        assert!(matches!(not_ready.state(), ClientState::NotReady));
        assert_eq!(not_ready.address(), 0x00);
        assert_eq!(not_ready.pending_response_count(), 0);
        not_ready_injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x01,
                FramePayload::Data(heapless::Vec::new()),
            ))
            .await
            .unwrap();
        let sent = decode_frame(&not_ready.write_tick().await.unwrap());
        assert_eq!(sent.payload(), &FramePayload::Data(heapless::Vec::new()));

        let mut joining = new_slim_client().0;
        let id = 0x6060_0006;
        joining.send_join(id).await.unwrap();
        joining.write_tick().await.unwrap();
        let ping = Frame::with_seq(Address::Unicast(0x00), 0x01, 920, FramePayload::Ping);
        let broadcast_ping = Frame::with_seq(Address::Broadcast, 0x01, 921, FramePayload::Ping);
        let wrong_id = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            922,
            FramePayload::SetAddress {
                address: 0x02,
                id: id + 1,
            },
        );
        let wrong_from = Frame::with_seq(
            Address::Unicast(0x00),
            0x03,
            923,
            FramePayload::SetAddress { address: 0x02, id },
        );
        for frame in [
            &ping,
            &broadcast_ping,
            &broadcast_set,
            &wrong_id,
            &wrong_from,
        ] {
            assert_eq!(joining.read_tick(&encode_frame(frame)).await.unwrap(), None);
        }
        assert!(matches!(joining.state(), ClientState::Joining(own_id) if *own_id == id));
        let assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            924,
            FramePayload::SetAddress { address: 0x02, id },
        );
        let accepted = joining
            .read_tick(&encode_frame(&assignment))
            .await
            .unwrap()
            .expect("assignment accepted");
        assert_eq!(accepted.payload(), assignment.payload());
        assert_eq!(joining.address(), 0x02);
        assert!(matches!(joining.state(), ClientState::Ready(own_id) if *own_id == id));
        let ack = decode_frame(&joining.write_tick().await.unwrap());
        assert_eq!(ack.payload(), &FramePayload::Ack(924));

        let mut master = new_master();
        let (mut ready, mut ready_injector) = new_slim_client();
        let own_id = 0x7070_0007;
        assert_eq!(join_slim(&mut master, &mut ready, own_id).await, 0x02);
        let other_assignment = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            930,
            FramePayload::SetAddress {
                address: 0x03,
                id: own_id + 1,
            },
        );
        let other_address = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            931,
            FramePayload::SetAddress {
                address: 0x03,
                id: own_id,
            },
        );
        assert_eq!(
            ready
                .read_tick(&encode_frame(&other_assignment))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            ready
                .read_tick(&encode_frame(&other_address))
                .await
                .unwrap(),
            None
        );
        assert_eq!(ready.address(), 0x02);
        assert_eq!(ready.pending_response_count(), 0);
        ready_injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Data(heapless::Vec::new()),
            ))
            .await
            .unwrap();
        let sent = decode_frame(&ready.write_tick().await.unwrap());
        assert_eq!(sent.payload(), &FramePayload::Data(heapless::Vec::new()));

        let duplicate = Frame::with_seq(
            Address::Unicast(0x00),
            0x01,
            932,
            FramePayload::SetAddress {
                address: 0x02,
                id: own_id,
            },
        );
        assert_eq!(
            ready.read_tick(&encode_frame(&duplicate)).await.unwrap(),
            None
        );
        let duplicate_ack = decode_frame(&ready.write_tick().await.unwrap());
        assert_eq!(duplicate_ack.payload(), &FramePayload::Ack(932));
    });
}

#[test]
fn slim_client_rejects_wrong_ack_and_releases_address() {
    block_on(async {
        let mut master = new_master();
        let (mut client, mut injector) = new_slim_client();
        let id = 0x8080_0008;
        assert_eq!(join_slim(&mut master, &mut client, id).await, 0x02);

        injector
            .send(Frame::new(
                Address::Unicast(0x01),
                0x02,
                FramePayload::Set(heapless::Vec::from_slice(&[0x10]).unwrap()),
            ))
            .await
            .unwrap();
        let set = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(client.pending_response_count(), 1);

        let stale_ack = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            950,
            FramePayload::Ack(set.sequence().wrapping_add(1)),
        );
        assert!(
            client
                .read_tick(&encode_frame(&stale_ack))
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(client.pending_response_count(), 1);

        let wrong_sender = Frame::with_seq(
            Address::Unicast(0x02),
            0x77,
            951,
            FramePayload::Ack(set.sequence()),
        );
        assert_eq!(
            client.read_tick(&encode_frame(&wrong_sender)).await,
            Err(ImcpError::ProtocolError(ProtocolError::UnexpectedAck))
        );
        assert_eq!(client.pending_response_count(), 1);

        let ack = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            952,
            FramePayload::Ack(set.sequence()),
        );
        client.read_tick(&encode_frame(&ack)).await.unwrap();
        assert_eq!(client.pending_response_count(), 0);

        let release = Frame::with_seq(
            Address::Unicast(0x02),
            0x01,
            953,
            FramePayload::ReleaseAddress(0x02),
        );
        let seen = client
            .read_tick(&encode_frame(&release))
            .await
            .unwrap()
            .expect("release delivered");
        assert_eq!(seen.payload(), release.payload());
        assert_eq!(client.address(), 0x00);
        assert!(matches!(client.state(), ClientState::NotReady));
        assert_eq!(client.pending_response_count(), 0);
        let release_ack = decode_frame(&client.write_tick().await.unwrap());
        assert_eq!(release_ack.payload(), &FramePayload::Ack(953));
        assert_eq!(release_ack.from_address(), 0x02);
        assert_eq!(
            client.read_tick(&encode_frame(&release)).await.unwrap(),
            None
        );
    });
}

#[test]
fn slim_client_converts_into_imcp_with_pending_join_state() {
    block_on(async {
        let (mut slim, _injector) = new_slim_client();
        let id = 0x9090_0009;
        slim.send_join(id).await.unwrap();
        let join = decode_frame(&slim.write_tick().await.unwrap());
        assert_eq!(join.payload(), &FramePayload::Join(id));
        assert_eq!(slim.pending_response_count(), 1);

        let mut node: Client = slim.into();
        assert_eq!(node.address(), 0x00);
        assert!(matches!(
            node.node_type(),
            NodeType::Client(ClientState::Joining(own_id)) if *own_id == id
        ));
        assert_eq!(node.pending_response_count(), 1);
        let retry = decode_frame(&node.write_tick().await.unwrap());
        assert_eq!(retry.payload(), &FramePayload::Join(id));
        assert_eq!(retry.sequence(), join.sequence());
    });
}

#[test]
fn address_pool_exhausts_after_all_client_addresses() {
    block_on(async {
        let mut master = new_master();
        let mut clients = Vec::new();
        for index in 0..253u32 {
            let (mut client, _injector) = new_client();
            let assigned = join(&mut master.master, &mut client, 0x1000 + index).await;
            clients.push((client, assigned));
        }
        let (mut overflow, _injector) = new_client();
        overflow.send_join(0xFFFF_FFFF).await.unwrap();
        let join_bytes = overflow.write_tick().await.unwrap();
        assert_eq!(
            master.master.read_tick(&join_bytes).await,
            Err(ImcpError::ProtocolError(
                ProtocolError::AddressPoolExhausted
            ))
        );
    });
}
