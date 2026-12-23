//! Plain HTTP(S) downloads, split over several connections like a download
//! manager: each connection fetches one byte range, and a connection that
//! finishes early takes over half of the biggest range still left.
//!
//! The data goes to `<name>.part`, renamed once complete. The ranges still
//! missing are saved in `downloads.json`, so a download resumes after a
//! pause or a restart. Servers that can't send ranges get one connection
//! and start over on resume.

use std::fs::{File, OpenOptions};
use std::num::NonZeroU32;
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use librqbit::Session;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::task::{JoinHandle, JoinSet};

use crate::app::post;
use crate::{settings, tr};

/// Connections per download, from the settings; read when a download starts.
pub static CONNECTIONS: AtomicUsize = AtomicUsize::new(crate::settings::DEFAULT_CONNECTIONS as usize);
/// A range is only split while both halves stay at least this big.
const MIN_SPLIT: u64 = 1 << 20;
/// One limiter request. librqbit's limiter refuses requests above its
/// one-second burst, and the smallest limit is 16 KiB/s.
const PIECE: usize = 16 * 1024;
/// Attempts in a row without progress before a connection gives up.
const RETRIES: u32 = 5;
const UNKNOWN: u64 = u64::MAX;

/// One byte range: `pos` is the next byte to write, `end` is exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub pos: u64,
    pub end: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum State {
    Running,
    Paused,
    Done,
    Error(String),
}

/// What the server said about a link, before downloading it.
pub struct Probe {
    pub url: String,
    pub name: String,
    pub size: Option<u64>,
    pub ranges: bool,
    /// It's a .torrent file: hand it to the BitTorrent side.
    pub torrent: bool,
}

/// A download as kept in downloads.json.
#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    name: String,
    folder: PathBuf,
    size: Option<u64>,
    ranges: bool,
    /// Only the ranges still missing.
    segments: Vec<Segment>,
    state: State,
}

#[derive(Default)]
struct Shared {
    segments: Mutex<Vec<Segment>>,
    /// Connections receiving data right now.
    live: AtomicUsize,
}

impl Shared {
    fn segments(&self) -> std::sync::MutexGuard<'_, Vec<Segment>> {
        self.segments.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Download {
    pub id: usize,
    pub url: String,
    pub name: String,
    pub folder: PathBuf,
    pub size: Option<u64>,
    pub ranges: bool,
    pub state: State,
    shared: Arc<Shared>,
    task: Option<JoinHandle<()>>,
    sample: (Instant, u64),
    /// Bytes per second.
    pub speed: f64,
}

impl Download {
    pub fn new(id: usize, probe: &Probe, folder: PathBuf, name: String) -> Self {
        let d = Download {
            id,
            url: probe.url.clone(),
            name,
            folder,
            size: probe.size,
            ranges: probe.ranges,
            state: State::Paused,
            shared: Arc::default(),
            task: None,
            sample: (Instant::now(), 0),
            speed: 0.0,
        };
        d.reset();
        d
    }

    fn from_saved(id: usize, s: Saved) -> Self {
        let mut d = Download {
            id,
            url: s.url,
            name: s.name,
            folder: s.folder,
            size: s.size,
            ranges: s.ranges,
            state: s.state,
            shared: Arc::default(),
            task: None,
            sample: (Instant::now(), 0),
            speed: 0.0,
        };
        *d.shared.segments() = s.segments;
        d.sample.1 = d.downloaded();
        d
    }

    fn saved(&self) -> Saved {
        Saved {
            url: self.url.clone(),
            name: self.name.clone(),
            folder: self.folder.clone(),
            size: self.size,
            ranges: self.ranges,
            segments: self.shared.segments().iter().copied().filter(|s| s.pos < s.end).collect(),
            state: self.state.clone(),
        }
    }

    /// Start from nothing: one range, which run() splits per connection.
    fn reset(&self) {
        *self.shared.segments() = vec![Segment { pos: 0, end: self.size.unwrap_or(UNKNOWN) }];
    }

    pub fn path(&self) -> PathBuf {
        self.folder.join(&self.name)
    }

    pub fn part_path(&self) -> PathBuf {
        self.folder.join(format!("{}.part", self.name))
    }

