//! The media cache: files chatd fetches for the shell. Bytes go from the network to disk and
//! nowhere else; chatd never decodes them and the socket only ever carries paths.
//!
//! Rules (`docs/product/07-budgets-and-risk.md`):
//! - Files live under `<support dir>/media/<network>/<account>/`, named by a hash of the media
//!   id. A changed picture is a new id, so nothing is ever revalidated and the old one ages out.
//! - At most [`IN_FLIGHT`] fetches at once, the newest request first: what is on screen now
//!   matters more than what scrolled past. A fetch is started only by `request`, which the
//!   shell sends for what is on screen; nothing is fetched ahead.
//! - A picture asked for as a row's (its avatar, while the row is in `Watching.rows`) waits,
//!   unfetched, once the row has scrolled away, and goes back in line when it is on screen again.
//! - Each account's own picture (the rail's) is fetched once the link is up, and again on each
//!   connect if it is not on disk, without the shell asking. Not while the link is still down.
//! - A picker's previews (stickers, GIF stills: ids made with [`pick`]) go to
//!   `media/<network>/pick/<account>/`, are fetched only while the picker asks for them, and are
//!   deleted when it closes ([`Blobs::picker_closed`], or [`PICK_IDLE`] without a request).
//!   Custom emoji are not picks: they stay in the cache at the 48 px size the adapter registers.
//! - Only the address the adapter registered is fetched (`Store::register_media`), and only
//!   from the network's own hosts (`fetch::Hosts`). The adapter's `Command::Download` supplies
//!   the session's headers or a fresh signed address. Never an arbitrary link from a message.
//! - A file is streamed to a part file through one buffer and renamed when whole. Its size is
//!   capped by kind, from the headers and again while it arrives.
//! - [`CACHE_BYTES`] on disk in all; least recently used goes first (`Store::media_on_disk`),
//!   except what was asked for in the last minute.
//! - A fetch that fails because of the file (gone, refused, the wrong kind, too large) is
//!   recorded with its reason (`Store::media_failed`) and announced once. The file is not
//!   fetched again until `Fetch` says `retry` or the adapter registers a fresh address, however
//!   often the shell asks: an expired address must not become a request to the network on
//!   every frame.
//! - A fetch that fails because of the line (`fetch::passing`: no connection, a certificate
//!   that could not be checked, a timeout, a 5xx) is announced but not recorded. The file rests
//!   in memory, [`RETRY_FIRST`] at first and twice as long each time after up to
//!   [`RETRY_MOST`], and is fetched again when asked for after that, when its account connects,
//!   and at every start. Such failures an older chatd recorded are forgotten at start.
//! - The size the shell draws at is the store's to choose (`Store::media_sized`, before
//!   `request`): the cache fetches whatever address the row names now, and a file whose
//!   address changed while it was arriving is fetched again rather than kept.
//! - Sign-out deletes the account's directory.
//!
//! The shell asks for a thumbnail and an original by their own ids (`Attachment::thumb`,
//! `Attachment::file`), so the original is fetched only when it is asked for.

mod fetch;
// CONTRACT: `upload` belongs in `lib.rs` (`pub mod upload;`), which is frozen; until the
// integrator moves it, adapters reach it as `crate::blobs::upload`.
#[path = "upload.rs"]
pub mod upload;

use crate::adapters::Command;
use crate::hub::{now, Hub};
use crate::session;
use protocol::{AccountKey, Change, Link, MediaFile, Network, Watching};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const CACHE_BYTES: u64 = 500 * 1024 * 1024;

/// D2 in bytes.
fn cap_of(hub: &Hub) -> u64 {
    u64::from(hub.settings().number(protocol::settings::CACHE_MB)) * 1024 * 1024
}
pub const IN_FLIGHT: usize = 4;
/// Most fetches waiting their turn. Past this the oldest request gives way: it is the one
/// most likely to have scrolled off screen, and the shell asks again if it is still there.
const WAITING: usize = 256;
/// A file asked for this recently is on screen, so it is never evicted.
const ON_SCREEN: Duration = Duration::from_secs(60);
/// Most files whose expired addresses are renewed in one request to the network, the one
/// being fetched included (Discord's own limit for `attachments/refresh-urls`).
const RENEWED_TOGETHER: usize = 50;
/// Most files whose last place on disk is remembered, to remove a smaller size once a larger
/// one lands. What this forgets, `reconcile` removes at the next start.
const REMEMBERED: usize = 4_096;
/// A picker that has asked for none of its previews for this long has closed, and its files go.
/// `TINYCLIENT_PICK_IDLE`, in seconds, replaces it in a scratch directory.
pub const PICK_IDLE: Duration = Duration::from_secs(120);
/// How often the accounts are looked at for one that signed in or connected, whose own picture
/// is then fetched.
const OWN_EVERY: Duration = Duration::from_secs(2);
/// How long after an account starts or connects its own picture is looked for.
const OWN_FOR: Duration = Duration::from_secs(120);
/// What marks a picker's preview among an account's files.
const PICK: &str = "pick:";
/// While a row's picture waits for its row to come back, the screen is looked at this often:
/// `Watch` goes to the server, which does not tell the cache.
const PARKED_LOOK: Duration = Duration::from_secs(1);
/// A row's picture whose row has been away this long is no longer waited for.
const PARKED_FOR: Duration = Duration::from_secs(600);
/// How long a file whose fetch failed for a moment's trouble rests before it is fetched again
/// on the next ask; each failure after doubles it, up to [`RETRY_MOST`].
const RETRY_FIRST: Duration = Duration::from_secs(15);
const RETRY_MOST: Duration = Duration::from_secs(600);

