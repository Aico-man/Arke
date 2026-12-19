//! System icon overlays (the badges File Explorer draws in an icon's bottom-left corner) are
//! asked for in a separate process, `arke.exe --overlay-host`, because the handlers that answer
//! are third-party shell extensions. They stay out of Arke, as the menu extensions do.
//!
//! - A request past [`TIMEOUT`] means the host is stuck on that file: it is killed and the file
//!   counts as having no overlay. The next request starts a new host.
//! - A host that exits mid-request gets the request once more in a new host; failing again, the
//!   file counts as having none.
//! - A host that can't start isn't tried again for [`SPAWN_COOLDOWN`].
//! - Hosts belong to a job object that ends them when Arke ends.
//! - A host with nothing to do for [`IDLE`] exits; the next request starts another.
//!
//! Transport is one JSON message per line over stdin/stdout; the picture comes back compressed
//! as hex. Only the overlay store's own background thread talks to the host. The UI thread only
//! reads the cache: a missing overlay is drawn as none, and the list, thumbnails and menus go on.
//!
//! On systems without this host the store still runs; the shell answers that there is no overlay.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use arke_core::thumbs::Thumbnail;
use gpui::{App, AppContext, Context, Entity, Global, RenderImage, Task};
use parking_lot::Mutex;

use crate::media::to_render_image;
use crate::shell::Shell;

#[cfg(windows)]
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::process::{Child, ChildStdin, Command, Stdio};
#[cfg(windows)]
use std::sync::OnceLock;
#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
use serde::{Deserialize, Serialize};

/// Starts arke.exe as an overlay host only: no window, no tray, no settings.
#[cfg(windows)]
pub(crate) const HOST_ARG: &str = "--overlay-host";
/// Longest an overlay may take. A slow handler holds only this host.
#[cfg(all(windows, not(test)))]
const TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(all(windows, test))]
const TIMEOUT: Duration = Duration::from_millis(1500);
/// The host exits after this long without a request.
#[cfg(all(windows, not(test)))]
const IDLE: Duration = Duration::from_secs(60);
#[cfg(all(windows, test))]
const IDLE: Duration = Duration::from_millis(400);
/// After the host failed to start, how long before trying again.
#[cfg(not(test))]
const SPAWN_COOLDOWN: Duration = Duration::from_secs(60);
#[cfg(test)]
const SPAWN_COOLDOWN: Duration = Duration::from_millis(300);
/// Most overlay answers kept. Files without an overlay cost a path; files with one share a
/// picture with the others that look the same. Past this, the least recently read answers go.
#[cfg(not(test))]
const CACHE_CAP: usize = 20_000;
#[cfg(test)]
const CACHE_CAP: usize = 32;

#[cfg(windows)]
#[derive(Debug, Serialize, Deserialize)]
struct Request {
    id: u64,
    path: PathBuf,
    px: u32,
}

#[cfg(windows)]
#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    id: u64,
    /// The compressed picture as hex, `None` when the file has no overlay.
    picture: Option<String>,
}

/// Why no answer came about the file itself.
#[cfg(windows)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum HostError {
    /// The host process couldn't be started (or recently couldn't).
    #[error("overlay host can't start: {0}")]
    Unavailable(String),
}

// ───────────────────────── Host side ─────────────────────────

/// Entry point of `arke.exe --overlay-host`: answers requests until Arke closes its input or none
/// comes for [`IDLE`].
#[cfg(windows)]
pub(crate) fn run() {
    let (tx, rx) = flume::unbounded::<Request>();
    let _ = std::thread::Builder::new()
        .name("overlay-host-in".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Ok(request) = serde_json::from_str(&line)
                    && tx.send(request).is_err()
                {
                    break;
                }
            }
        });
    let mut out = std::io::stdout().lock();
    while let Ok(request) = rx.recv_timeout(IDLE) {
        let picture = make(&request.path, request.px)
            .and_then(|thumb| arke_core::thumb_cache::encode(&thumb))
            .map(|bytes| arke_core::format::hex(&bytes));
        let reply = Reply {
            id: request.id,
            picture,
        };
        let Ok(line) = serde_json::to_string(&reply) else {
            continue;
        };
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
}

