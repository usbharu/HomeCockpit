#![cfg(feature = "test-utils")]

use futures::executor::block_on;
use imcp::{
    ClientState, Imcp, MAX_PENDING_RESPONSES, NodeType,
    channel::Sender,
    error::{ImcpError, ProtocolError},
    frame::{Address, Frame, FramePayload, MAX_ENCODED_FRAME_SIZE, MAX_FRAME_SIZE},
    imcp_test::{MemoryReceiver, MemorySender, memory_channel},
    parser::FrameParser,
};

struct MasterHarness {
    master: Imcp<'static, 'static, MemoryReceiver, MemorySender>,
    injector: MemorySender,
}

type Client = Imcp<'static, 'static, MemoryReceiver, MemorySender>;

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
