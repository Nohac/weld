use crate::platform::{Bridge, Requests};
use crate::{
    catalogue::{self, Grouping},
    media,
    session::{ConnectionRequest as Command, Phase, Session, Snapshot, StreamPhase, StreamToken},
    store::Host,
};
use anyhow::Result;
use dioxus::prelude::*;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

#[css_module("/assets/shell.css")]
struct Styles;

#[derive(Clone, Routable, PartialEq)]
enum Route {
    #[layout(Root)]
    #[layout(Shell)]
    #[route("/")]
    Hosts {},
    #[route("/pair")]
    Pair {},
    #[route("/host/:id")]
    Applications { id: String },
    #[end_layout]
    #[route("/host/:id/window/:window")]
    Stream { id: String, window: u64 },
}

#[derive(Clone)]
struct Client {
    session: Arc<Session>,
    snapshot: Signal<Snapshot>,
    error: Signal<Option<String>>,
    device_name: String,
    native: Rc<RefCell<Requests>>,
    insets: Signal<[f64; 4]>,
}
impl Client {
    fn send(&mut self, command: impl Into<crate::session::Command>) -> bool {
        match self.session.send(command) {
            Ok(()) => {
                self.error.set(None);
                true
            }
            Err(error) => {
                self.error.set(Some(error.to_string()));
                false
            }
        }
    }
}
pub fn launch(directory: PathBuf, device_name: String) -> Result<()> {
    let session = Arc::new(Session::start(directory)?);
    let config = dioxus_native::Config::new().with_window_attributes(
        dioxus_native::WindowAttributes::default()
            .with_title("Weld Station")
            .with_surface_size(dioxus_native::LogicalSize::new(960.0, 720.0)),
    );
    dioxus_native::launch_cfg_with_props(
        app,
        AppProps {
            session,
            device_name,
        },
        vec![],
        vec![Box::new(config)],
    );
    Ok(())
}
#[derive(Props, Clone)]
struct AppProps {
    session: Arc<Session>,
    device_name: String,
}
impl PartialEq for AppProps {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.session, &other.session) && self.device_name == other.device_name
    }
}
fn app(props: AppProps) -> Element {
    let mut snapshot = use_signal(Snapshot::default);
    let error = use_signal(|| None);
    let native = use_hook(|| Rc::new(RefCell::new(Requests::default())));
    let insets = use_signal(|| [0.0; 4]);
    use_context_provider(|| Client {
        session: props.session.clone(),
        snapshot,
        error,
        device_name: props.device_name.clone(),
        native,
        insets,
    });
    use_future(move || {
        let session = props.session.clone();
        async move {
            loop {
                if let Ok(view) = session.snapshot.lock()
                    && *snapshot.peek() != *view
                {
                    snapshot.set(view.clone());
                }
                futures_timer::Delay::new(Duration::from_millis(100)).await;
            }
        }
    });
    rsx! { Router::<Route> {} }
}
#[component]
fn Shell() -> Element {
    let client = use_context::<Client>();
    let navigator = use_navigator();
    dioxus_native::use_back_button({
        let mut client = client.clone();
        move || {
            client.send(Command::CancelPairing);
            navigator.replace(Route::Hosts {});
        }
    });
    rsx! {
        div { class: Styles::shell, style: "padding: {client.insets.read()[1]}px {client.insets.read()[2]}px {client.insets.read()[3]}px {client.insets.read()[0]}px;",
            header { class: Styles::header,
                div { class: Styles::brand, "Weld Station" }
                div { class: Styles::subtitle, "Your applications, wherever you are." }
            }
            main { class: Styles::content, div { class: Styles::page, Outlet::<Route> {} } }
            footer { class: Styles::status,
                if let Some(error) = (client.error)() { "{error}" } else { "{client.snapshot.read().status}" }
            }
        }
    }
}
#[component]
fn Hosts() -> Element {
    let client = use_context::<Client>();
    let navigator = use_navigator();
    let view = (client.snapshot)();
    rsx! {
        h1 { class: Styles::heading, "Your hosts" }
        p { class: Styles::description, "Your paired computers connect automatically. Open a host to browse its apps." }
        div { class: Styles::toolbar,
            button { class: "{Styles::button} {Styles::primary}", onclick: move |_| { navigator.push(Route::Pair {}); }, "Pair a device" }
        }
        if view.hosts.is_empty() {
            div { class: Styles::empty, "Bring your first computer into Weld Station. Create a pairing invitation with weldctl on that computer, then add it here." }
        }
        div { class: Styles::cards,
            for host in view.hosts {
                if let Ok(id) = host.id() {
                    HostCard { key: "{id}", host }
                }
            }
        }
    }
}
#[component]
fn HostCard(host: Host) -> Element {
    let mut client = use_context::<Client>();
    let navigator = use_navigator();
    let Ok(id) = host.id() else {
        return rsx! {};
    };
    let view = (client.snapshot)();
    let peer = view.peers.get(&id);
    let connected = peer.is_some_and(|peer| peer.phase == Phase::Connected);
    let label = peer.map_or("Connecting", |peer| peer.label());
    let badge = if connected {
        Styles::online
    } else {
        Styles::pending
    };
    let detail = if connected {
        format!(
            "{} running apps",
            peer.map_or(0, |peer| peer.applications.len())
        )
    } else {
        "Trying automatically · open for details".into()
    };
    rsx! {
        div { class: Styles::card,
            div { class: Styles::host_info,
                p { class: Styles::label, "{host.name}" }
                div { class: "{Styles::connection} {badge}", "{label}" }
                p { class: Styles::detail, "{detail}" }
            }
            button { class: Styles::button, onclick: move |_| {
                if client.send(Command::Connect(id.clone())) { navigator.push(Route::Applications { id: id.clone() }); }
            }, "Open" }
        }
    }
}
#[component]
fn Pair() -> Element {
    let mut client = use_context::<Client>();
    let navigator = use_navigator();
    let mut link = use_signal(String::new);
    let mut name = use_signal(|| client.device_name.clone());
    let view = (client.snapshot)();
    rsx! {
        h1 { class: Styles::heading, "Pair a device" }
        if Bridge::AVAILABLE {
            div { class: Styles::toolbar,
                button { class: "{Styles::button} {Styles::primary}", onclick: { let native = client.native.clone(); move |_| native.borrow_mut().scan = true }, "Scan pairing QR" }
                button { class: Styles::button, onclick: { let native = client.native.clone(); move |_| native.borrow_mut().paste = true }, "Paste pairing link" }
            }
        }
        p { class: Styles::description, "Create an invitation on your computer with weldctl pair. Compare the verification code on both devices before approving." }
        label { r#for: "device-name", "This device's name" }
        input { id: "device-name", class: Styles::input, value: "{name}", maxlength: 128, oninput: move |event| name.set(event.value()) }
        label { r#for: "pairing-link", "Pairing link" }
        input { id: "pairing-link", class: Styles::input, value: "{link}", placeholder: "weld://pair/…", maxlength: 4096, oninput: move |event| link.set(event.value()) }
        if let Some((host, code)) = view.verification {
            div { class: Styles::empty,
                p { "Verify this code on {host}" }
                div { class: Styles::code, "{code}" }
                p { "Approve the matching request on your computer." }
            }
        }
        div { class: Styles::toolbar,
            button { class: "{Styles::button} {Styles::primary}", disabled: view.pairing || link.read().is_empty(), onclick: {
                let mut client = client.clone();
                move |_| { let parsed = link.read().trim().parse(); match parsed {
                    Ok(invitation) => { if client.send(Command::Pair { invitation, name: name.read().trim().to_owned() }) { link.set(String::new()); } }
                    Err(_) => client.error.set(Some("Enter a valid Weld pairing link".into())),
                } }
            }, "Pair" }
            button { class: Styles::button, onclick: move |_| { client.send(Command::CancelPairing); navigator.replace(Route::Hosts {}); }, "Back to hosts" }
        }
    }
}
#[component]
fn Applications(id: String) -> Element {
    let mut client = use_context::<Client>();
    let navigator = use_navigator();
    let mut grouping = use_signal(Grouping::default);
    let view = (client.snapshot)();
    let peer = view.peers.get(&id);
    let connected = peer.is_some_and(|peer| peer.phase == Phase::Connected);
    let applications = peer.map_or(&[][..], |peer| peer.applications.as_slice());
    let releasing = applications.iter().any(|app| app.hoisted_here);
    let status = peer.map_or("Connecting", |peer| peer.label());
    let name = view
        .hosts
        .iter()
        .find(|host| host.id().is_ok_and(|value| value == id))
        .map_or("Host", |host| host.name.as_str());
    rsx! {
        h1 { class: Styles::heading, "{name}" }
        p { class: Styles::description, "Running applications" }
        div { class: Styles::toolbar,
            button { class: Styles::button, onclick: move |_| { navigator.replace(Route::Hosts {}); }, "Hosts" }
            button { class: Styles::button, aria_pressed: grouping() == Grouping::Windows, onclick: move |_| grouping.set(Grouping::Windows), "Windows" }
            button { class: Styles::button, aria_pressed: grouping() == Grouping::Application, onclick: move |_| grouping.set(Grouping::Application), "By application" }
        }
        if !connected {
            div { class: Styles::empty,
                p { class: Styles::label, "{status}…" }
                p { "We’ll keep trying. Your apps will appear when the host is reachable." }
                if let Some(error) = peer.and_then(|peer| peer.error.as_deref()) { p { class: Styles::detail, "{error}" } }
                button { class: Styles::button, onclick: {
                    let id = id.clone();
                    move |_| { client.send(Command::Connect(id.clone())); }
                }, "Retry now" }
            }
        } else if applications.is_empty() {
            div { class: Styles::empty, "No running applications are available on this host." }
        } else {
            for group in catalogue::groups(applications, grouping()) {
                h2 { class: Styles::group_title, "{group.label}" }
                div { class: Styles::cards,
                    for application in group.windows {
                        div { key: "{application.window}", class: Styles::card,
                            div {
                                p { class: Styles::label, "{application.title}" }
                                div { class: Styles::detail, "{application.app_id}" }
                            }
                            button { class: Styles::button, disabled: !application.available && !application.hoisted_here && !releasing, onclick: {
                                let id = id.clone();
                                let window = application.window;
                                move |_| {
                                    navigator.push(Route::Stream { id: id.clone(), window });
                                }
                            }, "Open" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Stream(id: String, window: u64) -> Element {
    let client = use_context::<Client>();
    let navigator = use_navigator();
    let native_window = dioxus_native::use_window();
    let initial_navigation = use_hook(|| client.snapshot.peek().navigation_revision);
    let mut target = use_signal(|| (id.clone(), window));
    if *target.peek() != (id.clone(), window) {
        target.set((id.clone(), window));
    }
    let active_token = use_hook(|| Rc::new(Cell::new(Option::<StreamToken>::None)));
    use_effect({
        let mut client = client.clone();
        let active_token = active_token.clone();
        move || {
            let (identity, window) = target();
            if let Some(previous) = active_token.take() {
                let _ = client
                    .session
                    .send(crate::session::Command::Release { token: previous });
            }
            match client.session.hoist(identity, window) {
                Ok(token) => {
                    client.error.set(None);
                    active_token.set(Some(token));
                }
                Err(error) => {
                    active_token.set(None);
                    client.error.set(Some(error.to_string()));
                }
            }
        }
    });
    use_effect({
        let snapshot = client.snapshot;
        move || {
            let (identity, window) = target();
            let view = snapshot.read();
            if view.navigation_revision != initial_navigation
                && view.return_to_apps.as_ref() == Some(&(identity.clone(), window))
            {
                navigator.replace(Route::Applications { id: identity });
            }
        }
    });
    dioxus_native::use_window_event({
        let session = client.session.clone();
        move |event, _| {
            use dioxus_native::winit::event::WindowEvent;
            if let WindowEvent::Focused(focused) = event {
                session.media.set_window_focus(if *focused {
                    media::WindowFocus::Focused
                } else {
                    media::WindowFocus::Unfocused
                });
                session.wake();
            }
        }
    });
    let widget = use_hook({
        let session = client.session.clone();
        move || {
            let redraw = Arc::new(move || native_window.request_redraw());
            dioxus_native::CustomWidgetAttr::new(crate::video::Video::new(session, redraw))
        }
    });
    use_drop({
        let session = client.session.clone();
        let active_token = active_token.clone();
        move || {
            if let Some(token) = active_token.take() {
                let _ = session.send(crate::session::Command::Release { token });
            }
        }
    });
    dioxus_native::use_back_button({
        let id = id.clone();
        move || {
            navigator.replace(Route::Applications { id: id.clone() });
        }
    });
    let overlay = match &client.snapshot.read().stream {
        StreamPhase::Starting { .. } => Some(("Opening application…".to_owned(), false)),
        StreamPhase::Reconnecting { message, .. } => Some((message.clone(), true)),
        StreamPhase::Error { message } => Some((message.clone(), false)),
        StreamPhase::Idle | StreamPhase::Streaming { .. } => None,
    };
    rsx! {
        div { class: Styles::stream,
            object { class: Styles::video, "data": widget }
            if let Some((message, reconnecting)) = overlay {
                div { class: Styles::stream_status,
                    p { "{message}" }
                    if reconnecting { p { class: Styles::detail, "Trying to resume. Returning to apps after 10 seconds if the connection does not recover." } }
                    button { class: Styles::button, onclick: {
                        let id = id.clone();
                        move |_| { navigator.replace(Route::Applications { id: id.clone() }); }
                    }, "Back to apps" }
                }
            }
            if !Bridge::AVAILABLE {
                button { class: Styles::stream_back, onclick: move |_| { navigator.replace(Route::Applications { id: id.clone() }); }, "Back" }
            }
        }
    }
}

#[component]
fn Root() -> Element {
    let client = use_context::<Client>();
    let navigator = use_navigator();
    let router = router();
    let window = dioxus_native::use_window();
    use_future(move || {
        let mut client = client.clone();
        let window = window.clone();
        async move {
            let mut bridge = Bridge::default();
            loop {
                let route = router.current::<Route>();
                let mut requests = client.native.borrow().clone();
                requests.streaming = matches!(route, Route::Stream { .. });
                if let Some(update) = bridge.poll(&mut requests) {
                    let insets = update
                        .insets
                        .map(|value| f64::from(value) / window.scale_factor());
                    if *client.insets.peek() != insets {
                        client.insets.set(insets);
                    }
                    if let Some(link) = update.link {
                        match link.parse() {
                            Ok(invitation) => {
                                if client.send(Command::Pair {
                                    invitation,
                                    name: update.name,
                                }) {
                                    navigator.replace(Route::Pair {});
                                }
                            }
                            Err(_) => client
                                .error
                                .set(Some("Not a valid Weld pairing link".into())),
                        }
                    } else if update.back {
                        match route {
                            Route::Stream { id, .. } => {
                                navigator.replace(Route::Applications { id });
                            }
                            Route::Hosts {} => requests.background = true,
                            _ => {
                                client.send(Command::CancelPairing);
                                navigator.replace(Route::Hosts {});
                            }
                        }
                    }
                }
                // Keep native one-shot requests outside the reactive render dependency graph.
                *client.native.borrow_mut() = requests;
                futures_timer::Delay::new(Duration::from_millis(100)).await;
            }
        }
    });
    rsx! { Outlet::<Route> {} }
}
