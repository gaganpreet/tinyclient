//! A fake chat.google.com on 127.0.0.1, for `tests/googlechat.rs`.
//!
//! One HTTP/1.1 server stands in for every path the adapter uses (design-v2 §6.2): the bootstrap
//! page `GET /`, the RPCs `POST /u/0/api/<method>?c=<n>`, and the realtime service under
//! `/punctual/prod-04-us/`: `v1/chooseServer`, `v1/refreshCreds`, and on `multi-watch/channel`
//! the init POST, the long-poll GET and the forward POST. `TINYCLIENT_GOOGLECHAT_API` points the
//! adapter at it.
//!
//! The shapes follow our own capture of the web client (research/live-findings.md, V1-V16).
//! Every value is invented: the people, spaces, ids, times, tokens and cookies. The fixtures
//! README says which file is which. Where the capture did not show a shape (the body of a lost
//! session, a refused chooseServer, a noop), the fake's choice is marked "[U]" and is kept in
//! one function, so the glue step can change it in one place.
//!
//! The fake records every request it is sent, and a test steers it: what page `GET /` shows,
//! one-off replies for an RPC, cookies to set, events to push on the long poll, a session to
//! lose. It reaches nothing outside the machine.

#![allow(dead_code, reason = "each test file uses a different part of the fake")]

use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// The invented account. Ids have the captured lengths: a 21-digit account id, 10-character
// conversation ids, 11-character message ids.

/// Our own account id (`S06Grb`): Sam Example.
pub const ME: &str = "100000000000000000001";
pub const ME_NAME: &str = "Sam Example";
pub const ME_EMAIL: &str = "sam@example.invalid";
pub const ADA: &str = "100000000000000000002";
pub const BO: &str = "100000000000000000003";
/// A space, all read.
pub const FERNHILL: &str = "AAAAfake01";
/// A space with 2 unread.
pub const ORCHARD: &str = "AAAAfake02";
/// A direct message with Ada Example, 1 unread.
pub const DM_ADA: &str = "AAAAfakeD1";
/// A direct message with Bo Example that the user hid (read state field 9 set).
pub const HIDDEN: &str = "AAAAfakeH1";
/// A space the user is not in (read state field 16 = 1, an invented value other than 2).
pub const OUTSIDE: &str = "AAAAfakeN1";
/// Every conversation id the listing holds.
pub const CONVERSATIONS: [&str; 5] = [DM_ADA, ORCHARD, FERNHILL, HIDDEN, OUTSIDE];
/// The times in the fixtures count from here (2026-11-11 09:00 UTC), in microseconds.
pub const T0: i64 = 1_794_387_600_000_000;

/// The realtime registration in `dfe.cr.rr` (`registration.json`).
pub const REGISTRATION: &str = "00000000-0000-4000-8000-00000000fa4e";
pub const HANDLE: &str = "f00df00df00df00df00df00df00df00d";
pub const KEY: &str = "fakeKEY0001";
/// The region in request paths: the record's `prod-dynamite-prod-04-us` less `prod-dynamite-`.
pub const REGION: &str = "prod-04-us";
pub const LOCALE: &str = "en";

/// The cookies the stand-in sign-in prints and the session holds. The names are ones the web
/// client sends to chat.google.com; the values are made up.
pub const COOKIES: [(&str, &str); 12] = [
    ("SID", "fakeSIDcookie0001"),
    ("HSID", "fakeHSID0001"),
    ("SSID", "fakeSSID0001"),
    ("OSID", "fakeOSID0001"),
    ("APISID", "fakeAPISID0001"),
    ("SAPISID", "fakeSAPISID0001"),
    ("COMPASS", "fakeCOMPASS0001"),
    ("__Secure-1PSID", "fake1PSID0001"),
    ("__Secure-1PSIDTS", "fake1PSIDTS0001"),
    ("__Secure-3PSIDTS", "fake3PSIDTS0001"),
    ("SIDCC", "fakeSIDCC0001"),
    ("OTZ", "fakeOTZ0001"),
];

/// The cookies `GET /` must see for the page to be Chat; without them it is the sign-in page.
pub const REQUIRED: [&str; 4] = ["SID", "HSID", "SSID", "OSID"];

/// The XSRF token (`SMqcke`) the n-th bootstrap hands out, from 1. A new page, a new token, so
/// a test sees which one the adapter sent.
pub fn xsrf(n: u32) -> String {
    format!("fakeXSRF{n:04}")
}

/// The 8-character token of each session's `[[null,null,[S8]]]` frame, which `refreshCreds`
/// sends back (live findings 2).
pub const CHANNEL_TOKEN: &str = "fakeS8ab";

/// The `gsessionid` the n-th chooseServer hands out, from 1.
pub fn gsessionid(n: u32) -> String {
    format!("fakeGSESSION{n:04}")
}

/// The channel `SID` the n-th init POST hands out, from 1: 8 characters, as captured.
pub fn sid(n: u32) -> String {
    format!("fakeS{n:03}")
}

/// Every secret value the fake ever hands out or is handed, for "nothing secret in the log".
pub fn secrets() -> Vec<String> {
    let mut all: Vec<String> = COOKIES.iter().map(|(_, value)| value.to_string()).collect();
    for n in 1..=9 {
        all.extend([xsrf(n), gsessionid(n), sid(n)]);
    }
    all.extend([KEY.to_owned(), CHANNEL_TOKEN.to_owned(), "fakeWZ0001".to_owned(), "fake1PSIDTS0002".to_owned(), "fakeSIDCC0002".to_owned(), "fake3PSIDTS0002".to_owned()]);
    all
}

/// The session as design-v2 §3.3 item 9 and `googlechat/session.rs` describe it: the accounts,
/// each with the full cookie map, the browser's user agent and its locale. [U] The field names
/// are the struct's; the glue step fixes the real form if `session.rs` chose another.
pub fn session_json(user_agent: &str) -> String {
    let cookies: BTreeMap<&str, &str> = COOKIES.iter().copied().collect();
    json!({"accounts": [{
        "id": ME, "name": ME_NAME, "email": ME_EMAIL,
        "cookies": cookies, "user_agent": user_agent, "locale": LOCALE,
    }]})
    .to_string()
}

/// What the stand-in sign-in helper prints (design-v2 §3.3 item 11: cookies, user agent, locale).
pub fn helper_output(user_agent: &str) -> String {
    let cookies: BTreeMap<&str, &str> = COOKIES.iter().copied().collect();
    json!({"cookies": cookies, "user_agent": user_agent, "locale": LOCALE}).to_string()
}

pub fn now_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as i64
}

// Requests.

/// One request the fake received.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    /// The path with its escapes read, no query.
    pub path: String,
    pub query: String,
    /// Lowercase names.
    pub headers: HashMap<String, String>,
    pub body: String,
    /// When it came, from the fake's start.
    pub at: Duration,
}

impl Call {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    /// A query parameter, unescaped.
    pub fn param(&self, name: &str) -> Option<String> {
        form(&self.query).remove(name)
    }

    /// The body as a form (`count=1&ofs=0&req0___data__=...`).
    pub fn form(&self) -> HashMap<String, String> {
        form(&self.body)
    }

    /// The body as JSON (an `/api` request is a positional array).
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The RPC's name for `/u/0/api/<method>`.
    pub fn rpc(&self) -> Option<&str> {
        self.path.strip_prefix("/u/0/api/")
    }