    pub fn downloaded(&self) -> u64 {
        if self.state == State::Done {
            return self.size.unwrap_or(0);
        }
        let segs = self.shared.segments();
        match self.size {
            Some(size) if self.ranges => size - segs.iter().map(|s| s.end.saturating_sub(s.pos)).sum::<u64>(),
            _ => segs.first().map_or(0, |s| s.pos),
        }
    }

    pub fn live(&self) -> usize {
        self.shared.live.load(Ordering::Relaxed)
    }

    pub fn is_running(&self) -> bool {
        self.task.is_some()
    }

    pub fn start(&mut self, rt: &Handle, client: &Client, session: &Arc<Session>) {
        self.stop();
        // The partial file is gone (or never resumable): what's saved
        // as done isn't on disk.
        if !self.ranges || !self.part_path().exists() {
            self.reset();
        }
        self.state = State::Running;
        self.sample = (Instant::now(), self.downloaded());
        let (id, shared, client, session) = (self.id, self.shared.clone(), client.clone(), session.clone());
        let (url, part, path, size, ranges) = (self.url.clone(), self.part_path(), self.path(), self.size, self.ranges);
        self.task = Some(rt.spawn(async move {
            let result = run(&shared, &client, &session, &url, &part, &path, size, ranges).await;
            post(move |app| app.http_finished(id, result));
        }));
    }

    pub fn stop(&mut self) {
        // Dropping the run task's JoinSet aborts every connection.
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.shared.live.store(0, Ordering::Relaxed);
        self.speed = 0.0;
    }

    /// The run task ended on its own.
    pub fn finished(&mut self, result: Result<(), String>) {
        self.task = None;
        self.shared.live.store(0, Ordering::Relaxed);
        self.speed = 0.0;
        self.state = match result {
            Ok(()) => {
                self.size = Some(self.size.unwrap_or_else(|| self.downloaded()));
                State::Done
            }
            Err(e) => State::Error(e),
        };
    }