#[cfg(all(windows, not(test)))]
fn make(path: &Path, px: u32) -> Option<Thumbnail> {
    crate::platform::sys::make_icon_overlay(path, px)
}

/// In tests the host is the test binary itself, and file names choose what happens: `hang*` never
/// answers, `crash*` ends the process, `none*` has no overlay, `slow*` takes a moment.
#[cfg(all(windows, test))]
fn make(path: &Path, px: u32) -> Option<Thumbnail> {
    let name = path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    if name.starts_with("hang") {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    if name.starts_with("crash") {
        std::process::exit(3);
    }
    if name.starts_with("none") {
        return None;
    }
    if name.starts_with("slow") {
        std::thread::sleep(Duration::from_millis(300));
    }
    let side = px.clamp(1, 32);
    Some(Thumbnail {
        width: side,
        height: side,
        rgba: vec![180; (side * side * 4) as usize],
    })
}

// ───────────────────────── Arke side: host process ─────────────────────────

#[cfg(windows)]
struct Host {
    child: Child,
    stdin: ChildStdin,
    replies: flume::Receiver<Reply>,
}

#[cfg(windows)]
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
#[derive(Default)]
struct State {
    host: Option<Host>,
    next_id: u64,
    /// Until when not to try starting a host again.
    blocked_until: Option<Instant>,
}

/// The running overlay host and its bookkeeping.
#[cfg(windows)]
static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// The overlay of `path` at about `px` pixels, from the host. `Ok(None)`: the file has none, or
/// the host stalled or crashed on it. `Err`: the host can't start, which says nothing about the
/// file.
#[cfg(windows)]
pub(crate) fn icon_overlay(path: &Path, px: u32) -> Result<Option<Thumbnail>, HostError> {
    let reply = exchange(&mut STATE.get_or_init(Mutex::default).lock(), path, px)?;
    Ok(reply
        .and_then(|reply| reply.picture)
        .and_then(|hex| picture_of(&hex)))
}

#[cfg(windows)]
fn picture_of(hex: &str) -> Option<Thumbnail> {
    let bytes = arke_core::format::from_hex(hex)?;
    arke_core::thumb_cache::decode(&bytes)
}

/// Sends one request and waits for its reply; `Ok(None)` when the host stalled on it (and was
/// ended) or crashed on it twice.
#[cfg(windows)]
fn exchange(state: &mut State, path: &Path, px: u32) -> Result<Option<Reply>, HostError> {
    for attempt in 0..2 {
        if state.host.is_none() {
            if state.blocked_until.is_some_and(|t| Instant::now() < t) {
                return Err(HostError::Unavailable("started recently and failed".into()));
            }
            match spawn() {
                Ok(host) => {
                    state.blocked_until = None;
                    state.host = Some(host);
                }
                Err(err) => {
                    log::warn!(
                        "overlay host can't start: {err} (code {})",
                        crate::platform::os_code(&err)
                    );
                    state.blocked_until = Some(Instant::now() + SPAWN_COOLDOWN);
                    return Err(HostError::Unavailable(err.to_string()));
                }
            }
        }
        state.next_id += 1;
        let id = state.next_id;
        let line = serde_json::to_string(&Request {
            id,
            path: path.to_path_buf(),
            px,
        })
        .map_err(|e| HostError::Unavailable(e.to_string()))?;
        let Some(host) = state.host.as_mut() else {
            continue;
        };
        // A host that exited while idle fails the write: start a new one and send once more.
        if writeln!(host.stdin, "{line}")
            .and_then(|()| host.stdin.flush())
            .is_err()
        {
            state.host = None;
            continue;
        }
        loop {
            match host.replies.recv_timeout(TIMEOUT) {
                Ok(reply) if reply.id == id => return Ok(Some(reply)),
                // A late answer to a request given up on before.
                Ok(_) => {}
                Err(flume::RecvTimeoutError::Timeout) => {
                    log::warn!(
                        "overlay host: no overlay of {} after {} ms, ending it",
                        path.display(),
                        TIMEOUT.as_millis()
                    );
                    state.host = None;
                    return Ok(None);
                }
                Err(flume::RecvTimeoutError::Disconnected) => {
                    log::info!(
                        "overlay host exited reading {} (try {})",
                        path.display(),
                        attempt + 1
                    );
                    state.host = None;
                    break;
                }
            }
        }
    }
    Ok(None)
}

/// The command that starts a host: this exe with [`HOST_ARG`]; in tests the test binary running
/// only `tests::host_child`.
#[cfg(windows)]
fn host_command() -> std::io::Result<Command> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    if cfg!(test) {
        command
            .args([
                "overlay_host::tests::host_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("ARKE_OVERLAY_HOST_CHILD", "1");
    } else {
        command.arg(HOST_ARG);
    }
    Ok(command)
}

/// Tests: makes starting a host fail, as on a machine that blocks child processes.
#[cfg(all(windows, test))]
static BLOCK_SPAWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn spawn() -> std::io::Result<Host> {
    if std::env::var_os("ARKE_TEST_HOST_BLOCKED").is_some() {
        return Err(std::io::Error::other("blocked (test)"));
    }
    #[cfg(test)]
    if BLOCK_SPAWN.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(std::io::Error::other("blocked (test)"));
    }
    let mut command = host_command()?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::platform::sys::as_background_helper(&mut command).spawn()?;
    crate::platform::sys::end_with_arke(&child);
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return Err(std::io::Error::other("no pipes to the overlay host"));
    };
    let (tx, replies) = flume::unbounded::<Reply>();
    std::thread::Builder::new()
        .name("overlay-host-read".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(reply) = serde_json::from_str::<Reply>(&line)
                    && tx.send(reply).is_err()
                {
                    break;
                }
            }
        })?;
    Ok(Host {
        child,
        stdin,
        replies,
    })
}

