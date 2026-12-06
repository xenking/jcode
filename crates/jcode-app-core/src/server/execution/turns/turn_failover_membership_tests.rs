//! Account-pool membership checks that run before a failover switch mutates
//! the provider.

use super::tests::TwoAccountProvider;
use super::*;

#[test]
fn applying_failover_rechecks_source_membership_before_switching() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut pool = crate::auth::account_pool::AccountPool {
        members: vec!["anthropic-api".into(), "openai-api".into()],
        ..Default::default()
    };
    pool.save().unwrap();
    let provider = TwoAccountProvider::default();
    let mut agent = Agent::new_with_session(
        Arc::new(provider.clone()),
        crate::tool::Registry::empty(),
        crate::session::Session::create(None, None),
        None,
    );
    let target = pick_failover_target(&agent, "HTTP 429 Too Many Requests")
        .expect("both accounts are initially enrolled");
    pool.excluded.push("anthropic-api".into());
    pool.save().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let error = apply_failover_target(&mut agent, &target, &tx).unwrap_err();
    assert!(error.to_string().contains("source account"));
    assert!(!*provider.on_openai.lock().unwrap());
    assert!(
        rx.try_recv().is_err(),
        "a canceled switch emits no model change"
    );
}

#[test]
fn prepared_switch_rechecks_source_membership_before_mutation() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    crate::config::Config::invalidate_cache();
    let provider = TwoAccountProvider::default();
    let mut agent = Agent::new(Arc::new(provider.clone()), crate::tool::Registry::empty());
    // This could have been prepared while both accounts were enrolled.
    let target = FailoverTarget {
        selection: None,
        spec: "openai-api:gpt-6.1-sol".into(),
        label: "backup".into(),
    };
    crate::auth::account_pool::AccountPool {
        members: vec!["anthropic-api".into(), "openai-api".into()],
        excluded: vec!["anthropic-api".into()],
        ..Default::default()
    }
    .save()
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let error = apply_failover_target(&mut agent, &target, &tx).unwrap_err();
    assert!(error.to_string().contains("source account"), "{error}");
    assert!(!*provider.on_openai.lock().unwrap());
    assert!(rx.try_recv().is_err(), "no model change may be published");
    crate::config::Config::invalidate_cache();
}