/// The id an adapter registers a picker's preview under (a sticker's or GIF's still), so it
/// lands in the picker's own directory and goes when the picker closes. Custom emoji keep their
/// plain id: they stay in the cache.
pub fn pick(id: &str) -> String {
    format!("{PICK}{id}")
}

fn is_pick(id: &str) -> bool {
    id.starts_with(PICK)
}

/// Where an account's picker previews go: `media/<network>/pick/<account>`.
fn pick_dir(media: &Path, account: &AccountKey) -> PathBuf {
    media.join(account.network.slug()).join("pick").join(&account.account)
}

/// The directory a file of the account lands in.
fn dir_for(media: &Path, account: &AccountKey, id: &str) -> PathBuf {
    match is_pick(id) {
        true => pick_dir(media, account),
        false => dir_under(media, account),
    }
}

/// Where an account's files go under the `media` directory.
pub fn dir_under(media: &Path, account: &AccountKey) -> PathBuf {
    media.join(account.network.slug()).join(&account.account)
}

fn fnv(text: &str) -> u64 {
    fnv_bytes(text.as_bytes())
}

/// FNV-1a of some bytes: what an adapter names a picture it fetched itself by, so a changed
/// picture is a new id.
pub fn fnv_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ *byte as u64).wrapping_mul(0x0100_0000_01b3))
}

/// JPEG, PNG, WebP or GIF, by their first bytes: a picture an adapter fetched itself is kept
/// only if it is one.
pub fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"\x89PNG")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
        || bytes.starts_with(b"GIF8")
}

/// A file's name on disk: FNV-1a of its id, so any id is a safe name of one length.
fn name_of(id: &str) -> String {
    format!("{:016x}", fnv(id))
}

/// Where a file is kept once it is on disk.
pub fn path_of(media: &Path, account: &AccountKey, id: &str) -> PathBuf {
    dir_under(media, account).join(name_of(id))
}

/// Where the cache keeps what it fetched from `url`. Another size of the same picture is
/// another address and so another path: a shell that holds the smaller one decoded can tell
/// that what landed is new.
fn path_from(media: &Path, account: &AccountKey, id: &str, url: &str) -> PathBuf {
    dir_for(media, account, id).join(format!("{}-{:08x}", name_of(id), fnv(url) as u32))
}

type FileKey = (AccountKey, String);

struct Job {
    file: FileKey,
    /// The account's sign-out count when this was asked for.
    epoch: u64,
    /// The picker session's generation when this was asked for. 0 for anything that is not a
    /// picker's preview; a close ends exactly the generations it closed.
    picker_generation: u64,
    adapter: Option<Sender<Command>>,
    /// Asked for as the picture of a row on screen: it waits while that row is scrolled away.
    row: bool,
    /// When it was asked for.
    at: Instant,
}

/// What is on screen, as files: worked out once per `Watching`.
#[derive(Default)]
struct Screen {
    watching: Arc<Watching>,
    /// The pictures of the rows in `Watching.rows`.
    rows: HashSet<FileKey>,
    /// Pictures on screen for another reason: the people drawn, the open conversation.
    kept: HashSet<FileKey>,
}

impl Screen {
    /// A row's picture that is not on screen now, while the shell says what is.
    fn scrolled_away(&self, file: &FileKey) -> bool {
        !self.watching.rows.is_empty() && !self.rows.contains(file) && !self.kept.contains(file)
    }
}

#[derive(Default)]
struct Queue {
    /// False until the directory has been checked against the store at start.
    ready: bool,
    /// Newest last. Workers take from the end.
    waiting: Vec<Job>,
    fetching: Vec<FileKey>,
    asked: HashMap<FileKey, Instant>,
    /// Where each file fetched in this run was put.
    landed: HashMap<FileKey, PathBuf>,
    /// How many times each account has been signed out since start.
    epochs: HashMap<AccountKey, u64>,
    /// Rows' pictures asked for and since scrolled away, newest last.
    parked: Vec<Job>,
    /// Accounts whose picker is open, with when it last asked for a preview and the picker
    /// session's generation: a close ends exactly the generations it closed.
    picked: HashMap<AccountKey, Picker>,
    /// The highest picker generation each account's sweep has closed.
    picker_closed: HashMap<AccountKey, u64>,
    /// Files whose last fetch failed for a moment's trouble (`fetch::passing`), which are not
    /// fetched again until their rest is over. Never in the store, so a start forgets them.
    resting: HashMap<FileKey, Rest>,
}

/// A file resting after a failure that was the line's, not its own.
struct Rest {
    until: Instant,
    /// Failures in a row, for how long the next rest is.
    tries: u32,
    why: String,
}

/// How long a file rests after its `tries`th failure in a row.
fn rest_for(tries: u32) -> Duration {
    RETRY_FIRST.saturating_mul(1 << tries.saturating_sub(1).min(16)).min(RETRY_MOST)
}

/// A picker session: the ask that opened it, and the generation its close will end.
#[derive(Clone, Copy)]
struct Picker {
    asked: Instant,
    generation: u64,
}

