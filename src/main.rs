#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod assoc;
mod http;
mod i18n;
mod instance;
mod settings;
mod update;
mod window;

use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::limits::LimitsConfig;
use librqbit::{DhtSessionConfig, ListenerOptions, Session, SessionOptions, SessionPersistenceConfig};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use crate::app::{App, Source, post, with_app};
use crate::settings::Settings;

slint::include_modules!();

/// Fixed so routers (UPnP) and peers can keep finding us; a random port is
/// the fallback when it's taken.
const LISTEN_PORT: u16 = 4240;

fn main() {
    let result = run();
    // After the session and the single-instance pipe are gone.
    update::restart_if_requested();
    if let Err(e) = result {
        // Release builds have no console, so show the error.
        rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title("Flood").set_description(format!("{e:#}")).show();
    }
}

fn run() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // From the Run key (see assoc::set_autostart): start in the tray.
    let start_hidden = args.iter().any(|a| a == "--tray");
    args.retain(|a| a != "--tray");
    let settings = Settings::load();
    i18n::select(settings.language);

    // For the uninstaller: undo the file associations and quit.
    if args.first().map(String::as_str) == Some("--unregister") {
        return assoc::unregister().context("--unregister");
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

    let server = match instance::claim(&rt, &args) {
        instance::Role::Secondary => return Ok(()),
        instance::Role::Primary(server) => server,
    };

    let session_dir = settings.download_dir.clone();
    let _ = std::fs::create_dir_all(&session_dir);
    let session = rt
        .block_on(create_session(session_dir.clone(), settings.peer_limit))
        .with_context(|| tr!("Não foi possível iniciar o BitTorrent", "Couldn't start BitTorrent"))?;

    let window_state = settings.window;
    let tray = settings.minimize_to_tray;
    let ui = AppWindow::new()?;
    App::install(&ui, rt.handle().clone(), session.clone(), session_dir, settings);
    wire_callbacks(&ui);

    if let Some(server) = server {
        instance::serve(&rt, server, |args| post(move |app| app.on_forwarded(args)));
    }
    for arg in &args {
        with_app(|app| app.add(Source::from_arg(arg)));
    }

    // Drag and drop comes straight from winit; Slint has no drop events.
    ui.window().on_winit_window_event(|_, event| {
        match event {
            WindowEvent::HoveredFile(_) => set_dragging(true),
            WindowEvent::HoveredFileCancelled => set_dragging(false),
            WindowEvent::DroppedFile(path) => {
                set_dragging(false);
                let path = path.clone();
                with_app(|app| app.add_dropped(path));
            }
            _ => {}
        }
        EventResult::Propagate
    });

    let refresh = Timer::default();
    refresh.start(TimerMode::Repeated, Duration::from_secs(1), || {
        with_app(|app| app.refresh());
    });

    // Slint has no restore event, so watch for the minimized -> shown
    // transition and force a full repaint (see `repaint` in app.slint).
    let restore = Timer::default();
    {
        let weak = ui.as_weak();
        let mut was_minimized = false;
        restore.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(w) = weak.upgrade() else { return };
            let minimized = w.window().is_minimized();
            if was_minimized && !minimized {
                w.set_repaint(!w.get_repaint());
            }
            was_minimized = minimized;
        });
    }

    window::prepare(&ui, window_state);
    ui.show()?;
    // Opened to add something: show the window even if it was in the tray.
    window::install(&ui, window_state, tray, args.is_empty(), start_hidden && args.is_empty());
    slint::run_event_loop()?;
    let _ = ui.hide();
    window::remove_tray_icon();
    if let Some(state) = window::final_state() {
        with_app(|app| app.save_window_state(state));
    }
    // Where every running download got to; the runtime stops them below.
    with_app(|app| app.save_downloads());

    rt.block_on(session.stop());
    // Closes the single-instance pipe, which a restart after an update needs.
    // A plain drop would wait out an update check still talking to GitHub.
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

fn set_dragging(dragging: bool) {
    with_app(|app| app.set_dragging(dragging));
}

