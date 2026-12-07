use serde::{Deserialize, Serialize};

use super::*;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Message {
    sequence: u64,
    label: String,
}

#[test]
fn seqpacket_preserves_postcard_message_and_descriptor_boundary() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    let descriptor = std::fs::File::open("/dev/null").expect("test descriptor");
    sender
        .queue(
            &Message {
                sequence: 7,
                label: String::from("surface"),
            },
            vec![descriptor.into()],
        )
        .expect("queued packet");
    sender.pump().expect("sent packet");
    let packets = receiver.drain::<Message>().expect("received packet");

    assert_eq!(packets.len(), 1);
    assert_eq!(
        packets[0].message,
        Message {
            sequence: 7,
            label: String::from("surface")
        }
    );
    assert_eq!(packets[0].file_descriptors.len(), 1);
}

#[test]
fn queue_immediately_flushes_writable_packets_in_order() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    for sequence in 0..3_u64 {
        sender
            .queue(&sequence, Vec::new())
            .expect("queue writable packet");
        assert!(sender.state().outgoing.is_empty());
    }

    let packets = receiver.drain::<u64>().expect("receive ordered packets");
    assert_eq!(
        packets
            .into_iter()
            .map(|packet| packet.message)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

#[test]
fn blocked_peer_reaches_the_userspace_packet_bound() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    constrain_socket_buffers(&sender, &receiver);
    let error = (0..10_000_u64)
        .find_map(|sequence| sender.queue(&sequence, Vec::new()).err())
        .expect("blocked peer should reach the bounded queue");

    assert!(matches!(
        error,
        TransportError::SendQueueFull {
            packets: MAX_QUEUED_PACKETS,
            preflush_sent: 0,
            preflush_blocked: true,
            ..
        }
    ));
    assert!(sender.is_disconnected());
    assert!(sender.state().outgoing.is_empty());
}

#[test]
fn calloop_wakes_for_a_queued_packet() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    let mut event_loop = calloop::EventLoop::<bool>::try_new().expect("event loop");
    event_loop
        .handle()
        .insert_source(receiver.into_event_source(), |_, connection, received| {
            let packets = connection.drain::<u64>()?;
            *received = packets.iter().any(|packet| packet.message == 42);
            Ok(calloop::PostAction::Continue)
        })
        .expect("transport source");
    sender.queue(&42_u64, Vec::new()).expect("queued packet");
    sender.pump().expect("sent packet");
    let mut received = false;

    event_loop
        .dispatch(Some(std::time::Duration::from_millis(50)), &mut received)
        .expect("event dispatch");

    assert!(received);
}

#[test]
fn final_packet_is_delivered_before_disconnect() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    sender.queue(&9_u64, Vec::new()).expect("queued packet");
    sender.pump().expect("sent packet");
    drop(sender);

    let packets = receiver.drain::<u64>().expect("final packet");

    assert_eq!(packets[0].message, 9);
    assert!(matches!(
        receiver.drain::<u64>(),
        Err(TransportError::Disconnected)
    ));
}

#[test]
fn packet_role_must_match_the_connection_endpoint() {
    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    let (left, right) =
        socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, flags, None).expect("socket pair");
    let receiver =
        LocalPacketConnection::from_socket(left, LocalPeerRole::Source).expect("source endpoint");
    let sender = LocalPacketConnection::from_socket(right, LocalPeerRole::Source)
        .expect("mislabeled endpoint");
    sender.queue(&3_u64, Vec::new()).expect("queued packet");
    sender.pump().expect("sent packet");

    assert!(matches!(
        receiver.drain::<u64>(),
        Err(TransportError::PeerRoleMismatch {
            expected: LocalPeerRole::Destination,
            actual: LocalPeerRole::Source,
        })
    ));
}

#[test]
fn descriptor_bearing_send_queue_is_bounded() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("socket pair");
    constrain_socket_buffers(&sender, &receiver);
    let error = (0..10_000_usize)
        .find_map(|sequence| {
            let descriptor = std::fs::File::open("/dev/null").expect("test descriptor");
            sender.queue(&sequence, vec![descriptor.into()]).err()
        })
        .expect("blocked peer should reach the descriptor bound");

    assert!(matches!(
        error,
        TransportError::SendQueueFull {
            file_descriptors,
            preflush_sent: 0,
            preflush_blocked: true,
            ..
        } if file_descriptors == MAX_QUEUED_FILE_DESCRIPTORS + 1
    ));
    assert!(sender.is_disconnected());
}

#[test]
fn encoded_busy_is_nonfatal_and_byte_charges_leave_with_sent_records() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("pair");
    constrain_socket_buffers(&sender, &receiver);
    let mut admitted = 0_u64;
    loop {
        match sender.try_queue(&admitted, Vec::new(), MAX_QUEUED_BYTES / 2 - 1024) {
            Ok(()) => admitted += 1,
            Err(TransportError::SendQueueFull { .. }) => break,
            Err(error) => panic!("unexpected send error: {error}"),
        }
        assert!(admitted < 100);
    }
    assert!(!sender.is_disconnected());
    assert!(sender.send_backlog().1 <= MAX_QUEUED_BYTES);
    let mut received = Vec::new();
    for _ in 0..100 {
        received.extend(
            receiver
                .drain::<u64>()
                .expect("receive")
                .into_iter()
                .map(|packet| packet.message),
        );
        sender.pump().expect("writable");
        if received.len() == admitted as usize {
            break;
        }
    }
    assert_eq!(received, (0..admitted).collect::<Vec<_>>());
    assert_eq!(sender.send_backlog(), (0, 0));
    sender
        .try_queue(&admitted, Vec::new(), 0)
        .expect("resumed without reconnect");
}

#[test]
fn partial_receive_drain_rearms_buffered_records_without_new_socket_input() {
    let (sender, receiver) = LocalPacketConnection::pair().expect("pair");
    receiver.set_receive_limit(2).expect("two records");
    for value in 0..4_u64 {
        sender.queue(&value, Vec::new()).expect("send");
    }
    receiver.pump().expect("fill inbox");
    assert_eq!(receiver.state().received.len(), 2);
    assert!(
        receiver
            .drain_limited::<u64>(0)
            .expect("no capacity")
            .is_empty()
    );
    let first = receiver.drain_limited::<u64>(1).expect("one record");
    assert_eq!(first[0].message, 0);
    receiver.wake_buffered().expect("rearm buffered record");
    let mut received = Vec::new();
    for _ in 0..3 {
        received.extend(
            receiver
                .drain_limited::<u64>(1)
                .expect("next")
                .into_iter()
                .map(|packet| packet.message),
        );
    }
    assert_eq!(received, vec![1, 2, 3]);
    assert!(receiver.state().received.is_empty());
}

fn constrain_socket_buffers(sender: &LocalPacketConnection, receiver: &LocalPacketConnection) {
    rustix::net::sockopt::set_socket_send_buffer_size(&sender.0.socket, 4_096)
        .expect("small send buffer");
    rustix::net::sockopt::set_socket_recv_buffer_size(&receiver.0.socket, 4_096)
        .expect("small receive buffer");
}
