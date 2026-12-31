use hirn_sync::{
    ALPN_PAIR, ALPN_SYNC, ChannelId, ControlMsg, DataSyncMsg, DeviceAddr, DeviceKeypair,
    DeviceRole, DeviceRoster, DeviceTransport, IrohTransport, IrohTransportConfig,
    PROTOCOL_VERSION, PairingTicket, ProjectSyncMsg, TransportError, now_unix_ms,
};
use iroh::Endpoint;
use iroh::endpoint::presets;
use std::sync::{Arc, RwLock};
use std::time::Duration;

fn loopback_config() -> IrohTransportConfig {
    IrohTransportConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        enable_mdns: false, // Deterministic localhost tests without LAN multicast noise.
        custom_relay_url: None, // Strictly RelayMode::Disabled.
        peer_addr_hints: Vec::new(),
        keep_alive_interval: Duration::from_secs(10),
        max_idle_timeout: Duration::from_secs(30),
    }
}

#[tokio::test]
async fn pairing_alpn_mutual_flow_reuse_refused_and_expiry_refused() {
    let kp_desktop = DeviceKeypair::generate();
    let kp_phone = DeviceKeypair::generate();
    let kp_other = DeviceKeypair::generate();

    let r_desktop = Arc::new(RwLock::new(DeviceRoster::new(
        kp_desktop.device_id(),
        "Desktop",
        DeviceRole::DesktopCli,
    )));
    let r_phone = Arc::new(RwLock::new(DeviceRoster::new(
        kp_phone.device_id(),
        "Phone",
        DeviceRole::Mobile,
    )));
    let r_other = Arc::new(RwLock::new(DeviceRoster::new(
        kp_other.device_id(),
        "Other",
        DeviceRole::Mobile,
    )));

    let t_desktop = IrohTransport::bind(kp_desktop.clone(), r_desktop.clone(), loopback_config())
        .await
        .unwrap();
    let t_phone = IrohTransport::bind(kp_phone.clone(), r_phone.clone(), loopback_config())
        .await
        .unwrap();
    let t_other = IrohTransport::bind(kp_other.clone(), r_other.clone(), loopback_config())
        .await
        .unwrap();

    // Before opening a ticket, b"hirn/pair/1" is NOT mounted.
    assert!(!t_desktop.is_pairing_open());

    // Open a fresh single-use 5-minute Pairing Ticket and encode/decode URI.
    let ticket = t_desktop.open_pairing_ticket(vec![]);
    let uri = ticket.to_uri();
    let decoded = PairingTicket::from_uri(&uri).unwrap();
    assert!(t_desktop.is_pairing_open());

    // Wrong secret is rejected.
    let mut bad_uri_ticket = PairingTicket::from_uri(&uri).unwrap();
    let mut bad_secret = *bad_uri_ticket.secret();
    bad_secret[0] ^= 0xFF;
    let bad_ticket = PairingTicket::from_uri(&format!(
        "hirn://pair?device={}&secret={}&expires={}{}",
        bad_uri_ticket.device_id,
        data_encoding::BASE64URL_NOPAD.encode(&bad_secret),
        bad_uri_ticket.expires_at_unix_ms,
        bad_uri_ticket
            .addrs
            .iter()
            .map(|a| format!("&addr={a}"))
            .collect::<String>()
    ))
    .unwrap();
    assert!(t_other.pair_with_ticket(&bad_ticket).await.is_err());

    // Valid mutual pairing succeeds (re-open ticket since wrong secret didn't consume it,
    // verify still open).
    assert!(t_desktop.is_pairing_open());
    let outcome = t_phone.pair_with_ticket(&decoded).await.unwrap();
    assert_eq!(outcome.device_id, kp_desktop.device_id());
    assert_eq!(outcome.role, DeviceRole::DesktopCli);

    // Wait briefly for initiator teardown of b"hirn/pair/1".
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!t_desktop.is_pairing_open());

    // Both rosters now trust each other; Introducer signed AddDevice for Phone.
    assert!(r_desktop.read().unwrap().is_trusted_for_sync(&kp_phone.device_id()));
    assert!(r_phone.read().unwrap().is_trusted_for_sync(&kp_desktop.device_id()));
    assert!(!r_desktop.read().unwrap().records().is_empty());
    assert!(!r_phone.read().unwrap().records().is_empty());

    // Immediate reuse of consumed ticket MUST be refused.
    assert!(t_other.pair_with_ticket(&decoded).await.is_err());

    // Expired ticket refuses dials and tears down b"hirn/pair/1".
    let short_ticket = PairingTicket::generate_with_ttl(
        kp_desktop.device_id(),
        t_desktop.bound_addrs(),
        None,
        now_unix_ms(),
        Duration::from_millis(100),
    );
    t_desktop.mount_pairing_ticket(short_ticket.clone());
    assert!(t_desktop.is_pairing_open());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!t_desktop.is_pairing_open());
    assert!(t_other.pair_with_ticket(&short_ticket).await.is_err());

    bad_uri_ticket.addrs.clear();
    t_desktop.shutdown().await;
    t_phone.shutdown().await;
    t_other.shutdown().await;
}