// ───────────────────────── Cache and the overlay thread ─────────────────────────

/// One overlay the views asked for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    px: u32,
}

enum Work {
    Wanted(Vec<Key>),
    Stop,
}

enum Event {
    Ready {
        key: Key,
        generation: u64,
        thumb: Result<Option<Thumbnail>, ()>,
    },
}

struct GlobalOverlay(Entity<OverlayStore>);

impl Global for GlobalOverlay {}

/// One cached answer: the shared picture, or none when the file has no overlay.
struct Slot {
    image: Option<Arc<RenderImage>>,
    /// Last insert or read, for dropping the least recently used when the cache is full.
    used: Cell<u64>,
}

/// Overlay answers by path, with identical pictures stored once.
struct OverlayCache {
    entries: HashMap<Key, Slot>,
    /// Pictures by the hash of their pixels. Weak: the entries hold the `Arc`s.
    pictures: HashMap<u64, Weak<RenderImage>>,
    tick: Cell<u64>,
}

impl OverlayCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            pictures: HashMap::new(),
            tick: Cell::new(0),
        }
    }

    fn contains_key(&self, key: &Key) -> bool {
        self.entries.contains_key(key)
    }

    fn bump(&self) -> u64 {
        let next = self.tick.get().wrapping_add(1);
        self.tick.set(next);
        next
    }

    /// The overlay of `path` at `px`, if the cache has an answer. `None` both while it is still
    /// unknown and when the file has none.
    fn get(&self, path: &Path, px: u32) -> Option<Arc<RenderImage>> {
        let slot = self.entries.get(&Key {
            path: path.to_path_buf(),
            px,
        })?;
        slot.used.set(self.bump());
        slot.image.clone()
    }

    fn insert(&mut self, key: Key, thumb: Option<Thumbnail>) {
        let image = thumb.and_then(|thumb| self.intern(thumb));
        self.entries.insert(
            key,
            Slot {
                image,
                used: Cell::new(self.bump()),
            },
        );
        self.evict();
        self.pictures.retain(|_, picture| picture.strong_count() > 0);
    }

    /// The same pixels share one `RenderImage`, so one GPU texture serves every file with that
    /// overlay at that size.
    fn intern(&mut self, thumb: Thumbnail) -> Option<Arc<RenderImage>> {
        let hash = picture_hash(&thumb);
        if let Some(picture) = self.pictures.get(&hash).and_then(Weak::upgrade) {
            return Some(picture);
        }
        let picture = to_render_image(thumb)?;
        self.pictures.insert(hash, Arc::downgrade(&picture));
        Some(picture)
    }

    fn forget_under(&mut self, dir: &Path) {
        self.entries.retain(|key, _| !under(&key.path, dir));
        self.pictures.retain(|_, picture| picture.strong_count() > 0);
    }

    fn evict(&mut self) {
        while self.entries.len() > CACHE_CAP {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.used.get())
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn picture_hash(thumb: &Thumbnail) -> u64 {
    let mut hasher = DefaultHasher::new();
    thumb.width.hash(&mut hasher);
    thumb.height.hash(&mut hasher);
    thumb.rgba.hash(&mut hasher);
    hasher.finish()
}

/// Cached overlays, filled on their own thread. Views read [`Self::get`] and never wait.
pub(crate) struct OverlayStore {
    cache: OverlayCache,
    /// What each view wants this frame.
    wanted: HashMap<gpui::EntityId, Vec<Key>>,
    /// Generation of the cache: bumped when a folder's overlays are forgotten, so a late answer
    /// from before the change is dropped.
    generation: u64,
    /// The same generation, read by the overlay thread when it stamps an answer.
    generation_flag: Arc<Mutex<u64>>,
    work: flume::Sender<Work>,
    /// A spawn failure left items uncached: ask again after [`SPAWN_COOLDOWN`].
    retrying: bool,
    _task: Task<()>,
}

impl OverlayStore {
    /// The global overlay cache, creating it on first use.
    pub(crate) fn global(shell: Arc<dyn Shell>, cx: &mut App) -> Entity<Self> {
        if let Some(g) = cx.try_global::<GlobalOverlay>() {
            return g.0.clone();
        }
        let store = cx.new(|cx| Self::new(shell, cx));
        cx.set_global(GlobalOverlay(store.clone()));
        store
    }

    fn new(shell: Arc<dyn Shell>, cx: &mut Context<Self>) -> Self {
        let (work, jobs) = flume::unbounded::<Work>();
        let (tx, rx) = flume::unbounded::<Event>();
        let wanted = Arc::new(Mutex::new(Vec::<Key>::new()));
        let generation = Arc::new(Mutex::new(0u64));
        {
            let wanted = Arc::clone(&wanted);
            let generation = Arc::clone(&generation);
            let _ = std::thread::Builder::new()
                .name("overlays".into())
                .spawn(move || overlay_thread(shell, jobs, tx, wanted, generation));
        }
        let task = cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                if this.update(cx, |this, cx| this.handle(event, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            cache: OverlayCache::new(),
            wanted: HashMap::new(),
            generation: 0,
            generation_flag: generation,
            work,
            retrying: false,
            _task: task,
        }
    }

    fn handle(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Ready {
                key,
                generation,
                thumb,
            } => {
                if generation != self.generation {
                    return;
                }
                // The host couldn't start: leave it uncached and ask again after the cooldown.
                if let Ok(thumb) = thumb {
                    self.cache.insert(key, thumb);
                } else {
                    self.retry_later(cx);
                }
            }
        }
        cx.notify();
    }

    /// Items `view` needs now. Already cached ones are skipped. Replaces what this view wanted
    /// before, so ones that scrolled away and haven't been asked yet are dropped.
    pub(crate) fn want(
        &mut self,
        view: gpui::EntityId,
        keys: Vec<(PathBuf, u32)>,
        cx: &mut Context<Self>,
    ) {
        let keys: Vec<Key> = keys
            .into_iter()
            .map(|(path, px)| Key { path, px })
            .filter(|key| !self.cache.contains_key(key))
            .collect();
        if self.wanted.get(&view) == Some(&keys) {
            return;
        }
        self.wanted.insert(view, keys);
        self.send_wanted();
        let _ = cx;
    }

    /// The overlay of `path` at `px`, if the cache has an answer. `None` both while it is still
    /// unknown and when the file has none: the view draws the icon without one either way.
    pub(crate) fn get(&self, path: &Path, px: u32) -> Option<Arc<RenderImage>> {
        self.cache.get(path, px)
    }

    /// Forgets overlays of items in `dir` (and below it). The next frame asks again for the ones
    /// still on screen. No disk is read here. In-flight answers from before the change are
    /// dropped even when the cache was still empty.
    pub(crate) fn forget_dir(&mut self, dir: &Path, cx: &mut Context<Self>) {
        self.cache.forget_under(dir);
        self.generation = self.generation.wrapping_add(1);
        *self.generation_flag.lock() = self.generation;
        self.send_wanted();
        cx.notify();
    }

    fn retry_later(&mut self, cx: &mut Context<Self>) {
        if self.retrying {
            return;
        }
        self.retrying = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SPAWN_COOLDOWN).await;
            let _ = this.update(cx, |this, _cx| {
                this.retrying = false;
                this.send_wanted();
            });
        })
        .detach();
    }

    fn send_wanted(&self) {
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for list in self.wanted.values() {
            for key in list {
                if self.cache.contains_key(key) {
                    continue;
                }
                if seen.insert(key.clone()) {
                    keys.push(key.clone());
                }
            }
        }
        let _ = self.work.send(Work::Wanted(keys));
    }
}