async fn create_session(download_dir: PathBuf, peer_limit: u32) -> anyhow::Result<Arc<Session>> {
    let data = settings::data_dir();
    let opts = |port: u16| SessionOptions {
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json { folder: Some(data.join("session")) }),
        dht: Some(DhtSessionConfig {
            persistence: Some(DhtPersistenceConfig { config_filename: Some(data.join("dht.json")), ..Default::default() }),
            ..Default::default()
        }),
        listen: Some(ListenerOptions {
            listen_addr: (Ipv6Addr::UNSPECIFIED, port).into(),
            enable_upnp_port_forwarding: true,
            ..Default::default()
        }),
        // Applied from the settings right after; see App::apply_limits.
        ratelimits: LimitsConfig::default(),
        peer_limit: Some(peer_limit.max(1) as usize),
        ..Default::default()
    };
    match Session::new_with_opts(download_dir.clone(), opts(LISTEN_PORT)).await {
        Ok(s) => Ok(s),
        Err(_) => Session::new_with_opts(download_dir, opts(0)).await,
    }
}

fn wire_callbacks(ui: &AppWindow) {
    // Every callback runs against the app state on the UI thread.
    macro_rules! on {
        ($setter:ident, |$app:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {
            ui.$setter(move |$($arg: $ty),*| {
                with_app(|$app| $body);
            });
        };
    }

    on!(on_set_filter, |app, f: i32| app.set_filter(f));
    on!(on_add_magnets, |app, text: SharedString| {
        for link in text.split_whitespace() {
            app.add(Source::Url(link.to_owned()));
        }
    });
    on!(on_select, |app, id: i32| app.select(id));
    on!(on_toggle_pause, |app, id: i32| app.toggle_pause(id));
    on!(on_open_folder, |app, id: i32| app.open_folder(id));
    on!(on_ask_remove, |app, id: i32| app.ask_remove(id));
    on!(on_confirm_remove, |app, id: i32, delete: bool| app.confirm_remove(id, delete));
    on!(on_set_file_wanted, |app, index: i32, wanted: bool| app.set_file_wanted(index, wanted));
    on!(on_set_all_wanted, |app, _all: bool| app.set_all_wanted());

    on!(on_add_toggle_file, |app, index: i32, wanted: bool| app.add_toggle_file(index, wanted));
    on!(on_add_all, |app, wanted: bool| app.add_all(wanted));
    on!(on_add_confirm, |app| app.add_confirm());
    on!(on_add_skip, |app| app.add_skip());

    on!(on_set_ask_on_add, |app, ask: bool| app.set_ask_on_add(ask));
    on!(on_apply_limits, |app| app.apply_limit_fields());
    on!(on_set_limit, |app, upload: bool, text: SharedString| app.set_limit(upload, &text));
    on!(on_change_language, |app, index: i32| app.change_language(index));
    on!(on_check_update, |app| app.check_update(true));
    on!(on_install_update, |app| app.install_update());
    on!(on_open_release_notes, |app| app.open_release_notes());
    on!(on_set_minimize_to_tray, |app, on: bool| app.set_minimize_to_tray(on));
    on!(on_set_watch_clipboard, |app, on: bool| app.set_watch_clipboard(on));
    on!(on_change_autostart, |app, on: bool| app.set_autostart(on));
    on!(on_set_connections_text, |app, text: SharedString| app.set_connections_text(&text));
    on!(on_set_peer_limit_text, |app, text: SharedString| app.set_peer_limit_text(&text));
    on!(on_associate, |app| app.associate());
    on!(on_unassociate, |app| app.unassociate());
    ui.on_open_default_apps(assoc::open_default_apps);

    // Native dialogs run their own message loop, so they're opened without
    // holding the app state (see `with_app`).
    ui.on_pick_torrents(|| {
        // .torrent files usually land in Downloads.
        let mut dialog = rfd::FileDialog::new().add_filter("Torrent", &["torrent"]).set_title(tr!("Adicionar torrents", "Add torrents"));
        if let Some(downloads) = dirs::download_dir() {
            dialog = dialog.set_directory(downloads);
        }
        let Some(files) = dialog.pick_files() else { return };
        with_app(|app| {
            for file in files {
                app.add(Source::File(file));
            }
        });
    });
    ui.on_add_change_folder(|| {
        let Some(start) = with_app(|app| app.add_folder_start()).flatten() else { return };
        if let Some(dir) = rfd::FileDialog::new().set_title(tr!("Salvar em", "Save to")).set_directory(start).pick_folder() {
            with_app(|app| app.set_add_folder(dir));
        }
    });
    ui.on_change_default_folder(|| {
        let start = with_app(|app| app.default_folder()).unwrap_or_default();
        if let Some(dir) = rfd::FileDialog::new().set_title(tr!("Pasta padrão", "Default folder")).set_directory(start).pick_folder() {
            with_app(|app| app.set_default_folder(dir));
        }
    });
}
