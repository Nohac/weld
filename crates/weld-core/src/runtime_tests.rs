mod launch_tests {
    use super::super::{BackendEvents, configure_client_command};
    use crate::cursor::CursorConfiguration;
    use std::{ffi::OsStr, process::Command};

    #[test]
    fn launch_environment_owns_both_display_endpoints() {
        for display in [None, Some(17)] {
            let mut command = Command::new("test-client");
            command
                .env("DISPLAY", ":foreign")
                .env("XCURSOR_THEME", "Old")
                .env("XCURSOR_SIZE", "24")
                .env("SWAYSOCK", "/foreign/sway.sock")
                .env("I3SOCK", "/foreign/i3.sock")
                .env("WAYLAND_SOCKET", "99");
            let cursor =
                CursorConfiguration::new("Configured", 36).expect("valid cursor configuration");
            configure_client_command(
                &mut command,
                OsStr::new("weld-private"),
                display,
                &cursor,
                &[],
            );
            let value = |name: &str| {
                command
                    .get_envs()
                    .find(|(key, _)| *key == OsStr::new(name))
                    .map(|(_, value)| value)
            };
            assert_eq!(
                value("WAYLAND_DISPLAY"),
                Some(Some(OsStr::new("weld-private")))
            );
            assert_eq!(value("WAYLAND_SOCKET"), Some(None));
            assert_eq!(value("XCURSOR_THEME"), Some(Some(OsStr::new("Configured"))));
            assert_eq!(value("XCURSOR_SIZE"), Some(Some(OsStr::new("36"))));
            assert_eq!(value("SWAYSOCK"), Some(None));
            assert_eq!(value("I3SOCK"), Some(None));
            assert_eq!(value("DISPLAY"), Some(display.map(|_| OsStr::new(":17"))));
            assert_eq!(
                value("GDK_BACKEND"),
                Some(if display.is_some() {
                    None
                } else {
                    Some(OsStr::new("wayland"))
                })
            );
        }
    }

    #[test]
    fn backend_publishers_preserve_dispatch_order_and_drain_once() {
        let queue = BackendEvents::default();
        let producer = queue.clone();
        producer.push_back(1);
        queue.push_back(2);
        assert_eq!(queue.pop_front(), Some(1));
        producer.push_back(3);
        assert_eq!(queue.pop_front(), Some(2));
        assert_eq!(queue.pop_front(), Some(3));
        assert!(queue.is_empty());
    }
}

mod frame_state_tests {
    use std::time::{Duration, Instant};

    use super::super::FrameState;

    #[test]
    fn physical_retirement_makes_pending_composition_immediately_due() {
        let interval = Duration::from_millis(16);
        let rendered_at = Instant::now();
        let mut state = FrameState::with_interval(interval);
        state.composition_rendered(rendered_at);
        state.request_composition();
        let vblank_at = rendered_at + Duration::from_millis(4);

        assert!(!state.composition_due(vblank_at));
        state.physical_frame_retired();

        assert!(state.composition_due(vblank_at));
        assert!(!state.present_needed());
    }

    #[test]
    fn physical_retirement_keeps_an_idle_frame_state_asleep() {
        let interval = Duration::from_millis(16);
        let now = Instant::now();
        let mut state = FrameState::with_interval(interval);
        for _ in 0..5 {
            state.composition_rendered(now);
        }
        state.presented();

        state.physical_frame_retired();

        assert!(!state.work_pending());
        assert_eq!(
            state.composition_timeout(now),
            super::super::MAINTENANCE_INTERVAL
        );
    }

    #[test]
    fn deferred_input_wake_promotes_on_retirement_and_respects_pacing_gate() {
        let interval = Duration::from_millis(16);
        let rendered_at = Instant::now();
        let mut state = FrameState::with_interval(interval);
        for _ in 0..5 {
            state.composition_rendered(rendered_at);
        }
        state.presented();

        let input_ready = rendered_at + Duration::from_millis(4);
        state.defer_input_wake(input_ready);
        // Before earliest wake, timeout is bounded by earliest input wake.
        assert_eq!(
            state.composition_timeout(rendered_at),
            Duration::from_millis(4)
        );
        // Once earliest wake is reached, polling promotes to PolicyOnly without
        // causing a zero-timeout spin while the frame pacing gate is still waiting.
        state.poll_input_wake(input_ready);
        assert!(!state.update_due(input_ready));
        assert_eq!(
            state.composition_timeout(input_ready),
            Duration::from_millis(12)
        );

        // Retiring a physical frame clears the pacing gate and promotes pending input.
        let mut retirement_state = FrameState::with_interval(interval);
        for _ in 0..5 {
            retirement_state.composition_rendered(rendered_at);
        }
        retirement_state.presented();
        retirement_state.defer_input_wake(rendered_at + Duration::from_millis(8));
        retirement_state.physical_frame_retired();
        assert!(retirement_state.update_due(input_ready));
        assert!(!retirement_state.composition_due(input_ready));
    }

    #[test]
    fn application_advanced_while_compose_pending_preserves_composition_and_settle_count() {
        let interval = Duration::from_millis(16);
        let now = Instant::now();
        let mut state = FrameState::with_interval(interval);
        state.request_settled_composition();
        assert!(state.update_due(now));
        assert!(state.composition_due(now));

        // Advancing policy alone (e.g. while a physical output is busy) keeps
        // composition and its settle count intact.
        state.application_advanced(now);
        assert!(!state.update_due(now + interval));
        assert!(state.composition_due(now + interval));

        state.composition_rendered(now + interval);
        assert!(state.present_needed());
        assert!(state.work_pending());
        assert!(state.composition_due(now + interval * 2));
    }
}