impl Drop for OverlayStore {
    fn drop(&mut self) {
        let _ = self.work.send(Work::Stop);
    }
}

fn overlay_thread(
    shell: Arc<dyn Shell>,
    jobs: flume::Receiver<Work>,
    tx: flume::Sender<Event>,
    wanted: Arc<Mutex<Vec<Key>>>,
    generation: Arc<Mutex<u64>>,
) {
    while let Ok(work) = jobs.recv() {
        match work {
            Work::Stop => break,
            Work::Wanted(keys) => {
                *wanted.lock() = keys;
            }
        }
        loop {
            let next = {
                let mut list = wanted.lock();
                if list.is_empty() {
                    None
                } else {
                    Some(list.remove(0))
                }
            };
            let Some(key) = next else { break };
            // A newer frame replaced the list: skip what is no longer wanted.
            if !wanted.lock().iter().any(|k| k == &key) && !jobs.is_empty() {
                continue;
            }
            let current = *generation.lock();
            let thumb = if shell.is_local_disk(&key.path) {
                shell.icon_overlay(&key.path, key.px).map_err(|_err| ())
            } else {
                Ok(None)
            };
            if tx
                .send(Event::Ready {
                    key,
                    generation: current,
                    thumb,
                })
                .is_err()
            {
                return;
            }
            // Take a newer wanted list if one arrived while this query ran.
            while let Ok(work) = jobs.try_recv() {
                match work {
                    Work::Stop => return,
                    Work::Wanted(keys) => *wanted.lock() = keys,
                }
            }
        }
    }
}

