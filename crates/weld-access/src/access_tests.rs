use super::*;
use std::sync::atomic::AtomicUsize;

#[test]
fn global_revocation_blocks_reconnect_and_reopening_never_revives_old_permits() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    let authority = AccessAuthority::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    });
    let first = authority.open("first".into()).expect("first");
    let second = authority.open("second".into()).expect("second");
    authority.revoke_all().expect("revoke");
    assert!(!first.is_authorized() && !second.is_authorized());
    assert!(authority.open("first".into()).is_err());
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    authority.allow_new_sessions().expect("allow");
    let fresh = authority.open("first".into()).expect("fresh");
    assert!(fresh.is_authorized());
    assert_ne!(fresh.id(), first.id());
    assert!(!first.is_authorized() && !second.is_authorized());
}

#[test]
fn scoped_revocation_preserves_other_participants_and_ended_sessions_retire() {
    let authority = AccessAuthority::new(|| {});
    let first = authority.open("first".into()).expect("first");
    let second = authority.open("second".into()).expect("second");
    authority.revoke(first.id()).expect("revoke");
    assert!(!first.is_authorized());
    assert!(second.is_authorized());
    assert!(authority.open("first".into()).is_err());
    second.end();
    assert!(!second.is_authorized());
    assert!(authority.open("second".into()).is_ok());
    drop(first);
    drop(second);
    assert!(authority.status().expect("status").sessions.is_empty());
}

#[test]
fn ended_permits_release_capacity_while_consumers_still_hold_them() {
    let authority = AccessAuthority::new(|| {});
    let mut live: Vec<_> = (0..MAX_SESSIONS)
        .map(|_| authority.open("remote-control".into()).expect("open"))
        .collect();
    assert!(authority.open("extra".into()).is_err());

    let ended = live.pop().expect("occupied slot");
    ended.end();
    let replacement = authority.open("remote-control".into()).expect("reuse slot");
    assert_ne!(ended.id(), replacement.id());
    assert!(!ended.is_authorized());
    assert!(authority.open("extra".into()).is_err());

    replacement.end();
    let status = authority.status().expect("status");
    assert_eq!(status.sessions.len(), live.len());
    assert!(status.sessions.iter().all(|session| session.authorized));
}

#[test]
fn authority_teardown_invalidates_every_retained_permit() {
    let authority = AccessAuthority::new(|| {});
    let session = authority.open("test".into()).expect("session");
    let second_owner = authority.clone();
    drop(authority);
    assert!(session.is_authorized());
    drop(second_owner);
    assert!(!session.is_authorized());
    let restarted = AccessAuthority::new(|| {});
    assert!(
        restarted
            .status()
            .expect("fresh status")
            .sessions
            .is_empty()
    );
    let fresh = restarted.open("test".into()).expect("fresh admission");
    assert!(fresh.is_authorized());
    assert!(!session.is_authorized());
}
