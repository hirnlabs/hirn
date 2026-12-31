use hirn_sync::{
    DeviceId, DeviceKeypair, DeviceRole, DeviceRoster, FileKeyStore, IdentityError, KeyStore,
    MemoryKeyStore, PAIRING_TICKET_TTL, PairingError, PairingTicket, PairingTicketState,
    RosterAction, RosterError, RosterRecord, hirn_home_dir, now_unix_ms,
};
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn device_id_encoding_serde_and_loro_peer_id() {
    let kp = DeviceKeypair::generate();
    let id = kp.device_id();

    // Hex round-trip
    let hex = id.to_hex();
    assert_eq!(hex.len(), 64);
    assert_eq!(DeviceId::from_hex(&hex).unwrap(), id);
    assert_eq!(hex.parse::<DeviceId>().unwrap(), id);

    // JSON encodes as hex string
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(json, format!("\"{hex}\""));
    let decoded_json: DeviceId = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded_json, id);

    // postcard encodes as compact bytes (32 bytes + 1 length varint = 33 bytes)
    let bin = postcard::to_stdvec(&id).unwrap();
    assert_eq!(bin.len(), 33);
    let decoded_bin: DeviceId = postcard::from_bytes(&bin).unwrap();
    assert_eq!(decoded_bin, id);

    // Stable non-zero loro_peer_id
    let p1 = id.loro_peer_id();
    let p2 = id.loro_peer_id();
    assert_eq!(p1, p2);
    assert_ne!(p1, 0);

    // Signature verification
    let sig = kp.sign(b"hirn-test-message");
    id.verify(b"hirn-test-message", &sig).unwrap();
    assert!(matches!(
        id.verify(b"tampered", &sig),
        Err(IdentityError::InvalidSignature)
    ));

    // Debug redacts secret key
    let dbg = format!("{kp:?}");
    assert!(dbg.contains("<redacted>"));
}