    /// The `c` counter of an RPC.
    pub fn counter(&self) -> Option<u32> {
        self.param("c")?.parse().ok()
    }

    /// Field `n` of the request body (field n = element n-1, or a key of a trailing object).
    pub fn field(&self, n: u32) -> Option<Value> {
        field(&self.json(), n).cloned()
    }

    /// The header every call carries: field 1 on `paginated_world`, `heartbeat` and
    /// `list_unsent_messages`, field 100 on the rest (live findings V3).
    pub fn common_fields(&self) -> Option<Value> {
        match self.rpc()? {
            "paginated_world" | "heartbeat" | "list_unsent_messages" => self.field(1),
            _ => self.field(100),
        }
    }

    /// The bare conversation id in a request body's conversation ref, wherever this RPC keeps it.
    pub fn conversation(&self) -> Option<String> {
        let at = match self.rpc()? {
            "list_topics" => 8,
            "create_topic" => 5,
            "mark_group_readstate" | "get_group" | "catch_up_group" => 1,
            _ => return None,
        };
        conversation_id(&self.field(at)?)
    }

    pub fn is_poll(&self) -> bool {
        self.method == "GET" && self.path == channel_path() && self.param("TYPE").as_deref() == Some("xmlhttp")
    }

    pub fn is_init(&self) -> bool {
        self.method == "POST" && self.path == channel_path() && self.param("SID").is_none()
    }

    pub fn is_forward(&self) -> bool {
        self.method == "POST" && self.path == channel_path() && self.param("SID").is_some()
    }

    pub fn is_choose_server(&self) -> bool {
        self.method == "POST" && self.path == choose_server_path()
    }

    pub fn is_refresh_creds(&self) -> bool {
        self.method == "POST" && self.path == format!("/punctual/{REGION}/v1/refreshCreds")
    }

    /// The events watch an init or forward POST adds, as `(id, field 1, field 8, field 9)`, from
    /// its `req<n>___data__` maps (live findings 3, F2).
    pub fn added_watches(&self) -> Vec<(i64, i64, i64, i64)> {
        let form = self.form();
        let mut found = Vec::new();
        for n in 0..8 {
            let Some(map) = form.get(&format!("req{n}___data__")).and_then(|data| serde_json::from_str::<Value>(data).ok()) else { continue };
            let spec = &map[0][0][1];
            if spec.is_array() {
                let number = |at: usize| spec.get(at).and_then(int).unwrap_or(0);
                found.push((map[0][0][0].as_i64().unwrap_or(-1), number(0), number(7), number(8)));
            }
        }
        found
    }

    /// The watch ids a forward POST removes (`[[[n,null,[]]]]`).
    pub fn removed_watches(&self) -> Vec<i64> {
        let form = self.form();
        (0..8)
            .filter_map(|n| form.get(&format!("req{n}___data__")).and_then(|data| serde_json::from_str::<Value>(data).ok()))
            .filter(|map| map[0][0][1].is_null())
            .filter_map(|map| map[0][0][0].as_i64())
            .collect()
    }

    pub fn is_bootstrap(&self) -> bool {
        self.method == "GET" && self.path == "/"
    }
}

/// Field `n` of a positional array: element n-1, skipping a leading type tag, or the key `"n"`
/// of a trailing object (how a sparse high field such as 100 may be written).
pub fn field(value: &Value, n: u32) -> Option<&Value> {
    let items = value.as_array()?;
    let skip = usize::from(items.first().is_some_and(|first| first.as_str().is_some_and(|tag| tag.starts_with("dfe.") || tag == "er")));
    if let Some(Value::Object(rest)) = items.last() {
        if let Some(found) = rest.get(&n.to_string()) {
            return Some(found);
        }
    }
    items.get(skip + n as usize - 1).filter(|found| !found.is_null())
}

/// A JSON number or a decimal string, as the web client writes 64-bit values.
pub fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

/// The bare id in a conversation ref: `[[id]]` for a space, `[null,null,[id]]` for a DM.
pub fn conversation_id(reference: &Value) -> Option<String> {
    let space = field(reference, 1).and_then(|space| field(space, 1));
    let direct = field(reference, 3).and_then(|direct| field(direct, 1));
    space.or(direct)?.as_str().map(str::to_owned)
}

/// A conversation ref for a bare id.
pub fn conversation_ref(id: &str) -> Value {
    if is_direct(id) {
        json!([null, null, [id]])
    } else {
        json!([[id]])
    }
}

pub fn is_direct(id: &str) -> bool {
    id == DM_ADA || id == HIDDEN || id.starts_with("AAAAfakeD")
}

pub fn channel_path() -> String {
    format!("/punctual/{REGION}/multi-watch/channel")
}

pub fn choose_server_path() -> String {
    format!("/punctual/{REGION}/v1/chooseServer")
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3).and_then(|hex| std::str::from_utf8(hex).ok());
        match (bytes[at], hex.and_then(|hex| u8::from_str_radix(hex, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn form(text: &str) -> HashMap<String, String> {
    let pairs = text.split('&').filter_map(|pair| pair.split_once('='));
    pairs.map(|(name, value)| (unescape(name), unescape(value))).collect()
}

/// A fixture's text from `fixtures/googlechat/`.
pub fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/googlechat/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("no fixture {path}"))
}

// Replies.

/// An answer the fake sends.
#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn new(status: u16, kind: &str, body: impl Into<Vec<u8>>) -> Reply {
        Reply { status, headers: vec![("Content-Type".into(), kind.into())], body: body.into() }
    }

    /// An RPC reply: `)]}'`, a newline, then the tagged message inside one more array (V4).
    pub fn rpc(message: &str) -> Reply {
        Reply::new(200, "application/json; charset=utf-8", format!(")]}}'\n[{message}]"))
    }

    /// An RPC error: top-level tag `er`, the status at field 5 and a code at field 9 (V4,
    /// seen as 403 / 7), with the same HTTP status.
    pub fn error(status: u16, code: i64) -> Reply {
        // The tag is element 0, so field n is element n.
        let body = json!([["er", null, null, null, null, status, null, null, null, code]]);
        Reply::new(status, "application/json; charset=utf-8", format!(")]}}'\n{body}"))
    }

    /// A 429. [U] The capture has none; this is the plain HTTP form with `Retry-After`.
    pub fn too_many(retry_after_s: u32) -> Reply {
        Reply::error(429, 8).with("Retry-After", &retry_after_s.to_string())
    }

    pub fn with(mut self, name: &str, value: &str) -> Reply {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// Which page `GET /` serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// Google Chat, signed in (if the cookies are there).
    Chat,
    /// Google's sign-in page (`qwAQke == AccountsSignInUi`).
    SignIn,
    /// A verify-it's-you page: no `WIZ_global_data` at all.
    Challenge,
}

/// What the fake writes on the open long poll.
#[derive(Clone, Debug)]
pub enum Push {
    /// One data array, framed with the next array id.
    Data(Value),
    /// One data array whose frame is written in two pieces, a moment apart.
    Split(Value),
    /// A frame that says it is longer than 1 MiB, then that many bytes.
    Oversized,
    /// The last chunk: the GET ends cleanly.
    End,
}