struct Cache {
    hub: Arc<Hub>,
    dir: PathBuf,
    /// Bytes on disk in all: Settings › Storage (D2), [`CACHE_BYTES`] by default.
    /// `TINYCLIENT_MEDIA_CAP` replaces it in a scratch directory, and then the setting does not.
    cap: AtomicU64,
    cap_fixed: bool,
    /// `TINYCLIENT_MEDIA_ON_SCREEN`, in seconds, replaces [`ON_SCREEN`] in a scratch directory.
    on_screen: Duration,
    /// `TINYCLIENT_PICK_IDLE`, in seconds, replaces [`PICK_IDLE`] in a scratch directory.
    pick_idle: Duration,
    hosts: fetch::Hosts,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Wakes the thread that deletes a closed picker's files.
    picks: Condvar,
    screen: Mutex<Arc<Screen>>,
    evicting: Mutex<()>,
}

pub struct Blobs {
    cache: Arc<Cache>,
}

/// A test's override. Read only in a scratch directory, like the sessions in `session::load`.
fn scratch(name: &str) -> Option<String> {
    if session::enabled() {
        return None;
    }
    std::env::var(name).ok()
}

impl Blobs {
    /// `dir` is the `media` directory under the support directory.
    pub fn new(hub: Arc<Hub>, dir: PathBuf) -> Blobs {
        // `TINYCLIENT_MEDIA_HOSTS`: hosts a test serves files from, separated by commas.
        let mut local: Vec<(String, fetch::Trust)> = scratch("TINYCLIENT_MEDIA_HOSTS")
            .map(|hosts| hosts.split(',').map(|host| (host.to_owned(), fetch::Trust::Open)).collect())
            .unwrap_or_default();
        // The demo's files come from its own server on localhost.
        if crate::demo::seeded() {
            local.push(("127.0.0.1".to_owned(), fetch::Trust::Open));
        }
        let number = |name: &str| scratch(name).and_then(|value| value.parse::<u64>().ok());
        let cache = Arc::new(Cache {
            hub: hub.clone(),
            dir,
            cap: AtomicU64::new(number("TINYCLIENT_MEDIA_CAP").unwrap_or_else(|| cap_of(&hub))),
            cap_fixed: number("TINYCLIENT_MEDIA_CAP").is_some(),
            on_screen: number("TINYCLIENT_MEDIA_ON_SCREEN").map_or(ON_SCREEN, Duration::from_secs),
            pick_idle: number("TINYCLIENT_PICK_IDLE").map_or(PICK_IDLE, Duration::from_secs),
            hosts: fetch::Hosts { local },
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            picks: Condvar::new(),
            screen: Mutex::default(),
            evicting: Mutex::new(()),
        });
        type Helper = fn(&Cache);
        let helpers: [(&str, Helper); 2] = [("media-pick", Cache::sweep_picks), ("media-own", Cache::own_pictures)];
        for (name, helper) in helpers {
            let cache = cache.clone();
            let spawned = std::thread::Builder::new().name(name.into()).stack_size(256 * 1024).spawn(move || helper(&cache));
            if let Err(err) = spawned {
                tracing::warn!("chatd: media: {err}");
            }
        }
        for worker in 0..IN_FLIGHT {
            let cache = cache.clone();
            // The first worker checks the directory before either fetches anything, so a file
            // on its way is never mistaken for one nobody knows.
            let spawned = std::thread::Builder::new().name("media".into()).spawn(move || {
                if worker == 0 {
                    cache.reconcile();
                    cache.evict();
                    crate::hub::lock(&cache.queue).ready = true;
                    cache.wake.notify_all();
                }
                cache.work(worker == 0);
            });
            if let Err(err) = spawned {
                tracing::warn!("chatd: media: {err}");
            }
        }
        Blobs { cache }
    }

    /// Where an account's files go.
    pub fn dir_of(&self, account: &AccountKey) -> PathBuf {
        dir_under(&self.cache.dir, account)
    }

    /// The shell has these files on screen. Answers at once with what is known, paths included
    /// for those on disk, and marks them used. Ids nobody registered are left out. A file that
    /// failed is answered with why and left alone. The rest are queued; each lands, or fails,
    /// as a `Change::Media`.
    ///
    /// `adapter` is the account's adapter, for `Command::Download`; `None` when the account is
    /// not connected, in which case only files that need no session can be fetched.
    pub fn request(
        &self,
        account: &AccountKey,
        ids: &[String],
        adapter: Option<Sender<Command>>,
    ) -> rusqlite::Result<Vec<MediaFile>> {
        self.cache.request(account, ids, adapter)
    }

    /// The user asked for these again (`Fetch` with `retry`): whatever rest they were taking
    /// after a failure of the line is over too.
    pub fn retried(&self, account: &AccountKey, ids: &[String]) {
        let mut queue = crate::hub::lock(&self.cache.queue);
        for id in ids {
            queue.resting.remove(&(account.clone(), id.clone()));
        }
    }

    /// The picker closed: its previews' files go now, and whatever of them is still waiting is
    /// not fetched.
    // CONTRACT: nothing in the protocol says the picker closed, so the server cannot call this
    // yet; until it can (a `Request::PickerClosed { account }`, or `Watching.picker`), a picker
    // counts as closed after `PICK_IDLE` with no `Fetch` of a preview.
    pub fn picker_closed(&self, account: &AccountKey) {
        self.cache.close_picker(account, false);
    }

    /// Brings the cache back under its cap. Runs after a fetch lands and at start.
    pub fn evict(&self) {
        self.cache.evict();
    }

    /// The cap setting changed: takes it up, and brings the cache under it off this thread.
    pub fn cap_changed(&self) {
        if self.cache.cap_fixed {
            return;
        }
        self.cache.cap.store(cap_of(&self.cache.hub), Ordering::Relaxed);
        let cache = self.cache.clone();
        let spawned = std::thread::Builder::new().name("media-evict".into()).stack_size(256 * 1024).spawn(move || cache.evict());
        if let Err(err) = spawned {
            tracing::warn!("chatd: media: {err}");
        }
    }