#[tokio::test]
async fn sync_alpn_rejects_unpaired_and_revoked_devices_immediately() {
    let kp_host = DeviceKeypair::generate();
    let kp_stranger = DeviceKeypair::generate();
    let kp_revoked = DeviceKeypair::generate();

    let mut r_host = DeviceRoster::new(kp_host.device_id(), "Host", DeviceRole::DesktopCli);
    r_host
        .introducer_add_device(
            &kp_host,
            kp_revoked.device_id(),
            "Lost Phone",
            DeviceRole::Mobile,
            1000,
        )
        .unwrap();
    r_host
        .introducer_revoke_device(
            &kp_host,
            kp_revoked.device_id(),
            Some("lost".into()),
            2000,
        )
        .unwrap();
    let r_host = Arc::new(RwLock::new(r_host));
    let t_host = IrohTransport::bind(kp_host.clone(), r_host, loopback_config())
        .await
        .unwrap();
    let host_addr = t_host.local_addr();

    // Raw iroh endpoint simulating an unpaired stranger bypassing client-side roster checks.
    let stranger_ep = Endpoint::builder(presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&kp_stranger.secret_bytes()))
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_address_lookup()
        .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let host_ep_addr = {
        let mut a = iroh::EndpointAddr::new(iroh::EndpointId::from_bytes(kp_host.device_id().as_bytes()).unwrap());
        for ip in &host_addr.addrs {
            a = a.with_ip_addr(*ip);
        }
        a
    };
    let conn = stranger_ep.connect(host_ep_addr.clone(), ALPN_SYNC).await.unwrap();
    let closed_reason = tokio::time::timeout(Duration::from_secs(3), conn.closed())
        .await
        .expect("unpaired peer must be closed immediately on accept");
    assert!(matches!(closed_reason, iroh::endpoint::ConnectionError::ApplicationClosed(_)));

    // Raw iroh endpoint simulating a Revoked Device dialing b"hirn/1".
    let revoked_ep = Endpoint::builder(presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&kp_revoked.secret_bytes()))
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_address_lookup()
        .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let conn_rev = revoked_ep.connect(host_ep_addr.clone(), ALPN_SYNC).await.unwrap();
    let closed_rev = tokio::time::timeout(Duration::from_secs(3), conn_rev.closed())
        .await
        .expect("revoked peer must be closed immediately on accept");
    assert!(matches!(closed_rev, iroh::endpoint::ConnectionError::ApplicationClosed(_)));

    // Stranger also cannot dial b"hirn/pair/1" when no ticket is mounted.
    assert!(
        tokio::time::timeout(Duration::from_secs(3), stranger_ep.connect(host_ep_addr, ALPN_PAIR))
            .await
            .map_or(true, |r| r.is_err())
    );

    stranger_ep.close().await;
    revoked_ep.close().await;
    t_host.shutdown().await;
}