/// An event the client missed while it had no session: answered by `catch_up_user` (every one)
/// and `catch_up_group` (those of the conversation asked about), and shown in the listing.
#[derive(Clone, Debug)]
struct Missed {
    conversation: String,
    user: String,
    /// The event's time and its revision, µs.
    at: i64,
    /// The payload as a positional array (kind at field 12).
    payload: Value,
    /// A message by someone else: the listing counts it unread and moves the conversation's time.
    message: bool,
    /// A read up to `at`: the listing shows the conversation read.
    read: bool,
}

/// The realtime session the fake is holding.
#[derive(Debug, Default)]
struct Channel {
    gsessionid: Option<String>,
    sid: Option<String>,
    /// The array id last framed (0 is the init reply).
    aid: u64,
    /// The watch id the init POST gave the events watch.
    watch: Option<String>,
    /// Set by `lose_session`: the next poll with this SID is answered 400 Unknown SID.
    lost: bool,
    /// Data waiting for a long poll to carry it.
    queued: VecDeque<Push>,
    /// The open long poll's number and feed.
    poll: Option<(u64, Sender<Push>)>,
    polls: u64,
}

pub struct Fake {
    /// `http://127.0.0.1:<port>`: `TINYCLIENT_GOOGLECHAT_API`.
    pub base: String,
    started: std::time::Instant,
    calls: Mutex<Vec<Call>>,
    page: Mutex<Page>,
    bootstraps: AtomicU32,
    chosen: AtomicU32,
    inits: AtomicU32,
    /// One-off replies per RPC name, used before the normal answer.
    scripted: Mutex<HashMap<String, VecDeque<Reply>>>,
    /// Set-Cookie lines for the next reply on a path that starts with the key.
    set_cookies: Mutex<Vec<(String, Vec<String>)>>,
    /// chooseServer refusals still to give.
    refuse_choose: Mutex<u32>,
    /// Page loads still to answer with a 429, and the Retry-After each carries.
    limit_pages: Mutex<(u32, u32)>,
    /// Long polls still to answer with a 429, and the Retry-After each carries.
    limit_polls: Mutex<(u32, u32)>,
    /// Push our own sends back on the stream, as Google does (V16).
    pub echo: AtomicBool,
    channel: Mutex<Channel>,
    /// How many long polls are open now (0 or 1 for a well-behaved client).
    open_polls: AtomicU32,
    /// Refuse to resume a watch on the next init (live findings 2, V10: after a long outage).
    refuse_resume: AtomicBool,
    /// How old the registration in a page is, in seconds (to test its TTL).
    registration_age: Mutex<i64>,
    missed: Mutex<Vec<Missed>>,
}