#[test]
fn file_and_memory_key_stores() {
    let mem = MemoryKeyStore::new();
    let kp1 = mem.load_or_generate().unwrap();
    let kp2 = mem.load_or_generate().unwrap();
    assert_eq!(kp1.device_id(), kp2.device_id());

    let dir = tempdir().unwrap();
    let key_path = dir.path().join("nested").join("device.key");
    let store = FileKeyStore::new(&key_path);
    assert!(store.load().unwrap().is_none());

    let generated = store.load_or_generate().unwrap();
    assert!(key_path.exists());
    let loaded = store.load().unwrap().unwrap();
    assert_eq!(generated.device_id(), loaded.device_id());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(key_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    // Wrong key file length is rejected.
    std::fs::write(&key_path, b"short").unwrap();
    assert!(matches!(
        store.load(),
        Err(IdentityError::InvalidKeyLength(5))
    ));
}

#[test]
fn hirn_home_env_override() {
    let prev = std::env::var_os("HIRN_HOME");
    let dir = tempdir().unwrap();
    unsafe {
        std::env::set_var("HIRN_HOME", dir.path());
    }
    let resolved = hirn_home_dir().unwrap();
    match prev {
        Some(v) => unsafe { std::env::set_var("HIRN_HOME", v) },
        None => unsafe { std::env::remove_var("HIRN_HOME") },
    }
    assert_eq!(resolved, dir.path());
}

#[test]
fn pairing_ticket_uri_round_trip_and_validation() {
    let kp = DeviceKeypair::generate();
    let now = now_unix_ms();
    let addrs = vec![
        "127.0.0.1:4433".parse().unwrap(),
        "192.168.1.42:4433".parse().unwrap(),
    ];
    let ticket = PairingTicket::generate(
        kp.device_id(),
        addrs.clone(),
        Some("https://relay.example.com".into()),
        now,
    );
    assert_eq!(
        ticket.expires_at_unix_ms - ticket.created_at_unix_ms,
        PAIRING_TICKET_TTL.as_millis() as u64
    );
    assert!(format!("{ticket:?}").contains("<redacted>"));

    let uri = ticket.to_uri();
    assert!(uri.starts_with("hirn://pair?"));
    let decoded = PairingTicket::from_uri(&uri).unwrap();
    assert_eq!(decoded, ticket);
    assert_eq!(decoded.addrs, addrs);
    assert_eq!(decoded.relay_url.as_deref(), Some("https://relay.example.com"));

    // Invalid URIs rejected.
    assert!(PairingTicket::from_uri("https://pair?foo=bar").is_err());
    assert!(PairingTicket::from_uri("hirn://wrong?foo=bar").is_err());
    assert!(PairingTicket::from_uri("hirn://pair?secret=AAAA&expires=1").is_err());
    assert!(
        PairingTicket::from_uri(&format!(
            "hirn://pair?device={}&secret=AAAAAAAAAAAAAAAAAAAAAA&expires=1&relay=ftp://bad",
            kp.device_id()
        ))
        .is_err()
    );
}

#[test]
fn pairing_ticket_single_use_expiry_and_wrong_secret() {
    let kp = DeviceKeypair::generate();
    let t0 = 1_700_000_000_000u64;
    let ticket = PairingTicket::generate(kp.device_id(), vec![], None, t0);
    let secret = *ticket.secret();
    let mut wrong = secret;
    wrong[0] ^= 0xFF;

    let mut state = PairingTicketState::new(ticket);
    assert!(state.is_active(t0));

    // Wrong secret rejected without consuming the ticket.
    assert_eq!(state.try_consume(&wrong, t0 + 1000), Err(PairingError::InvalidSecret));
    assert!(!state.is_consumed());

    // Valid consume succeeds once.
    assert_eq!(state.try_consume(&secret, t0 + 2000), Ok(()));
    assert!(state.is_consumed());
    assert!(!state.is_active(t0 + 2000));

    // Immediate reuse rejected.
    assert_eq!(
        state.try_consume(&secret, t0 + 2001),
        Err(PairingError::AlreadyConsumed)
    );

    // >5 min expired rejected.
    let expired_ticket = PairingTicket::generate_with_ttl(
        kp.device_id(),
        vec![],
        None,
        t0,
        Duration::from_secs(5 * 60),
    );
    let exp_secret = *expired_ticket.secret();
    let mut exp_state = PairingTicketState::new(expired_ticket);
    assert_eq!(
        exp_state.try_consume(&exp_secret, t0 + 5 * 60 * 1000),
        Err(PairingError::Expired)
    );
    assert!(!exp_state.is_active(t0 + 5 * 60 * 1000 + 1));

    // Explicit cancel rejected.
    let cancel_ticket = PairingTicket::generate(kp.device_id(), vec![], None, t0);
    let cancel_secret = *cancel_ticket.secret();
    let mut cancel_state = PairingTicketState::new(cancel_ticket);
    cancel_state.cancel();
    assert_eq!(
        cancel_state.try_consume(&cancel_secret, t0 + 10),
        Err(PairingError::NoActiveTicket)
    );
}

#[test]
fn roster_asymmetric_authority_revocation_and_persistence() {
    let desktop_a = DeviceKeypair::generate();
    let desktop_b = DeviceKeypair::generate();
    let mobile_m = DeviceKeypair::generate();
    let rogue_x = DeviceKeypair::generate();

    let mut roster_a = DeviceRoster::new(desktop_a.device_id(), "Desktop A", DeviceRole::DesktopCli);
    let t0 = 1_700_000_000_000u64;

    // Introducer A adds Introducer B and Mobile M.
    let rec_add_b = roster_a
        .introducer_add_device(
            &desktop_a,
            desktop_b.device_id(),
            "Desktop B",
            DeviceRole::DesktopCli,
            t0,
        )
        .unwrap();
    let rec_add_m = roster_a
        .introducer_add_device(
            &desktop_a,
            mobile_m.device_id(),
            "Phone",
            DeviceRole::Mobile,
            t0 + 10,
        )
        .unwrap();

    assert!(roster_a.is_trusted_for_sync(&desktop_b.device_id()));
    assert!(roster_a.is_trusted_introducer(&desktop_b.device_id()));
    assert!(roster_a.is_trusted_for_sync(&mobile_m.device_id()));
    assert!(!roster_a.is_trusted_introducer(&mobile_m.device_id()));

    // Forged AddDevice signed by Mobile MUST be rejected.
    let forged_add = RosterRecord::add_device(
        &mobile_m,
        rogue_x.device_id(),
        "Rogue",
        DeviceRole::DesktopCli,
        t0 + 20,
    );
    assert!(matches!(
        roster_a.apply_record(forged_add.clone()),
        Err(RosterError::UnauthorizedSigner { .. })
    ));
    assert!(!roster_a.is_trusted_for_sync(&rogue_x.device_id()));

    // Forged global RevokeDevice signed by Mobile MUST be rejected.
    let forged_revoke = RosterRecord::revoke_device(
        &mobile_m,
        desktop_a.device_id(),
        Some("stolen".into()),
        t0 + 30,
    );
    assert!(matches!(
        roster_a.apply_record(forged_revoke.clone()),
        Err(RosterError::UnauthorizedSigner { .. })
    ));
    assert!(!roster_a.is_revoked(&desktop_a.device_id()));

    // Tampered signature MUST be rejected.
    let mut tampered = rec_add_b.clone();
    tampered.signature.0[0] ^= 0x01;
    assert!(matches!(
        roster_a.apply_record(tampered),
        Err(RosterError::InvalidSignature { .. })
    ));

    // Out-of-order transitive chain merge on a fresh peer B that directly paired with A.
    let mut roster_b = DeviceRoster::new(desktop_b.device_id(), "Desktop B", DeviceRole::DesktopCli);
    roster_b
        .record_direct_pairing(desktop_a.device_id(), "Desktop A", DeviceRole::DesktopCli, t0)
        .unwrap();
    let cli_c = DeviceKeypair::generate();
    let rec_add_c_by_a = RosterRecord::add_device(
        &desktop_a,
        cli_c.device_id(),
        "CLI C",
        DeviceRole::DesktopCli,
        t0 + 40,
    );
    let rec_add_m_by_c = RosterRecord::add_device(
        &cli_c,
        mobile_m.device_id(),
        "Phone",
        DeviceRole::Mobile,
        t0 + 50,
    );
    // Feed C->M BEFORE A->C, plus forged Mobile records.
    let (accepted, errors) = roster_b.merge_records(vec![
        rec_add_m_by_c.clone(),
        forged_add,
        forged_revoke,
        rec_add_c_by_a.clone(),
    ]);
    assert_eq!(accepted, 2);
    assert_eq!(errors.len(), 2);
    assert!(roster_b.is_trusted_for_sync(&cli_c.device_id()));
    assert!(roster_b.is_trusted_for_sync(&mobile_m.device_id()));
    assert!(!roster_b.is_trusted_for_sync(&rogue_x.device_id()));

    // Permanent Revocation beats replayed AddDevice AND prevents future re-add/direct pairing.
    let revoke_m = roster_a
        .introducer_revoke_device(&desktop_a, mobile_m.device_id(), Some("lost phone".into()), t0 + 60)
        .unwrap();
    assert!(roster_a.is_revoked(&mobile_m.device_id()));
    assert!(!roster_a.is_trusted_for_sync(&mobile_m.device_id()));

    // Replay a newer AddDevice for revoked M.
    let replay_add_m = RosterRecord::add_device(
        &desktop_b,
        mobile_m.device_id(),
        "Phone resurrected?",
        DeviceRole::Mobile,
        t0 + 9999,
    );
    assert!(roster_a.apply_record(replay_add_m.clone()).unwrap());
    assert!(roster_a.is_revoked(&mobile_m.device_id()));
    assert!(!roster_a.is_trusted_for_sync(&mobile_m.device_id()));
    assert!(matches!(
        roster_a.record_direct_pairing(mobile_m.device_id(), "Phone", DeviceRole::Mobile, t0 + 10000),
        Err(RosterError::DeviceRevoked(_))
    ));
    assert!(matches!(
        roster_a.introducer_add_device(&desktop_a, mobile_m.device_id(), "Phone", DeviceRole::Mobile, t0 + 10001),
        Err(RosterError::DeviceRevoked(_))
    ));

    // A Revoked Introducer cannot introduce a rogue Device in the same batch.
    let revoke_c = RosterRecord::revoke_device(&desktop_a, cli_c.device_id(), Some("compromised".into()), t0 + 70);
    let rogue_by_c = RosterRecord::add_device(&cli_c, rogue_x.device_id(), "Rogue 2", DeviceRole::Mobile, t0 + 80);
    let mut roster_d = DeviceRoster::new(desktop_b.device_id(), "Desktop B", DeviceRole::DesktopCli);
    roster_d
        .record_direct_pairing(desktop_a.device_id(), "Desktop A", DeviceRole::DesktopCli, t0)
        .unwrap();
    let (_acc, errs) = roster_d.merge_records(vec![rec_add_c_by_a, rogue_by_c, revoke_c]);
    assert_eq!(errs.len(), 1);
    assert!(roster_d.is_revoked(&cli_c.device_id()));
    assert!(!roster_d.is_trusted_for_sync(&rogue_x.device_id()));

    // Persistence round-trip preserves entries and revocation.
    let dir = tempdir().unwrap();
    let roster_path = dir.path().join("roster.json");
    roster_a.save_to_path(&roster_path).unwrap();
    let reloaded = DeviceRoster::load_from_path(&roster_path).unwrap();
    assert!(reloaded.is_revoked(&mobile_m.device_id()));
    assert!(reloaded.is_trusted_for_sync(&desktop_b.device_id()));
    assert!(!reloaded.is_trusted_for_sync(&mobile_m.device_id()));
    assert!(reloaded.records().iter().any(|r| r == &revoke_m));
    assert!(reloaded.records().iter().any(|r| r == &rec_add_m));
    assert!(reloaded.records().iter().any(|r| r == &rec_add_b));
}

#[test]
fn mobile_local_unpair_works_without_global_revocation() {
    let desktop = DeviceKeypair::generate();
    let mobile = DeviceKeypair::generate();

    let mut mobile_roster = DeviceRoster::new(mobile.device_id(), "Phone", DeviceRole::Mobile);
    mobile_roster
        .record_direct_pairing(desktop.device_id(), "Desktop", DeviceRole::DesktopCli, 1000)
        .unwrap();
    assert!(mobile_roster.is_trusted_for_sync(&desktop.device_id()));

    // Mobile cannot sign global AddDevice or RevokeDevice.
    assert!(matches!(
        mobile_roster.introducer_revoke_device(&mobile, desktop.device_id(), None, 2000),
        Err(RosterError::UnauthorizedSigner { .. })
    ));

    // Local unpair works locally without creating any RevokeDevice tombstone.
    assert!(mobile_roster.local_unpair(&desktop.device_id()));
    assert!(!mobile_roster.is_trusted_for_sync(&desktop.device_id()));
    assert!(mobile_roster.is_locally_unpaired(&desktop.device_id()));
    assert!(!mobile_roster.is_revoked(&desktop.device_id()));
    assert!(
        !mobile_roster
            .records()
            .iter()
            .any(|r| matches!(r.payload.action, RosterAction::RevokeDevice { .. }))
    );
}