    /// Clear (D3): every cached file goes, with whatever is on its way. The store's rows are
    /// `Store::clear_cache`'s, which runs after.
    pub fn clear(&self) {
        let _one = crate::hub::lock(&self.cache.evicting);
        {
            let mut queue = crate::hub::lock(&self.cache.queue);
            for epoch in queue.epochs.values_mut() {
                *epoch += 1;
            }
            let queued = queue.waiting.iter().chain(queue.parked.iter()).map(|job| job.file.0.clone());
            let accounts: Vec<AccountKey> = queued.chain(queue.fetching.iter().map(|file| file.0.clone())).collect();
            for account in accounts {
                *queue.epochs.entry(account).or_default() += 1;
            }
            queue.waiting.clear();
            queue.parked.clear();
            queue.asked.clear();
            queue.landed.clear();
            queue.resting.clear();
        }
        if let Ok(networks) = std::fs::read_dir(&self.cache.dir) {
            for network in networks.flatten() {
                let _ = std::fs::remove_dir_all(network.path());
            }
        }
    }

    /// Bytes of cached files on disk, as the store counts them.
    pub fn bytes(&self) -> u64 {
        self.cache.hub.store().media_bytes().unwrap_or(0)
    }

    /// Sign-out: every file of the account goes, and whatever is on its way is dropped. The
    /// store's rows go with `Store::forget`.
    pub fn forget(&self, account: &AccountKey) {
        {
            let mut queue = crate::hub::lock(&self.cache.queue);
            *queue.epochs.entry(account.clone()).or_default() += 1;
            queue.waiting.retain(|job| job.file.0 != *account);
            queue.parked.retain(|job| job.file.0 != *account);
            queue.picked.remove(account);
            queue.asked.retain(|(of, _), _| of != account);
            queue.landed.retain(|(of, _), _| of != account);
            queue.resting.retain(|(of, _), _| of != account);
        }
        let _ = std::fs::remove_dir_all(self.dir_of(account));
        let _ = std::fs::remove_dir_all(pick_dir(&self.cache.dir, account));
    }
}

impl Cache {
    /// Tells the shell a file landed (`path` set) or will not (`failed` says why).
    fn announce(&self, account: &AccountKey, file: MediaFile) {
        self.hub.changed(Change::Media {
            account: account.clone(),
            file,
        });
    }

    /// [`Blobs::request`].
    fn request(&self, account: &AccountKey, ids: &[String], adapter: Option<Sender<Command>>) -> rusqlite::Result<Vec<MediaFile>> {
        let mut files: Vec<MediaFile> = {
            let mut store = self.hub.store();
            store.media_used(account, ids, now())?;
            let mut files = Vec::with_capacity(ids.len());
            for (mut file, _) in store.media(account, ids)? {
                // Something else deleted it: it is simply not fetched yet.
                if file.path.as_ref().is_some_and(|path| !Path::new(path).exists()) {
                    store.media_evicted(account, &file.id)?;
                    file.path = None;
                }
                files.push(file);
            }
            files
        };
        let screen = self.screen();
        let mut dropped = Vec::new();
        let mut picking = false;
        {
            let mut queue = crate::hub::lock(&self.queue);
            let at = Instant::now();
            queue.asked.retain(|_, asked| at.duration_since(*asked) < self.on_screen);
            let epoch = queue.epochs.get(account).copied().unwrap_or(0);
            for file in &mut files {
                let key = (account.clone(), file.id.clone());
                queue.asked.insert(key.clone(), at);
                // The picker asking for a preview is the picker being open. Its session's
                // generation stands above whatever a sweep has closed, so its jobs land while
                // a job of the closed session is dropped.
                let mut picker_generation = 0;
                if is_pick(&file.id) {
                    picker_generation = next_generation(
                        queue.picker_closed.get(account).copied().unwrap_or(0),
                        queue.picked.get(account).map(|picker| picker.generation),
                    );
                    queue.picked.insert(account.clone(), Picker { asked: at, generation: picker_generation });
                    picking = true;
                }
                // A failure stands until `Fetch` says `retry` (the server clears it before
                // this) or the adapter registers a fresh address.
                if file.path.is_some() || file.failed.is_some() || queue.fetching.contains(&key) {
                    continue;
                }
                // A failure of the line rests a while, and is answered with why until then.
                if let Some(rest) = queue.resting.get(&key).filter(|rest| rest.until > at) {
                    file.failed = Some(rest.why.clone());
                    continue;
                }
                // Asked for again while waiting: it goes back to the front.
                queue.waiting.retain(|job| job.file != key);
                queue.parked.retain(|job| job.file != key);
                queue.waiting.push(Job {
                    at,
                    row: screen.rows.contains(&key),
                    file: key,
                    epoch,
                    picker_generation,
                    adapter: adapter.clone(),
                });
                if queue.waiting.len() > WAITING {
                    dropped.push(queue.waiting.remove(0).file);
                }
            }
        }
        self.wake.notify_all();
        if picking {
            self.picks.notify_all();
        }
        // Whoever asked for what gave way is told it did not arrive, so nothing waits on it.
        for (account, id) in dropped {
            let known = self.hub.store().media(&account, &[id])?;
            for (file, _) in known {
                self.announce(&account, file);
            }
        }
        Ok(files)
    }