impl Fake {
    pub fn start() -> Arc<Fake> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Arc::new(Fake {
            base: format!("http://{}", listener.local_addr().unwrap()),
            started: std::time::Instant::now(),
            calls: Mutex::default(),
            page: Mutex::new(Page::Chat),
            bootstraps: AtomicU32::new(0),
            chosen: AtomicU32::new(0),
            inits: AtomicU32::new(0),
            scripted: Mutex::default(),
            set_cookies: Mutex::default(),
            refuse_choose: Mutex::new(0),
            limit_pages: Mutex::new((0, 0)),
            limit_polls: Mutex::new((0, 0)),
            echo: AtomicBool::new(true),
            channel: Mutex::default(),
            open_polls: AtomicU32::new(0),
            refuse_resume: AtomicBool::new(false),
            registration_age: Mutex::new(0),
            missed: Mutex::default(),
        });
        let serving = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let fake = serving.clone();
                std::thread::spawn(move || fake.serve(stream));
            }
        });
        fake
    }

    // What a test asks of it.

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Every `/u/0/api/` call, in the order they came.
    pub fn rpcs(&self) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.rpc().is_some()).collect()
    }

    /// The calls of one RPC.
    pub fn rpc(&self, method: &str) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.rpc() == Some(method)).collect()
    }

    pub fn bootstraps(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_bootstrap).collect()
    }

    pub fn choose_servers(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_choose_server).collect()
    }

    pub fn inits(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_init).collect()
    }

    pub fn polls(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_poll).collect()
    }

    pub fn forwards(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_forward).collect()
    }

    pub fn refresh_creds(&self) -> Vec<Call> {
        self.calls().into_iter().filter(Call::is_refresh_creds).collect()
    }

    /// The next init that asks to resume a watch is refused for it, as after a long outage.
    pub fn refuse_resume(&self, refuse: bool) {
        self.refuse_resume.store(refuse, Ordering::SeqCst);
    }

    /// Pages made from now on carry a registration made `seconds` ago.
    pub fn set_registration_age(&self, seconds: i64) {
        *self.registration_age.lock().unwrap() = seconds;
    }

    /// A message posted while the client had no session: it is not pushed on the stream, only
    /// kept for the catch-up calls and the listing. Its time is now.
    pub fn miss_message(&self, conversation: &str, id: &str, author: &str, text: &str) {
        let at = now_us();
        let message = WireMessage { conversation, id, author, created: at, text, client_id: id, system: false };
        self.missed.lock().unwrap().push(Missed {
            conversation: conversation.to_owned(),
            user: author.to_owned(),
            at,
            payload: payload_posted_json(&message),
            message: author != ME,
            read: false,
        });
    }

    /// The conversation was read on another device while the client had no session.
    pub fn miss_read(&self, conversation: &str) {
        let at = now_us();
        self.missed.lock().unwrap().push(Missed {
            conversation: conversation.to_owned(),
            user: ME.to_owned(),
            at,
            payload: payload_read_json(conversation, at),
            message: false,
            read: true,
        });
    }

    /// True while a long poll is open.
    pub fn polling(&self) -> bool {
        self.channel.lock().unwrap().poll.is_some()
    }

    /// How many long polls are open right now.
    pub fn open_polls(&self) -> u32 {
        self.open_polls.load(Ordering::SeqCst)
    }

    /// The highest array id framed so far on the current session.
    pub fn aid(&self) -> u64 {
        self.channel.lock().unwrap().aid
    }

    /// The SID of the current session.
    pub fn sid(&self) -> Option<String> {
        self.channel.lock().unwrap().sid.clone()
    }

    pub fn set_page(&self, page: Page) {
        *self.page.lock().unwrap() = page;
    }

    /// The next call of `method` gets `reply` instead of the normal answer. Several queue up.
    pub fn script(&self, method: &str, reply: Reply) {
        self.scripted.lock().unwrap().entry(method.to_owned()).or_default().push_back(reply);
    }

    /// The next reply on a path starting with `prefix` carries these `Set-Cookie` lines.
    pub fn set_cookie_once(&self, prefix: &str, lines: &[&str]) {
        let lines = lines.iter().map(|line| line.to_string()).collect();
        self.set_cookies.lock().unwrap().push((prefix.to_owned(), lines));
    }

    /// Drops every reply still queued for `method` by `script`.
    pub fn unscript(&self, method: &str) {
        self.scripted.lock().unwrap().remove(method);
    }

    /// The next `n` page loads (`GET /`) are answered 429 with this Retry-After.
    pub fn limit_pages(&self, n: u32, retry_after_s: u32) {
        *self.limit_pages.lock().unwrap() = (n, retry_after_s);
    }

    /// The next `n` long polls (`GET` on the channel) are answered 429 with this Retry-After.
    pub fn limit_polls(&self, n: u32, retry_after_s: u32) {
        *self.limit_polls.lock().unwrap() = (n, retry_after_s);
    }

    /// The next `n` chooseServer calls are refused.
    pub fn refuse_choose_server(&self, n: u32) {
        *self.refuse_choose.lock().unwrap() = n;
    }

    /// Ends the open long poll and forgets the session: the next poll with its SID gets 400.
    pub fn lose_session(&self) {
        let mut channel = self.channel.lock().unwrap();
        channel.lost = true;
        if let Some((_, poll)) = channel.poll.take() {
            let _ = poll.send(Push::End);
        }
    }

    /// Writes on the open long poll, or keeps it for the next one, as a server keeps a
    /// session's data until a poll comes for it.
    pub fn push(&self, push: Push) {
        let mut channel = self.channel.lock().unwrap();
        let poll = channel.poll.clone();
        match poll {
            Some((_, poll)) => {
                if let Err(unsent) = poll.send(push) {
                    channel.poll = None;
                    channel.queued.push_back(unsent.0);
                }
            }
            None => channel.queued.push_back(push),
        }
    }

    /// `["noop"]`: in the capture it opens every long poll after the first (live findings 2).
    pub fn push_noop(&self) {
        self.push(Push::Data(json!(["noop"])));
    }

    /// A watermark batch, as an idle poll carries every 20 s (live findings 2).
    pub fn push_watermark(&self) {
        let watch = self.watch();
        self.push(Push::Data(watermark(&watch)));
    }

    /// Ends the open long poll cleanly (a zero-length chunk); the session stays.
    pub fn end_poll(&self) {
        if let Some((_, poll)) = self.channel.lock().unwrap().poll.take() {
            let _ = poll.send(Push::End);
        }
    }

    /// A message posted (kind 6) by `author` in `conversation`, as a stream event.
    pub fn push_message(&self, conversation: &str, id: &str, author: &str, text: &str) {
        let message = WireMessage { conversation, id, author, created: now_us(), text, client_id: id, system: false };
        self.push_event(conversation, author, &[payload_posted(&message)]);
    }

    /// The same, written in two pieces so a reader sees it split across reads.
    pub fn push_message_split(&self, conversation: &str, id: &str, author: &str, text: &str) {
        let message = WireMessage { conversation, id, author, created: now_us(), text, client_id: id, system: false };
        let watch = self.watch();
        self.push(Push::Split(event_data(&watch, conversation, &envelope(conversation, author, &[payload_posted(&message)]))));
    }

    /// The conversation was read on another device up to `micros` (kind 3).
    pub fn push_read_elsewhere(&self, conversation: &str, micros: i64) {
        self.push_event(conversation, ME, &[payload_read(conversation, micros)]);
    }

    /// An event by `user` with these payloads (each from a `payload_*` function) on the events
    /// watch.
    pub fn push_event(&self, conversation: &str, user: &str, payloads: &[Vec<u8>]) {
        let watch = self.watch();
        self.push(Push::Data(event_data(&watch, conversation, &envelope(conversation, user, payloads))));
    }

    fn watch(&self) -> String {
        self.channel.lock().unwrap().watch.clone().unwrap_or_else(|| "1".to_owned())
    }

    // Serving.

    fn serve(self: Arc<Fake>, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut out = stream;
        while let Some(call) = read_request(&mut reader, self.started) {
            self.calls.lock().unwrap().push(call.clone());
            if call.is_poll() {
                if !self.poll(&call, &mut out) {
                    return;
                }
                continue;
            }
            let mut reply = self.answer(&call);
            let cookies = {
                let mut pending = self.set_cookies.lock().unwrap();
                let at = pending.iter().position(|(prefix, _)| call.path.starts_with(prefix.as_str()));
                at.map(|at| pending.remove(at).1).unwrap_or_default()
            };
            for line in cookies {
                reply.headers.push(("Set-Cookie".into(), line));
            }
            if write_reply(&mut out, &reply).is_err() {
                return;
            }
        }
    }

    fn answer(&self, call: &Call) -> Reply {
        if call.is_bootstrap() {
            return self.bootstrap(call);
        }
        if let Some(method) = call.rpc() {
            return self.api(method, call);
        }
        if call.is_choose_server() {
            return self.choose_server(call);
        }
        if call.is_refresh_creds() {
            return self.refresh(call);
        }
        if call.is_init() {
            return self.init(call);
        }
        if call.is_forward() {
            return self.forward(call);
        }
        Reply::new(404, "text/html; charset=utf-8", "<!doctype html><title>Error 404 (Not Found)</title>")
    }

    fn signed_in(call: &Call) -> bool {
        let sent = call.header("cookie").unwrap_or_default();
        let names: Vec<&str> = sent.split(';').filter_map(|pair| pair.trim().split_once('=')).map(|(name, _)| name).collect();
        REQUIRED.iter().all(|required| names.contains(required))
    }

    /// `GET /`: the Chat page with this bootstrap's XSRF token, the inline listing and a fresh
    /// registration; or the sign-in page; or a challenge. [U] Google redirects a signed-out
    /// browser to accounts.google.com; the fake serves the sign-in page in place, which is what
    /// the adapter reads at the end of the redirect.
    fn bootstrap(&self, call: &Call) -> Reply {
        {
            let mut limited = self.limit_pages.lock().unwrap();
            if limited.0 > 0 {
                limited.0 -= 1;
                return Reply::too_many(limited.1);
            }
        }
        let page = *self.page.lock().unwrap();
        let html = |text: String| Reply::new(200, "text/html; charset=utf-8", text);
        if page == Page::Challenge {
            return html(fixture("challenge.html"));
        }
        if page == Page::SignIn || !Fake::signed_in(call) {
            return html(fixture("signin.html"));
        }
        let n = self.bootstraps.fetch_add(1, Ordering::SeqCst) + 1;
        let age = *self.registration_age.lock().unwrap();
        html(bootstrap_page(&xsrf(n), now_us() / 1_000_000 - age))
    }

    fn current_xsrf(&self) -> String {
        xsrf(self.bootstraps.load(Ordering::SeqCst).max(1))
    }

    /// `POST /u/0/api/<method>?c=<n>` (V3).
    fn api(&self, method: &str, call: &Call) -> Reply {
        if call.method != "POST" {
            return Reply::error(405, 3);
        }
        if !Fake::signed_in(call) {
            return Reply::error(401, 16);
        }
        if call.header("x-framework-xsrf-token") != Some(self.current_xsrf().as_str()) {
            return Reply::error(403, 7);
        }
        if let Some(reply) = self.scripted.lock().unwrap().get_mut(method).and_then(VecDeque::pop_front) {
            return reply;
        }
        match method {
            "paginated_world" => Reply::rpc(&self.world(call.field(9).and_then(|renew| int(&renew)) == Some(1)).to_string()),
            "catch_up_user" => self.catch_up(call, None),
            "catch_up_group" => self.catch_up(call, call.conversation()),
            "list_topics" => {
                let id = call.conversation().unwrap_or_default();
                let text = match id.as_str() {
                    FERNHILL | ORCHARD | DM_ADA => fixture(&format!("topics.{id}.json")),
                    _ => json!(["dfe.t.lt", [], [], [now_us().to_string()], true, true, []]).to_string(),
                };
                // The newest page also holds what the client missed in this conversation, each
                // message the head of its own thread, after the fixture's.
                let mut page: Value = serde_json::from_str(text.trim()).expect("a topics page");
                for missed in self.missed.lock().unwrap().iter().filter(|missed| missed.conversation == id && missed.payload[11] == 6) {
                    let message = missed.payload[5][0].clone();
                    let at = missed.at.to_string();
                    let head = message[0][1].clone();
                    let mut thread = vec![Value::Null; 15];
                    thread[0] = json!([null, head, conversation_ref(&id)]);
                    thread[1] = at.clone().into();
                    thread[6] = json!([message]);
                    thread[12] = json!([1]);
                    thread[14] = at.into();
                    page[1].as_array_mut().expect("the threads").push(Value::Array(thread));
                }
                Reply::rpc(&page.to_string())
            }
            "create_topic" => self.create_topic(call),
            "mark_group_readstate" => {
                let time = call.field(2).and_then(|time| int(&time)).unwrap_or(0);
                let mut state = vec![Value::Null; 22];
                state[1] = time.to_string().into();
                state[3] = 0.into();
                state[15] = 2.into();
                let reply = json!(["dfe.rs.mgrs", state, [now_us().to_string()]]);
                Reply::rpc(&reply.to_string())
            }
            // Recorded so a test can count it. The adapter sends none by default (design §5.5).
            "heartbeat" => Reply::rpc(r#"["dfe.hb.hbr"]"#),
            "get_group" => Reply::rpc(&json!(["dfe.g.gg", [conversation_ref(&call.conversation().unwrap_or_default())]]).to_string()),
            "list_members" => Reply::rpc(r#"["dfe.mem.lm",[]]"#),
            // The reply shape is from spec §7.1, not yet captured (V23 decides the call).
            "get_members" => {
                let people = [(ME, ME_NAME, ME_EMAIL), (ADA, "Ada Example", "ada@example.invalid"), (BO, "Bo Example", "bo@example.invalid")];
                let members: Vec<Value> = people.iter().map(|(id, name, email)| json!([[[id, 0], name, null, email]])).collect();
                Reply::rpc(&json!(["dfe.mem.gm", members]).to_string())
            }
            _ => Reply::error(404, 5),
        }
    }

    /// The listing as the server holds it now: `world.json`, with the account revision (field 3) now,
    /// each missed message counted and dated in its entry, each missed read shown read, and, when
    /// the call asked to renew (field 9 = 1), a fresh registration at field 10 with the same
    /// handle (live findings 2, V11).
    fn world(&self, renew: bool) -> Value {
        let mut world: Value = serde_json::from_str(&fixture("world.json")).unwrap();
        let items = world.as_array_mut().unwrap();
        // The tag is element 0, so field n is element n.
        items[3] = json!([now_us().to_string()]);
        for missed in self.missed.lock().unwrap().iter() {
            let entries = items[4].as_array_mut().unwrap();
            let Some(entry) = entries.iter_mut().find(|entry| conversation_id(&entry[0]).as_deref() == Some(missed.conversation.as_str())) else { continue };
            let at = missed.at.to_string();
            if missed.message {
                entry[1] = json!([at.clone()]);
                entry[2] = at.clone().into();
                let unread = entry[3][3].as_i64().unwrap_or(0);
                entry[3][3] = (unread + 1).into();
            }
            if missed.read {
                entry[3][1] = at.into();
                entry[3][3] = 0.into();
            }
        }
        if renew {
            let registration = fixture("registration.json").replace("{{CREATED_S}}", &(now_us() / 1_000_000).to_string());
            items.resize(11, Value::Null);
            items[10] = serde_json::from_str(&registration).unwrap();
        }
        world
    }

    /// `catch_up_user` / `catch_up_group` (live findings 2, V11): the missed events whose revision
    /// is in `(from, to]` of field 1 (user) or 2 (group), as envelopes in positional form with the
    /// binary envelope's field numbers, at reply field 2; field 3 = 1 (complete); the group reply
    /// also has 4 = `[1]`. [U] That the user's catch-up holds messages of every conversation, as
    /// the user's stream does, is our reading: the capture's held none.
    fn catch_up(&self, call: &Call, conversation: Option<String>) -> Reply {
        let range = call.field(if conversation.is_some() { 2 } else { 1 }).unwrap_or(Value::Null);
        let (from, to) = (field(&range, 1).and_then(int).unwrap_or(0), field(&range, 2).and_then(int).unwrap_or(i64::MAX));
        let envelopes: Vec<Value> = self
            .missed
            .lock()
            .unwrap()
            .iter()
            .filter(|missed| missed.at > from && missed.at <= to)
            .filter(|missed| conversation.as_ref().is_none_or(|id| *id == missed.conversation))
            .map(|missed| {
                let revision = json!([missed.at.to_string(), (missed.at - 1).to_string()]);
                json!([conversation_ref(&missed.conversation), null, null, null, [missed.user, 0], revision, revision, [missed.payload]])
            })
            .collect();
        let mut reply = vec![json!("dfe.cu.cu"), Value::Null, Value::Array(envelopes), json!(1)];
        if conversation.is_some() {
            reply.push(json!([1]));
        }
        Reply::rpc(&Value::Array(reply).to_string())
    }

    /// `create_topic` (V16): the client's 11-character id in field 7 becomes the message id,
    /// the thread id and message field 14. The reply holds the thread; the same message then
    /// comes back on the stream.
    fn create_topic(&self, call: &Call) -> Reply {
        let id = call.field(7).and_then(|id| id.as_str().map(str::to_owned)).unwrap_or_default();
        let text = call.field(2).and_then(|text| text.as_str().map(str::to_owned)).unwrap_or_default();
        let conversation = call.conversation().unwrap_or_default();
        let created = now_us();
        let message = WireMessage { conversation: &conversation, id: &id, author: ME, created, text: &text, client_id: &id, system: false };
        let thread = json!([[null, id, conversation_ref(&conversation)], created.to_string(), null, null, null, null,
            [message.json()], null, null, null, null, null, [1], null, created.to_string()]);
        let reply = json!(["dfe.t.ct", thread, [created.to_string(), (created - 1_000_000).to_string()]]);
        if self.echo.load(Ordering::SeqCst) {
            self.push_event(&conversation, ME, &[payload_posted(&message)]);
        }
        Reply::rpc(&reply.to_string())
    }

    /// `chooseServer` (V5): checks the key and the registration's handle in the body, and hands
    /// out a `gsessionid`. [U] A refusal is a 400 in Google's usual JSON error form.
    fn choose_server(&self, call: &Call) -> Reply {
        let refuse = {
            let mut left = self.refuse_choose.lock().unwrap();
            let refuse = *left > 0;
            *left = left.saturating_sub(1);
            refuse
        };
        if refuse || call.param("key").as_deref() != Some(KEY) || !call.body.contains(HANDLE) {
            let body = json!({"error": {"code": 400, "message": "Request contains an invalid argument.", "status": "INVALID_ARGUMENT"}});
            return Reply::new(400, "application/json; charset=UTF-8", body.to_string());
        }
        let n = self.chosen.fetch_add(1, Ordering::SeqCst) + 1;
        let session = gsessionid(n);
        {
            let mut channel = self.channel.lock().unwrap();
            channel.gsessionid = Some(session.clone());
            channel.sid = None;
        }
        let now = now_us().to_string();
        Reply::new(200, "application/json+protobuf; charset=UTF-8", json!([session, 1, null, now, now]).to_string())
    }

    fn session_matches(&self, call: &Call) -> bool {
        let channel = self.channel.lock().unwrap();
        channel.gsessionid.is_some() && call.param("gsessionid") == channel.gsessionid && call.param("key").as_deref() == Some(KEY)
    }

    /// `refreshCreds` (live findings 2): `["<the session's token>"]` on the current gsessionid,
    /// with no SID. Answered `[]`. [U] What a wrong one gets was not seen; a 400 here.
    fn refresh(&self, call: &Call) -> Reply {
        let current = self.channel.lock().unwrap().gsessionid.clone();
        let right = call.param("key").as_deref() == Some(KEY) && call.param("gsessionid") == current && call.param("SID").is_none();
        if !right || call.json() != json!([CHANNEL_TOKEN]) {
            return Reply::new(400, "text/html; charset=UTF-8", "Bad Request");
        }
        Reply::new(200, "application/json+protobuf; charset=UTF-8", "[]")
    }

    /// The init POST (V6): the first watch rides in the form; the SID comes back in the body. A
    /// watch with field 8 = 1 asks to resume from its field 1 (live findings 2, V10); it is
    /// accepted from there, or refused after `refuse_resume`.
    fn init(&self, call: &Call) -> Reply {
        if !self.session_matches(call) || call.param("VER").as_deref() != Some("8") {
            return Reply::new(400, "text/html; charset=UTF-8", "Unknown SID");
        }
        let n = self.inits.fetch_add(1, Ordering::SeqCst) + 1;
        let session = sid(n);
        let added = call.added_watches();
        let watch = added.first().map(|(id, ..)| id.to_string());
        let (from, resumed) = added.first().map_or((now_us(), false), |(_, from, f8, _)| (*from, *f8 == 1));
        let refused = resumed && self.refuse_resume.swap(false, Ordering::SeqCst);
        {
            let mut channel = self.channel.lock().unwrap();
            channel.sid = Some(session.clone());
            channel.aid = 0;
            channel.lost = false;
            channel.watch = watch.clone();
            if let Some((_, poll)) = channel.poll.take() {
                let _ = poll.send(Push::End);
            }
            // What the first poll carries before any event (V8): the token at array id 1, and the
            // watch accepted from its start (its field 1), or its resume refused.
            let watch = watch.unwrap_or_else(|| "1".to_owned());
            let answer = if refused { refused_watch(&watch) } else { accepted_watch(&watch, from) };
            channel.queued.push_front(Push::Data(answer));
            channel.queued.push_front(Push::Data(json!([[null, null, [CHANNEL_TOKEN]]])));
        }
        let body = json!([[0, ["c", session, "", 8, 15, 30000]]]).to_string();
        Reply::new(200, "application/javascript; charset=utf-8", frame_text(&body))
    }

    /// A forward POST (V7): adds or removes watches. Answered `[1,<last array id>,7]`; then the
    /// stream says each removal (`[T,null,[[]]]`) and each acceptance (live findings 2, V10). An
    /// added watch on the user's events becomes the watch events come on.
    fn forward(&self, call: &Call) -> Reply {
        let body = {
            let mut channel = self.channel.lock().unwrap();
            if channel.lost || call.param("SID") != channel.sid || call.param("gsessionid") != channel.gsessionid {
                return Reply::new(400, "text/html; charset=UTF-8", "Unknown SID");
            }
            if call.body.contains("user-targeted-changes") {
                if let Some((id, ..)) = call.added_watches().first() {
                    channel.watch = Some(id.to_string());
                }
            }
            json!([1, channel.aid, 7]).to_string()
        };
        for id in call.removed_watches() {
            self.push(Push::Data(json!([[[[id.to_string(), null, [[]]]]]])));
        }
        for (id, from, ..) in call.added_watches() {
            self.push(Push::Data(accepted_watch(&id.to_string(), from)));
        }
        Reply::new(200, "application/javascript; charset=utf-8", frame_text(&body))
    }

    /// The long poll (V7): chunked, one WebChannel frame per HTTP chunk, held open until the
    /// test ends it or the client goes. False when the connection is done.
    fn poll(&self, call: &Call, out: &mut TcpStream) -> bool {
        {
            let mut limited = self.limit_polls.lock().unwrap();
            if limited.0 > 0 {
                limited.0 -= 1;
                let retry_after = limited.1;
                drop(limited);
                return write_reply(out, &Reply::too_many(retry_after)).is_ok();
            }
        }
        let (feed, pushes) = channel();
        let number = {
            let mut channel = self.channel.lock().unwrap();
            let known = call.param("SID") == channel.sid && call.param("gsessionid") == channel.gsessionid;
            if channel.lost || !known || channel.sid.is_none() {
                drop(channel);
                // [U] V10 has not shown the real body of a lost session.
                return write_reply(out, &Reply::new(400, "text/html; charset=UTF-8", "Unknown SID")).is_ok();
            }
            // Every poll after the first of a session opens with a noop (live findings 2, V8).
            if call.param("AID").is_some_and(|aid| aid != "0") {
                let _ = feed.send(Push::Data(json!(["noop"])));
            }
            while let Some(waiting) = channel.queued.pop_front() {
                let _ = feed.send(waiting);
            }
            channel.polls += 1;
            let number = channel.polls;
            if let Some((_, old)) = channel.poll.replace((number, feed)) {
                let _ = old.send(Push::End);
            }
            number
        };
        self.open_polls.fetch_add(1, Ordering::SeqCst);
        let open = self.stream(out, &pushes);
        self.open_polls.fetch_sub(1, Ordering::SeqCst);
        // This poll is over: whatever was sent to it and not written waits for the next one.
        let mut channel = self.channel.lock().unwrap();
        if channel.poll.as_ref().is_some_and(|(open, _)| *open == number) {
            channel.poll = None;
        }
        let unsent: Vec<Push> = pushes.try_iter().filter(|push| !matches!(push, Push::End)).collect();
        for push in unsent.into_iter().rev() {
            channel.queued.push_front(push);
        }
        open
    }

    fn stream(&self, out: &mut TcpStream, pushes: &Receiver<Push>) -> bool {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/javascript; charset=utf-8\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache, no-store, max-age=0, must-revalidate\r\n\r\n";
        if out.write_all(head.as_bytes()).is_err() {
            return false;
        }
        loop {
            let push = match pushes.recv_timeout(Duration::from_millis(500)) {
                Ok(push) => push,
                Err(RecvTimeoutError::Timeout) => {
                    // A client that hung up is noticed here, not only on the next write.
                    let mut probe = [0u8; 1];
                    let _ = out.set_nonblocking(true);
                    let gone = matches!(out.peek(&mut probe), Ok(0));
                    let _ = out.set_nonblocking(false);
                    if gone {
                        return false;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => Push::End,
            };
            let written = match push {
                Push::End => return out.write_all(b"0\r\n\r\n").is_ok(),
                Push::Data(data) => {
                    let text = self.frame(data);
                    chunk(out, text.as_bytes())
                }
                Push::Split(data) => {
                    let text = self.frame(data);
                    let half = text.len() / 2;
                    chunk(out, &text.as_bytes()[..half]).and_then(|()| {
                        std::thread::sleep(Duration::from_millis(300));
                        chunk(out, &text.as_bytes()[half..])
                    })
                }
                Push::Oversized => {
                    let size = 1_100_000;
                    chunk(out, format!("{size}\n").as_bytes()).and_then(|()| {
                        let block = vec![b'x'; 64 * 1024];
                        (0..size / block.len() + 1).try_for_each(|_| chunk(out, &block))
                    })
                }
            };
            if written.is_err() {
                return false;
            }
        }
    }

    /// `<length>\n[[<array id>, <data>]]` with the next array id.
    fn frame(&self, data: Value) -> String {
        let mut channel = self.channel.lock().unwrap();
        channel.aid += 1;
        frame_text(&json!([[channel.aid, data]]).to_string())
    }
}

/// `<length>\n<json>`, the length in UTF-16 code units (V8; all the fake writes is ASCII).
pub fn frame_text(json: &str) -> String {
    format!("{}\n{json}", json.encode_utf16().count())
}

fn chunk(out: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    out.write_all(format!("{:x}\r\n", bytes.len()).as_bytes())?;
    out.write_all(bytes)?;
    out.write_all(b"\r\n")?;
    out.flush()
}

fn write_reply(out: &mut TcpStream, reply: &Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\n", reply.status, reply.body.len());
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    out.write_all(&reply.body)?;
    out.flush()
}

fn read_request(reader: &mut BufReader<TcpStream>, started: std::time::Instant) -> Option<Call> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?.to_owned(), parts.next().unwrap_or("/").to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        match header.trim_end().split_once(':') {
            Some((name, value)) => {
                let name = name.trim().to_ascii_lowercase();
                // Two headers of a name are one, joined as HTTP allows (`Cookie` may be split).
                let joined = match headers.remove(&name) {
                    Some(before) if name == "cookie" => format!("{before}; {}", value.trim()),
                    Some(before) => format!("{before}, {}", value.trim()),
                    None => value.trim().to_owned(),
                };
                headers.insert(name, joined);
            }
            None => break,
        }
    }
    let body = if headers.get("transfer-encoding").is_some_and(|coding| coding.eq_ignore_ascii_case("chunked")) {
        read_chunked(reader)?
    } else {
        let length = headers.get("content-length").and_then(|length| length.parse().ok()).unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).ok()?;
        body
    };
    let (raw, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    Some(Call {
        method,
        path: unescape(raw),
        query: query.to_owned(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
        at: started.elapsed(),
    })
}

fn read_chunked(reader: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut size = String::new();
        reader.read_line(&mut size).ok()?;
        let size = usize::from_str_radix(size.trim().split(';').next()?, 16).ok()?;
        let mut piece = vec![0; size + 2];
        reader.read_exact(&mut piece).ok()?;
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(&piece[..size]);
    }
}

/// The Chat page: `bootstrap.html` with the XSRF token, our account id, and `ds:0` built from
/// `world.json`, `settings.json` and `registration.json` (made at `created_s`).
pub fn bootstrap_page(xsrf: &str, created_s: i64) -> String {
    let ds0 = ds0(created_s).to_string();
    fixture("bootstrap.html").replace("{{XSRF}}", xsrf).replace("{{ACCOUNT}}", ME).replace("{{DS0}}", &ds0)
}

/// `ds:0` as live findings 3 (E2) found it: a 7-element array whose element 3 is the page's own
/// listing request and its `dfe.w.pw` reply, with the registration at the reply's field 10, and
/// whose element 7 holds the settings second.
pub fn ds0(created_s: i64) -> Value {
    let registration: Value = serde_json::from_str(&fixture("registration.json").replace("{{CREATED_S}}", &created_s.to_string())).unwrap();
    let mut world: Value = serde_json::from_str(&fixture("world.json")).unwrap();
    let items = world.as_array_mut().unwrap();
    // The tag is element 0, so field 10 is element 10.
    items.resize(11, Value::Null);
    items[10] = registration;
    // The account revision is the time the page is made, as a server's is now.
    items[3] = json!([now_us().to_string()]);
    let settings: Value = serde_json::from_str(&fixture("settings.json")).unwrap();
    let request = json!([null, [[30]], null, [4, 2, 5, 6, 7, 3, 8], null, null, null, null, 0]);
    json!([null, null, [request, world], null, null, null, [null, settings]])
}

/// A watermark batch on the events watch (live findings 2): what an idle poll carries every 20 s.
pub fn watermark(watch: &str) -> Value {
    watermark_at(watch, now_us())
}

pub fn watermark_at(watch: &str, at: i64) -> Value {
    json!([[[[watch, [null, null, [at.to_string()]]]]]])
}

/// A watch accepted from `from`, its start watermark (live findings 2, V8).
pub fn accepted_watch(watch: &str, from: i64) -> Value {
    json!([[[[watch, [[from.to_string()]]]]]])
}

/// A watch whose resume was refused (live findings 2, V8): field 5 = `[[1]]`.
pub fn refused_watch(watch: &str) -> Value {
    json!([[[[watch, [null, null, null, null, [[1]]]]]]])
}

// Event envelopes: binary protobuf, base64 inside the JSON frame (V8, V22).

/// A small protobuf writer, our own: integration tests cannot reach chatd's `wire.rs`.
#[derive(Default)]
pub struct Proto(Vec<u8>);

impl Proto {
    pub fn new() -> Proto {
        Proto::default()
    }

    fn varint_raw(&mut self, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                self.0.push(byte);
                return;
            }
            self.0.push(byte | 0x80);
        }
    }

    fn key(&mut self, field: u32, wire: u8) {
        self.varint_raw(u64::from(field) << 3 | u64::from(wire));
    }

    pub fn varint(mut self, field: u32, value: i64) -> Proto {
        self.key(field, 0);
        self.varint_raw(value as u64);
        self
    }

    pub fn bytes(mut self, field: u32, value: &[u8]) -> Proto {
        self.key(field, 2);
        self.varint_raw(value.len() as u64);
        self.0.extend_from_slice(value);
        self
    }

    pub fn string(self, field: u32, value: &str) -> Proto {
        self.bytes(field, value.as_bytes())
    }

    pub fn message(self, field: u32, value: Proto) -> Proto {
        self.bytes(field, &value.0)
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

/// One protobuf field as read back, for the fake's own tests.
#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    Varint(u64),
    Bytes(Vec<u8>),
}