    pub fn sample_speed(&mut self) {
        let elapsed = self.sample.0.elapsed().as_secs_f64();
        if elapsed < 0.5 {
            return;
        }
        let now = self.downloaded();
        self.speed = if self.is_running() { now.saturating_sub(self.sample.1) as f64 / elapsed } else { 0.0 };
        self.sample = (Instant::now(), now);
    }
}

/// Give half of the biggest range left to a new connection. Returns the
/// new range's index.
fn split_largest(segs: &mut Vec<Segment>) -> Option<usize> {
    let (i, s) = segs.iter().enumerate().filter(|(_, s)| s.end - s.pos.min(s.end) >= 2 * MIN_SPLIT).max_by_key(|(_, s)| s.end - s.pos)?;
    let mid = s.pos + (s.end - s.pos) / 2;
    let end = s.end;
    segs[i].end = mid;
    segs.push(Segment { pos: mid, end });
    Some(segs.len() - 1)
}

pub fn client() -> Client {
    Client::builder()
        .user_agent(concat!("Flood/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        // A stalled connection errors out and is retried.
        .read_timeout(Duration::from_secs(30))
        // A kept-alive connection the server already closed fails the next
        // request ("connection closed before message completed").
        .pool_max_idle_per_host(0)
        .build()
        .unwrap_or_default()
}

/// Ask for the whole file as a range: a 206 says ranges work and gives the
/// size. Only the headers are read.
pub async fn probe(client: &Client, url: &str) -> Result<Probe, String> {
    let resp = client.get(url).header(RANGE, "bytes=0-").send().await.map_err(net_error)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(http_error(status));
    }
    let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let total = header(CONTENT_RANGE).rsplit('/').next().and_then(|t| t.trim().parse::<u64>().ok());
    let (size, ranges) = match (status, total) {
        (StatusCode::PARTIAL_CONTENT, Some(total)) => (Some(total), true),
        (StatusCode::PARTIAL_CONTENT, None) => (None, false),
        _ => (resp.content_length(), false),
    };
    let final_url = resp.url().clone();
    let name = disposition_name(header(CONTENT_DISPOSITION))
        .or_else(|| final_url.path_segments()?.next_back().map(crate::app::percent_decode))
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| final_url.host_str().unwrap_or("download").to_owned());
    let torrent = header(CONTENT_TYPE).contains("bittorrent") || name.to_ascii_lowercase().ends_with(".torrent");
    Ok(Probe { url: url.to_owned(), name, size, ranges, torrent })
}

/// `filename*=UTF-8''…` or `filename="…"`.
fn disposition_name(value: &str) -> Option<String> {
    let params = || value.split(';').map(str::trim);
    if let Some(v) = params().find_map(|p| p.strip_prefix("filename*=")) {
        let v = v.trim_matches('"');
        let v = v.split_once("''").map_or(v, |(_, rest)| rest);
        return Some(crate::app::percent_decode(v));
    }
    params().find_map(|p| p.strip_prefix("filename=")).map(|v| v.trim_matches('"').to_owned())
}

/// A file name Windows accepts.
fn sanitize(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    clean.trim().trim_end_matches('.').to_owned()
}

#[allow(clippy::too_many_arguments)]
async fn run(
    shared: &Arc<Shared>,
    client: &Client,
    session: &Arc<Session>,
    url: &str,
    part: &Path,
    path: &Path,
    size: Option<u64>,
    ranges: bool,
) -> Result<(), String> {
    let io = |e: std::io::Error| tr!("Erro no disco: {e}", "Disk error: {e}");
    if let Some(dir) = part.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(part).map_err(io)?;
    if !ranges {
        file.set_len(0).map_err(io)?;
    } else if let Some(size) = size {
        set_sparse(&file);
        if file.metadata().map_err(io)?.len() != size {
            file.set_len(size).map_err(io)?;
        }
    }
    let file = Arc::new(file);

    let mut workers = JoinSet::new();
    let spawn = |workers: &mut JoinSet<_>, i: usize| {
        let job = worker(shared.clone(), client.clone(), session.clone(), url.to_owned(), file.clone(), i, ranges);
        workers.spawn(async move { (i, job.await) });
    };
    let connections = if ranges { CONNECTIONS.load(Ordering::Relaxed).max(1) } else { 1 };
    // Ranges waiting for a connection: what's left from last time, and
    // ranges whose connection gave up.
    let mut waiting: Vec<usize> = shared.segments().iter().enumerate().filter(|(_, s)| s.pos < s.end).map(|(i, _)| i).rev().collect();
    let next = |waiting: &mut Vec<usize>| waiting.pop().or_else(|| if ranges { split_largest(&mut shared.segments()) } else { None });
    while workers.len() < connections
        && let Some(i) = next(&mut waiting)
    {
        spawn(&mut workers, i);
    }
    while let Some(joined) = workers.join_next().await {
        let (i, result) = joined.map_err(|e| e.to_string())?;
        if let Err(e) = result {
            // Servers often cap connections per client: carry on with one
            // fewer, and fail only once every connection has.
            if workers.is_empty() {
                return Err(e);
            }
            waiting.push(i);
            continue;
        }
        if let Some(i) = next(&mut waiting) {
            spawn(&mut workers, i);
        }
    }
    file.sync_all().map_err(io)?;
    drop(file);
    std::fs::rename(part, path).map_err(io)
}

/// Keeps one range coming until it's complete, reconnecting when the
/// connection drops.
async fn worker(
    shared: Arc<Shared>,
    client: Client,
    session: Arc<Session>,
    url: String,
    file: Arc<File>,
    i: usize,
    ranges: bool,
) -> Result<(), String> {
    let mut failures = 0;
    loop {
        let before = shared.segments()[i].pos;
        if !ranges {
            // Without ranges every attempt starts at byte 0.
            shared.segments()[i].pos = 0;
        }
        let result = fetch(&shared, &client, &session, &url, &file, i, ranges).await;
        match result {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) if failures >= RETRIES => return Err(e),
            Err(_) => {}
        }
        if shared.segments()[i].pos > before {
            failures = 0;
        }
        failures += 1;
        if failures > RETRIES {
            return Err(tr!("A conexão caiu muitas vezes", "The connection dropped too many times"));
        }
        tokio::time::sleep(Duration::from_secs(2 * failures as u64)).await;
    }
}

