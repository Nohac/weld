use crate::platform::{Bridge, Requests};
use crate::{
    catalogue::{self, Grouping},
    media,
    session::{
        ConnectionRequest as Command, Phase, Session, Snapshot, StreamPhase, StreamToken,
        ThumbnailView,
    },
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
use weld_hoist_protocol::device::ApplicationInfo;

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
    #[end_layout]
    #[route("/host/:id")]
    Applications { id: String },
    #[route("/host/:id/window/:window")]
    Stream { id: String, window: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostTab {
    OnPhone,
    HostApps,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamOverlay {
    Collapsed,
    QuickCapsule,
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
            .with_surface_size(dioxus_native::LogicalSize::new(430.0, 860.0)),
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

fn monogram(label: &str) -> String {
    label
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .map_or_else(|| "W".to_owned(), |ch| ch.to_uppercase().to_string())
}

fn display_title(app: &ApplicationInfo) -> &str {
    if !app.title.is_empty() {
        &app.title
    } else if !app.app_id.is_empty() {
        &app.app_id
    } else {
        "Untitled window"
    }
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
    let insets = *client.insets.read();
    rsx! {
        div {
            class: Styles::shell,
            style: "padding: {insets[1]}px {insets[2]}px {insets[3]}px {insets[0]}px;",
            main { class: Styles::content, div { class: Styles::page, Outlet::<Route> {} } }
            footer { class: Styles::status_bar,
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
    let resume = view.hosts.iter().find_map(|host| {
        let id = host.id().ok()?;
        let peer = view.peers.get(&id)?;
        if peer.phase != Phase::Connected {
            return None;
        }
        let window = peer.recent.first().copied()?;
        let app = peer
            .applications
            .iter()
            .find(|app| app.window == window && app.hoisted_here)?;
        Some((id, host.name.clone(), app.clone()))
    });
    rsx! {
        div { class: Styles::top_bar,
            div { class: Styles::brand_stack,
                h1 { class: Styles::title, "Weld Station" }
                p { class: Styles::subtitle, "Your Linux desktop, pocket-sized" }
            }
            button {
                class: "{Styles::pill_button} {Styles::pill_primary}",
                onclick: move |_| { navigator.push(Route::Pair {}); },
                "+ Pair"
            }
        }
        if let Some((host_id, host_name, app)) = resume {
            div { class: Styles::resume_banner,
                div { class: Styles::resume_meta,
                    span { class: Styles::resume_kicker, "Continue on {host_name}" }
                    p { class: Styles::label, "{display_title(&app)}" }
                    p { class: Styles::detail, "{app.app_id}" }
                }
                button {
                    class: "{Styles::pill_button} {Styles::pill_primary}",
                    onclick: move |_| {
                        navigator.push(Route::Stream { id: host_id.clone(), window: app.window });
                    },
                    "Resume"
                }
            }
        }
        div { class: Styles::section_row,
            span { class: Styles::section_label, "Paired computers" }
            span { class: Styles::detail, "{view.hosts.len()} hosts" }
        }
        if view.hosts.is_empty() {
            div { class: Styles::empty,
                p { class: Styles::label, "No computers paired yet" }
                p { class: Styles::detail, "Run weldctl pair on your Linux host, then scan the QR code or paste the pairing link here." }
            }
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
        Styles::badge_online
    } else {
        Styles::badge_pending
    };
    let total = peer.map_or(0, |peer| peer.applications.len());
    let on_phone = peer.map_or(0, |peer| {
        peer.applications
            .iter()
            .filter(|app| app.hoisted_here)
            .count()
    });
    let detail = if connected && on_phone > 0 {
        format!("{total} windows · {on_phone} on phone")
    } else if connected {
        format!("{total} running windows")
    } else {
        "Trying automatically · open for status".into()
    };
    let initial = monogram(&host.name);
    let monogram_class = if connected {
        Styles::monogram
    } else {
        Styles::monogram_muted
    };
    rsx! {
        div { class: Styles::host_card,
            div { class: Styles::host_top,
                div { class: Styles::host_identity,
                    div { class: "{Styles::monogram} {monogram_class}", "{initial}" }
                    div { class: Styles::brand_stack,
                        p { class: Styles::label, "{host.name}" }
                        p { class: Styles::detail, "{detail}" }
                    }
                }
                span { class: "{Styles::badge} {badge}", "{label}" }
            }
            div { class: Styles::host_footer,
                if let Some(error) = peer.and_then(|peer| peer.error.as_deref()) {
                    span { class: Styles::detail, "{error}" }
                } else {
                    span { class: Styles::detail, "Encrypted via Iroh" }
                }
                button {
                    class: "{Styles::pill_button} {Styles::pill_soft}",
                    onclick: move |_| {
                        if client.send(Command::Connect(id.clone())) {
                            navigator.push(Route::Applications { id: id.clone() });
                        }
                    },
                    "Open"
                }
            }
        }
    }
}

#[component]
fn Pair() -> Element {
    let client = use_context::<Client>();
    let navigator = use_navigator();
    let mut link = use_signal(String::new);
    let mut name = use_signal(|| client.device_name.clone());
    let view = (client.snapshot)();
    rsx! {
        div { class: Styles::top_bar,
            div { class: Styles::top_left,
                button {
                    class: Styles::icon_button,
                    onclick: {
                        let mut client = client.clone();
                        move |_| {
                            client.send(Command::CancelPairing);
                            navigator.replace(Route::Hosts {});
                        }
                    },
                    "←"
                }
                div { class: Styles::brand_stack,
                    h1 { class: Styles::title, "Pair a Computer" }
                    p { class: Styles::subtitle, "Run weldctl pair on your Linux host" }
                }
            }
        }
        if Bridge::AVAILABLE {
            div { class: Styles::pair_panel,
                p { class: Styles::label, "Quick pair with Android scanner" }
                p { class: Styles::detail, "Scan the QR code printed by weldctl pair, or paste an invitation link from your clipboard." }
                div { class: Styles::toolbar,
                    button {
                        class: "{Styles::button} {Styles::primary}",
                        onclick: {
                            let native = client.native.clone();
                            move |_| native.borrow_mut().scan = true
                        },
                        "Scan pairing QR"
                    }
                    button {
                        class: Styles::button,
                        onclick: {
                            let native = client.native.clone();
                            move |_| native.borrow_mut().paste = true
                        },
                        "Paste pairing link"
                    }
                }
            }
        }
        div { class: Styles::pair_panel,
            label { class: Styles::field_label, r#for: "device-name", "This device's name" }
            input {
                id: "device-name",
                class: Styles::input,
                value: "{name}",
                maxlength: 128,
                oninput: move |event| name.set(event.value())
            }
            label { class: Styles::field_label, r#for: "pairing-link", "Pairing link" }
            input {
                id: "pairing-link",
                class: Styles::input,
                value: "{link}",
                placeholder: "weld://pair/…",
                maxlength: 4096,
                oninput: move |event| link.set(event.value())
            }
            div { class: Styles::toolbar,
                button {
                    class: "{Styles::button} {Styles::primary}",
                    disabled: view.pairing || link.read().is_empty(),
                    onclick: {
                        let mut client = client.clone();
                        move |_| {
                            let parsed = link.read().trim().parse();
                            match parsed {
                                Ok(invitation) => {
                                    if client.send(Command::Pair {
                                        invitation,
                                        name: name.read().trim().to_owned(),
                                    }) {
                                        link.set(String::new());
                                    }
                                }
                                Err(_) => client
                                    .error
                                    .set(Some("Enter a valid Weld pairing link".into())),
                            }
                        }
                    },
                    "Pair"
                }
            }
        }
        if let Some((host, code)) = view.verification {
            div { class: Styles::verify_panel,
                span { class: "{Styles::badge} {Styles::badge_mint}", "Verifying · {host}" }
                p { class: Styles::detail, "Confirm this code matches on {host}, then approve the request there." }
                div { class: Styles::code, "{code}" }
                button {
                    class: "{Styles::pill_button} {Styles::pill_danger}",
                    onclick: {
                        let mut client = client.clone();
                        move |_| { client.send(Command::CancelPairing); }
                    },
                    "Cancel pairing"
                }
            }
        }
    }
}

#[component]
fn Applications(id: String) -> Element {
    let mut client = use_context::<Client>();
    let navigator = use_navigator();
    let mut grouping = use_signal(Grouping::default);
    let mut query = use_signal(String::new);
    let initial_has_parked = use_hook(|| {
        client
            .snapshot
            .peek()
            .peers
            .get(&id)
            .is_some_and(|peer| peer.applications.iter().any(|app| app.hoisted_here))
    });
    let mut tab = use_signal(move || {
        if initial_has_parked {
            HostTab::OnPhone
        } else {
            HostTab::HostApps
        }
    });
    dioxus_native::use_back_button({
        move || {
            navigator.replace(Route::Hosts {});
        }
    });

    let view = (client.snapshot)();
    let peer = view.peers.get(&id);
    let connected = peer.is_some_and(|peer| peer.phase == Phase::Connected);
    let applications = peer.map_or(&[][..], |peer| peer.applications.as_slice());
    let status = peer.map_or("Connecting", |peer| peer.label());
    let name = view
        .hosts
        .iter()
        .find(|host| host.id().is_ok_and(|value| value == id))
        .map_or("Host", |host| host.name.as_str());

    let mut on_phone: Vec<ApplicationInfo> = applications
        .iter()
        .filter(|app| app.hoisted_here)
        .cloned()
        .collect();
    if let Some(peer) = peer {
        on_phone.sort_by_key(|app| {
            peer.recent
                .iter()
                .position(|&window| window == app.window)
                .unwrap_or(usize::MAX)
        });
    }
    let filter_text = query.read().trim().to_lowercase();
    let host_apps: Vec<ApplicationInfo> = applications
        .iter()
        .filter(|app| !app.hoisted_here)
        .filter(|app| {
            filter_text.is_empty()
                || app.title.to_lowercase().contains(&filter_text)
                || app.app_id.to_lowercase().contains(&filter_text)
        })
        .cloned()
        .collect();
    let total_host_apps = applications.iter().filter(|app| !app.hoisted_here).count();
    let insets = *client.insets.read();

    rsx! {
        div {
            class: Styles::shell,
            style: "padding: {insets[1]}px {insets[2]}px {insets[3]}px {insets[0]}px;",
            main { class: Styles::content,
                div { class: Styles::page,
                    div { class: Styles::top_bar,
                        div { class: Styles::top_left,
                            button {
                                class: Styles::icon_button,
                                onclick: move |_| { navigator.replace(Route::Hosts {}); },
                                "←"
                            }
                            div { class: Styles::brand_stack,
                                h1 { class: Styles::title, "{name}" }
                                if connected {
                                    p { class: Styles::subtitle, "{total_host_apps} on desktop · {on_phone.len()} on phone" }
                                } else {
                                    p { class: Styles::subtitle, "{status}…" }
                                }
                            }
                        }
                        if connected && tab() == HostTab::OnPhone && !on_phone.is_empty() {
                            button {
                                class: "{Styles::pill_button} {Styles::pill_danger}",
                                onclick: {
                                    let mut client = client.clone();
                                    let id = id.clone();
                                    move |_| {
                                        client.send(crate::session::Command::ReleaseAll { identity: id.clone() });
                                    }
                                },
                                "Return all"
                            }
                        } else if connected && tab() == HostTab::HostApps {
                            button {
                                class: if grouping() == Grouping::Application {
                                    "{Styles::pill_button} {Styles::pill_soft}"
                                } else {
                                    "{Styles::pill_button}"
                                },
                                onclick: move |_| {
                                    let next = match grouping() {
                                        Grouping::Windows => Grouping::Application,
                                        Grouping::Application => Grouping::Windows,
                                    };
                                    grouping.set(next);
                                },
                                if grouping() == Grouping::Application { "Grouped" } else { "Group" }
                            }
                        }
                    }

                    if !connected {
                        div { class: Styles::empty,
                            p { class: Styles::label, "{status}…" }
                            p { class: Styles::detail, "We'll keep trying. Your desktop windows will appear as soon as the host is reachable." }
                            if let Some(error) = peer.and_then(|peer| peer.error.as_deref()) {
                                p { class: Styles::detail, "{error}" }
                            }
                            button {
                                class: Styles::button,
                                onclick: {
                                    let id = id.clone();
                                    move |_| { client.send(Command::Connect(id.clone())); }
                                },
                                "Retry now"
                            }
                        }
                    } else if tab() == HostTab::OnPhone {
                        if on_phone.is_empty() {
                            div { class: Styles::empty,
                                p { class: Styles::label, "No windows on your phone yet" }
                                p { class: Styles::detail, "Open any window from Host Apps. Once opened, it stays parked here for instant switching with zero resize." }
                                button {
                                    class: "{Styles::button} {Styles::primary}",
                                    onclick: move |_| tab.set(HostTab::HostApps),
                                    "Browse Host Apps ({total_host_apps})"
                                }
                            }
                        } else {
                            p { class: Styles::recents_hint, "Parked windows switch instantly · tap Return to send back to desktop" }
                            div { class: Styles::recents_deck,
                                for (index, application) in on_phone.iter().enumerate() {
                                    {
                                        let window = application.window;
                                        let id_open = id.clone();
                                        let id_release = id.clone();
                                        let mut client_release = client.clone();
                                        let thumb = peer.and_then(|peer| peer.thumbnails.get(&window)).cloned();
                                        let card_class = if index == 0 {
                                            Styles::recents_card
                                        } else {
                                            Styles::recents_card_parked
                                        };
                                        let title = display_title(application).to_owned();
                                        let app_id = application.app_id.clone();
                                        let initial = monogram(if !app_id.is_empty() { &app_id } else { &title });
                                        rsx! {
                                            div { key: "{window}", class: "{Styles::recents_card} {card_class}",
                                                div { class: Styles::recents_header,
                                                    div { class: Styles::host_identity,
                                                        div { class: Styles::monogram, "{initial}" }
                                                        div { class: Styles::brand_stack,
                                                            p { class: Styles::thumb_title, "{title}" }
                                                            p { class: Styles::thumb_app, "{app_id}" }
                                                        }
                                                    }
                                                    if index == 0 {
                                                        span { class: "{Styles::badge} {Styles::badge_online}", "ACTIVE" }
                                                    } else {
                                                        span { class: "{Styles::badge} {Styles::badge_muted}", "PARKED" }
                                                    }
                                                }
                                                button {
                                                    class: Styles::recents_preview,
                                                    onclick: move |_| {
                                                        navigator.push(Route::Stream { id: id_open.clone(), window });
                                                    },
                                                    match thumb {
                                                        Some(ThumbnailView::Ready { data_uri, .. }) => rsx! {
                                                            img { class: Styles::recents_image, src: "{data_uri}" }
                                                        },
                                                        _ => rsx! {
                                                            div { class: Styles::recents_preview_empty,
                                                                div { class: Styles::monogram, "{initial}" }
                                                                p { class: Styles::label, "{title}" }
                                                                p { class: Styles::detail, "Paused at phone size · tap to resume" }
                                                            }
                                                        },
                                                    }
                                                }
                                                div { class: Styles::recents_footer,
                                                    button {
                                                        class: "{Styles::pill_button} {Styles::pill_soft}",
                                                        onclick: {
                                                            let id = id.clone();
                                                            move |_| {
                                                                navigator.push(Route::Stream { id: id.clone(), window });
                                                            }
                                                        },
                                                        "Resume"
                                                    }
                                                    button {
                                                        class: "{Styles::pill_button} {Styles::pill_danger}",
                                                        onclick: move |_| {
                                                            client_release.send(crate::session::Command::ReleaseWindow {
                                                                identity: id_release.clone(),
                                                                window,
                                                            });
                                                        },
                                                        "Return"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        input {
                            class: Styles::search_input,
                            value: "{query}",
                            placeholder: "Filter by title or app_id…",
                            oninput: move |event| query.set(event.value())
                        }
                        if host_apps.is_empty() {
                            div { class: Styles::empty,
                                if total_host_apps == 0 {
                                    p { class: Styles::label, "All running windows are on your phone" }
                                    p { class: Styles::detail, "Switch to the On Phone tab to jump between them." }
                                } else {
                                    p { class: Styles::label, "No matching windows" }
                                    p { class: Styles::detail, "Try clearing your search filter." }
                                }
                            }
                        } else {
                            for group in catalogue::groups(&host_apps, grouping()) {
                                if grouping() == Grouping::Application {
                                    p { class: Styles::section_label, "{group.label} · {group.windows.len()}" }
                                }
                                div { class: Styles::thumb_grid,
                                    for application in group.windows {
                                        {
                                            let window = application.window;
                                            let id = id.clone();
                                            let title = display_title(application).to_owned();
                                            let app_id = application.app_id.clone();
                                            let initial = monogram(if !app_id.is_empty() { &app_id } else { &title });
                                            let thumb = peer.and_then(|peer| peer.thumbnails.get(&window)).cloned();
                                            let disabled = !application.available && !application.hoisted_here;
                                            rsx! {
                                                button {
                                                    key: "{window}",
                                                    class: Styles::thumb_card,
                                                    disabled: disabled,
                                                    onclick: move |_| {
                                                        navigator.push(Route::Stream { id: id.clone(), window });
                                                    },
                                                    div { class: Styles::thumb_preview,
                                                        match thumb {
                                                            Some(ThumbnailView::Ready { data_uri, .. }) => rsx! {
                                                                img { class: Styles::thumb_image, src: "{data_uri}" }
                                                            },
                                                            Some(ThumbnailView::Pending) => rsx! {
                                                                div { class: "{Styles::monogram} {Styles::monogram_muted}", "{initial}" }
                                                                span { class: Styles::thumb_app, "Preview pending" }
                                                            },
                                                            _ => rsx! {
                                                                div { class: "{Styles::monogram} {Styles::monogram_muted}", "{initial}" }
                                                            },
                                                        }
                                                    }
                                                    div { class: Styles::thumb_body,
                                                        p { class: Styles::thumb_title, "{title}" }
                                                        p { class: Styles::thumb_app, "{app_id}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            div { class: Styles::dock_wrap,
                div { class: Styles::dock,
                    button {
                        class: if tab() == HostTab::OnPhone {
                            "{Styles::dock_tab} {Styles::dock_tab_active}"
                        } else {
                            "{Styles::dock_tab}"
                        },
                        onclick: move |_| tab.set(HostTab::OnPhone),
                        "On Phone ({on_phone.len()})"
                    }
                    button {
                        class: if tab() == HostTab::HostApps {
                            "{Styles::dock_tab} {Styles::dock_tab_active}"
                        } else {
                            "{Styles::dock_tab}"
                        },
                        onclick: move |_| tab.set(HostTab::HostApps),
                        "Host Apps ({total_host_apps})"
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
    let mut overlay_mode = use_signal(|| StreamOverlay::Collapsed);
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
                    .send(crate::session::Command::Park { token: previous });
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
                let _ = session.send(crate::session::Command::Park { token });
            }
        }
    });
    dioxus_native::use_back_button({
        let id = id.clone();
        move || {
            navigator.replace(Route::Applications { id: id.clone() });
        }
    });

    let view = (client.snapshot)();
    let current_app = view
        .peers
        .get(&id)
        .and_then(|peer| peer.applications.iter().find(|app| app.window == window));
    let stream_title = current_app
        .map(|app| display_title(app).to_owned())
        .unwrap_or_else(|| format!("Window #{window}"));
    let stream_app_id = current_app
        .map(|app| app.app_id.clone())
        .unwrap_or_default();
    let status_card = match &view.stream {
        StreamPhase::Starting { .. } => Some(("OPENING", "Opening application…".to_owned(), false)),
        StreamPhase::Reconnecting { message, .. } => Some(("RECONNECTING", message.clone(), true)),
        StreamPhase::Error { message } => Some(("STREAM ENDED", message.clone(), false)),
        StreamPhase::Idle | StreamPhase::Streaming { .. } => None,
    };

    rsx! {
        div { class: Styles::stream,
            object { class: Styles::video, "data": widget }

            if let Some((badge, message, reconnecting)) = status_card {
                div { class: Styles::stream_overlay,
                    span {
                        class: if reconnecting {
                            "{Styles::badge} {Styles::badge_pending}"
                        } else {
                            "{Styles::badge} {Styles::badge_mint}"
                        },
                        "{badge}"
                    }
                    p { class: Styles::label, "{stream_title}" }
                    p { class: Styles::detail, "{message}" }
                    div { class: Styles::capsule_actions,
                        button {
                            class: "{Styles::capsule_action} {Styles::primary}",
                            onclick: {
                                let id = id.clone();
                                move |_| { navigator.replace(Route::Applications { id: id.clone() }); }
                            },
                            "Switch App"
                        }
                        button {
                            class: "{Styles::capsule_action} {Styles::pill_danger}",
                            onclick: {
                                let mut client = client.clone();
                                let id = id.clone();
                                move |_| {
                                    client.send(crate::session::Command::ReleaseWindow {
                                        identity: id.clone(),
                                        window,
                                    });
                                    navigator.replace(Route::Applications { id: id.clone() });
                                }
                            },
                            "Return"
                        }
                    }
                }
            } else if overlay_mode() == StreamOverlay::QuickCapsule {
                div { class: Styles::capsule_scrim,
                    div { class: Styles::capsule_header,
                        div { class: Styles::brand_stack,
                            p { class: Styles::label, "{stream_title}" }
                            if !stream_app_id.is_empty() {
                                p { class: Styles::detail, "{stream_app_id} · stays parked on switch" }
                            }
                        }
                        button {
                            class: Styles::icon_button,
                            onclick: move |_| overlay_mode.set(StreamOverlay::Collapsed),
                            "×"
                        }
                    }
                    div { class: Styles::capsule_actions,
                        button {
                            class: "{Styles::capsule_action} {Styles::primary}",
                            onclick: {
                                let id = id.clone();
                                move |_| {
                                    overlay_mode.set(StreamOverlay::Collapsed);
                                    navigator.replace(Route::Applications { id: id.clone() });
                                }
                            },
                            "Switch App"
                        }
                        button {
                            class: Styles::capsule_action,
                            onclick: move |_| {
                                overlay_mode.set(StreamOverlay::Collapsed);
                                navigator.replace(Route::Hosts {});
                            },
                            "Hosts"
                        }
                        button {
                            class: "{Styles::capsule_action} {Styles::pill_danger}",
                            onclick: {
                                let mut client = client.clone();
                                let id = id.clone();
                                move |_| {
                                    client.send(crate::session::Command::ReleaseWindow {
                                        identity: id.clone(),
                                        window,
                                    });
                                    navigator.replace(Route::Applications { id: id.clone() });
                                }
                            },
                            "Return"
                        }
                    }
                }
            } else {
                button {
                    class: Styles::edge_handle,
                    onclick: move |_| overlay_mode.set(StreamOverlay::QuickCapsule),
                    div { class: Styles::edge_handle_bar }
                }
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