/// Whether `path` is `dir` or inside it.
fn under(path: &Path, dir: &Path) -> bool {
    path == dir || path.starts_with(dir)
}

/// Paths the overlay store may ask for: on this computer's disks, not in an archive, not on a
/// server or a phone, and not a network share or a mapped network drive.
pub(crate) fn may_ask(path: &Path) -> bool {
    if arke_core::site::off_disk(path) {
        return false;
    }
    // A mapped drive is `Z:\…`, so the UNC check below misses it. `is_network_path` reads the
    // drive type Windows records and does not wait on the network.
    if crate::platform::sys::is_network_path(path) {
        return false;
    }
    let text = path.as_os_str().to_string_lossy();
    !text.starts_with(r"\\") && !text.starts_with("//")
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn key(name: &str) -> Key {
        Key {
            path: PathBuf::from(format!(r"C:\overlays\{name}")),
            px: 16,
        }
    }

    fn badge(fill: u8) -> Thumbnail {
        Thumbnail {
            width: 2,
            height: 2,
            rgba: vec![fill; 16],
        }
    }

    /// Two files with the same overlay picture share one `RenderImage`.
    #[test]
    fn identical_overlays_share_one_picture() {
        let mut cache = OverlayCache::new();
        cache.insert(key("a.txt"), Some(badge(180)));
        cache.insert(key("b.txt"), Some(badge(180)));
        let a = cache
            .get(Path::new(r"C:\overlays\a.txt"), 16)
            .expect("first overlay");
        let b = cache
            .get(Path::new(r"C:\overlays\b.txt"), 16)
            .expect("second overlay");
        assert!(Arc::ptr_eq(&a, &b));
        cache.insert(key("c.txt"), Some(badge(90)));
        let c = cache
            .get(Path::new(r"C:\overlays\c.txt"), 16)
            .expect("other overlay");
        assert!(!Arc::ptr_eq(&a, &c));
    }

    /// Past the cap, the answer read longest ago is dropped; one just read stays.
    #[test]
    fn a_full_cache_drops_the_least_recently_read() {
        let mut cache = OverlayCache::new();
        for i in 0..CACHE_CAP {
            cache.insert(key(&format!("{i}.txt")), None);
        }
        assert!(cache.get(Path::new(r"C:\overlays\0.txt"), 16).is_none());
        assert!(cache.contains_key(&key("0.txt")));
        cache.insert(key("new.txt"), None);
        assert!(cache.contains_key(&key("0.txt")), "just read, kept");
        assert!(!cache.contains_key(&key("1.txt")), "oldest unread, dropped");
        assert!(cache.contains_key(&key("new.txt")));
        assert_eq!(cache.entries.len(), CACHE_CAP);
    }
}

