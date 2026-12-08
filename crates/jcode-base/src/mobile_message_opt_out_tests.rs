#[test]
fn phone_message_opt_out_survives_sync_saves_and_disable() {
    let _lock = storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _env = TestEnv::set(&[("JCODE_HOME", home.path().as_os_str())]);
    save_state(&MobileSyncState {
        enabled: true,
        ..Default::default()
    })
    .unwrap();
    assert!(!uncached_mobile_state().phone_messages_off);
    let stale = uncached_mobile_state();

    assert!(set_phone_messages_off(true).unwrap().phone_messages_off);
    // A writer holding an older read must not turn messages back on.
    save_state(&stale).unwrap();
    assert!(uncached_mobile_state().phone_messages_off);
    assert!(uncached_mobile_state().enabled);
    save_state(&MobileSyncState::default()).unwrap();
    assert!(uncached_mobile_state().phone_messages_off);

    assert!(!set_phone_messages_off(false).unwrap().phone_messages_off);
    assert!(!uncached_mobile_state().phone_messages_off);
}

#[test]
fn auto_enable_respects_explicit_and_legacy_opt_out() {
    let fresh = MobileSyncState::default();
    assert!(
        !user_opted_out(&fresh),
        "a never-configured install may auto-enable"
    );
    let explicit = MobileSyncState {
        opted_out: true,
        ..Default::default()
    };
    assert!(user_opted_out(&explicit));
    // Legacy `jcode mobile disable` wrote a default state after an enable.
    let legacy = MobileSyncState {
        generation: 2,
        ..Default::default()
    };
    assert!(user_opted_out(&legacy));
    let on = MobileSyncState {
        enabled: true,
        opted_out: true,
        generation: 3,
        ..Default::default()
    };
    assert!(!user_opted_out(&on));
}
