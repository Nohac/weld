use super::*;
use std::os::unix::fs::PermissionsExt;
use std::{
    io::{Read, Write},
    time::Duration,
};

fn unavailable_launch(_: LaunchRequest) -> Result<LaunchReceipt> {
    anyhow::bail!("launch unavailable in fixture")
}

#[test]
fn drag_rpc_reaches_native_operations_and_reports_rejections() {
    let directory = tempfile::tempdir().expect("directory");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let socket = directory.path().join("control.sock");
    let offered = directory.path().join("file with spaces.txt");
    let expected = offered.clone();
    let native =
        NativeOperations::from(unavailable_launch).with_drag(move |request| match request {
            native::DragRequest::Files(paths) => {
                ensure!(paths == [expected.clone()], "unexpected paths");
                Ok(())
            }
            native::DragRequest::Cancel => anyhow::bail!("native cancellation failure"),
        });
    let service = ControlService::start_at(
        socket.clone(),
        "test",
        None,
        None,
        AccessAuthority::new(|| {}),
        native,
    )
    .expect("service");
    assert!(matches!(
        call(
            &socket,
            &Request::Drag(native::DragRequest::Files(vec![offered]))
        )
        .expect("drag"),
        Response::Ok
    ));
    assert!(
        call(&socket, &Request::Drag(native::DragRequest::Cancel))
            .map(|_| ())
            .expect_err("native error")
            .to_string()
            .contains("native cancellation failure")
    );
    drop(service);
    assert!(!socket.exists());
}

#[test]
fn diagnostic_queries_do_not_start_a_network_host_or_create_device_storage() {
    let directory = tempfile::tempdir().expect("directory");
    let storage = directory.path().join("devices");
    let mut owner = Owner {
        access: AccessAuthority::new(|| {}),
        native: NativeOperations::from(unavailable_launch),
        host: None,
        enabled: false,
        pairing: Some(PairingSetup {
            directory: storage.clone(),
            desktop: SourceSessions::new(|| Ok(()), || Ok(()), weld_media::VideoCodec::H264)
                .expect("session service"),
        }),
        name: "test".into(),
    };
    assert!(
        matches!(owner.request(Request::DiagnosticSessions).expect("list"), Response::DiagnosticSessions(sessions) if sessions.is_empty())
    );
    assert!(
        owner
            .request(Request::DiagnosticReport(weld_diagnostics::SessionId(
                [0; 16]
            )))
            .is_err()
    );
    assert!(owner.host.is_none());
    assert!(!storage.exists());
}

#[test]
fn private_control_socket_rejects_oversized_records_and_keeps_serving() {
    let directory = tempfile::tempdir().expect("directory");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let socket = directory.path().join("test.sock");
    let identity = IrohDeviceIdentity::load_or_create(directory.path()).expect("identity");
    let host = IrohHost::bind_with_identity(
        &SessionRuntime::start().expect("session runtime"),
        IrohNetwork::Direct,
        &identity,
    )
    .expect("endpoint");
    let desktop = SourceSessions::new(|| Ok(()), || Ok(()), weld_media::VideoCodec::H264)
        .expect("session service");
    let service = ControlService::start_at(
        socket.clone(),
        "test",
        Some(host.clone()),
        Some(PairingSetup {
            directory: directory.path().to_owned(),
            desktop: desktop.clone(),
        }),
        AccessAuthority::new(|| {}),
        Box::new(unavailable_launch),
    )
    .expect("service");
    assert!(
        ControlService::start_at(
            socket.clone(),
            "test",
            Some(host.clone()),
            Some(PairingSetup {
                directory: directory.path().to_owned(),
                desktop
            }),
            AccessAuthority::new(|| {}),
            Box::new(unavailable_launch),
        )
        .is_err()
    );
    let mut invalid = UnixStream::connect(&socket).expect("socket");
    invalid
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    invalid
        .write_all(&65537u32.to_be_bytes())
        .expect("oversized length");
    assert_eq!(
        invalid
            .read(&mut [0; 1])
            .expect("oversized connection closed"),
        0
    );
    assert!(
        matches!(call(&socket, &Request::Devices).expect("still serves"), Response::Devices(devices) if devices.is_empty())
    );
    let Response::Invitation(link) = call(&socket, &Request::Pair).expect("pair") else {
        panic!("invitation");
    };
    let invitation: weld_hoist_iroh::pairing::PairingInvitation = link.parse().expect("invitation");
    assert_eq!(
        invitation.profile().expect("profile").peer(),
        &identity.public_id()
    );
    call(&socket, &Request::Cancel).expect("cancel");
    drop(service);
    assert!(!socket.exists());
    let diagnostics = ControlService::start_at(
        socket.clone(),
        "test",
        Some(host),
        None,
        AccessAuthority::new(|| {}),
        Box::new(unavailable_launch),
    )
    .expect("diagnostics-only service");
    assert!(matches!(
        call(&socket, &Request::DiagnosticSessions).expect("diagnostics"),
        Response::DiagnosticSessions(_)
    ));
    assert!(
        call(&socket, &Request::Pair)
            .expect_err("no enrollment")
            .to_string()
            .contains("device enrollment unavailable")
    );
    drop(diagnostics);
}

