use super::*;
use crate::Capabilities;
use weld_access::AccessAuthority;
use weld_client::{ClientId, ClientSurfaceRole, ToplevelState};

struct NoCapture;

impl Capture for NoCapture {
    fn begin(&mut self, _: &ComposedBuffer) -> Result<Box<dyn CaptureJob>> {
        anyhow::bail!("capture unavailable")
    }
}

#[test]
fn destroyed_windows_release_mapped_and_pending_grants() -> Result<()> {
    let authority = AccessAuthority::new(|| {});
    let upstream = ClientSourceId::new(1);
    let (registration, client) = registration(upstream, ClientSourceId::new(2), || {}, NoCapture);
    let mut driver = registration.into_parts().runtime.driver;
    let surface = |local| ClientSurfaceId::new(ClientId::new(upstream, 1), local);
    let control = |surface| {
        client.grant(
            surface,
            authority.open("test".into())?,
            Capabilities::default(),
        )
    };
    driver.observe_event(&ClientSurfaceEvent {
        surface: surface(1),
        kind: ClientSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(ToplevelState {
            parent: None,
            decoration: Default::default(),
            hints: Default::default(),
        })),
    });
    let mapped = control(surface(1))?;
    let pending = control(surface(2))?;
    let mut events = ClientEventQueue::default();
    driver.drain_events(&mut events);
    let retired = [mapped, pending].map(|grant| {
        assert!(grant.active());
        driver.observe_event(&ClientSurfaceEvent {
            surface: grant.surface(),
            kind: ClientSurfaceEventKind::Destroyed,
        });
        assert!(!grant.active());
        Arc::downgrade(&grant.state)
    });
    driver.drain_effects(&mut Vec::new());

    // A new grant prunes the client registry. The running adapter must also
    // release both old grants, even though neither can be withdrawn anymore.
    let current = control(surface(3))?;
    driver.drain_events(&mut events);
    assert!(current.active());
    assert!(retired.iter().all(|grant| grant.upgrade().is_none()));
    Ok(())
}