#[tokio::test]
async fn simultaneous_dials_collapse_to_single_connection_and_multiplex_data_sync() {
    let (kp_small, kp_large) = {
        let a = DeviceKeypair::generate();
        let b = DeviceKeypair::generate();
        if a.device_id() < b.device_id() {
            (a, b)
        } else {
            (b, a)
        }
    };

    let mut r_small = DeviceRoster::new(kp_small.device_id(), "Small", DeviceRole::DesktopCli);
    let mut r_large = DeviceRoster::new(kp_large.device_id(), "Large", DeviceRole::DesktopCli);
    r_small
        .record_direct_pairing(kp_large.device_id(), "Large", DeviceRole::DesktopCli, 1)
        .unwrap();
    r_large
        .record_direct_pairing(kp_small.device_id(), "Small", DeviceRole::DesktopCli, 1)
        .unwrap();

    let t_small = IrohTransport::bind(kp_small.clone(), Arc::new(RwLock::new(r_small)), loopback_config())
        .await
        .unwrap();
    let t_large = IrohTransport::bind(kp_large.clone(), Arc::new(RwLock::new(r_large)), loopback_config())
        .await
        .unwrap();

    let addr_small = DeviceAddr::new(kp_small.device_id()).with_addrs(t_small.bound_addrs());
    let addr_large = DeviceAddr::new(kp_large.device_id()).with_addrs(t_large.bound_addrs());

    // Simultaneous dials between both real iroh endpoints.
    let (res_small, res_large) = tokio::join!(
        t_small.connect(&addr_large),
        t_large.connect(&addr_small)
    );
    assert!(
        res_small.is_ok(),
        "small connect failed: {:?}",
        res_small.as_ref().err()
    );
    assert!(
        res_large.is_ok(),
        "large connect failed: {:?}",
        res_large.as_ref().err()
    );

    // Allow accept loops and tie-break closures to settle.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let active_small = t_small.active_connections();
    let active_large = t_large.active_connections();
    assert_eq!(active_small.len(), 1, "small must hold exactly 1 DeviceConnection");
    assert_eq!(active_large.len(), 1, "large must hold exactly 1 DeviceConnection");

    // Winning connection MUST be the one initiated by the smaller DeviceId.
    assert!(
        active_small[0].initiated_locally(),
        "smaller DeviceId's outgoing connection must win"
    );
    assert!(
        !active_large[0].initiated_locally(),
        "larger DeviceId must keep the incoming connection from smaller DeviceId"
    );

    // Exchange real framed postcard messages over the single surviving connection.
    let conn_s = active_small[0].clone();
    let conn_l = active_large[0].clone();

    let (ch_s, ch_l) = tokio::join!(
        conn_s.open_channel(ChannelId::DataSync),
        conn_l.accept_channel()
    );
    let mut ch_s = ch_s.unwrap();
    let mut ch_l = ch_l.unwrap();
    assert_eq!(ch_l.channel_id, ChannelId::DataSync);

    let hello = DataSyncMsg::Control(ControlMsg::Hello {
        protocol_version: PROTOCOL_VERSION,
        roster_records: vec![],
        project_slugs: vec!["personal-notes".into()],
    });
    ch_s.send_msg(&hello).await.unwrap();
    let received_hello: DataSyncMsg = ch_l.recv_msg().await.unwrap();
    assert_eq!(received_hello, hello);

    let delta = DataSyncMsg::Project(ProjectSyncMsg::DocDelta {
        doc_id: "doc-abc".into(),
        is_snapshot: false,
        bytes: vec![1, 2, 3, 4, 5],
    });
    ch_l.send_msg(&delta).await.unwrap();
    let received_delta: DataSyncMsg = ch_s.recv_msg().await.unwrap();
    assert_eq!(received_delta, delta);

    // Client-side guard also rejects unpaired/revoked peers before dialing.
    let stranger = DeviceKeypair::generate();
    assert!(matches!(
        t_small.connect(&DeviceAddr::new(stranger.device_id())).await,
        Err(TransportError::UnauthorizedPeer(_))
    ));

    t_small.shutdown().await;
    t_large.shutdown().await;
}