#[test]
fn launch_rpc_preserves_arguments_and_errors_without_starting_network_services() {
    let directory = tempfile::tempdir().expect("directory");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let socket = directory.path().join("control.sock");
    let expected_directory = directory.path().to_owned();
    let service = ControlService::start_at(
        socket.clone(),
        "test",
        None,
        None,
        AccessAuthority::new(|| {}),
        Box::new(move |request: LaunchRequest| {
            assert_eq!(request.directory, expected_directory);
            assert_eq!(request.arguments, ["space in argument", "$(literal)"]);
            ensure!(request.program == "available", "executable missing");
            Ok(LaunchReceipt {
                process_id: 123,
                launch_id: Some("01234567".into()),
            })
        }),
    )
    .expect("service");
    for program in ["missing", "available"] {
        let response = call(
            &socket,
            &Request::Run(LaunchRequest {
                options: Default::default(),
                program: program.into(),
                arguments: vec!["space in argument".into(), "$(literal)".into()],
                directory: directory.path().into(),
            }),
        );
        if program == "missing" {
            assert!(
                response
                    .expect_err("failure")
                    .to_string()
                    .contains("executable missing")
            );
        } else {
            assert!(matches!(
                response.expect("launch"),
                Response::Launched(LaunchReceipt {
                    process_id: 123,
                    ..
                })
            ));
        }
    }
    assert!(
        matches!(call(&socket, &Request::DiagnosticSessions).expect("diagnostics"), Response::DiagnosticSessions(sessions) if sessions.is_empty())
    );
    assert!(!directory.path().join("devices.json").exists());
    drop(service);
    assert!(!socket.exists());
}

#[test]
fn access_revocation_bypasses_a_blocked_launch_request() {
    let directory = tempfile::tempdir().expect("directory");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let socket = directory.path().join("control.sock");
    let access = AccessAuthority::new(|| {});
    let permit = access.open("test-peer".into()).expect("permit");
    let (entered, started) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let service = ControlService::start_at(
        socket.clone(),
        "test",
        None,
        None,
        access,
        Box::new(move |_| {
            entered.send(()).expect("entered");
            wait.recv_timeout(Duration::from_secs(5)).expect("release");
            Ok(LaunchReceipt {
                process_id: 123,
                launch_id: Some("01234567".into()),
            })
        }),
    )
    .expect("service");
    let launch_socket = socket.clone();
    let launch = thread::spawn(move || {
        call(
            &launch_socket,
            &Request::Run(LaunchRequest {
                options: Default::default(),
                program: "test".into(),
                arguments: Vec::new(),
                directory: PathBuf::from("/tmp"),
            }),
        )
    });
    started
        .recv_timeout(Duration::from_secs(2))
        .expect("launch started");
    let (answer, result) = std::sync::mpsc::channel();
    let revoke = thread::spawn(move || {
        let response = call(&socket, &Request::Access(access::AccessRequest::RevokeAll));
        let _ = answer.send(response);
    });
    let response = result.recv_timeout(Duration::from_secs(2));
    let revoked_before_release = !permit.is_authorized();
    release.send(()).expect("release launch");
    launch
        .join()
        .expect("launch worker")
        .expect("launch response");
    revoke.join().expect("revoke worker");
    assert!(matches!(
        response.expect("prompt revoke").expect("revoke response"),
        Response::Ok
    ));
    assert!(revoked_before_release);
    drop(service);
}

