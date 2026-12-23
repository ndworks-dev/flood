//! The app state, owned by the UI thread, and everything the window does.
//! Engine work runs on the tokio runtime and reports back with `post`.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Magnet, ManagedTorrent, Session, TorrentStats, TorrentStatsState};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use tokio::runtime::Handle;

use crate::http::{self, Download, Probe};
use crate::i18n::{self, Language};
use crate::settings::Settings;
use crate::update::{self, Release};
use crate::window::{self, WindowState};
use crate::{AppWindow, FileRow, L, TorrentDetail, TorrentRow, TorrentState, assoc, tr};

/// How long to wait for a magnet's metadata before giving up.
const METADATA_TIMEOUT: Duration = Duration::from_secs(180);
/// Past this, more connections mostly cost memory and router state.
const MAX_PEER_LIMIT: u32 = 2000;
/// Like IDM's maximum.
const MAX_CONNECTIONS: u32 = 32;
/// One block; see `App::apply_limits`.
const MIN_LIMIT_KIB: u32 = 16;
/// How often to look for a new release, and how soon to retry a failed look.
const UPDATE_EVERY: Duration = Duration::from_secs(6 * 3600);
const UPDATE_RETRY: Duration = Duration::from_secs(15 * 60);
/// List ids from here on are HTTP downloads; below are librqbit's torrent ids.
const HTTP_ID: usize = 1 << 24;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` against the app state on the UI thread. Returns `None` while the
/// state is borrowed, which happens when a native dialog runs a nested
/// message loop and a timer fires inside it; timers just skip that tick.
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| {
        let mut guard = a.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

/// Run `f` on the UI thread, from any thread.
pub fn post(f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(f);
    });
}

pub enum Source {
    File(PathBuf),
    Url(String),
}

impl Source {
    pub fn from_arg(arg: &str) -> Self {
        let lower = arg.to_ascii_lowercase();
        if lower.starts_with("magnet:") || lower.starts_with("http://") || lower.starts_with("https://") {
            Source::Url(arg.to_owned())
        } else {
            Source::File(PathBuf::from(arg))
        }
    }
}

struct PendingFile {
    name: String,
    len: u64,
    padding: bool,
}

enum Kind {
    Torrent {
        info_hash: librqbit::dht::Id20,
        /// librqbit's own sub-folder for multi-file torrents (empty otherwise).
        sub_folder: PathBuf,
        torrent_bytes: Vec<u8>,
        peers: Vec<SocketAddr>,
    },
    Http(Probe),
}

/// A torrent whose metadata we have, or a link the server described,
/// waiting in the add dialog.
struct Pending {
    name: String,
    kind: Kind,
    files: Vec<PendingFile>,
    wanted: Vec<bool>,
    base: PathBuf,
}

impl Pending {
    fn http(probe: Probe, base: PathBuf) -> Self {
        let file = PendingFile { name: probe.name.clone(), len: probe.size.unwrap_or(0), padding: false };
        Pending { name: probe.name.clone(), kind: Kind::Http(probe), files: vec![file], wanted: vec![true], base }
    }

    fn folder(&self) -> PathBuf {
        match &self.kind {
            Kind::Torrent { sub_folder, .. } => self.base.join(sub_folder),
            Kind::Http(_) => self.base.clone(),
        }
    }

    fn real_files(&self) -> impl Iterator<Item = (usize, &PendingFile)> {
        self.files.iter().enumerate().filter(|(_, f)| !f.padding)
    }

    fn selected_bytes(&self) -> u64 {
        self.real_files().filter(|(i, _)| self.wanted[*i]).map(|(_, f)| f.len).sum()
    }

    fn summary(&self) -> String {
        let count = self.real_files().count();
        let total: u64 = self.real_files().map(|(_, f)| f.len).sum();
        if let Kind::Http(Probe { size: None, .. }) = self.kind {
            return tr!("1 arquivo · tamanho desconhecido", "1 file · unknown size");
        }
        if count == 1 {
            return tr!("1 arquivo · {}", "1 file · {}", format_bytes(total));
        }
        let chosen = self.real_files().filter(|(i, _)| self.wanted[*i]).count();
        tr!(
            "{chosen} de {count} arquivos · {} de {}",
            "{chosen} of {count} files · {} of {}",
            format_bytes(self.selected_bytes()),
            format_bytes(total)
        )
    }

    fn file_rows(&self) -> Vec<FileRow> {
        self.real_files()
            .map(|(i, f)| FileRow {
                index: i as i32,
                name: f.name.clone().into(),
                size: format_bytes(f.len).into(),
                progress: 0.0,
                percent: SharedString::new(),
                checked: self.wanted[i],
            })
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum UpdatePhase {
    Idle,
    Checking,
    Installing,
}

struct UpdateState {
    phase: UpdatePhase,
    latest: Option<Release>,
    checked: Option<Instant>,
    /// Why the last check or install failed.
    error: Option<String>,
    /// Whether that was an install rather than a check.
    install_failed: bool,
}

pub struct App {
    ui: Weak<AppWindow>,
    rt: Handle,
    session: Arc<Session>,
    /// The session's default folder; librqbit reports sub-folders under it.
    session_dir: PathBuf,
    settings: Settings,
    filter: i32,
    selected: Option<usize>,
    resolving: i32,
    queue: VecDeque<Pending>,
    /// Torrents that entered the queue since it was last empty, for "2 de 3".
    queue_seen: usize,
    torrents: Rc<VecModel<TorrentRow>>,
    counts: Rc<VecModel<i32>>,
    detail_files: Rc<VecModel<FileRow>>,
    detail_for: Option<usize>,
    add_files: Rc<VecModel<FileRow>>,
    toast_timer: Timer,
    ticks: u32,
    update: UpdateState,
    downloads: Vec<Download>,
    client: reqwest::Client,
    /// The link last offered from the clipboard; clicking the notification
    /// adds it.
    clip: String,
}

/// One torrent as the list sees it, before filtering.
struct Item {
    row: TorrentRow,
    down: f64,
    up: f64,
    finished: bool,
}

impl App {
    pub fn install(ui: &AppWindow, rt: Handle, session: Arc<Session>, session_dir: PathBuf, settings: Settings) {
        let app = App {
            ui: ui.as_weak(),
            rt,
            session,
            session_dir,
            settings,
            filter: 0,
            selected: None,
            resolving: 0,
            queue: VecDeque::new(),
            queue_seen: 0,
            torrents: Rc::new(VecModel::default()),
            counts: Rc::new(VecModel::from(vec![0; 4])),
            detail_files: Rc::new(VecModel::default()),
            detail_for: None,
            add_files: Rc::new(VecModel::default()),
            toast_timer: Timer::default(),
            ticks: 0,
            update: UpdateState { phase: UpdatePhase::Idle, latest: None, checked: None, error: None, install_failed: false },
            downloads: http::load(HTTP_ID),
            client: http::client(),
            clip: String::new(),
        };
        ui.set_torrents(ModelRc::from(app.torrents.clone()));
        ui.set_counts(ModelRc::from(app.counts.clone()));
        ui.set_detail_files(ModelRc::from(app.detail_files.clone()));
        ui.set_add_files(ModelRc::from(app.add_files.clone()));
        ui.set_set_tray(app.settings.minimize_to_tray);
        ui.set_set_folder(app.settings.download_dir.display().to_string().into());
        ui.set_set_ask(app.settings.ask_on_add);
        ui.set_set_clipboard(app.settings.watch_clipboard);
        ui.set_set_autostart(assoc::autostart());
        ui.set_set_connections(app.settings.connections.to_string().into());
        http::CONNECTIONS.store(app.settings.connections.clamp(1, MAX_CONNECTIONS) as usize, Ordering::Relaxed);
        ui.set_set_peer_limit(app.settings.peer_limit.to_string().into());
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|app| {
            app.apply_language();
            app.apply_limits();
            app.show_limit_fields();
            app.update_peer_limit_note();
            app.update_assoc();
            for d in &mut app.downloads {
                if d.state == http::State::Running {
                    d.start(&app.rt, &app.client, &app.session);
                }
            }
            app.refresh();
        });
        update::clean_up();
    }

    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    pub fn toast(&mut self, message: impl Into<SharedString>) {
        let Some(ui) = self.ui() else { return };
        ui.set_toast(message.into());
        let weak = self.ui.clone();
        self.toast_timer.start(TimerMode::SingleShot, Duration::from_millis(3500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast(SharedString::new());
            }
        });
    }

    fn handle(&self, id: i32) -> Option<Arc<ManagedTorrent>> {
        usize::try_from(id).ok().and_then(|id| self.session.get(TorrentIdOrHash::Id(id)))
    }

    // ------------------------------------------------------------ adding

    pub fn add(&mut self, source: Source) {
        match source {
            Source::Url(url) if http::is_http(&url) && !link_path(&url).to_ascii_lowercase().ends_with(".torrent") => self.add_http(url),
            source => self.add_torrent(source),
        }
    }

    /// Ask the server about the link first: its name, its size, and whether
    /// it can resume. A .torrent behind the link goes to the torrent side.
    fn add_http(&mut self, url: String) {
        if self.downloads.iter().any(|d| d.url == url) {
            self.toast(tr!("Esse link já está na lista", "That link is already in the list"));
            return;
        }
        self.resolving += 1;
        self.show_resolving();
        let client = self.client.clone();
        let base = self.settings.download_dir.clone();
        self.rt.spawn(async move {
            let result = http::probe(&client, &url).await;
            post(move |app| {
                app.resolving -= 1;
                app.show_resolving();
                match result {
                    Ok(p) if p.torrent => app.add_torrent(Source::Url(p.url)),
                    Ok(p) => app.on_resolved(Pending::http(p, base)),
                    Err(e) => app.toast(tr!("Não foi possível abrir o link: {e}", "Couldn't open the link: {e}")),
                }
            });
        });
    }

    fn add_torrent(&mut self, source: Source) {
        if let Source::Url(url) = &source
            && let Some(hash) = Magnet::parse(url).ok().and_then(|m| m.as_id20())
            && self.session.get(TorrentIdOrHash::Hash(hash)).is_some()
        {
            self.toast(tr!("Esse torrent já está na lista", "That torrent is already in the list"));
            return;
        }
        let is_url = matches!(source, Source::Url(_));
        if is_url {
            self.resolving += 1;
            self.show_resolving();
        }
        let session = self.session.clone();
        let session_dir = self.session_dir.clone();
        let base = self.settings.download_dir.clone();
        self.rt.spawn(async move {
            let result = resolve(&session, &session_dir, base, source).await;
            post(move |app| {
                if is_url {
                    app.resolving -= 1;
                    app.show_resolving();
                }
                match result {
                    Ok(p) => app.on_resolved(p),
                    Err(e) => app.toast(e),
                }
            });
        });
    }

    pub fn add_dropped(&mut self, path: PathBuf) {
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
            self.add(Source::File(path));
        } else {
            self.toast(tr!("{} não é um arquivo .torrent", "{} is not a .torrent file", file_label(&path)));
        }
    }

    /// Arguments from a second launch (file association, magnet link).
    pub fn on_forwarded(&mut self, args: Vec<String>) {
        // Also brings it back from the tray.
        window::show();
        for arg in args {
            self.add(Source::from_arg(&arg));
        }
    }

    pub fn set_dragging(&self, dragging: bool) {
        if let Some(ui) = self.ui() {
            ui.set_dragging(dragging);
        }
    }

    fn show_resolving(&self) {
        if let Some(ui) = self.ui() {
            ui.set_resolving(self.resolving);
        }
    }

    fn on_resolved(&mut self, p: Pending) {
        let same = |q: &Pending| match (&q.kind, &p.kind) {
            (Kind::Torrent { info_hash: a, .. }, Kind::Torrent { info_hash: b, .. }) => a == b,
            (Kind::Http(a), Kind::Http(b)) => a.url == b.url,
            _ => false,
        };
        let listed = match &p.kind {
            Kind::Torrent { info_hash, .. } => self.session.get(TorrentIdOrHash::Hash(*info_hash)).is_some(),
            Kind::Http(probe) => self.downloads.iter().any(|d| d.url == probe.url),
        };
        if listed || self.queue.iter().any(same) {
            self.toast(tr!("{} já está na lista", "{} is already in the list", p.name));
            return;
        }
        if !self.settings.ask_on_add {
            self.commit(p, false);
            return;
        }
        self.queue.push_back(p);
        self.queue_seen += 1;
        self.show_add_dialog(self.queue.len() == 1);
    }

    /// Show the front of the queue. `fresh` resets the per-torrent controls;
    /// otherwise only the step counter changes.
    fn show_add_dialog(&mut self, fresh: bool) {
        let Some(ui) = self.ui() else { return };
        let Some(p) = self.queue.front() else {
            ui.set_add_open(false);
            self.queue_seen = 0;
            self.add_files.set_vec(Vec::new());
            return;
        };
        let step = if self.queue_seen > 1 {
            tr!("{} de {}", "{} of {}", self.queue_seen - self.queue.len() + 1, self.queue_seen)
        } else {
            String::new()
        };
        ui.set_add_step(step.into());
        if !fresh {
            return;
        }
        ui.set_add_name(p.name.clone().into());
        ui.set_add_http(matches!(p.kind, Kind::Http(_)));
        ui.set_add_paused(false);
        self.add_files.set_vec(p.file_rows());
        self.update_add_summary();
        ui.set_add_open(true);
        // The dialog needs an answer; don't leave it hidden in the tray.
        window::show();
    }

    fn update_add_summary(&self) {
        let (Some(ui), Some(p)) = (self.ui(), self.queue.front()) else { return };
        ui.set_add_summary(p.summary().into());
        ui.set_add_folder(p.folder().display().to_string().into());
        ui.set_add_can_confirm(p.real_files().any(|(i, _)| p.wanted[i]));
    }

    pub fn add_toggle_file(&mut self, index: i32, wanted: bool) {
        let Some(p) = self.queue.front_mut() else { return };
        let Some(slot) = p.wanted.get_mut(index as usize) else { return };
        *slot = wanted;
        if let Some(row) = self.add_files.iter().position(|r| r.index == index) {
            let mut r = self.add_files.row_data(row).unwrap();
            r.checked = wanted;
            self.add_files.set_row_data(row, r);
        }
        self.update_add_summary();
    }

    pub fn add_all(&mut self, wanted: bool) {
        let Some(p) = self.queue.front_mut() else { return };
        p.wanted.iter_mut().for_each(|w| *w = wanted);
        self.add_files.set_vec(p.file_rows());
        self.update_add_summary();
    }

    pub fn add_folder_start(&self) -> Option<PathBuf> {
        self.queue.front().map(|p| p.base.clone())
    }

    pub fn set_add_folder(&mut self, dir: PathBuf) {
        if let Some(p) = self.queue.front_mut() {
            p.base = dir;
        }
        self.update_add_summary();
    }

    pub fn add_confirm(&mut self) {
        let paused = self.ui().is_some_and(|ui| ui.get_add_paused());
        if let Some(p) = self.queue.pop_front() {
            self.commit(p, paused);
        }
        self.show_add_dialog(true);
    }

    pub fn add_skip(&mut self) {
        self.queue.pop_front();
        self.show_add_dialog(true);
    }

    fn commit(&mut self, p: Pending, paused: bool) {
        let all = p.real_files().all(|(i, _)| p.wanted[i]);
        let only_files = (!all).then(|| p.real_files().filter(|(i, _)| p.wanted[*i]).map(|(i, _)| i).collect());
        let folder = p.folder();
        let (bytes, peers) = match p.kind {
            Kind::Http(probe) => return self.start_http(&probe, folder, paused),
            Kind::Torrent { torrent_bytes, peers, .. } => (torrent_bytes, peers),
        };
        let opts = AddTorrentOptions {
            paused,
            // Lets a torrent resume on top of files already on disk; they
            // are checked against the piece hashes first.
            overwrite: true,
            output_folder: Some(folder.to_string_lossy().into_owned()),
            only_files,
            initial_peers: Some(peers),
            ..Default::default()
        };
        let session = self.session.clone();
        let name = p.name;
        self.rt.spawn(async move {
            let msg = match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
                Ok(AddTorrentResponse::AlreadyManaged(..)) => tr!("{name} já está na lista", "{name} is already in the list"),
                Ok(_) => tr!("Adicionado: {name}", "Added: {name}"),
                Err(e) => tr!("Não foi possível adicionar {name}: {e:#}", "Couldn't add {name}: {e:#}"),
            };
            post(move |app| {
                app.toast(msg);
                app.refresh();
            });
        });
    }

    // ------------------------------------------------------------ HTTP downloads

    fn start_http(&mut self, probe: &Probe, folder: PathBuf, paused: bool) {
        let id = self.downloads.last().map_or(HTTP_ID, |d| d.id + 1);
        let name = self.free_name(&folder, &probe.name);
        let mut d = Download::new(id, probe, folder, name);
        if !paused {
            d.start(&self.rt, &self.client, &self.session);
        }
        self.toast(tr!("Adicionado: {}", "Added: {}", d.name));
        self.downloads.push(d);
        self.save_downloads();
        self.refresh();
    }

    /// `name`, or `name (2)` and so on when the folder or the list has it.
    fn free_name(&self, folder: &Path, name: &str) -> String {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
            _ => (name, String::new()),
        };
        (1..)
            .map(|n| if n == 1 { name.to_owned() } else { format!("{stem} ({n}){ext}") })
            .find(|n| {
                !folder.join(n).exists()
                    && !folder.join(format!("{n}.part")).exists()
                    && !self.downloads.iter().any(|d| d.folder == folder && d.name == *n)
            })
            .unwrap_or_else(|| name.to_owned())
    }

    fn download_mut(&mut self, id: i32) -> Option<&mut Download> {
        self.downloads.iter_mut().find(|d| d.id as i32 == id)
    }

    /// A download's task ended on its own: complete, or out of retries.
    pub fn http_finished(&mut self, id: usize, result: Result<(), String>) {
        let Some(d) = self.download_mut(id as i32) else { return };
        d.finished(result);
        self.save_downloads();
        self.refresh();
    }

    pub fn save_downloads(&mut self) {
        if let Err(e) = http::save(&self.downloads) {
            self.toast(tr!("Não foi possível salvar a lista de downloads: {e}", "Couldn't save the download list: {e}"));
        }
    }

    /// Text copied anywhere. A file link or a magnet gets a notification
    /// that adds it when clicked.
    pub fn on_clipboard(&mut self, text: String) {
        let link = text.trim();
        if !self.settings.watch_clipboard || link.len() > 4096 || link.contains(char::is_whitespace) || link == self.clip {
            return;
        }
        let magnet = Magnet::parse(link).ok().and_then(|m| m.as_id20());
        let new = match magnet {
            Some(hash) => self.session.get(TorrentIdOrHash::Hash(hash)).is_none(),
            None => http::looks_like_file(link) && !self.downloads.iter().any(|d| d.url == link),
        };
        if !new {
            return;
        }
        self.clip = link.to_owned();
        let name = if magnet.is_some() { magnet_label(link) } else { http_label(link) };
        window::notify(
            &tr!("Baixar com o Flood?", "Download with Flood?"),
            &tr!("{name}\nClique para baixar.", "{name}\nClick to download."),
        );
    }

    /// The clipboard notification was clicked.
    pub fn accept_clip(&mut self) {
        if !self.clip.is_empty() {
            self.add(Source::Url(self.clip.clone()));
        }
    }

    /// Applies to downloads started or resumed afterwards.
    pub fn set_connections_text(&mut self, text: &str) {
        let Ok(n) = text.trim().parse::<u32>() else { return };
        if !(1..=MAX_CONNECTIONS).contains(&n) {
            return;
        }
        self.settings.connections = n;
        http::CONNECTIONS.store(n as usize, Ordering::Relaxed);
        self.save_settings();
    }

    pub fn set_autostart(&mut self, on: bool) {
        if let Err(e) = assoc::set_autostart(on) {
            self.toast(tr!("Não foi possível alterar o início com o Windows: {e}", "Couldn't change starting with Windows: {e}"));
        }
        if let Some(ui) = self.ui() {
            ui.set_set_autostart(assoc::autostart());
        }
    }

    pub fn set_watch_clipboard(&mut self, on: bool) {
        self.settings.watch_clipboard = on;
        if let Some(ui) = self.ui() {
            ui.set_set_clipboard(on);
        }
        self.save_settings();
    }

    // ------------------------------------------------------------ torrent actions

    pub fn select(&mut self, id: i32) {
        self.selected = usize::try_from(id).ok();
        self.detail_for = None;
        if let Some(ui) = self.ui() {
            ui.set_selected_id(id);
        }
        self.refresh();
    }

    pub fn set_filter(&mut self, filter: i32) {
        self.filter = filter;
        if let Some(ui) = self.ui() {
            ui.set_filter(filter);
        }
        self.refresh();
    }

    pub fn toggle_pause(&mut self, id: i32) {
        let (rt, client, session) = (self.rt.clone(), self.client.clone(), self.session.clone());
        if let Some(d) = self.download_mut(id) {
            match d.state {
                http::State::Done => return,
                http::State::Running => {
                    d.stop();
                    d.state = http::State::Paused;
                }
                // Paused or failed: try again.
                _ => d.start(&rt, &client, &session),
            }
            self.save_downloads();
            self.refresh();
            return;
        }
        let Some(h) = self.handle(id) else { return };
        let session = self.session.clone();
        self.rt.spawn(async move {
            // An errored torrent restarts the same way a paused one does.
            let stopped = h.is_paused() || matches!(h.stats().state, TorrentStatsState::Error);
            let result = if stopped { session.unpause(&h).await } else { session.pause(&h).await };
            post(move |app| {
                if let Err(e) = result {
                    app.toast(tr!("Erro: {e:#}", "Error: {e:#}"));
                }
                app.refresh();
            });
        });
    }

    pub fn open_folder(&mut self, id: i32) {
        if let Some(d) = self.download_mut(id) {
            // Point at the file itself once it exists.
            let file = [d.path(), d.part_path()].into_iter().find(|p| p.exists());
            let mut cmd = std::process::Command::new("explorer");
            match file {
                Some(f) => cmd.raw_arg(format!("/select,\"{}\"", f.display())),
                None => cmd.arg(&d.folder),
            };
            if let Err(e) = cmd.spawn() {
                self.toast(tr!("Não foi possível abrir a pasta: {e}", "Couldn't open the folder: {e}"));
            }
            return;
        }
        let Some(h) = self.handle(id) else { return };
        let mut dir = h.output_folder().to_path_buf();
        // Nothing written yet: open the closest folder that exists.
        while !dir.exists() {
            match dir.parent() {
                Some(p) => dir = p.to_path_buf(),
                None => break,
            }
        }
        if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
            self.toast(tr!("Não foi possível abrir a pasta: {e}", "Couldn't open the folder: {e}"));
        }
    }

    pub fn ask_remove(&mut self, id: i32) {
        let Some(ui) = self.ui() else { return };
        let name = match self.download_mut(id) {
            Some(d) => d.name.clone(),
            None => match self.handle(id) {
                Some(h) => torrent_name(&h),
                None => return,
            },
        };
        ui.set_remove_id(id);
        ui.set_remove_name(name.into());
        ui.set_remove_files(false);
        ui.set_remove_open(true);
    }

    pub fn confirm_remove(&mut self, id: i32, delete_files: bool) {
        let Ok(tid) = usize::try_from(id) else { return };
        if self.selected == Some(tid) {
            self.select(-1);
        }
        if let Some(i) = self.downloads.iter().position(|d| d.id == tid) {
            let mut d = self.downloads.remove(i);
            d.stop();
            let deleted = !delete_files || [d.part_path(), d.path()].iter().filter(|p| p.exists()).all(|p| std::fs::remove_file(p).is_ok());
            self.save_downloads();
            self.toast(match (delete_files, deleted) {
                (true, true) => tr!("Download e arquivo apagados", "Download and file deleted"),
                (true, false) => {
                    tr!("Download removido, mas o arquivo não pôde ser apagado", "Download removed, but the file couldn't be deleted")
                }
                _ => tr!("Download removido", "Download removed"),
            });
            self.refresh();
            return;
        }
        let session = self.session.clone();
        self.rt.spawn(async move {
            let result = session.delete(TorrentIdOrHash::Id(tid), delete_files).await;
            post(move |app| {
                app.toast(match result {
                    Ok(()) if delete_files => tr!("Torrent e arquivos apagados", "Torrent and files deleted"),
                    Ok(()) => tr!("Torrent removido", "Torrent removed"),
                    Err(e) => tr!("Não foi possível remover: {e:#}", "Couldn't remove it: {e:#}"),
                });
                app.refresh();
            });
        });
    }

    /// Wanted files of a torrent; `None` from librqbit means all of them.
    fn wanted_files(h: &ManagedTorrent) -> HashSet<usize> {
        match h.only_files() {
            Some(list) => list.into_iter().collect(),
            None => h
                .with_metadata(|m| m.file_infos.iter().enumerate().filter(|(_, f)| !f.attrs.padding).map(|(i, _)| i).collect())
                .unwrap_or_default(),
        }
    }

    pub fn set_file_wanted(&mut self, index: i32, wanted: bool) {
        let Some(h) = self.selected.and_then(|id| self.session.get(TorrentIdOrHash::Id(id))) else { return };
        let mut set = Self::wanted_files(&h);
        if wanted {
            set.insert(index as usize);
        } else {
            set.remove(&(index as usize));
        }
        if set.is_empty() {
            self.toast(tr!("Deixe pelo menos um arquivo marcado", "Keep at least one file checked"));
            self.refresh();
            return;
        }
        self.update_files(h, set);
    }

    pub fn set_all_wanted(&mut self) {
        let Some(h) = self.selected.and_then(|id| self.session.get(TorrentIdOrHash::Id(id))) else { return };
        let all = h
            .with_metadata(|m| m.file_infos.iter().enumerate().filter(|(_, f)| !f.attrs.padding).map(|(i, _)| i).collect())
            .unwrap_or_default();
        self.update_files(h, all);
    }

    fn update_files(&mut self, h: Arc<ManagedTorrent>, set: HashSet<usize>) {
        // Show the change right away; the next refresh confirms it.
        for row in 0..self.detail_files.row_count() {
            let mut r = self.detail_files.row_data(row).unwrap();
            let checked = set.contains(&(r.index as usize));
            if r.checked != checked {
                r.checked = checked;
                self.detail_files.set_row_data(row, r);
            }
        }
        let session = self.session.clone();
        self.rt.spawn(async move {
            if let Err(e) = session.update_only_files(&h, &set).await {
                post(move |app| app.toast(tr!("Não foi possível mudar os arquivos: {e:#}", "Couldn't change the files: {e:#}")));
            }
        });
    }

    // ------------------------------------------------------------ settings

    pub fn default_folder(&self) -> PathBuf {
        self.settings.download_dir.clone()
    }

    pub fn set_default_folder(&mut self, dir: PathBuf) {
        if let Some(ui) = self.ui() {
            ui.set_set_folder(dir.display().to_string().into());
        }
        self.settings.download_dir = dir;
        self.save_settings();
    }

    pub fn set_ask_on_add(&mut self, ask: bool) {
        self.settings.ask_on_add = ask;
        if let Some(ui) = self.ui() {
            ui.set_set_ask(ask);
        }
        self.save_settings();
    }

    /// From the settings fields, when Apply is pressed. Applying while
    /// typing would pass through every prefix of the number on the way.
    pub fn apply_limit_fields(&mut self) {
        let Some(ui) = self.ui() else { return };
        let (Some(down), Some(up)) = (parse_limit(&ui.get_set_down_limit()), parse_limit(&ui.get_set_up_limit())) else {
            self.toast(tr!("Use números inteiros nos limites", "Use whole numbers for the limits"));
            return;
        };
        self.set_limits(down, up);
    }

    /// From the sidebar's limit dialog.
    pub fn set_limit(&mut self, upload: bool, text: &str) {
        let Some(kib) = parse_limit(text) else {
            self.toast(tr!("Use um número inteiro no limite", "Use a whole number for the limit"));
            return;
        };
        let (down, up) = if upload { (self.settings.download_limit_kib, kib) } else { (kib, self.settings.upload_limit_kib) };
        self.set_limits(down, up);
    }

    fn set_limits(&mut self, down: u32, up: u32) {
        self.settings.download_limit_kib = down;
        self.settings.upload_limit_kib = up;
        self.apply_limits();
        self.save_settings();
        self.show_limit_fields();
    }

    fn show_limit_fields(&self) {
        let Some(ui) = self.ui() else { return };
        let down: SharedString = self.settings.download_limit_kib.to_string().into();
        let up: SharedString = self.settings.upload_limit_kib.to_string().into();
        ui.set_set_down_limit(down.clone());
        ui.set_applied_down_limit(down);
        ui.set_set_up_limit(up.clone());
        ui.set_applied_up_limit(up);
    }

    /// Applies after a restart; until then the settings page says so.
    pub fn set_peer_limit_text(&mut self, text: &str) {
        let Ok(n) = text.trim().parse::<u32>() else { return };
        if !(1..=MAX_PEER_LIMIT).contains(&n) {
            return;
        }
        self.settings.peer_limit = n;
        self.save_settings();
        self.update_peer_limit_note();
    }

    fn update_peer_limit_note(&self) {
        let Some(ui) = self.ui() else { return };
        let active = self.session.peer_limit.unwrap_or(0) as u32;
        let note = if active != self.settings.peer_limit {
            tr!("Em uso: {active}. O novo valor vale ao reabrir o Flood.", "In use: {active}. The new value applies when Flood reopens.")
        } else {
            String::new()
        };
        ui.set_peer_limit_note(note.into());
    }

    fn apply_limits(&self) {
        // librqbit's limiter allows bursts of one second's worth, and asking
        // it for more than that is an error: a limit below one 16 KiB block
        // kills the torrent's upload task for good, and every download peer.
        let kib = |kib: u32| if kib == 0 { 0 } else { kib.max(MIN_LIMIT_KIB) };
        let bps = |k: u32| NonZeroU32::new(kib(k).saturating_mul(1024));
        self.session.ratelimits.set_download_bps(bps(self.settings.download_limit_kib));
        self.session.ratelimits.set_upload_bps(bps(self.settings.upload_limit_kib));
        if let Some(ui) = self.ui() {
            let tip = |k: u32| {
                if k == 0 {
                    tr!("Sem limite · clique para definir", "No limit · click to set one")
                } else {
                    tr!("Limite: {}", "Limit: {}", format_speed_kib(kib(k)))
                }
            };
            ui.set_down_limit_tip(tip(self.settings.download_limit_kib).into());
            ui.set_up_limit_tip(tip(self.settings.upload_limit_kib).into());
            ui.set_down_limited(self.settings.download_limit_kib > 0);
            ui.set_up_limited(self.settings.upload_limit_kib > 0);
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.toast(tr!("Não foi possível salvar as configurações: {e}", "Couldn't save the settings: {e}"));
        }
    }

    pub fn associate(&mut self) {
        match assoc::register() {
            Ok(()) => {
                let s = assoc::status();
                if s.torrent && s.magnet {
                    self.toast(tr!(
                        "O Flood agora abre arquivos .torrent e links magnet",
                        "Flood now opens .torrent files and magnet links"
                    ));
                } else {
                    // Windows keeps an earlier explicit choice; only the user
                    // can change it, in Default apps.
                    self.toast(tr!("Escolha o Flood em Apps padrão para concluir", "Pick Flood in Default apps to finish"));
                    assoc::open_default_apps();
                }
            }
            Err(e) => self.toast(tr!("Não foi possível associar: {e}", "Couldn't associate: {e}")),
        }
        self.update_assoc();
    }

    pub fn unassociate(&mut self) {
        match assoc::unregister() {
            Ok(()) => self.toast(tr!("Associação removida", "Association removed")),
            Err(e) => self.toast(tr!("Não foi possível remover a associação: {e}", "Couldn't remove the association: {e}")),
        }
        self.update_assoc();
    }

    fn update_assoc(&self) {
        let Some(ui) = self.ui() else { return };
        let s = assoc::status();
        let text = match (s.torrent, s.magnet) {
            (true, true) => tr!("O Flood abre arquivos .torrent e links magnet.", "Flood opens .torrent files and magnet links."),
            _ if !s.registered => tr!(
                "O Flood não está associado a arquivos .torrent nem a links magnet.",
                "Flood isn't associated with .torrent files or magnet links."
            ),
            (false, false) => tr!(
                "O Windows ainda usa outro app para arquivos .torrent e links magnet. Escolha o Flood em Apps padrão.",
                "Windows still uses another app for .torrent files and magnet links. Pick Flood in Default apps."
            ),
            (false, true) => tr!(
                "O Windows ainda usa outro app para arquivos .torrent. Escolha o Flood em Apps padrão.",
                "Windows still uses another app for .torrent files. Pick Flood in Default apps."
            ),
            (true, false) => tr!(
                "O Windows ainda usa outro app para links magnet. Escolha o Flood em Apps padrão.",
                "Windows still uses another app for magnet links. Pick Flood in Default apps."
            ),
        };
        ui.set_assoc_status(text.into());
        ui.set_assoc_ok(s.torrent && s.magnet);
        ui.set_assoc_registered(s.registered);
    }

    pub fn set_minimize_to_tray(&mut self, on: bool) {
        self.settings.minimize_to_tray = on;
        window::set_tray_enabled(on);
        if let Some(ui) = self.ui() {
            ui.set_set_tray(on);
        }
        self.save_settings();
    }

    pub fn save_window_state(&mut self, state: WindowState) {
        self.settings.window = Some(state);
        self.save_settings();
    }

    // ------------------------------------------------------------ language

    pub fn change_language(&mut self, index: i32) {
        self.settings.language = Language::from_index(index);
        self.save_settings();
        self.apply_language();
        self.toast(tr!("Idioma alterado", "Language changed"));
    }

    /// Switch the UI over, and redo every string the Rust side made.
    fn apply_language(&mut self) {
        let english = i18n::select(self.settings.language);
        let Some(ui) = self.ui() else { return };
        ui.global::<L>().set_english(english);
        ui.set_language(self.settings.language.index());
        ui.set_network(network_label(&self.session).into());
        self.apply_limits();
        self.update_peer_limit_note();
        self.update_assoc();
        self.show_update();
        if !self.queue.is_empty() {
            self.show_add_dialog(false);
            self.update_add_summary();
        }
        self.refresh();
    }

    // ------------------------------------------------------------ updates

    /// Look up the latest release in the background. `manual` reports the
    /// outcome even when there is nothing new.
    pub fn check_update(&mut self, manual: bool) {
        if self.update.phase != UpdatePhase::Idle {
            return;
        }
        self.update.phase = UpdatePhase::Checking;
        self.update.checked = Some(Instant::now());
        self.show_update();
        self.rt.spawn_blocking(move || {
            let result = update::latest_release();
            post(move |app| {
                app.update.phase = UpdatePhase::Idle;
                match result {
                    Ok(release) => {
                        app.update.error = None;
                        if manual && !update::is_newer(&release.version) {
                            app.toast(tr!("O Flood está atualizado", "Flood is up to date"));
                        }
                        app.update.latest = Some(release);
                    }
                    Err(e) => {
                        app.update.error = Some(e);
                        app.update.install_failed = false;
                    }
                }
                app.show_update();
            });
        });
    }

    /// Check now and then while the app is open.
    fn check_update_if_due(&mut self) {
        let wait = if self.update.error.is_some() { UPDATE_RETRY } else { UPDATE_EVERY };
        if self.update.checked.is_none_or(|t| t.elapsed() >= wait) {
            self.check_update(false);
        }
    }

    pub fn install_update(&mut self) {
        let Some(release) = self.update.latest.clone().filter(|r| update::is_newer(&r.version)) else { return };
        if self.update.phase != UpdatePhase::Idle {
            return;
        }
        self.update.phase = UpdatePhase::Installing;
        self.update.error = None;
        self.show_update();
        self.rt.spawn_blocking(move || {
            let result = update::install(&release);
            post(move |app| {
                app.update.phase = UpdatePhase::Idle;
                match result {
                    Ok(exe) => {
                        // main() starts it once this process has let go of
                        // the session and the single-instance pipe.
                        update::restart_into(exe);
                        window::capture();
                        if let Some(ui) = app.ui() {
                            let _ = ui.hide();
                        }
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => {
                        app.update.error = Some(e);
                        app.update.install_failed = true;
                        app.show_update();
                    }
                }
            });
        });
    }

    pub fn open_release_notes(&self) {
        if let Some(r) = &self.update.latest {
            assoc::open_url(&r.page);
        }
    }

    fn show_update(&self) {
        let Some(ui) = self.ui() else { return };
        let u = &self.update;
        let newer = u.latest.as_ref().filter(|r| update::is_newer(&r.version));
        let status = match (u.phase, newer, &u.error) {
            (UpdatePhase::Checking, ..) => tr!("Procurando atualizações…", "Checking for updates…"),
            (UpdatePhase::Installing, Some(r), _) => {
                tr!("Baixando e instalando a versão {}…", "Downloading and installing version {}…", r.version)
            }
            (_, _, Some(e)) if u.install_failed => tr!("Não foi possível atualizar: {e}", "Couldn't update: {e}"),
            (_, _, Some(e)) => tr!("Não foi possível procurar atualizações: {e}", "Couldn't check for updates: {e}"),
            (_, Some(r), _) => tr!("A versão {} está disponível.", "Version {} is available.", r.version),
            (_, None, None) if u.latest.is_some() => tr!("Você está na versão mais recente.", "You're on the latest version."),
            _ => String::new(),
        };
        ui.set_version(update::CURRENT.into());
        ui.set_update_status(status.into());
        ui.set_update_available(newer.is_some());
        ui.set_update_busy(u.phase != UpdatePhase::Idle);
        ui.set_update_has_notes(newer.is_some_and(|r| !r.page.is_empty()));
    }

    // ------------------------------------------------------------ refresh

    /// Pull fresh stats into the models. Rows are only replaced when they
    /// changed, so the renderer redraws just those.
    pub fn refresh(&mut self) {
        let Some(ui) = self.ui() else { return };
        self.ticks = self.ticks.wrapping_add(1);
        self.check_update_if_due();
        // The user may change Default apps while we're open.
        if ui.get_page() == 1 && self.ticks.is_multiple_of(3) {
            self.update_assoc();
        }

        let mut items: Vec<Item> = self.session.with_torrents(|iter| iter.map(|(id, h)| make_item(id, h)).collect());
        items.sort_unstable_by_key(|i| i.row.id);
        for d in &mut self.downloads {
            d.sample_speed();
        }
        items.extend(self.downloads.iter().map(http_item));
        // Saved now and then, so a crash loses little of a running download.
        if self.ticks.is_multiple_of(10) && self.downloads.iter().any(Download::is_running) {
            self.save_downloads();
        }

        let downloading = |i: &Item| matches!(i.row.state, TorrentState::Downloading | TorrentState::Checking | TorrentState::Metadata);
        let stopped = |i: &Item| matches!(i.row.state, TorrentState::Paused | TorrentState::Error);
        let counts = [
            items.len(),
            items.iter().filter(|i| downloading(i)).count(),
            items.iter().filter(|i| i.finished).count(),
            items.iter().filter(|i| stopped(i)).count(),
        ];
        for (n, c) in counts.into_iter().enumerate() {
            if self.counts.row_data(n) != Some(c as i32) {
                self.counts.set_row_data(n, c as i32);
            }
        }

        let total_down: f64 = items.iter().map(|i| i.down).sum();
        let total_up: f64 = items.iter().map(|i| i.up).sum();
        ui.set_total_down(format_speed(total_down).into());
        ui.set_total_up(format_speed(total_up).into());
        window::set_tray_tip(&format!("Flood\n↓ {}   ↑ {}", format_speed(total_down), format_speed(total_up)));

        if self.selected.is_some_and(|id| !items.iter().any(|i| i.row.id == id as i32)) {
            self.selected = None;
            ui.set_selected_id(-1);
        }

        let rows: Vec<TorrentRow> = items
            .into_iter()
            .filter(|i| match self.filter {
                1 => downloading(i),
                2 => i.finished,
                3 => stopped(i),
                _ => true,
            })
            .map(|i| i.row)
            .collect();
        sync_model(&self.torrents, rows);

        self.refresh_detail(&ui);
    }

    fn refresh_detail(&mut self, ui: &AppWindow) {
        if let Some(d) = self.selected.and_then(|id| self.downloads.iter().find(|d| d.id == id)) {
            ui.set_detail(TorrentDetail {
                id: d.id as i32,
                http: true,
                name: d.name.clone().into(),
                folder: d.folder.display().to_string().into(),
                hash: d.url.clone().into(),
                size: d.size.map(format_bytes).unwrap_or_else(|| "—".to_owned()).into(),
                downloaded: format_bytes(d.downloaded()).into(),
                uploaded: SharedString::new(),
                ratio: SharedString::new(),
                peers: if d.is_running() {
                    tr!("{} de {}", "{} of {}", d.live(), if d.ranges { self.settings.connections } else { 1 })
                } else {
                    "—".to_owned()
                }
                .into(),
                error: match &d.state {
                    http::State::Error(e) => e.clone().into(),
                    _ => SharedString::new(),
                },
            });
            self.detail_for = None;
            self.detail_files.set_vec(Vec::new());
            ui.set_has_detail(true);
            return;
        }
        let Some(h) = self.selected.and_then(|id| self.session.get(TorrentIdOrHash::Id(id))) else {
            ui.set_has_detail(false);
            self.detail_for = None;
            self.detail_files.set_vec(Vec::new());
            return;
        };
        let s = h.stats();
        let peers = s
            .live
            .as_ref()
            .map(|l| {
                let p = &l.snapshot.peer_stats;
                tr!("{} conectados · {} na fila", "{} connected · {} queued", format_count(p.live), format_count(p.queued))
            })
            .unwrap_or_else(|| "—".to_owned());
        let ratio =
            if s.progress_bytes > 0 { format!("{:.2}", s.uploaded_bytes as f64 / s.progress_bytes as f64) } else { "—".to_owned() };
        ui.set_detail(TorrentDetail {
            id: h.id() as i32,
            http: false,
            name: torrent_name(&h).into(),
            folder: h.output_folder().display().to_string().into(),
            hash: h.info_hash().as_string().into(),
            size: format_bytes(s.total_bytes).into(),
            downloaded: format_bytes(s.progress_bytes).into(),
            uploaded: format_bytes(s.uploaded_bytes).into(),
            ratio: ratio.into(),
            peers: peers.into(),
            error: s.error.clone().unwrap_or_default().into(),
        });

        let wanted = Self::wanted_files(&h);
        let files: Vec<FileRow> = h
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| !f.attrs.padding)
                    .map(|(i, f)| {
                        let done = s.file_progress.get(i).copied().unwrap_or(0);
                        let progress = if f.len > 0 { done as f32 / f.len as f32 } else { 1.0 };
                        FileRow {
                            index: i as i32,
                            name: f.relative_filename.to_string_lossy().into_owned().into(),
                            size: format_bytes(f.len).into(),
                            progress,
                            percent: format_percent(progress).into(),
                            checked: wanted.contains(&i),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if self.detail_for != Some(h.id()) {
            self.detail_files.set_vec(files);
            self.detail_for = Some(h.id());
        } else {
            sync_model(&self.detail_files, files);
        }
        ui.set_has_detail(true);
    }
}

/// Replace a model's rows, touching only the ones that changed.
fn sync_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if rows.len() != model.row_count() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn make_item(id: usize, h: &Arc<ManagedTorrent>) -> Item {
    let s: TorrentStats = h.stats();
    let (down, up) = s.live.as_ref().map(|l| (l.download_speed.mbps, l.upload_speed.mbps)).unwrap_or((0.0, 0.0));
    let (state, status) = match s.state {
        TorrentStatsState::Initializing { .. } => (TorrentState::Checking, tr!("Verificando arquivos", "Checking files")),
        TorrentStatsState::Paused if s.finished => (TorrentState::Paused, tr!("Concluído · pausado", "Completed · paused")),
        TorrentStatsState::Paused => (TorrentState::Paused, tr!("Pausado", "Paused")),
        TorrentStatsState::Error => {
            (TorrentState::Error, tr!("Erro: {}", "Error: {}", s.error.clone().unwrap_or_else(|| tr!("desconhecido", "unknown"))))
        }
        TorrentStatsState::Live if s.finished => (TorrentState::Seeding, tr!("Semeando", "Seeding")),
        TorrentStatsState::Live if s.total_bytes == 0 => (TorrentState::Metadata, tr!("Obtendo metadados", "Fetching metadata")),
        TorrentStatsState::Live => (TorrentState::Downloading, tr!("Baixando", "Downloading")),
    };
    let progress = if s.total_bytes > 0 { s.progress_bytes as f32 / s.total_bytes as f32 } else { 0.0 };
    let live = s.live.as_ref();
    let peers = live
        .filter(|_| matches!(state, TorrentState::Downloading | TorrentState::Seeding))
        .map(|l| {
            let n = l.snapshot.peer_stats.live;
            if n == 1 { "1 peer".to_owned() } else { format!("{n} peers") }
        })
        .unwrap_or_default();
    let eta = live
        .filter(|_| state == TorrentState::Downloading)
        .and_then(|l| l.time_remaining.as_ref())
        .map(|t| tr!("faltam {t}", "{t} left"))
        .unwrap_or_default();
    Item {
        row: TorrentRow {
            id: id as i32,
            name: torrent_name(h).into(),
            size: if s.total_bytes > 0 { format_bytes(s.total_bytes).into() } else { SharedString::new() },
            progress,
            percent: format_percent(progress).into(),
            status: status.into(),
            state,
            down: format_speed(down).into(),
            up: format_speed(up).into(),
            eta: eta.into(),
            peers: peers.into(),
        },
        down,
        up,
        finished: s.finished,
    }
}

fn http_item(d: &Download) -> Item {
    let done = d.downloaded();
    let progress = match d.size {
        Some(0) => 1.0,
        Some(size) => done as f32 / size as f32,
        None => 0.0,
    };
    let (state, status) = match &d.state {
        http::State::Done => (TorrentState::Done, tr!("Concluído", "Completed")),
        http::State::Paused => (TorrentState::Paused, tr!("Pausado", "Paused")),
        http::State::Error(e) => (TorrentState::Error, tr!("Erro: {e}", "Error: {e}")),
        http::State::Running if d.live() == 0 => (TorrentState::Checking, tr!("Conectando", "Connecting")),
        http::State::Running => (TorrentState::Downloading, tr!("Baixando", "Downloading")),
    };
    let running = state == TorrentState::Downloading;
    let eta = match d.size {
        Some(size) if running && d.speed > 0.0 => {
            tr!("faltam {}", "{} left", format_duration(size.saturating_sub(done) as f64 / d.speed))
        }
        _ => String::new(),
    };
    let connections = if running {
        let n = d.live();
        if n == 1 { tr!("1 conexão", "1 connection") } else { tr!("{n} conexões", "{n} connections") }
    } else {
        String::new()
    };
    let down = d.speed / (1024.0 * 1024.0);
    Item {
        row: TorrentRow {
            id: d.id as i32,
            name: d.name.clone().into(),
            size: d.size.map(format_bytes).unwrap_or_else(|| format_bytes(done)).into(),
            progress,
            percent: if d.size.is_some() { format_percent(progress).into() } else { SharedString::new() },
            status: status.into(),
            state,
            down: format_speed(down).into(),
            up: SharedString::new(),
            eta: eta.into(),
            peers: connections.into(),
        },
        down,
        up: 0.0,
        finished: d.state == http::State::Done,
    }
}

/// The link's file name, for the clipboard notification.
fn http_label(url: &str) -> String {
    let name = link_path(url).rsplit('/').next().map(percent_decode).unwrap_or_default();
    if name.is_empty() { url.to_owned() } else { name }
}

/// A link without its query and fragment.
fn link_path(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn format_duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

async fn resolve(session: &Arc<Session>, session_dir: &Path, base: PathBuf, source: Source) -> Result<Pending, String> {
    let (label, add) = match source {
        Source::File(path) => {
            let label = file_label(&path);
            let bytes = tokio::fs::read(&path).await.map_err(|e| tr!("Não foi possível ler {label}: {e}", "Couldn't read {label}: {e}"))?;
            (label, AddTorrent::from_bytes(bytes))
        }
        Source::Url(url) => (magnet_label(&url), AddTorrent::from_url(url)),
    };
    let opts = AddTorrentOptions { list_only: true, ..Default::default() };
    let response = tokio::time::timeout(METADATA_TIMEOUT, session.add_torrent(add, Some(opts)))
        .await
        .map_err(|_| {
            tr!("Sem resposta dos peers para {label}. Tente de novo mais tarde.", "No answer from peers for {label}. Try again later.")
        })?
        .map_err(|e| tr!("Não foi possível abrir {label}: {e:#}", "Couldn't open {label}: {e:#}"))?;
    let r = match response {
        AddTorrentResponse::ListOnly(r) => r,
        _ => return Err(tr!("{label} já está na lista", "{label} is already in the list")),
    };
    let files: Vec<PendingFile> = r
        .info
        .iter_file_details()
        .map(|d| PendingFile { name: d.filename.to_pathbuf().to_string_lossy().into_owned(), len: d.len, padding: d.attrs().padding })
        .collect();
    let name = r.info.name().map(|n| n.into_owned()).filter(|n| !n.is_empty()).unwrap_or(label);
    Ok(Pending {
        name,
        kind: Kind::Torrent {
            info_hash: r.info_hash,
            sub_folder: r.output_folder.strip_prefix(session_dir).map(Path::to_path_buf).unwrap_or_default(),
            torrent_bytes: r.torrent_bytes.to_vec(),
            peers: r.seen_peers,
        },
        wanted: vec![true; files.len()],
        files,
        base,
    })
}

/// A speed limit field in KiB/s; empty means none. `None` if it isn't a
/// whole number.
fn parse_limit(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() { Some(0) } else { text.parse().ok() }
}

fn torrent_name(h: &ManagedTorrent) -> String {
    h.name().unwrap_or_else(|| h.info_hash().as_string())
}

fn network_label(session: &Session) -> String {
    match session.announce_port().or_else(|| session.listen_addr().map(|a| a.port())) {
        Some(port) => tr!("Porta {port} (TCP) · UPnP · DHT", "Port {port} (TCP) · UPnP · DHT"),
        None => tr!("Sem porta de entrada · DHT", "No incoming port · DHT"),
    }
}

fn file_label(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// A magnet's display name (`dn=`), or a shortened link.
fn magnet_label(url: &str) -> String {
    let dn = url.split(['?', '&']).find_map(|kv| kv.strip_prefix("dn=")).map(percent_decode).filter(|s| !s.is_empty());
    dn.unwrap_or_else(|| {
        let short: String = url.chars().take(48).collect();
        if short.len() < url.len() { format!("{short}…") } else { short }
    })
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn format_percent(progress: f32) -> String {
    if progress >= 1.0 { "100%".to_owned() } else { format!("{:.1}%", (progress * 1000.0).floor() / 10.0) }
}

/// librqbit reports speeds in MiB/s.
fn format_speed(mib_per_sec: f64) -> String {
    format!("{}/s", format_bytes((mib_per_sec * 1024.0 * 1024.0) as u64))
}

fn format_speed_kib(kib: u32) -> String {
    format!("{}/s", format_bytes(kib as u64 * 1024))
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

/// Whole number with thousands separators: dots in Portuguese, commas in
/// English.
fn format_count(n: u32) -> String {
    let sep = if i18n::english() { ',' } else { '.' };
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
    out
}