/// Reads a protobuf message into its fields, in order. None if it is not one.
pub fn read_proto(mut bytes: &[u8]) -> Option<Vec<(u32, Wire)>> {
    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut fields = Vec::new();
    while !bytes.is_empty() {
        let key = varint(&mut bytes)?;
        let (field, wire) = ((key >> 3) as u32, key & 7);
        match wire {
            0 => fields.push((field, Wire::Varint(varint(&mut bytes)?))),
            2 => {
                let length = varint(&mut bytes)? as usize;
                let value = bytes.get(..length)?.to_vec();
                bytes = &bytes[length..];
                fields.push((field, Wire::Bytes(value)));
            }
            _ => return None,
        }
    }
    Some(fields)
}

/// The first field `n` of a read message, as bytes.
pub fn proto_bytes(fields: &[(u32, Wire)], n: u32) -> Option<Vec<u8>> {
    fields.iter().find_map(|(field, value)| match value {
        Wire::Bytes(bytes) if *field == n => Some(bytes.clone()),
        _ => None,
    })
}

pub fn proto_varint(fields: &[(u32, Wire)], n: u32) -> Option<u64> {
    fields.iter().find_map(|(field, value)| match value {
        Wire::Varint(number) if *field == n => Some(*number),
        _ => None,
    })
}

