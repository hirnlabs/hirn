use hirn_sync::wire::{
    ALPN_PAIR, ALPN_SYNC, ChannelId, ControlMsg, DataSyncMsg, MAX_FRAME_LEN, PROTOCOL_VERSION,
    PairingMsg, ProjectSyncMsg, StreamHeader, WIRE_VERSION, decode_frame, decode_message,
    encode_frame, encode_message, read_frame, read_stream_header, write_frame, write_stream_header,
};
use hirn_sync::{
    DeviceAddr, DeviceKeypair, DeviceRole, DeviceRoster, DeviceTransport, FaultConfig,
    MemoryNetwork, ReconnectBackoff, RosterRecord, TransportError, WireError,
};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::duplex;

#[tokio::test]
async fn stream_header_and_postcard_round_trip() {
    assert_eq!(ALPN_SYNC, b"hirn/1");
    assert_eq!(ALPN_PAIR, b"hirn/pair/1");

    for ch in [ChannelId::DataSync, ChannelId::DataRpc, ChannelId::Acp] {
        let header = StreamHeader::new(ch);
        let bytes = header.encode();
        assert_eq!(bytes[0], WIRE_VERSION);
        assert_eq!(bytes[1], ch.to_byte());
        assert_eq!(StreamHeader::decode(bytes).unwrap(), header);

        let (mut w, mut r) = duplex(64);
        write_stream_header(&mut w, header).await.unwrap();
        assert_eq!(read_stream_header(&mut r).await.unwrap(), header);
    }

    assert!(matches!(
        StreamHeader::decode([0, 1]),
        Err(WireError::UnsupportedVersion(0))
    ));
    assert!(matches!(
        StreamHeader::decode([2, 1]),
        Err(WireError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        StreamHeader::decode([1, 0]),
        Err(WireError::UnknownChannel(0))
    ));
    assert!(matches!(
        StreamHeader::decode([1, 4]),
        Err(WireError::UnknownChannel(4))
    ));

    let signer = DeviceKeypair::generate();
    let peer = DeviceKeypair::generate();
    let record = RosterRecord::add_device(
        &signer,
        peer.device_id(),
        "Laptop",
        DeviceRole::DesktopCli,
        1_700_000_000_000,
    );

    let messages = vec![
        DataSyncMsg::Control(ControlMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            roster_records: vec![record.clone()],
            project_slugs: vec!["notes".into(), "work".into()],
        }),
        DataSyncMsg::Project(ProjectSyncMsg::OpenProject {
            project_slug: "notes".into(),
        }),
        DataSyncMsg::Project(ProjectSyncMsg::ManifestState {
            version_vector: vec![1, 2, 3],
        }),
        DataSyncMsg::Project(ProjectSyncMsg::ManifestDelta {
            updates: vec![4, 5, 6, 7],
        }),
        DataSyncMsg::Project(ProjectSyncMsg::DocVectors {
            vectors: vec![("doc-1".into(), vec![8, 9]), ("doc-2".into(), vec![])],
        }),
        DataSyncMsg::Project(ProjectSyncMsg::DocDelta {
            doc_id: "doc-1".into(),
            is_snapshot: true,
            bytes: vec![42; 128],
        }),
        DataSyncMsg::Project(ProjectSyncMsg::NeedSchema {
            path: "notes/schema.toml".into(),
        }),
        DataSyncMsg::Project(ProjectSyncMsg::SchemaFile {
            path: "notes/schema.toml".into(),
            blake3_hex: blake3::hash(b"[schema]").to_hex().to_string(),
            bytes: b"[schema]".to_vec(),
        }),
    ];

    for msg in messages {
        let encoded = encode_message(&msg).unwrap();
        let framed = encode_frame(&encoded).unwrap();
        let (payload, rest) = decode_frame(&framed).unwrap();
        assert!(rest.is_empty());
        let decoded: DataSyncMsg = decode_message(payload).unwrap();
        assert_eq!(decoded, msg);
    }

    let pair_msgs = vec![
        PairingMsg::Request {
            protocol_version: PROTOCOL_VERSION,
            secret: [7u8; 16],
            label: "Phone".into(),
            role: DeviceRole::Mobile,
        },
        PairingMsg::Accepted {
            label: "Desktop".into(),
            role: DeviceRole::DesktopCli,
            roster_records: vec![record],
        },
        PairingMsg::Rejected {
            reason: "expired".into(),
        },
    ];
    for msg in pair_msgs {
        let encoded = encode_message(&msg).unwrap();
        let decoded: PairingMsg = decode_message(&encoded).unwrap();
        assert_eq!(decoded, msg);
    }
}