/// One request for what's left of range `i`. `Ok(true)` once it's complete,
/// `Ok(false)` if the server stopped early.
async fn fetch(
    shared: &Shared,
    client: &Client,
    session: &Session,
    url: &str,
    file: &File,
    i: usize,
    ranges: bool,
) -> Result<bool, String> {
    let Segment { pos, end } = shared.segments()[i];
    if pos >= end {
        return Ok(true);
    }
    let mut req = client.get(url);
    if ranges {
        req = req.header(RANGE, format!("bytes={pos}-{}", end - 1));
    }
    let mut resp = req.send().await.map_err(net_error)?;
    let status = resp.status();
    if ranges && status != StatusCode::PARTIAL_CONTENT {
        return Err(if status.is_success() {
            tr!("O servidor parou de aceitar continuar downloads", "The server stopped accepting resumed downloads")
        } else {
            http_error(status)
        });
    }
    if !status.is_success() {
        return Err(http_error(status));
    }
    shared.live.fetch_add(1, Ordering::Relaxed);
    let result = receive(shared, session, &mut resp, file, i).await;
    shared.live.fetch_sub(1, Ordering::Relaxed);
    result
}

async fn receive(shared: &Shared, session: &Session, resp: &mut reqwest::Response, file: &File, i: usize) -> Result<bool, String> {
    while let Some(chunk) = resp.chunk().await.map_err(net_error)? {
        for piece in chunk.chunks(PIECE) {
            if let Some(n) = NonZeroU32::new(piece.len() as u32) {
                session.ratelimits.prepare_for_download(n).await.map_err(|e| e.to_string())?;
            }
            // Another connection may have taken the end of this range since.
            let Segment { pos, end } = shared.segments()[i];
            let take = (end - pos.min(end)).min(piece.len() as u64) as usize;
            write_at(file, &piece[..take], pos).map_err(|e| tr!("Erro no disco: {e}", "Disk error: {e}"))?;
            let mut segs = shared.segments();
            segs[i].pos = (pos + take as u64).min(segs[i].end);
            if segs[i].pos >= segs[i].end {
                return Ok(true);
            }
        }
    }
    // The body ended: complete only when the size was never known.
    Ok(shared.segments()[i].end == UNKNOWN)
}

// shortcut: blocking writes on the runtime's threads; fine at 16 KiB each, move to spawn_blocking if disks stall.
fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Without this, NTFS zero-fills everything before the first write near the
/// end of a big file, and that write blocks until it's done. Not every file
/// system has sparse files; they just do without.
fn set_sparse(file: &File) {
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
}

fn net_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text = format!("{text}: {s}");
        source = s.source();
    }
    text
}

fn http_error(status: StatusCode) -> String {
    tr!("O servidor respondeu {status}", "The server answered {status}")
}