/// A conversation ref (spec §6.3): field 1 a space ref, or field 3 a DM ref, each with the id at 1.
pub fn proto_conversation(id: &str) -> Proto {
    let inner = Proto::new().string(1, id);
    Proto::new().message(if is_direct(id) { 3 } else { 1 }, inner)
}

/// A message, for the stream (binary) and for `create_topic`'s reply (positional JSON).
pub struct WireMessage<'a> {
    pub conversation: &'a str,
    pub id: &'a str,
    pub author: &'a str,
    pub created: i64,
    pub text: &'a str,
    pub client_id: &'a str,
    pub system: bool,
}

impl WireMessage<'_> {
    /// The fields the fake writes: 1 message ref, 2 author, 3 and 4 times, 10 text, 13 time,
    /// 14 client id, 28 kind. A head message's thread id is its own id (V16).
    pub fn proto(&self) -> Proto {
        let thread = Proto::new().string(2, self.id).message(3, proto_conversation(self.conversation));
        let reference = Proto::new().message(1, Proto::new().message(4, thread)).string(2, self.id);
        let author = Proto::new().message(1, Proto::new().string(1, self.author).varint(2, 0));
        Proto::new()
            .message(1, reference)
            .message(2, author)
            .varint(3, self.created)
            .varint(4, self.created)
            .string(10, self.text)
            .varint(13, self.created)
            .string(14, self.client_id)
            .varint(28, if self.system { 2 } else { 1 })
    }

    pub fn json(&self) -> Value {
        let conversation = conversation_ref(self.conversation);
        let reference = json!([[null, null, null, [null, self.id, conversation]], self.id]);
        let mut fields = vec![Value::Null; 28];
        fields[0] = reference;
        fields[1] = json!([[self.author, 0]]);
        fields[2] = self.created.to_string().into();
        fields[3] = self.created.to_string().into();
        fields[9] = self.text.into();
        fields[12] = self.created.to_string().into();
        fields[13] = self.client_id.into();
        fields[27] = (if self.system { 2 } else { 1 }).into();
        Value::Array(fields)
    }
}