    /// What is on screen now, as files. Worked out again only when `Watching` changed; then the
    /// rows' pictures that were waiting for their row to come back go back in line.
    fn screen(&self) -> Arc<Screen> {
        let watching = self.hub.watching();
        {
            let held = crate::hub::lock(&self.screen);
            if Arc::ptr_eq(&held.watching, &watching) {
                return held.clone();
            }
        }
        let mut screen = Screen {
            watching: watching.clone(),
            ..Screen::default()
        };
        {
            let store = self.hub.store();
            let avatar_of = |key: &protocol::Key| store.conversation(key).ok().flatten().and_then(|row| row.avatar).map(|file| (key.account(), file.id));
            screen.rows.extend(watching.rows.iter().filter_map(avatar_of));
            screen.kept.extend(watching.conversation.iter().filter_map(avatar_of));
            let person = |key: &protocol::Key| store.person(key).ok().flatten().and_then(|person| person.avatar).map(|file| (key.account(), file.id));
            screen.kept.extend(watching.people.iter().filter_map(person));
        }
        let screen = Arc::new(screen);
        *crate::hub::lock(&self.screen) = screen.clone();
        let back = {
            let mut queue = crate::hub::lock(&self.queue);
            let (back, still): (Vec<Job>, Vec<Job>) = std::mem::take(&mut queue.parked).into_iter().partition(|job| !screen.scrolled_away(&job.file));
            queue.parked = still;
            let any = !back.is_empty();
            queue.waiting.extend(back);
            any
        };
        if back {
            self.wake.notify_all();
        }
        screen
    }

    /// Deletes the files of each picker that has closed. Sleeps while no picker is open.
    fn sweep_picks(&self) {
        let mut queue = crate::hub::lock(&self.queue);
        loop {
            let at = Instant::now();
            let closed = stale(&queue.picked, at, self.pick_idle);
            if !closed.is_empty() {
                drop(queue);
                for account in &closed {
                    self.close_picker(account, true);
                }
                queue = crate::hub::lock(&self.queue);
                continue;
            }
            let next = queue
                .picked
                .values()
                .map(|picker| self.pick_idle.saturating_sub(at.duration_since(picker.asked)))
                .min();
            queue = match next {
                Some(wait) => self.picks.wait_timeout(queue, wait).map_or_else(|err| err.into_inner().0, |(queue, _)| queue),
                None => self.picks.wait(queue).unwrap_or_else(std::sync::PoisonError::into_inner),
            };
        }
    }