#[test]
fn window_rpc_waits_for_publication_and_reports_retired_windows() {
    let directory = tempfile::tempdir().expect("directory");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let socket = directory.path().join("control.sock");
    let service = ControlService::start_at(
        socket.clone(),
        "test",
        None,
        None,
        AccessAuthority::new(|| {}),
        Box::new(unavailable_launch),
    )
    .expect("service");
    let publisher = service.windows();
    let client = windows::WindowClient::new(socket);
    assert!(client.list().is_err(), "uninstalled manager is explicit");
    publisher.publish(Vec::new()).expect("empty inventory");
    let initial = client.list().expect("initial");
    let invalid = futures_lite::future::block_on(client.jsonrpc_handle_async(serde_json::json!({
        "jsonrpc":"2.0", "id":null, "method":"nonexistent", "params":{}
    })));
    assert!(invalid.get("id").is_some(), "JSON-RPC null ID must remain");

    publisher.publish(Vec::new()).expect("unchanged");
    assert_eq!(client.list().expect("unchanged").revision, initial.revision);
    let waiting = client.clone();
    let wait = thread::spawn(move || waiting.wait(initial.revision, 2000));
    let window = windows::WindowInfo {
        launch_id: None,
        owner: None,
        id: "9007199254740993".into(),
        app_id: Some("test".into()),
        title: Some("Window".into()),
        workspace: Some("1".into()),
        output: Some("1".into()),
        wayland_process_id: None,
        desktop_slot: windows::Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        },
        application_viewport: None,
        occupied: true,
        desktop_focused: true,
        remote_keyboard_target: false,
        urgent: false,
        visible: true,
        floating: false,
        control: None,
        control_key: None,
        capabilities: None,
    };
    publisher.publish(vec![window.clone()]).expect("mapped");
    assert_eq!(
        wait.join().expect("worker").expect("changed").windows,
        vec![window.clone()]
    );
    assert_eq!(client.get(window.id.clone()).expect("inspect").0, window);
    let json = client
        .mcp_call("window_get", serde_json::json!({"id":window.id}))
        .expect("MCP result");
    assert!(json.get("owner").is_none());
    assert!(json.get("launch_id").is_none());
    assert_eq!(json["occupied"], true);
    assert_eq!(json["app_id"], "test");

    let mut controlled = window.clone();
    controlled.control = Some("AbCdEf12".into());
    controlled.control_key = Some("w12".into());
    publisher
        .publish(vec![controlled.clone()])
        .expect("control");
    assert_eq!(client.resolve("w12".into()).expect("resolve").0, controlled);
    controlled.occupied = false;
    controlled.control = None;
    publisher
        .publish(vec![controlled.clone()])
        .expect("vacant slot");
    assert_eq!(
        client.resolve("w12".into()).expect("vacant shorthand").0,
        controlled
    );
    assert!(
        client
            .capture("w12".into(), None)
            .expect_err("vacant capture")
            .contains("waiting for application")
    );
    assert_eq!(
        client
            .find(Some("test".into()), Some(false), Some(true), None, None)
            .expect("controlled empty filter")
            .windows,
        vec![controlled.clone()]
    );
    controlled.occupied = true;
    controlled.control = Some("RsTuVw34".into());
    publisher
        .publish(vec![controlled.clone()])
        .expect("replacement");
    assert_eq!(
        client
            .resolve("w12".into())
            .expect("replacement shorthand")
            .0,
        controlled
    );
    assert!(client.resolve("AbCdEf12".into()).is_err());
    publisher.publish(Vec::new()).expect("closed");
    assert!(client.get(window.id).is_err());
    assert!(
        client
            .wait(client.list().expect("current").revision, 1)
            .is_err()
    );
    assert!(client.wait(0, 20_001).is_err());
}

#[test]
fn absolute_wayland_endpoints_have_distinct_private_control_directories() {
    assert_eq!(
        socket_path("/tmp/first/wayland").expect("socket"),
        PathBuf::from("/tmp/first/weld-control/wayland.sock")
    );
    assert_eq!(
        socket_path("/tmp/second/wayland").expect("socket"),
        PathBuf::from("/tmp/second/weld-control/wayland.sock")
    );
    assert!(socket_path("/tmp/invalid\nname").is_err());
}

#[test]
fn session_names_cannot_escape_the_runtime_directory() {
    for invalid in ["", "..", "../other", "/tmp/other", "a/b", "a\n"] {
        assert!(validate_session(invalid).is_err());
    }
    assert!(validate_session("weld-0").is_ok());
}