/// A payload of kind 6, message posted (spec §8.3/8.4): kind at 12, the posted payload at 6
/// with the message at 1 and "is thread head" at 6.
pub fn payload_posted(message: &WireMessage) -> Vec<u8> {
    let posted = Proto::new().message(1, message.proto()).varint(4, message.created).varint(6, 1);
    Proto::new().message(6, posted).varint(12, 6).finish()
}

/// The same payload as a positional array, as a catch-up reply holds it (live findings 2, V11).
pub fn payload_posted_json(message: &WireMessage) -> Value {
    let mut payload = vec![Value::Null; 12];
    payload[5] = json!([message.json(), null, null, message.created.to_string(), null, 1]);
    payload[11] = 6.into();
    Value::Array(payload)
}

/// A payload of kind 3 as a positional array.
pub fn payload_read_json(conversation: &str, micros: i64) -> Value {
    let mut payload = vec![Value::Null; 12];
    payload[2] = json!([conversation_ref(conversation), micros.to_string()]);
    payload[11] = 3.into();
    Value::Array(payload)
}

/// A payload of kind 3, the conversation read on another device: 1 conversation, 2 time.
pub fn payload_read(conversation: &str, micros: i64) -> Vec<u8> {
    let viewed = Proto::new().message(1, proto_conversation(conversation)).varint(2, micros);
    Proto::new().message(3, viewed).varint(12, 3).finish()
}

