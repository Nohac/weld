use super::*;

#[test]
fn named_pointer_actions_easing_and_repeats_share_plan_validation_and_permissions() {
    let input: InputSequenceOptions = serde_json::from_str(r#"{"actions":[["m",1,2],["m",10,20,100,"ease_in_out"],["click","middle",2,10],["wheel",0,1,5,20],["scroll",0,300]]}"#).expect("actions");
    let plan = Plan::new(input.actions.clone(), 0, 0, 0).expect("plan");
    assert_eq!(plan.duration, Duration::from_millis(190));
    assert_eq!(plan.resolve(vec![]).expect("steps").len(), 10);
    let operation = Operation::RecordInput {
        options: weld_recording::Options {
            include_cursor: false,
            include_audio: false,
            duration_ms: 200,
            codec: Default::default(),
            region: None,
            after_sequence: None,
        },
        input,
    };
    assert!(operation.allowed_by(crate::Capabilities {
        pointer: true,
        view: true,
        ..Default::default()
    }));
    assert!(!operation.allowed_by(crate::Capabilities {
        keyboard: true,
        view: true,
        ..Default::default()
    }));
    for json in [
        r#"[["b","middle",true],["click","middle"],["b","middle",false]]"#,
        r#"[["wheel",0,1,1000,26]]"#,
        r#"[["click",999]]"#,
        r#"[["wheel",0,1,1000],["wheel",0,1,1000],["wheel",0,1,1000],["wheel",0,1,1000],["wheel",0,1,1000]]"#,
    ] {
        assert!(
            Plan::new(serde_json::from_str(json).expect("syntax"), 0, 0, 0)
                .and_then(|plan| plan.resolve(vec![]))
                .is_err(),
            "{json}"
        );
    }
    assert!(serde_json::from_str::<InputAction>(r#"["m",1,2,100,"unknown_curve"]"#).is_err());
    assert_eq!(
        "middle"
            .parse::<crate::MouseButton>()
            .expect("named button")
            .code(),
        274
    );
    assert_eq!(
        "274"
            .parse::<crate::MouseButton>()
            .expect("numeric button")
            .code(),
        274
    );
}

#[test]
fn timeline_budget_balance_and_capabilities_cover_all_actions() {
    for json in [
        r#"[["w",20],["at",10]]"#,
        r#"[["at",25001]]"#,
        r#"[["m",-1,0]]"#,
        r#"[["b",272,true]]"#,
        r#"[["b",272,false]]"#,
    ] {
        let result = Plan::new(serde_json::from_str(json).expect("syntax"), 0, 0, 0)
            .and_then(|plan| plan.resolve(vec![]));
        assert!(result.is_err(), "{json}");
    }
    let input: InputSequenceOptions = serde_json::from_str(
        r#"{"actions":[["m",2,3],["at",50],["m",20,10,100],["b",272,true],["b",272,false]]}"#,
    )
    .expect("options");
    let plan = Plan::new(input.actions.clone(), 0, 0, 0).expect("plan");
    assert_eq!(plan.duration, Duration::from_millis(150));
    let operation = Operation::RecordInput {
        options: weld_recording::Options {
            include_cursor: false,
            include_audio: false,
            duration_ms: 200,
            region: None,
            codec: Default::default(),
            after_sequence: None,
        },
        input,
    };
    assert!(operation.allowed_by(crate::Capabilities {
        view: true,
        pointer: true,
        ..Default::default()
    }));
    assert!(!operation.allowed_by(crate::Capabilities {
        view: true,
        keyboard: true,
        ..Default::default()
    }));
    assert!(!operation.allowed_by(crate::Capabilities {
        pointer: true,
        ..Default::default()
    }));
}

fn key(name: &str, state: KeyState, delay_ms: Option<u32>) -> InputAction {
    InputAction::Keys {
        keys: vec![name.into()],
        state,
        delay_ms,
        hold_ms: None,
    }
}

fn input(step: &Step) -> &InputStep {
    let Step::Input(input) = step else {
        panic!("expected input step")
    };
    input
}

#[test]
fn plans_validate_the_whole_sequence_and_preserve_character_boundaries() {
    assert!(Plan::new(vec![InputAction::Text("a".repeat(26))], 1000, 0, 0).is_ok());
    assert!(Plan::new(vec![InputAction::Text("a".repeat(27))], 1000, 0, 0).is_err());
    assert!(
        Plan::new(
            vec![
                InputAction::Text("prefix".into()),
                key("a", KeyState::Press, None)
            ],
            0,
            0,
            0
        )
        .expect("plan")
        .resolve(vec![LinuxKeycode(0)])
        .is_err()
    );
    assert!(
        Plan::new(
            vec![
                InputAction::Text("valid".into()),
                InputAction::Text("bad\0".into())
            ],
            0,
            0,
            0
        )
        .is_err()
    );
    assert!(Plan::new(vec![InputAction::Text("é".repeat(2049))], 0, 0, 0).is_err());
    assert!(Plan::new(vec![InputAction::Text("ab".repeat(1000))], 25, 0, 0).is_err());
    assert!(
        Plan::new(
            vec![InputAction::Keys {
                keys: vec!["Control".into(), "Ctrl".into()],
                state: KeyState::Press,
                delay_ms: None,
                hold_ms: None,
            }],
            0,
            0,
            0
        )
        .expect("names")
        .resolve(vec![LinuxKeycode(29), LinuxKeycode(29)])
        .is_err()
    );
    let plan = Plan::new(
        vec![
            InputAction::Text("é🦀".into()),
            key("Return", KeyState::Press, None),
        ],
        25,
        0,
        0,
    )
    .expect("plan");
    let steps = plan.resolve(vec![LinuxKeycode(28)]).expect("resolved");
    assert_eq!(steps.len(), 3);
    assert!(matches!(&input(&steps[0]).operation, Operation::TypeText { text } if text == "é"));
    assert!(!input(&steps[0]).ends_action);
    assert_eq!(input(&steps[0]).delay_after, Duration::from_millis(25));
    assert!(matches!(&input(&steps[1]).operation, Operation::TypeText { text } if text == "🦀"));
    assert!(input(&steps[1]).ends_action);
    assert!(input(&steps[1]).delay_after.is_zero());
}

#[test]
fn transitions_override_global_timing_and_waits_share_the_duration_budget() {
    let plan = Plan::new(
        vec![
            key("Control", KeyState::Down, Some(10)),
            key("a", KeyState::Press, None),
            InputAction::Wait { wait_ms: 200 },
            key("Control", KeyState::Up, Some(0)),
            key("Return", KeyState::Press, Some(15)),
        ],
        0,
        50,
        0,
    )
    .expect("plan");
    let steps = plan
        .resolve(vec![
            LinuxKeycode(29),
            LinuxKeycode(30),
            LinuxKeycode(29),
            LinuxKeycode(28),
        ])
        .expect("resolve");
    assert!(
        matches!(&input(&steps[0]).operation, Operation::Keys { keycodes, pressed: true } if keycodes == &[29])
    );
    assert_eq!(input(&steps[0]).delay_after, Duration::from_millis(10));
    assert_eq!(input(&steps[1]).delay_after, Duration::from_millis(50));
    assert!(matches!(steps[2], Step::Wait(duration) if duration == Duration::from_millis(200)));
    assert!(
        matches!(&input(&steps[3]).operation, Operation::Keys { keycodes, pressed: false } if keycodes == &[29])
    );
    assert_eq!(input(&steps[3]).delay_after, Duration::ZERO);
    assert_eq!(input(&steps[4]).delay_after, Duration::from_millis(15));
    assert!(Plan::new(vec![InputAction::Wait { wait_ms: 25_000 }], 0, 0, 0).is_ok());
    assert!(
        Plan::new(
            vec![
                InputAction::Wait { wait_ms: 25_000 },
                key("a", KeyState::Press, None)
            ],
            0,
            1,
            0
        )
        .is_err()
    );
    assert!(Plan::new(vec![key("a", KeyState::Press, Some(u32::MAX))], 0, 0, 0).is_err());
    assert!(
        Plan::new(
            vec![
                InputAction::Text("ab".into()),
                InputAction::Wait { wait_ms: 25_000 }
            ],
            1,
            0,
            0
        )
        .is_err()
    );
}

#[test]
fn resolution_rejects_unbalanced_keys_alias_collisions_and_text_while_held() {
    for actions in [
        vec![key("Control", KeyState::Down, None)],
        vec![key("Control", KeyState::Up, None)],
        vec![
            key("Control", KeyState::Down, None),
            key("Ctrl", KeyState::Down, None),
        ],
        vec![
            key("Control", KeyState::Down, None),
            key("Ctrl", KeyState::Press, None),
        ],
        vec![
            key("Control", KeyState::Down, None),
            InputAction::Text("text".into()),
            key("Ctrl", KeyState::Up, None),
        ],
        vec![
            key("Control", KeyState::Down, None),
            key("Ctrl", KeyState::Press, None),
        ],
    ] {
        let plan = Plan::new(actions, 0, 0, 0).expect("syntax");
        let codes = vec![LinuxKeycode(29); plan.names.len()];
        assert!(plan.resolve(codes).is_err());
    }
}

#[test]
fn compact_rows_plan_numeric_groups_named_keys_and_timed_presses() {
    let actions = serde_json::from_str(
        r#"[
        ["p",57], ["d",[29,"a"],0], ["w",20], ["u",["a",29]],
        ["p",[29,30],7,0], ["t","ok"]
    ]"#,
    )
    .expect("compact actions");
    let plan = Plan::new(actions, 0, 9, 5).expect("plan");
    assert_eq!(plan.names, ["a", "a"]);
    let steps = plan
        .resolve(vec![LinuxKeycode(30), LinuxKeycode(30)])
        .expect("resolved");
    assert_eq!(steps.len(), 8);
    assert!(
        matches!(&input(&steps[0]).operation, Operation::Keys { keycodes, pressed: true } if keycodes == &[57])
    );
    assert_eq!(input(&steps[0]).delay_after, Duration::from_millis(5));
    assert_eq!(input(&steps[1]).delay_after, Duration::from_millis(9));
    assert!(
        matches!(&input(&steps[2]).operation, Operation::Keys { keycodes, pressed: true } if keycodes == &[29,30])
    );
    assert!(matches!(steps[3], Step::Wait(duration) if duration == Duration::from_millis(20)));
    assert!(
        matches!(&input(&steps[4]).operation, Operation::Keys { keycodes, pressed: false } if keycodes == &[30,29])
    );
    assert_eq!(input(&steps[5]).delay_after, Duration::from_millis(7));
    assert!(
        matches!(&input(&steps[6]).operation, Operation::Keys { keycodes, pressed: false } if keycodes == &[30,29])
    );
    assert_eq!(input(&steps[6]).delay_after, Duration::ZERO);
    assert!(matches!(&input(&steps[7]).operation, Operation::TypeText { text } if text == "ok"));

    for json in [r#"[["p",0]]"#, r#"[["p",[]]]"#, r#"[["p",57,25001]]"#] {
        assert!(Plan::new(serde_json::from_str(json).expect("syntax"), 0, 0, 0).is_err());
    }
    let plan = Plan::new(
        serde_json::from_str(r#"[["p",[29,"Control"]]]"#).expect("syntax"),
        0,
        0,
        0,
    )
    .expect("plan");
    assert!(plan.resolve(vec![LinuxKeycode(29)]).is_err());
}