    /// A picker closed: its previews go, on disk and in the store, and none waits to be
    /// fetched. The sweeper asks `only_if_idle`: an ask that re-registered the picker while
    /// the sweep was waking opened the next session, which keeps its registration, its jobs,
    /// and its files.
    fn close_picker(&self, account: &AccountKey, only_if_idle: bool) {
        {
            let mut queue = crate::hub::lock(&self.queue);
            if only_if_idle && !queue.picked.get(account).is_none_or(|picker| picker.asked.elapsed() >= self.pick_idle) {
                return;
            }
            // The close ends this session's generation: a job of it is dropped unless a new
            // session reopens the picker, narrowing the window against the directory removal
            // below.
            if let Some(generation) = queue.picked.get(account).map(|picker| picker.generation) {
                queue.picker_closed.insert(account.clone(), generation);
            }
            queue.picked.remove(account);
            let gone = |file: &FileKey| file.0 == *account && is_pick(&file.1);
            queue.waiting.retain(|job| !gone(&job.file));
            queue.parked.retain(|job| !gone(&job.file));
            queue.landed.retain(|file, _| !gone(file));
        }
        let dir = pick_dir(&self.dir, account);
        // Read first: the store is locked again for each row.
        let rows = self.hub.store().media_on_disk(Some(account), u32::MAX).unwrap_or_default();
        for row in rows.iter().filter(|row| is_pick(&row.id) || Path::new(&row.path).starts_with(&dir)) {
            let _ = self.hub.store().media_evicted(account, &row.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
        // The network's directory of pickers goes too once no account's is left.
        let _ = std::fs::remove_dir(dir.parent().unwrap_or(&dir));
    }

    /// True when this picker generation has been closed and no newer session is open.
    fn closed_since(&self, account: &AccountKey, generation: u64) -> bool {
        let queue = crate::hub::lock(&self.queue);
        let closed = queue.picker_closed.get(account).copied().unwrap_or(0);
        generation <= closed && !queue.picked.contains_key(account)
    }

    /// Fetches each account's own picture (the rail's) once the link is up, and on each connect
    /// if it is not on disk. Not while the link is still down: the adapter records who we are as
    /// it connects and can replace the id the store already had. Looks at the links every
    /// [`OWN_EVERY`] (one lock); the store only while an account that just connected has not had
    /// its picture asked for, for at most [`OWN_FOR`], since the adapter records us a little after.
    fn own_pictures(&self) {
        struct Own {
            connected: bool,
            /// Until when to look for the picture, while it has not been asked for.
            until: Option<Instant>,
        }
        let mut seen: HashMap<AccountKey, Own> = HashMap::new();
        loop {
            std::thread::sleep(OWN_EVERY);
            let links = self.hub.links();
            seen.retain(|account, _| links.iter().any(|linked| linked.account == *account));
            let at = Instant::now();
            for linked in &links {
                let connected = linked.link == Link::Connected;
                // New here: signed in, or chatd started with it.
                let own = seen.entry(linked.account.clone()).or_insert(Own { connected, until: Some(at + OWN_FOR) });
                if connected && !own.connected {
                    own.until = Some(at + OWN_FOR);
                    // What failed while the line was down is worth asking for at once.
                    crate::hub::lock(&self.queue).resting.retain(|(of, _), _| *of != linked.account);
                }
                own.connected = connected;
                if own.until.is_some_and(|until| until < at) {
                    own.until = None;
                }
            }
            if seen.values().all(|own| own.until.is_none()) {
                continue;
            }
            let Ok(accounts) = self.hub.store().accounts() else {
                continue;
            };
            for (account, own) in seen.iter_mut().filter(|(_, own)| own.until.is_some()) {
                // Offline, the store can still hold the picture from the last session, or from a
                // test that seeded one. The adapter replaces that id as it connects (Discord's
                // READY does). Fetching now takes the stale picture, and the connect that follows
                // takes the real one: two downloads of "the" picture. Wait until the link is up,
                // which is also when that id is the one the rail will show.
                if !own.connected {
                    continue;
                }
                let Some(avatar) = accounts.iter().find(|row| row.key == *account).and_then(|row| row.avatar.clone()) else {
                    continue;
                };
                own.until = None;
                if avatar.path.as_ref().is_some_and(|path| Path::new(path).exists()) {
                    continue;
                }
                // CONTRACT: the server holds the adapters, so this thread asks without one: a
                // picture behind the session (Teams, Telegram) waits for the shell's `Fetch`,
                // which the server sends with the adapter. `Blobs::new` taking a way to reach
                // the adapters would let it come here too.
                let url = self.hub.store().media(account, std::slice::from_ref(&avatar.id)).ok().and_then(|mut known| known.pop()).map(|(_, url)| url);
                if url.is_none_or(|url| self.hosts.trust(account.network, &url) != Some(fetch::Trust::Open)) {
                    continue;
                }
                if let Err(err) = self.request(account, &[avatar.id], None) {
                    tracing::warn!("chatd: {}: own picture: {err}", account.network.label());
                }
            }
        }
    }

    /// Makes the directory and the store agree, once, at start. A file no row points to is
    /// removed, parts of interrupted downloads included; a row whose file is gone loses its path.
    fn reconcile(&self) {
        match self.hub.store().media_forgive(fetch::passing) {
            Ok(0) => {}
            Ok(forgiven) => tracing::warn!("chatd: media: {forgiven} files that failed for a moment's trouble will be fetched again"),
            Err(err) => tracing::warn!("chatd: media: {err}"),
        }
        for network in Network::ALL {
            let Ok(accounts) = std::fs::read_dir(self.dir.join(network.slug())) else {
                continue;
            };
            for entry in accounts.flatten() {
                // No picker is open at start: every preview from before goes.
                if entry.file_name() == "pick" {
                    let _ = std::fs::remove_dir_all(entry.path());
                    continue;
                }
                let account = AccountKey {
                    network,
                    account: entry.file_name().to_string_lossy().into_owned(),
                };
                let Ok(rows) = self.hub.store().media_on_disk(Some(&account), u32::MAX) else {
                    continue;
                };
                let known: HashSet<&std::ffi::OsStr> = rows.iter().filter_map(|row| Path::new(&row.path).file_name()).collect();
                let Ok(files) = std::fs::read_dir(entry.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    if !known.contains(file.file_name().as_os_str()) {
                        let _ = std::fs::remove_file(file.path());
                    }
                }
                // Only an empty directory goes: an account with nothing cached.
                let _ = std::fs::remove_dir(entry.path());
            }
        }
        let Ok(rows) = self.hub.store().media_on_disk(None, u32::MAX) else {
            return;
        };
        for row in rows.iter().filter(|row| !Path::new(&row.path).exists()) {
            let _ = self.hub.store().media_evicted(&row.account, &row.id);
        }
    }

    /// Deletes least recently used files until the cache is under its cap. What was asked for
    /// in the last minute stays, even if that leaves the cache over for a while.
    fn evict(&self) {
        // Two workers landing files at once need only one of them to do this.
        let Ok(_one) = self.evicting.try_lock() else {
            return;
        };
        let mut batch = 64;
        loop {
            let (mut total, oldest) = {
                let store = self.hub.store();
                match (store.media_bytes(), store.media_on_disk(None, batch)) {
                    (Ok(total), Ok(oldest)) => (total, oldest),
                    _ => return,
                }
            };
            let cap = self.cap.load(Ordering::Relaxed);
            if total <= cap {
                return;
            }
            let on_screen: HashSet<FileKey> = {
                let queue = crate::hub::lock(&self.queue);
                let recent = queue.asked.iter().filter(|(_, asked)| asked.elapsed() < self.on_screen);
                recent.map(|(key, _)| key.clone()).collect()
            };
            let listed = oldest.len();
            let mut freed = false;
            for file in oldest {
                if total <= cap {
                    return;
                }
                let key = (file.account, file.id);
                if on_screen.contains(&key) {
                    continue;
                }
                // Only what this cache put there is its to delete.
                if Path::new(&file.path).starts_with(&self.dir) {
                    let _ = std::fs::remove_file(&file.path);
                }
                if self.hub.store().media_evicted(&key.0, &key.1).is_err() {
                    return;
                }
                total = total.saturating_sub(file.bytes);
                freed = true;
            }
            // Everything listed was on screen: look further, if there is further to look.
            if !freed {
                if listed < batch as usize {
                    return;
                }
                batch = batch.saturating_mul(4);
            }
        }
    }

    /// One worker: takes the newest request, fetches it, and says how it went. The `first`
    /// also looks at the screen while rows' pictures wait for their rows.
    fn work(&self, first: bool) {
        let agent = fetch::agent();
        let mut buffer = vec![0u8; fetch::BUFFER];
        loop {
            let job = {
                let mut queue = crate::hub::lock(&self.queue);
                loop {
                    let next = if queue.ready { queue.waiting.pop() } else { None };
                    match next {
                        Some(job) => {
                            queue.fetching.push(job.file.clone());
                            break job;
                        }
                        None if first && !queue.parked.is_empty() => {
                            queue.parked.retain(|job| job.at.elapsed() < PARKED_FOR);
                            let (waited, _) = self.wake.wait_timeout(queue, PARKED_LOOK).unwrap_or_else(std::sync::PoisonError::into_inner);
                            drop(waited);
                            // Rows that came back put their pictures in line.
                            self.screen();
                            queue = crate::hub::lock(&self.queue);
                        }
                        None => queue = self.wake.wait(queue).unwrap_or_else(std::sync::PoisonError::into_inner),
                    }
                }
            };
            // A row's picture whose row scrolled away waits for it to come back.
            if job.row && self.screen().scrolled_away(&job.file) {
                let mut queue = crate::hub::lock(&self.queue);
                queue.fetching.retain(|file| file != &job.file);
                queue.parked.push(job);
                if queue.parked.len() > WAITING {
                    queue.parked.remove(0);
                }
                continue;
            }
            let outcome = self.fetch(&agent, &job, &mut buffer);
            let (account, id) = &job.file;
            crate::hub::lock(&self.queue).fetching.retain(|file| file != &job.file);
            match outcome {
                Some(Ok(file)) => {
                    crate::hub::lock(&self.queue).resting.remove(&job.file);
                    self.announce(account, file);
                    self.evict();
                }
                Some(Err((mut file, reason))) if fetch::passing(&reason) => {
                    tracing::warn!("chatd: {}: media {id}: {}", account.network.label(), crate::adapters::net::redact(&reason));
                    // Not recorded: it rests, and is fetched again when asked for after that.
                    self.rest(&job.file, &reason);
                    file.failed = Some(reason);
                    self.announce(account, file);
                }
                Some(Err((mut file, reason))) => {
                    tracing::warn!("chatd: {}: media {id}: {}", account.network.label(), crate::adapters::net::redact(&reason));
                    crate::hub::lock(&self.queue).resting.remove(&job.file);
                    // Recorded, so asking again answers with the reason and fetches nothing.
                    match self.hub.store().media_failed(account, id, &reason) {
                        Ok(Some(recorded)) => file = recorded,
                        Ok(None) => continue,
                        Err(_) => file.failed = Some(reason),
                    }
                    self.announce(account, file);
                }
                // The account signed out, or the file was forgotten: nobody is waiting.
                None => {}
            }
        }
    }

    /// A fetch failed for a moment's trouble: the file rests, longer each time in a row.
    fn rest(&self, file: &FileKey, why: &str) {
        let mut queue = crate::hub::lock(&self.queue);
        let at = Instant::now();
        if queue.resting.len() >= REMEMBERED && !queue.resting.contains_key(file) {
            queue.resting.retain(|_, rest| rest.until > at);
            if queue.resting.len() >= REMEMBERED {
                queue.resting.clear();
            }
        }
        let tries = queue.resting.get(file).map_or(0, |rest| rest.tries) + 1;
        queue.resting.insert(file.clone(), Rest { until: at + rest_for(tries), tries, why: why.to_owned() });
    }

    fn signed_out_since(&self, job: &Job) -> bool {
        let queue = crate::hub::lock(&self.queue);
        queue.epochs.get(&job.file.0).copied().unwrap_or(0) != job.epoch
    }

    /// Up to [`RENEWED_TOGETHER`] other files of the account that are waiting their turn, as
    /// `(id, address)`: when one address has to be renewed, the adapter is told of these too
    /// and renews those that ran out in the same request.
    fn waiting_with(&self, job: &Job) -> Vec<(String, String)> {
        let ids: Vec<String> = {
            let queue = crate::hub::lock(&self.queue);
            let same = queue.waiting.iter().rev().filter(|other| other.file.0 == job.file.0);
            same.take(RENEWED_TOGETHER - 1).map(|other| other.file.1.clone()).collect()
        };
        let known = self.hub.store().media(&job.file.0, &ids).unwrap_or_default();
        known.into_iter().map(|(file, url)| (file.id, url)).collect()
    }

    /// Fetches one file. `Ok` carries it with its path; `Err` carries it without one and why.
    fn fetch(&self, agent: &ureq::Agent, job: &Job, buffer: &mut [u8]) -> Option<Result<MediaFile, (MediaFile, String)>> {
        let (account, id) = &job.file;
        let failed = |file: &MediaFile, why: String| Some(Err((file.clone(), why)));
        let dir = dir_for(&self.dir, account, id);
        let part = dir.join(format!(".{}.part", name_of(id)));
        // Twice at most: a file the shell wanted larger while the smaller one was arriving is
        // fetched again from where the row points now.
        for last in [false, true] {
            // Read the row now, not when it was queued: the adapter may have registered a fresh
            // address since, and the account may be gone.
            let (file, url) = self.hub.store().media(account, std::slice::from_ref(id)).ok()?.pop()?;
            if self.signed_out_since(job) {
                return None;
            }
            // A job of a picker session the sweep closed (with no newer session open): its
            // files went with the close, and the bytes are not fetched only to be thrown away.
            if is_pick(id) && self.closed_since(account, job.picker_generation) {
                return None;
            }
            if file.path.is_some() {
                return Some(Ok(file));
            }
            if let Err(err) = protocol::private::dir(&dir) {
                return failed(&file, format!("The cache directory could not be made: {err}."));
            }
            let want = fetch::Want {
                network: account.network,
                file: &file,
                url: &url,
                adapter: job.adapter.as_ref(),
                part: &part,
                cap: fetch::cap(&file, self.cap.load(Ordering::Relaxed)),
                also: &|| self.waiting_with(job),
            };
            let (bytes, from) = match fetch::download(&self.hosts, agent, &want, buffer) {
                Ok(fetched) => fetched,
                Err(why) => {
                    if is_pick(id) && self.closed_since(account, job.picker_generation) {
                        return None;
                    }
                    if is_pick(id) && !last && !dir.exists() {
                        continue;
                    }
                    return failed(&file, why);
                }
            };
            if self.signed_out_since(job) || (is_pick(id) && self.closed_since(account, job.picker_generation)) {
                let _ = std::fs::remove_file(&part);
                return None;
            }
            // The row may name another size by now. A renewed address for the same picture
            // (`from`, which the adapter recorded) is not that.
            let now_at = self.hub.store().media(account, std::slice::from_ref(id)).ok()?.pop()?.1;
            if now_at != url && now_at != from && !last {
                let _ = std::fs::remove_file(&part);
                continue;
            }
            let path = path_from(&self.dir, account, id, &now_at);
            if let Err(err) = std::fs::rename(&part, &path) {
                let _ = std::fs::remove_file(&part);
                // The picker closed and took its directory while this arrived: nobody wants it.
                if is_pick(id) && self.closed_since(account, job.picker_generation) {
                    return None;
                }
                // A picker reopened as the sweep took its directory: the second pass makes
                // the directory again and fetches once more.
                if is_pick(id) && !last && err.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return failed(&file, format!("The file could not be kept: {err}."));
            }
            let landed = self.hub.store().media_landed(account, id, &path.to_string_lossy(), bytes, now());
            return match landed {
                Ok(Some(file)) => {
                    self.replaced(job, path);
                    Some(Ok(file))
                }
                // Forgotten while it was arriving.
                Ok(None) => {
                    let _ = std::fs::remove_file(&path);
                    None
                }
                Err(err) => {
                    let _ = std::fs::remove_file(&path);
                    failed(&file, format!("The file could not be recorded: {err}."))
                }
            };
        }
        None
    }

    /// Remembers where a file landed and removes the smaller size it replaces.
    fn replaced(&self, job: &Job, path: PathBuf) {
        let mut queue = crate::hub::lock(&self.queue);
        if queue.landed.len() >= REMEMBERED {
            queue.landed.clear();
        }
        let before = queue.landed.insert(job.file.clone(), path.clone());
        drop(queue);
        if let Some(before) = before.filter(|before| *before != path) {
            let _ = std::fs::remove_file(before);
        }
    }
}

/// The generation the picker session after this ask stands at: one above whatever a sweep has
/// closed, and above whatever the last ask opened. A job of the closed generation is below
/// every session that follows, and is dropped before its bytes are kept.
fn next_generation(closed: u64, open: Option<u64>) -> u64 {
    closed.max(open.unwrap_or(0)) + 1
}

/// The pickers whose idle ran out: the accounts whose close ends their generation.
fn stale(picked: &HashMap<AccountKey, Picker>, at: Instant, idle: Duration) -> Vec<AccountKey> {
    picked
        .iter()
        .filter(|(_, picker)| at.duration_since(picker.asked) >= idle)
        .map(|(account, _)| account.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_of_the_line_rests_longer_each_time_up_to_a_limit() {
        assert_eq!(rest_for(1), RETRY_FIRST);
        assert_eq!(rest_for(2), RETRY_FIRST * 2);
        assert_eq!(rest_for(3), RETRY_FIRST * 4);
        assert_eq!(rest_for(10), RETRY_MOST);
        assert_eq!(rest_for(u32::MAX), RETRY_MOST);
    }

    #[test]
    fn a_close_ends_one_picker_generation_and_an_ask_opens_the_next() {
        // The first session stands above no close at all.
        assert_eq!(next_generation(0, None), 1);
        // An ask while the sweep is closing generation 1 opens generation 2, whose jobs land
        // where the close's removals cannot reach. A job of the closed generation stands at 1,
        // meets `picker_closed` = 1, and is dropped before its bytes are kept.
        assert_eq!(next_generation(1, Some(1)), 2);
        assert!(1 < next_generation(1, Some(1)));
    }

    #[test]
    fn the_sweep_closes_only_what_stood_idle_and_a_reopened_picker_is_never_stale() {
        let account = AccountKey { network: Network::Discord, account: "1".into() };
        let at = Instant::now();
        let idle = Duration::from_secs(2);
        let mut picked = HashMap::new();
        // Open long enough: the sweep closes it.
        picked.insert(account.clone(), Picker { asked: at - Duration::from_secs(3), generation: 1 });
        assert_eq!(stale(&picked, at, idle), std::slice::from_ref(&account));
        // Re-asked a moment ago — the next session's generation: never stale, whatever the
        // generation's number.
        picked.insert(account.clone(), Picker { asked: at, generation: next_generation(1, Some(1)) });
        assert!(stale(&picked, at, idle).is_empty());
        // With no picker open, nothing is closed.
        picked.clear();
        assert!(stale(&picked, at, idle).is_empty());
    }
}
