use super::{
    CallbackLedger, DeferredPresent, DmabufReleaseId, FrameFlags, OutputId, OutputLifecycle,
    OutputLifecycleEffect, OutputLifecycleEvent, RetiredFrame, ScanoutMode,
    complete_queued_callbacks, frame_flags_for_scanout,
};

#[test]
fn scanout_modes_select_matching_drm_plane_flags() {
    assert_eq!(
        frame_flags_for_scanout(ScanoutMode::CompositionOnly),
        FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    );
    assert_eq!(
        frame_flags_for_scanout(ScanoutMode::PrimaryScanout),
        FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    );
    assert_eq!(
        frame_flags_for_scanout(ScanoutMode::OverlayScanout),
        FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    );
}

#[test]
fn queued_frame_opens_client_callback_without_releasing_scanout_admission() {
    let output = OutputId::new(1);
    let mut callbacks = CallbackLedger::default();
    assert!(callbacks.push(7, [output]).is_empty());
    let mut lifecycle = OutputLifecycle::new();
    assert!(matches!(
        lifecycle.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: Some(7),
            queued_scanout_release: None,
            feedback: None,
        }),
        OutputLifecycleEffect::Queued {
            stale_release: None
        }
    ));
    assert_eq!(
        complete_queued_callbacks(Some(7), output, &mut callbacks),
        vec![7]
    );
    assert!(!lifecycle.is_idle(), "scanout still owns the queued frame");
    lifecycle.apply(OutputLifecycleEvent::DeferPresent);
    assert!(matches!(
        lifecycle.apply(OutputLifecycleEvent::RetireFrame {
            submitted_generation: 0,
            lock_generation: None,
        }),
        OutputLifecycleEffect::Retired {
            frame: RetiredFrame {
                lock_generation: None,
                presentation_id: Some(7),
                deferred_present: DeferredPresent::Pending,
            },
            retired_scanout_release: None,
            feedback: None,
        }
    ));
    assert!(lifecycle.is_idle());
    assert!(
        callbacks.retire(7, output).is_empty(),
        "callback completes once"
    );
}

#[test]
fn callback_batch_waits_for_each_output_submission_but_not_their_vblanks() {
    let first = OutputId::new(1);
    let second = OutputId::new(2);
    let mut callbacks = CallbackLedger::default();
    callbacks.push(7, [first, second]);
    let mut a = OutputLifecycle::new();
    let mut b = OutputLifecycle::new();
    a.apply(OutputLifecycleEvent::QueueFrame {
        presentation_id: Some(7),
        queued_scanout_release: None,
        feedback: None,
    });
    assert!(complete_queued_callbacks(Some(7), first, &mut callbacks).is_empty());
    b.apply(OutputLifecycleEvent::QueueFrame {
        presentation_id: Some(7),
        queued_scanout_release: None,
        feedback: None,
    });
    assert_eq!(
        complete_queued_callbacks(Some(7), second, &mut callbacks),
        vec![7]
    );
    assert!(!a.is_idle() && !b.is_idle());
    assert!(matches!(
        a.apply(OutputLifecycleEvent::RetireFrame {
            submitted_generation: 0,
            lock_generation: None,
        }),
        OutputLifecycleEffect::Retired { .. }
    ));
    assert!(!b.is_idle(), "outputs retain independent scanout admission");
}

#[test]
fn scanout_releases_advance_on_retire_and_drain_on_pause_or_failure() {
    let first = DmabufReleaseId::new(1);
    let second = DmabufReleaseId::new(2);
    let mut lifecycle = OutputLifecycle::new();

    lifecycle.apply(OutputLifecycleEvent::QueueFrame {
        presentation_id: None,
        queued_scanout_release: Some(first),
        feedback: None,
    });
    assert!(matches!(
        lifecycle.apply(OutputLifecycleEvent::RetireFrame {
            submitted_generation: 0,
            lock_generation: None,
        }),
        OutputLifecycleEffect::Retired {
            retired_scanout_release: None,
            ..
        }
    ));

    lifecycle.apply(OutputLifecycleEvent::QueueFrame {
        presentation_id: None,
        queued_scanout_release: Some(second),
        feedback: None,
    });
    assert!(matches!(
        lifecycle.apply(OutputLifecycleEvent::MarkUnavailable),
        OutputLifecycleEffect::Releases(releases) if releases == vec![second, first]
    ));
    assert!(!lifecycle.is_available());
    assert_eq!(lifecycle.generation(), None);
}

#[test]
fn activate_advances_generation_so_stale_pre_suspend_vblanks_are_ignored() {
    let mut lifecycle = OutputLifecycle::new();
    lifecycle.apply(OutputLifecycleEvent::QueueFrame {
        presentation_id: Some(11),
        queued_scanout_release: None,
        feedback: None,
    });
    lifecycle.apply(OutputLifecycleEvent::Pause);
    lifecycle.apply(OutputLifecycleEvent::Activate);
    assert_eq!(lifecycle.generation(), Some(1));
    assert!(lifecycle.is_idle());

    assert!(matches!(
        lifecycle.apply(OutputLifecycleEvent::RetireFrame {
            submitted_generation: 0,
            lock_generation: None,
        }),
        OutputLifecycleEffect::None
    ));
}
