use weld_diagnostics::{
    Confidence, Endpoint, Event, NetworkSample, Observation, PathKind, Report, ReportBundle,
    SCHEMA_VERSION, SessionId, explain,
};

fn bundle_with_events(events: Vec<Event>) -> ReportBundle {
    ReportBundle {
        local: Report {
            schema: SCHEMA_VERSION,
            session: SessionId([7; 16]),
            endpoint: Endpoint::Source,
            started_unix_ms: 1_700_000_000_000,
            ended: true,
            overwritten_events: 0,
            first_failure: None,
            events,
        },
        peer: None,
    }
}

fn event(sequence: u64, elapsed_us: u64, observation: Observation) -> Event {
    Event {
        sequence,
        elapsed_us,
        observation,
    }
}

#[test]
fn reports_direct_to_relay_fallback() {
    let explanation = explain(&bundle_with_events(vec![
        event(1, 0, Observation::Path(PathKind::Ipv4)),
        event(2, 10_000_000, Observation::Path(PathKind::Relay)),
        event(3, 60_000_000, Observation::Path(PathKind::Ipv4)),
    ]));

    let finding = explanation
        .findings
        .iter()
        .find(|finding| finding.message.contains("fell back from a direct path to a relay path"))
        .expect("expected relay fallback finding");
    assert_eq!(finding.confidence, Confidence::Observed);
    assert_eq!(finding.evidence, vec![1, 2]);
}

#[test]
fn reports_relay_only_session_with_traffic() {
    let explanation = explain(&bundle_with_events(vec![
        event(1, 0, Observation::Path(PathKind::Relay)),
        event(
            2,
            1_000_000,
            Observation::Network(NetworkSample {
                epoch: 1,
                rtt_us: 35_000,
                sent_bytes: 64_000,
                received_bytes: 16_000,
                ..Default::default()
            }),
        ),
    ]));

    let finding = explanation
        .findings
        .iter()
        .find(|finding| finding.message.contains("stayed on a relay path"))
        .expect("expected relay-only finding");
    assert_eq!(finding.confidence, Confidence::Observed);
    assert_eq!(finding.evidence, vec![1]);
}

#[test]
fn ignores_fast_initial_relay_upgrade_to_direct() {
    let explanation = explain(&bundle_with_events(vec![
        event(1, 0, Observation::Path(PathKind::Relay)),
        event(2, 300_000, Observation::Path(PathKind::Ipv4)),
    ]));

    assert!(
        explanation
            .findings
            .iter()
            .all(|finding| !finding.message.contains("relay")),
        "fast relay->direct upgrade should not emit a relay finding: {:?}",
        explanation.findings
    );
}

#[test]
fn reports_slow_initial_relay_before_direct_upgrade() {
    let explanation = explain(&bundle_with_events(vec![
        event(1, 0, Observation::Path(PathKind::Relay)),
        event(2, 5_500_000, Observation::Path(PathKind::Ipv4)),
    ]));

    let finding = explanation
        .findings
        .iter()
        .find(|finding| finding.message.contains("used a relay path for 5.5 s"))
        .expect("expected slow relay upgrade finding");
    assert_eq!(finding.confidence, Confidence::Possible);
    assert_eq!(finding.evidence, vec![1, 2]);
}

#[test]
fn reports_repeated_path_churn() {
    let explanation = explain(&bundle_with_events(vec![
        event(1, 0, Observation::Path(PathKind::Ipv4)),
        event(2, 5_000_000, Observation::Path(PathKind::Ipv4)),
        event(3, 12_000_000, Observation::Path(PathKind::Ipv4)),
        event(4, 20_000_000, Observation::Path(PathKind::Ipv4)),
    ]));

    let finding = explanation
        .findings
        .iter()
        .find(|finding| finding.message.contains("Transport path changed 3 times"))
        .expect("expected path churn finding");
    assert_eq!(finding.confidence, Confidence::Possible);
    assert_eq!(finding.evidence, vec![1, 4]);
    assert!(finding.next_check.contains("power_save"));
}