/// Whether Flood should treat a link as a plain download.
pub fn is_http(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// The link's path ends in a file extension worth offering from the
/// clipboard: archives, installers, disk images, media, documents.
pub fn looks_like_file(url: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "7z", "apk", "appimage", "avi", "bin", "bz2", "deb", "dmg", "epub", "exe", "flac", "gz", "img", "iso", "m4a", "m4v", "mkv", "mov",
        "mp3", "mp4", "msi", "msix", "ogg", "pdf", "pkg", "rar", "rpm", "tar", "tgz", "torrent", "wav", "webm", "xz", "zip", "zst",
    ];
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    is_http(url) && last.rsplit_once('.').is_some_and(|(_, ext)| EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn list_path() -> PathBuf {
    settings::data_dir().join("downloads.json")
}

/// Saved downloads, numbered from `first_id`.
pub fn load(first_id: usize) -> Vec<Download> {
    let saved: Vec<Saved> = std::fs::read(list_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    saved.into_iter().enumerate().map(|(n, s)| Download::from_saved(first_id + n, s)).collect()
}

pub fn save(list: &[Download]) -> std::io::Result<()> {
    let saved: Vec<Saved> = list.iter().map(Download::saved).collect();
    std::fs::create_dir_all(settings::data_dir())?;
    // Write then rename, so a crash mid-write can't leave a truncated file.
    let tmp = list_path().with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&saved)?)?;
    std::fs::rename(tmp, list_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_cover_the_file() {
        let size = 10 * MIN_SPLIT + 3;
        let mut segs = vec![Segment { pos: 0, end: size }];
        while segs.len() < 4 {
            split_largest(&mut segs).unwrap();
        }
        segs.sort_by_key(|s| s.pos);
        assert_eq!(segs.last().unwrap().end, size);
        assert!(segs.windows(2).all(|w| w[0].end == w[1].pos));
        assert_eq!(split_largest(&mut vec![Segment { pos: 0, end: 100 }]), None);
    }

    #[test]
    fn steals_half_of_the_biggest() {
        let mut segs = vec![Segment { pos: 0, end: 0 }, Segment { pos: MIN_SPLIT, end: 5 * MIN_SPLIT }];
        assert_eq!(split_largest(&mut segs), Some(2));
        assert_eq!(segs[1], Segment { pos: MIN_SPLIT, end: 3 * MIN_SPLIT });
        assert_eq!(segs[2], Segment { pos: 3 * MIN_SPLIT, end: 5 * MIN_SPLIT });
        let mut small = vec![Segment { pos: 0, end: MIN_SPLIT }];
        assert_eq!(split_largest(&mut small), None);
    }

    #[test]
    fn names_and_links() {
        assert_eq!(disposition_name(r#"attachment; filename="a b.zip""#).as_deref(), Some("a b.zip"));
        assert_eq!(disposition_name("attachment; filename*=UTF-8''caf%C3%A9.txt; filename=x").as_deref(), Some("café.txt"));
        assert_eq!(sanitize("a:b?.exe."), "a_b_.exe");
        assert!(looks_like_file("https://x.org/dl/setup.EXE?sig=1"));
        assert!(!looks_like_file("https://x.org/page.html"));
        assert!(!looks_like_file("https://x.org/"));
    }

    /// Downloads Flood's own v0.1.0 package over the network, pausing it
    /// halfway, and checks it against the published SHA-256.
    /// `cargo test -- --ignored`
    #[test]
    #[ignore = "network"]
    fn downloads_in_ranges_and_resumes() {
        const URL: &str = "https://github.com/ndworks-dev/flood/releases/download/v0.1.0/Flood-0.1.0-windows-x64.zip";
        const SHA: &str = "340ccffaf002b99698a1695b408b6295d0ba6808b314c438f5bdb685ea0af67d";
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("flood-http-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        rt.block_on(async {
            let opts = librqbit::SessionOptions { dht: None, listen: None, persistence: None, ..Default::default() };
            let session = Session::new_with_opts(dir.clone(), opts).await.unwrap();
            let client = client();
            let p = probe(&client, URL).await.unwrap();
            assert!(p.ranges && !p.torrent, "the server should accept ranges");
            assert_eq!(p.name, "Flood-0.1.0-windows-x64.zip");
            let size = p.size.unwrap();

            let shared = Arc::new(Shared::default());
            *shared.segments() = vec![Segment { pos: 0, end: size }];
            let (part, path) = (dir.join("f.part"), dir.join("f.zip"));
            let go = |shared: Arc<Shared>| {
                let (client, session, part, path) = (client.clone(), session.clone(), part.clone(), path.clone());
                tokio::spawn(async move { run(&shared, &client, &session, URL, &part, &path, Some(size), true).await })
            };
            // Pause once about a third is in.
            let task = go(shared.clone());
            let remaining = |s: &Shared| s.segments().iter().map(|s| s.end - s.pos).sum::<u64>();
            while remaining(&shared) > size * 2 / 3 && !task.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            task.abort();
            let _ = task.await;
            let saved: Vec<Segment> = shared.segments().iter().copied().filter(|s| s.pos < s.end).collect();
            assert!(remaining(&shared) < size, "something was downloaded before the pause");

            // Resume from only what was left, as after a restart.
            let resumed = Arc::new(Shared::default());
            *resumed.segments() = saved;
            go(resumed).await.unwrap().unwrap();

            let data = std::fs::read(&path).unwrap();
            assert_eq!(data.len() as u64, size);
            let hex: String = crate::update::sha256(&data).unwrap().iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, SHA);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