#[tokio::test]
async fn frame_cap_16_mib_rejected() {
    let oversized_len = MAX_FRAME_LEN + 1;
    let oversized = vec![0u8; oversized_len];

    assert!(matches!(
        encode_frame(&oversized),
        Err(WireError::FrameTooLarge { len, max }) if len == oversized_len && max == MAX_FRAME_LEN
    ));

    let header = (oversized_len as u32).to_be_bytes();
    assert!(matches!(
        decode_frame(&header),
        Err(WireError::FrameTooLarge { len, max }) if len == oversized_len && max == MAX_FRAME_LEN
    ));

    let (mut w, mut r) = duplex(64);
    assert!(matches!(
        write_frame(&mut w, &oversized).await,
        Err(WireError::FrameTooLarge { .. })
    ));

    // Sending only the 4-byte length header must be rejected before allocating.
    tokio::io::AsyncWriteExt::write_all(&mut w, &header)
        .await
        .unwrap();
    assert!(matches!(
        read_frame(&mut r).await,
        Err(WireError::FrameTooLarge { len, max }) if len == oversized_len && max == MAX_FRAME_LEN
    ));
}

#[test]
fn reconnect_backoff_exponential_cap_and_reset() {
    let mut b = ReconnectBackoff::default();
    // Neutral jitter = 0.5 => factor = 1.0
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(1));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(2));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(4));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(8));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(16));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(30));
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(30));
    assert_eq!(b.attempts(), 7);

    // Reset on mDNS re-announcement.
    b.reset();
    assert_eq!(b.attempts(), 0);
    assert_eq!(b.next_delay_with_jitter(0.5), Duration::from_secs(1));
}

#[tokio::test]
async fn memory_transport_faults_and_tie_break() {
    let (kp_small, kp_large) = {
        let a = DeviceKeypair::generate();
        let b = DeviceKeypair::generate();
        if a.device_id() < b.device_id() {
            (a, b)
        } else {
            (b, a)
        }
    };
    let kp_unpaired = DeviceKeypair::generate();

    let mut r_small = DeviceRoster::new(kp_small.device_id(), "Small", DeviceRole::DesktopCli);
    let mut r_large = DeviceRoster::new(kp_large.device_id(), "Large", DeviceRole::DesktopCli);
    let r_unpaired = DeviceRoster::new(kp_unpaired.device_id(), "Stranger", DeviceRole::Mobile);

    r_small
        .record_direct_pairing(kp_large.device_id(), "Large", DeviceRole::DesktopCli, 1)
        .unwrap();
    r_large
        .record_direct_pairing(kp_small.device_id(), "Small", DeviceRole::DesktopCli, 1)
        .unwrap();

    let r_small = Arc::new(RwLock::new(r_small));
    let r_large = Arc::new(RwLock::new(r_large));
    let r_unpaired = Arc::new(RwLock::new(r_unpaired));

    let net = MemoryNetwork::new();
    let t_small = net.register(r_small.clone());
    let t_large = net.register(r_large.clone());
    let t_unpaired = net.register(r_unpaired);

    // Unpaired peer rejected.
    assert!(matches!(
        t_unpaired.connect(&DeviceAddr::new(kp_small.device_id())).await,
        Err(TransportError::UnauthorizedPeer(_))
    ));

    // Simultaneous dials collapse to one connection initiated by smaller DeviceId.
    let (c_small, c_large) = tokio::join!(
        t_small.connect(&DeviceAddr::new(kp_large.device_id())),
        t_large.connect(&DeviceAddr::new(kp_small.device_id()))
    );
    let c_small = c_small.unwrap();
    let c_large = c_large.unwrap();

    // Drain accept queues so tie-break runs on both endpoints.
    let accepted_on_large = t_large.accept().await.unwrap();
    assert!(accepted_on_large.remote_device_id() == kp_small.device_id());
    assert!(!accepted_on_large.initiated_locally());
    assert!(c_large.is_closed()); // Large's outgoing lost tie-break!
    assert!(!c_small.is_closed()); // Small's outgoing won tie-break!

    // Test drop + reorder + delay fault injection on Small -> Large.
    net.set_fault(
        kp_small.device_id(),
        kp_large.device_id(),
        FaultConfig {
            drop_every_n: Some(2),
            reorder_window: 2,
            delay: Duration::from_millis(5),
            disconnect_after_frames: None,
        },
    );
    let (ch_s, ch_l) = tokio::join!(
        c_small.open_channel(ChannelId::DataSync),
        accepted_on_large.accept_channel()
    );
    let mut ch_s = ch_s.unwrap();
    let mut ch_l = ch_l.unwrap();
    for i in 1..=4u8 {
        ch_s.send_frame(&[i]).await.unwrap();
    }
    // Frames 2 and 4 dropped -> surviving frames [1, 3] reordered to [3, 1].
    assert_eq!(ch_l.recv_frame().await.unwrap(), vec![3]);
    assert_eq!(ch_l.recv_frame().await.unwrap(), vec![1]);

    // Test disconnect fault injection.
    net.set_fault(
        kp_small.device_id(),
        kp_large.device_id(),
        FaultConfig {
            disconnect_after_frames: Some(0),
            ..Default::default()
        },
    );
    assert!(matches!(
        ch_s.send_frame(&[99]).await,
        Err(TransportError::ConnectionClosed(_))
    ));
}