/// An event envelope (spec §8.2, V22): 1 conversation, 5 user, 6 account revision, 7 conversation
/// revision, and every payload at 8 (the capture never showed 3 or 4).
pub fn envelope(conversation: &str, user: &str, payloads: &[Vec<u8>]) -> Vec<u8> {
    let now = now_us();
    let mut envelope = Proto::new()
        .message(1, proto_conversation(conversation))
        .message(5, Proto::new().string(1, user).varint(2, 0))
        .message(6, Proto::new().varint(1, now))
        .message(7, Proto::new().varint(1, now).varint(2, now - 1_000_000));
    for payload in payloads {
        envelope = envelope.bytes(8, payload);
    }
    envelope.finish()
}

/// The data of one event on watch `watch` (V8): the envelope as standard base64, with the
/// conversation's group path beside it. [U] The capture's form was elided in places; this is
/// one whole, consistent reading of it: `[[[[T,[null,[[[null,B64,null,TS],[[["group"],[ID],[null,TS]]],0,1]]]]]]]`.
pub fn event_data(watch: &str, conversation: &str, envelope: &[u8]) -> Value {
    let encoded = base64::engine::general_purpose::STANDARD.encode(envelope);
    let now = now_us().to_string();
    json!([[[[watch, [null, [[[null, encoded, null, now], [[["group"], [conversation], [null, now]]], 0, 1]]]]]]])
}

/// The base64 envelope inside `event_data`, for the fake's own tests.
pub fn event_envelope(data: &Value) -> Option<Vec<u8>> {
    let encoded = data.pointer("/0/0/0/1/1/0/0/1")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(encoded).ok()
}

// A bare HTTP client, for the fake's own tests (the adapter brings its own).

/// One answer: status, lowercase headers (repeated ones in order), body.
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }
}

pub fn request(base: &str, method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let address = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut reader = BufReader::new(stream);
    let (status, headers) = read_head(&mut reader);
    let length = headers.iter().find(|(name, _)| name == "content-length").and_then(|(_, value)| value.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    Answer { status, headers, body: String::from_utf8_lossy(&body).into_owned() }
}

fn read_head(reader: &mut impl BufRead) -> (u16, Vec<(String, String)>) {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).and_then(|status| status.parse().ok()).unwrap_or(0);
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        match header.trim_end().split_once(':') {
            Some((name, value)) => headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned())),
            None => return (status, headers),
        }
    }
}

/// An open long poll, read one WebChannel frame at a time across HTTP chunks.
pub struct Poll {
    reader: BufReader<TcpStream>,
    pub status: u16,
    /// Bytes of the current HTTP chunk not yet read.
    left: usize,
    done: bool,
}

impl Poll {
    pub fn open(base: &str, target: &str, headers: &[(&str, &str)]) -> Poll {
        let address = base.trim_start_matches("http://");
        let mut stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut head = format!("GET {target} HTTP/1.1\r\nHost: {address}\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let (status, _) = read_head(&mut reader);
        Poll { reader, status, left: 0, done: false }
    }

    fn byte(&mut self) -> Option<u8> {
        while self.left == 0 {
            if self.done {
                return None;
            }
            let mut size = String::new();
            self.reader.read_line(&mut size).ok()?;
            if size.trim().is_empty() {
                continue;
            }
            self.left = usize::from_str_radix(size.trim(), 16).ok()?;
            if self.left == 0 {
                self.done = true;
                return None;
            }
        }
        let mut one = [0u8; 1];
        self.reader.read_exact(&mut one).ok()?;
        self.left -= 1;
        if self.left == 0 {
            let mut end = [0u8; 2];
            self.reader.read_exact(&mut end).ok()?;
        }
        Some(one[0])
    }

    /// The next frame's JSON, or None when the poll ended.
    pub fn next(&mut self) -> Option<Value> {
        let mut length = String::new();
        loop {
            match self.byte()? {
                b'\n' => break,
                byte => length.push(byte as char),
            }
        }
        let length: usize = length.trim().parse().ok()?;
        let mut text = Vec::with_capacity(length);
        while text.len() < length {
            text.push(self.byte()?);
        }
        serde_json::from_slice(&text).ok()
    }
}