#[cfg(all(test, windows))]
pub(crate) mod tests {
    use super::*;

    /// The host process in tests: the test binary started by [`host_command`] runs only this.
    #[test]
    #[ignore = "started by the overlay host tests as their host process"]
    #[expect(
        clippy::print_stdout,
        reason = "ends the harness's line so replies start on their own"
    )]
    fn host_child() {
        if std::env::var_os("ARKE_OVERLAY_HOST_CHILD").is_some() {
            println!();
            run();
            std::process::exit(0);
        }
    }

    static SERIAL: Mutex<()> = Mutex::new(());

    fn ask_for(name: &str) -> Result<Option<Thumbnail>, HostError> {
        icon_overlay(&PathBuf::from(format!(r"C:\files\{name}")), 16)
    }

    fn host_pid() -> Option<u32> {
        STATE
            .get()
            .and_then(|s| s.lock().host.as_ref().map(|h| h.child.id()))
    }

    /// A real host process answers; a file without an overlay is `Ok(None)`.
    #[test]
    fn a_host_process_answers() {
        let _serial = SERIAL.lock();
        let overlay = ask_for("plain.txt").unwrap().expect("an overlay");
        assert_eq!((overlay.width, overlay.height), (16, 16));
        assert!(ask_for("none.txt").unwrap().is_none());
        assert!(ask_for("slow.txt").unwrap().is_some());
    }

    /// A file the handler hangs on: given up after the timeout, its host ended, and the next file
    /// gets a new host.
    #[test]
    fn a_hung_handler_is_ended_and_the_next_file_still_works() {
        let _serial = SERIAL.lock();
        assert!(ask_for("plain.txt").unwrap().is_some());
        let first = host_pid().expect("a host");
        let started = Instant::now();
        assert!(ask_for("hang.txt").unwrap().is_none());
        assert!(started.elapsed() >= TIMEOUT, "waited for the timeout");
        assert!(started.elapsed() < TIMEOUT * 3, "no second try of a hang");
        assert!(host_pid().is_none(), "the stuck host was ended");
        assert!(!crate::platform::sys::process_alive(first), "and is gone");
        assert!(ask_for("other.txt").unwrap().is_some());
        assert_ne!(host_pid(), Some(first));
    }

    /// A handler that crashes the host: tried once more, then the file has no overlay, and the
    /// next file still works.
    #[test]
    fn a_crash_is_retried_once() {
        let _serial = SERIAL.lock();
        assert!(ask_for("crash.txt").unwrap().is_none());
        assert!(ask_for("plain.txt").unwrap().is_some());
    }
}
