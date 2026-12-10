use crate::{Cause, Endpoint, Event, Observation, Operation, PathKind, Report, ReportBundle, Stage};
use std::fmt::Write;

const INITIAL_RELAY_WARN_US: u64 = 3_000_000;
const RELAY_ONLY_MIN_DURATION_US: u64 = 2_000_000;
const PATH_CHURN_MIN_SWITCHES: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Confidence {
    Observed,
    Possible,
}
#[derive(Clone, Debug)]
pub struct Finding {
    pub endpoint: Endpoint,
    pub confidence: Confidence,
    pub message: String,
    pub evidence: Vec<u64>,
    pub next_check: &'static str,
}
#[derive(Clone, Debug, Default)]
pub struct Explanation {
    pub findings: Vec<Finding>,
    pub limitations: Vec<String>,
}

pub fn explain(bundle: &ReportBundle) -> Explanation {
    let mut result = Explanation::default();
    if let Err(error) = bundle.validate() {
        result.limitations.push(format!("Report rejected: {error}"));
        return result;
    }
    for report in std::iter::once(&bundle.local).chain(bundle.peer.iter()) {
        analyze(report, &mut result);
        if report.endpoint == Endpoint::Receiver
            && !report.events.iter().any(|event| {
                matches!(
                    event.observation,
                    Observation::Stage {
                        stage: Stage::Presentation,
                        ..
                    }
                )
            })
        {
            result.limitations.push("Receiver presentation measurements are missing; successful decoding does not prove smooth display.".into());
        }
    }
    if bundle.peer.is_none() {
        result.limitations.push("Peer evidence is missing. Collect its matching session report after reconnecting, or import an export.".into());
    }
    if result.findings.is_empty() {
        result.limitations.push("No supported failure or lag pattern was found in the retained evidence. This does not prove that the session was smooth.".into());
    }
    result
}

fn analyze(report: &Report, result: &mut Explanation) {
    let mut finding = |event: &Event, confidence, message, next_check| {
        result.findings.push(Finding {
            endpoint: report.endpoint,
            confidence,
            message,
            evidence: vec![event.sequence],
            next_check,
        });
    };
    if let Some(event) = &report.first_failure
        && let Observation::Failure { operation, cause } = event.observation
    {
        let action = match operation {
            Operation::SessionRead => "waiting for an application-control reply/request",
            Operation::SessionWrite => "sending an application-control record",
            Operation::Control => "processing the hoist control stream",
            Operation::Media => "processing the video stream",
            Operation::Connection => "maintaining the transport connection",
            Operation::Encode => "encoding video",
            Operation::Decode => "decoding video",
            Operation::Presentation => "presenting video",
            Operation::Shutdown => "closing the session",
        };
        let reason = match cause {
            Cause::Timeout => "A local deadline expired",
            Cause::PeerClosed => "The peer closed the connection",
            Cause::TransportLost => "The transport connection was lost",
            Cause::ProtocolOrIo => "A protocol or I/O operation failed",
            Cause::Codec => "The codec reported a failure",
            Cause::LocalShutdown => "The local endpoint requested shutdown",
        };
        finding(
            event,
            Confidence::Observed,
            format!(
                "{reason} while {action}. This is the first recorded failure, not necessarily the underlying cause."
            ),
            "Compare transport and pipeline progress immediately before this event.",
        );
    }
    let mut network_baseline = None;
    let mut reported_network = false;
    let mut reported_stages = Vec::new();
    let mut seen_direct: Option<(u64, u64)> = None;
    let mut initial_relay: Option<(u64, u64)> = None;
    let mut relay_fallback: Option<(u64, u64)> = None;
    let mut relay_upgrade: Option<(u64, u64, u64)> = None;
    let mut path_events: Vec<u64> = Vec::new();
    let mut saw_traffic = false;
    let mut last_elapsed_us = 0u64;
    for event in &report.events {
        last_elapsed_us = last_elapsed_us.max(event.elapsed_us);
        match event.observation {
            Observation::Path(kind) => {
                path_events.push(event.sequence);
                match kind {
                    PathKind::Ipv4 | PathKind::Ipv6 | PathKind::Adb => {
                        if seen_direct.is_none() {
                            if let Some((relay_seq, relay_at)) = initial_relay {
                                relay_upgrade = Some((
                                    relay_seq,
                                    event.sequence,
                                    event.elapsed_us.saturating_sub(relay_at),
                                ));
                            }
                            seen_direct = Some((event.sequence, event.elapsed_us));
                        }
                    }
                    PathKind::Relay => {
                        if let Some((direct_seq, _)) = seen_direct {
                            if relay_fallback.is_none() {
                                relay_fallback = Some((direct_seq, event.sequence));
                            }
                        } else if initial_relay.is_none() {
                            initial_relay = Some((event.sequence, event.elapsed_us));
                        }
                    }
                    PathKind::Other | PathKind::Unavailable => {}
                }
            }
            Observation::Network(sample) => {
                if sample.sent_bytes > 0 || sample.received_bytes > 0 {
                    saw_traffic = true;
                }
                if let Some(previous) = network_baseline {
                    let previous: crate::NetworkSample = previous;
                    if previous.epoch == sample.epoch && !reported_network {
                        let increased_rtt = sample.rtt_us >= previous.rtt_us.saturating_mul(2)
                            && sample.rtt_us.saturating_sub(previous.rtt_us) >= 20_000;
                        let increased_loss = sample.lost_packets > previous.lost_packets;
                        if increased_rtt || increased_loss {
                            finding(
                                event,
                                Confidence::Possible,
                                format!(
                                    "Transport delay/loss increased: RTT {:.1} to {:.1} ms; {} additional lost packets. This can contribute to lag, but does not locate the fault.",
                                    previous.rtt_us as f64 / 1000.0,
                                    sample.rtt_us as f64 / 1000.0,
                                    sample.lost_packets.saturating_sub(previous.lost_packets)
                                ),
                                "Compare both endpoints and an independent latency probe on the same network path.",
                            );
                            reported_network = true;
                        }
                    }
                }
                if !reported_network && sample.rtt_us >= 100_000 && sample.received_bytes > 0 {
                    finding(
                        event,
                        Confidence::Possible,
                        format!(
                            "Transport RTT estimate was {:.1} ms. A consistently high RTT can make interaction slow even without packet loss; it does not measure one-way video latency.",
                            sample.rtt_us as f64 / 1000.0
                        ),
                        "Check direct versus relay routing and compare an independent latency probe.",
                    );
                    reported_network = true;
                }
                network_baseline = Some(sample);
            }
            Observation::Stage { stage, sample } if !reported_stages.contains(&stage) => {
                if sample.pending > 0 && sample.oldest_pending_us >= 100_000 {
                    finding(
                        event,
                        Confidence::Observed,
                        format!(
                            "{stage:?} had {} pending items; reported pending age was {:.1} ms.",
                            sample.pending,
                            sample.oldest_pending_us as f64 / 1000.0
                        ),
                        "Compare upstream progress with this stage. Pending receive work can mean missing media; it does not prove decoder saturation.",
                    );
                    reported_stages.push(stage);
                } else if sample.completed > 0 && sample.work_max_us >= 50_000 {
                    finding(
                        event,
                        Confidence::Possible,
                        format!(
                            "A {stage:?} operation took {:.1} ms, potentially contributing to uneven frame delivery.",
                            sample.work_max_us as f64 / 1000.0
                        ),
                        "Inspect repeated slow operations and local scheduling. Stage durations may overlap and include waits.",
                    );
                    reported_stages.push(stage);
                } else if stage == Stage::Presentation
                    && (sample.superseded > 0 || sample.stale > 0)
                {
                    finding(
                        event,
                        Confidence::Observed,
                        format!(
                            "Presentation replaced {} queued snapshots and skipped {} stale snapshots in this interval. These are local discards, not network packet loss.",
                            sample.superseded, sample.stale
                        ),
                        "Compare arrival bursts and display pacing; replacement alone does not identify a slow GPU.",
                    );
                    reported_stages.push(stage);
                }
            }
            _ => {}
        }
    }
    if let Some((direct_seq, relay_seq)) = relay_fallback {
        result.findings.push(Finding {
            endpoint: report.endpoint,
            confidence: Confidence::Observed,
            message: "Transport fell back from a direct path to a relay path. Relay routing has higher latency and lower bandwidth, which can stall video delivery.".into(),
            evidence: vec![direct_seq, relay_seq],
            next_check: "Check Wi-Fi stability and power-save settings on both devices, and confirm local UDP traffic is not interrupted.",
        });
    } else if let Some((relay_seq, relay_at)) = initial_relay {
        if let Some((relay_seq, direct_seq, duration_us)) = relay_upgrade {
            if duration_us >= INITIAL_RELAY_WARN_US {
                result.findings.push(Finding {
                    endpoint: report.endpoint,
                    confidence: Confidence::Possible,
                    message: format!(
                        "Transport used a relay path for {:.1} s before establishing a direct path.",
                        duration_us as f64 / 1_000_000.0
                    ),
                    evidence: vec![relay_seq, direct_seq],
                    next_check: "Verify both devices are on the same LAN with mDNS/UDP allowed, or check firewall and NAT rules.",
                });
            }
        } else if saw_traffic || last_elapsed_us.saturating_sub(relay_at) >= RELAY_ONLY_MIN_DURATION_US
        {
            result.findings.push(Finding {
                endpoint: report.endpoint,
                confidence: Confidence::Observed,
                message: "Transport stayed on a relay path without establishing a direct path. Relay routing has higher latency and lower bandwidth than a direct LAN/WAN link.".into(),
                evidence: vec![relay_seq],
                next_check: "Verify both devices are on the same LAN with mDNS/UDP allowed (not client-isolated Wi-Fi), or check firewall and NAT rules.",
            });
        }
    }
    let path_switches = path_events.len().saturating_sub(1);
    if path_switches >= PATH_CHURN_MIN_SWITCHES {
        let evidence = match (path_events.first(), path_events.last()) {
            (Some(&first), Some(&last)) if first != last => vec![first, last],
            (Some(&first), _) => vec![first],
            _ => Vec::new(),
        };
        result.findings.push(Finding {
            endpoint: report.endpoint,
            confidence: Confidence::Possible,
            message: format!(
                "Transport path changed {path_switches} times during this session. Repeated path switches or idle timeouts can cause multi-second video freezes."
            ),
            evidence,
            next_check: "Check Wi-Fi power-save (on Linux: `iw dev <iface> get power_save`), access-point roaming, or wireless signal stability.",
        });
    }
}

impl Explanation {
    pub fn render(&self, verbose: bool) -> String {
        let mut text = String::new();
        for finding in &self.findings {
            let _ = writeln!(
                text,
                "{:?} / {:?}: {}",
                finding.endpoint, finding.confidence, finding.message
            );
            if verbose {
                let _ = writeln!(
                    text,
                    "  Evidence events: {:?}\n  Next check: {}",
                    finding.evidence, finding.next_check
                );
            }
        }
        for limitation in &self.limitations {
            let _ = writeln!(text, "Note: {limitation}");
        }
        text
    }
}
