//! Runs the real chatd against a local fake of chat.google.com and asks it, over its own socket,
//! what the shell would ask (design-v2 §6.2).
//!
//! The fake (`support/googlechat_fake.rs`) is one HTTP server on localhost standing in for the
//! bootstrap page, the `/u/0/api/` RPCs and the `/punctual/` realtime channel. It answers from
//! the invented payloads in `fixtures/googlechat/`, records every request, and pushes events
//! when a test tells it to. Nothing here reaches Google, the keychain or the real support
//! directory.
//!
//! The tests at the top check the fake itself. The rest start chatd against it, none ignored:
//! the waits that are long in real time are shortened in a scratch directory
//! (`TINYCLIENT_GOOGLECHAT_QUIET_MS` for the 60 s silence) or driven by the fake (a poll the
//! server ends, a registration made long ago).
//!
//! What this proves is that the adapter does what its notes say against payloads shaped like our
//! own capture of the web client. It proves nothing about Google Chat itself.

#[path = "support/googlechat_fake.rs"]
mod fake;

use fake::{field, int, Fake, Page as FakePage, Poll, Push, Reply, ADA, BO, CHANNEL_TOKEN, DM_ADA, FERNHILL, HANDLE, HIDDEN, OUTSIDE, KEY, LOCALE, ME, ME_NAME, ORCHARD, REGISTRATION};
use protocol::{
    read_frame, write_frame, AccountKey, Change, ChatStream, Conversation, ConversationKind, Key, Link, Message, Network, Page, Request, Response,
    SendState, SignInInput, SignInStep, Watching,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

fn agent() -> &'static str {
    chatd::adapters::net::browser()
}

/// The `Cookie` header a browser sends with the invented cookie set.
fn cookie_header() -> String {
    fake::COOKIES.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
}

// The fake on its own: these run now, with no adapter.

/// The JSON value that starts right after `data:` in the page's `ds:0` block.
fn ds0(page: &str) -> Value {
    let block = &page[page.find("key: 'ds:0'").expect("a ds:0 block")..];
    let data = &block[block.find("data:").unwrap() + "data:".len()..];
    serde_json::Deserializer::from_str(data).into_iter::<Value>().next().unwrap().unwrap()
}

#[test]
fn the_fake_page_holds_the_tokens_the_listing_and_the_registration() {
    let fake = Fake::start();
    let cookies = cookie_header();

    // No cookies: Google's sign-in page.
    let signed_out = fake::request(&fake.base, "GET", "/", &[], "");
    assert_eq!(signed_out.status, 200);
    assert!(signed_out.body.contains(r#""qwAQke":"AccountsSignInUi""#));

    let page = fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "");
    assert_eq!(page.status, 200);
    for wanted in [r#""SMqcke":"fakeXSRF0001""#, &format!(r#""S06Grb":"{ME}""#), r#""qwAQke":"DynamiteWebUi""#, "window.WIZ_global_data"] {
        assert!(page.body.contains(wanted), "the page lacks {wanted}");
    }
    // `ds:0` as live findings 3 (E2) found it: the listing at element 3 after its request, the
    // registration inside it at field 10, the settings at element 7.
    let data = ds0(&page.body);
    assert_eq!(data.as_array().unwrap().len(), 7);
    let world = &data[2][1];
    assert_eq!(world[0], "dfe.w.pw");
    assert_eq!(data[6][1][0], "dfe.uset.gus");

    // The listing: every conversation, at field 4.
    let entries = field(world, 4).unwrap().as_array().unwrap();
    let ids: Vec<String> = entries.iter().map(|entry| fake::conversation_id(field(entry, 1).unwrap()).unwrap()).collect();
    assert_eq!(ids, fake::CONVERSATIONS);
    let unread = |entry: &Value| field(entry, 4).and_then(|state| field(state, 4)).and_then(int);
    assert_eq!(entries.iter().map(unread).collect::<Vec<_>>(), [Some(1), Some(2), Some(0), Some(0), Some(0)]);

    // The registration (live findings 3, E1): 1 the id, 2 the record, made just now and living an
    // hour.
    let registration = field(world, 10).unwrap();
    assert_eq!(registration[0], "dfe.cr.rr");
    assert_eq!(field(registration, 1).unwrap(), &json!([REGISTRATION]));
    let record = field(registration, 2).unwrap();
    assert_eq!(field(field(record, 2).unwrap(), 2).unwrap(), "/punctual/prod-dynamite-prod-04-us/user-targeted-changes");
    let created = int(&field(record, 3).unwrap()[0]).unwrap();
    assert!((fake::now_us() / 1_000_000 - created).abs() < 60);
    assert_eq!(field(record, 4).unwrap(), &json!([3600]));
    assert_eq!((field(record, 5).unwrap(), field(record, 6).unwrap()), (&json!(HANDLE), &json!(KEY)));

    // Each page load is a new token.
    let again = fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "");
    assert!(again.body.contains(r#""SMqcke":"fakeXSRF0002""#));

    fake.set_page(FakePage::Challenge);
    let challenge = fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "");
    assert!(!challenge.body.contains("WIZ_global_data"));
    fake.set_page(FakePage::SignIn);
    assert!(fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "").body.contains("AccountsSignInUi"));
    assert_eq!(fake.bootstraps().len(), 5, "every page load is recorded");
}

/// A `list_topics` request in the captured form (V13a), with the header as a trailing object.
fn list_topics_body(conversation: &str) -> String {
    let header = json!(["0", 3, 1, LOCALE, []]);
    let flags = if fake::is_direct(conversation) { json!([3, 4]) } else { json!([3, 1, 4]) };
    let size = if fake::is_direct(conversation) { 40 } else { 32 };
    json!([null, size, null, [null, null, null, null, ["1"]], flags, 1000, 20, fake::conversation_ref(conversation), ["1"], ["1"], {"100": header}]).to_string()
}

/// The JSON after `)]}'` and its newline.
fn reply_json(body: &str) -> Value {
    let text = body.strip_prefix(")]}'\n").expect("a reply starts with )]}'");
    serde_json::from_str(text).unwrap()
}

#[test]
fn the_fake_answers_rpcs_as_tagged_arrays_and_refuses_a_wrong_token() {
    let fake = Fake::start();
    let cookies = cookie_header();
    fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "");
    let call = |method: &str, c: u32, token: &str, body: &str| {
        let headers = [("Cookie", cookies.as_str()), ("X-Framework-Xsrf-Token", token), ("Content-Type", "application/json")];
        fake::request(&fake.base, "POST", &format!("/u/0/api/{method}?c={c}"), &headers, body)
    };

    let topics = call("list_topics", 1, "fakeXSRF0001", &list_topics_body(DM_ADA));
    assert_eq!(topics.status, 200);
    let reply = reply_json(&topics.body);
    assert_eq!(reply[0][0], "dfe.t.lt");
    let threads = field(&reply[0], 1).unwrap().as_array().unwrap();
    let times: Vec<i64> = threads.iter().map(|thread| int(field(thread, 2).unwrap()).unwrap()).collect();
    assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "threads come oldest first (V13a)");
    let recorded = fake.rpc("list_topics");
    assert_eq!((recorded[0].counter(), recorded[0].conversation().as_deref()), (Some(1), Some(DM_ADA)));
    assert_eq!(recorded[0].common_fields().unwrap()[3], LOCALE);

    // A stale token is refused as the web client sees an error: `er`, 403 at field 5, 7 at 9.
    let refused = call("list_topics", 2, "fakeXSRF0099", &list_topics_body(DM_ADA));
    assert_eq!(refused.status, 403);
    let er = reply_json(&refused.body);
    assert_eq!((er[0][0].as_str(), field(&er[0], 5).and_then(int), field(&er[0], 9).and_then(int)), (Some("er"), Some(403), Some(7)));
    assert_eq!(call("no_such_call", 3, "fakeXSRF0001", "[]").status, 404);

    // Scripted answers come first, once each.
    fake.script("list_topics", Reply::too_many(2));
    let limited = call("list_topics", 4, "fakeXSRF0001", &list_topics_body(ORCHARD));
    assert_eq!((limited.status, limited.header("retry-after")), (429, Some("2")));
    assert_eq!(call("list_topics", 5, "fakeXSRF0001", &list_topics_body(ORCHARD)).status, 200);

    // create_topic: field 7 names the message and the thread (V16).
    let body = json!([null, "Bring a flask.", null, null, [[FERNHILL]], [1], "fakeCli0001", true, [1], null, {"100": ["123", 3, 1, LOCALE, []]}]);
    let created = reply_json(&call("create_topic", 6, "fakeXSRF0001", &body.to_string()).body);
    assert_eq!(created[0][0], "dfe.t.ct");
    let thread = field(&created[0], 1).unwrap();
    assert_eq!(field(field(thread, 1).unwrap(), 2).unwrap(), "fakeCli0001");
    let message = &field(thread, 7).unwrap()[0];
    assert_eq!((field(message, 10).unwrap(), field(message, 14).unwrap()), (&json!("Bring a flask."), &json!("fakeCli0001")));

    // Set-Cookie rides on the next reply under a prefix, once.
    fake.set_cookie_once("/u/0/api/", &["SIDCC=fakeSIDCC0002; Domain=.google.com; Path=/; Secure"]);
    let rotated = call("mark_group_readstate", 7, "fakeXSRF0001", &json!([[[FERNHILL]], "1794388680000000"]).to_string());
    assert_eq!(rotated.header("set-cookie"), Some("SIDCC=fakeSIDCC0002; Domain=.google.com; Path=/; Secure"));
    assert_eq!(reply_json(&rotated.body)[0][0], "dfe.rs.mgrs");
    assert!(call("heartbeat", 8, "fakeXSRF0001", "[]").header("set-cookie").is_none());
}

#[test]
fn the_fake_channel_hands_out_a_session_and_frames_what_it_pushes() {
    let fake = Fake::start();
    let cookies = cookie_header();
    fake::request(&fake.base, "GET", "/", &[("Cookie", &cookies)], "");
    let choose = format!("{}?key={KEY}", fake::choose_server_path());
    let body = format!(r#"[[null,null,null,[9,5],null,[["user-targeted-changes"],[null,1],[[["userTargeted"],["{HANDLE}"],["events"]]]]],null,null,0,0]"#);
    assert_eq!(fake::request(&fake.base, "POST", &format!("{}?key=wrong", fake::choose_server_path()), &[], &body).status, 400);
    let chosen: Value = serde_json::from_str(&fake::request(&fake.base, "POST", &choose, &[("Cookie", &cookies)], &body).body).unwrap();
    assert_eq!(chosen[0], "fakeGSESSION0001");

    // The init POST: the first watch rides in the form, the SID comes back framed (V6).
    // A fresh events watch as captured (live findings 3, F2): numbers, 8 and 9 = 0, 1, and a tail.
    let watch = format!(r#"[[[7,[1794387600000000,null,null,[9,5],null,[["user-targeted-changes"],[null,1],[[["userTargeted"],["{HANDLE}"],["events"]]]],null,0,1],null,1]]]"#);
    let form = format!("count=1&ofs=0&req0___data__={}", watch.replace('"', "%22").replace(',', "%2C").replace('[', "%5B").replace(']', "%5D"));
    let channel = fake::channel_path();
    let init = fake::request(&fake.base, "POST", &format!("{channel}?VER=8&gsessionid=fakeGSESSION0001&key={KEY}&RID=12345&CVER=22&zx=abc&t=1"), &[], &form);
    let (length, json) = init.body.split_once('\n').unwrap();
    assert_eq!(length.parse::<usize>().unwrap(), json.len());
    assert_eq!(serde_json::from_str::<Value>(json).unwrap(), json!([[0, ["c", "fakeS001", "", 8, 15, 30000]]]));

    // The long poll: the token at id 1, the watch accepted from its field 1, then whatever is pushed.
    let target = |aid: u64| format!("{channel}?VER=8&gsessionid=fakeGSESSION0001&key={KEY}&RID=rpc&SID=fakeS001&AID={aid}&CI=0&TYPE=xmlhttp&zx=def&t=1");
    let mut poll = Poll::open(&fake.base, &target(0), &[]);
    assert_eq!(poll.status, 200);
    assert_eq!(poll.next().unwrap()[0][0], 1);
    let accepted = poll.next().unwrap();
    assert_eq!((accepted[0][0].as_u64(), accepted[0][1].pointer("/0/0/0/0").and_then(Value::as_str)), (Some(2), Some("7")));
    assert_eq!(accepted[0][1].pointer("/0/0/0/1/0/0"), Some(&json!("1794387600000000")));

    fake.push_message(ORCHARD, "fakeMsg0101", ADA, "New beds arrive Tuesday.");
    let event = poll.next().unwrap();
    assert_eq!(event[0][0], 3);
    assert_eq!(event[0][1].pointer("/0/0/0/0").and_then(Value::as_str), Some("7"), "the event is on the events watch");
    let envelope = fake::read_proto(&fake::event_envelope(&event[0][1]).unwrap()).unwrap();
    assert!(fake::proto_bytes(&envelope, 3).is_none() && fake::proto_bytes(&envelope, 4).is_none(), "payloads only at 8 (V22)");
    let payload = fake::read_proto(&fake::proto_bytes(&envelope, 8).unwrap()).unwrap();
    assert_eq!(fake::proto_varint(&payload, 12), Some(6));
    let posted = fake::read_proto(&fake::proto_bytes(&payload, 6).unwrap()).unwrap();
    let message = fake::read_proto(&fake::proto_bytes(&posted, 1).unwrap()).unwrap();
    assert_eq!(fake::proto_bytes(&message, 10).unwrap(), b"New beds arrive Tuesday.");
    assert_eq!(fake::proto_bytes(&message, 14).unwrap(), b"fakeMsg0101");

    // A frame split across chunks reads whole; a noop is a frame like any other.
    fake.push_message_split(FERNHILL, "fakeMsg0102", BO, "Split in two.");
    assert_eq!(poll.next().unwrap()[0][0], 4);
    fake.push_noop();
    assert_eq!(poll.next().unwrap(), json!([[5, ["noop"]]]));
    assert_eq!((fake.aid(), fake.open_polls()), (5, 1));

    // A forward POST is answered with the last array id.
    let forward = fake::request(&fake.base, "POST", &format!("{channel}?VER=8&gsessionid=fakeGSESSION0001&key={KEY}&SID=fakeS001&RID=12346&AID=5&zx=x&t=1"), &[], "count=0&ofs=1");
    assert_eq!(forward.body, "7\n[1,5,7]");

    // A clean end, then a new poll on the same session picks up what was pushed meanwhile.
    fake.end_poll();
    assert!(poll.next().is_none());
    fake.push_noop();
    // A poll after the first opens with a noop (live findings 2), then what waited for it.
    let mut again = Poll::open(&fake.base, &target(5), &[]);
    assert_eq!(again.next().unwrap(), json!([[6, ["noop"]]]));
    assert_eq!(again.next().unwrap(), json!([[7, ["noop"]]]));

    // A lost session: the poll ends, and the next one with that SID is refused.
    fake.lose_session();
    assert!(again.next().is_none());
    assert_eq!(Poll::open(&fake.base, &target(7), &[]).status, 400);
    assert_eq!((fake.polls().len(), fake.inits().len(), fake.choose_servers().len()), (3, 1, 2));
    let first = &fake.polls()[0];
    assert_eq!((first.param("RID").as_deref(), first.param("SID").as_deref()), (Some("rpc"), Some("fakeS001")));
}

/// Every file in `fixtures/googlechat/`, with its name.
fn fixture_files() -> Vec<(String, String)> {
    let dir = format!("{}/tests/fixtures/googlechat", env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir).unwrap().flatten()
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(entry.path()).unwrap()))
        .collect();
    files.sort();
    files
}

/// Runs of `wanted(char)` characters exactly `length` long.
fn runs(text: &str, length: usize, wanted: impl Fn(char) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut run = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if wanted(c) {
            run.push(c);
        } else {
            if run.len() == length {
                found.push(run.clone());
            }
            run.clear();
        }
    }
    found
}

#[test]
fn the_fixtures_hold_only_invented_values_and_the_readme_names_each() {
    let files = fixture_files();
    let readme = &files.iter().find(|(name, _)| name == "README.md").expect("a README").1;
    for (name, text) in &files {
        if name != "README.md" {
            assert!(readme.contains(&format!("`{name}`")), "the README does not say what {name} is");
        }
        // The checks design-v2 §6.1 asks of fixtures.
        for domain in ["@gmail.com", "@google.com", "@googlemail.com"] {
            assert!(!text.contains(domain), "{name} holds an address at {domain}");
        }
        for id in runs(text, 21, |c| c.is_ascii_digit()) {
            assert!([ME, ADA, BO].contains(&id.as_str()), "{name} holds an account id that is not one of ours: {id}");
        }
        for hex in runs(text, 32, |c| c.is_ascii_hexdigit()) {
            assert_eq!(hex, HANDLE, "{name} holds a 32-hex value that is not the fake handle");
        }
        for id in runs(text, 10, |c| c.is_ascii_alphanumeric()).iter().filter(|id| id.starts_with("AAAA")) {
            assert!(id.contains("fake"), "{name} holds a conversation id that is not marked fake: {id}");
        }
        assert!(!text.contains("SID=") || text.contains("SID=fake"), "{name} holds a cookie value that is not fake");
    }
}

// The adapter through chatd's socket. Ignored until step G joins the adapter.

fn key(id: &str) -> Key {
    Key { network: Network::GoogleChat, account: ME.to_owned(), id: id.to_owned() }
}

/// Our id for a space (`s.<id>`) or a direct message (`d.<id>`), design §2.
fn ours(id: &str) -> Key {
    key(&format!("{}.{id}", if fake::is_direct(id) { "d" } else { "s" }))
}

fn account() -> AccountKey {
    AccountKey { network: Network::GoogleChat, account: ME.to_owned() }
}

/// A fake Google Chat and a chatd in a scratch directory, signed in to it (or not).
struct World {
    fake: Arc<Fake>,
    child: Child,
    dir: PathBuf,
}

impl World {
    fn start() -> World {
        World::with(Some(fake::session_json(agent())), &[])
    }

    fn with(session: Option<String>, vars: &[(&str, &str)]) -> World {
        World::on(Fake::start(), session, vars)
    }

    fn on(fake: Arc<Fake>, session: Option<String>, vars: &[(&str, &str)]) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // Short path: a unix socket address holds about 100 bytes.
        let dir = std::path::absolute(format!("/tmp/tinyclient-gchat-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = std::fs::File::create(dir.join("stderr.log")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_chatd"));
        command
            .env("TINYCLIENT_DIR", &dir)
            .env("TINYCLIENT_GOOGLECHAT_API", &fake.base)
            .env("TINYCLIENT_MEDIA_HOSTS", "127.0.0.1")
            // [proposed] A shorter silence deadline for the long poll (design §5.3 point 8: 60 s).
            // A glue that does not read it still passes, only slower.
            .env("TINYCLIENT_GOOGLECHAT_QUIET_MS", "3000")
            .env_remove("TINYCLIENT_SESSION_GOOGLECHAT");
        for network in Network::ALL {
            command.env_remove(format!("TINYCLIENT_SESSION_{}", network.slug().to_uppercase()));
        }
        if let Some(session) = session {
            command.env("TINYCLIENT_SESSION_GOOGLECHAT", session);
        }
        for (name, value) in vars {
            command.env(name, value);
        }
        let child = command.stderr(Stdio::from(log)).spawn().unwrap();
        let world = World { fake, child, dir };
        let deadline = Instant::now() + Duration::from_secs(10);
        while ChatStream::connect(&world.dir.join("chat.sock")).is_err() {
            assert!(Instant::now() < deadline, "chatd did not open its socket");
            sleep(Duration::from_millis(10));
        }
        world
    }

    fn ask(&self, request: Request) -> Response {
        let mut stream = ChatStream::connect(&self.dir.join("chat.sock")).unwrap();
        write_frame(&mut stream, &request).unwrap();
        read_frame(&mut stream).unwrap()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default()
    }

    /// Asks again until `look` finds what it is waiting for.
    fn until<T>(&self, what: &str, look: impl FnMut() -> Option<T>) -> T {
        self.within(Duration::from_secs(20), what, look)
    }

    fn within<T>(&self, limit: Duration, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(found) = look() {
                return found;
            }
            if Instant::now() > deadline {
                let asked: Vec<String> = self.fake.calls().iter().map(|call| format!("{} {}?{}", call.method, call.path, call.query)).collect();
                panic!("waited {limit:?} for {what}; Google Chat was asked: {asked:#?}\nchatd said:\n{}", self.stderr());
            }
            sleep(Duration::from_millis(40));
        }
    }

    fn status(&self) -> Option<protocol::AccountStatus> {
        match self.ask(Request::Status) {
            Response::Status { accounts, .. } => accounts.into_iter().find(|status| status.key == account()),
            other => panic!("{other:?}"),
        }
    }

    /// Where a `Wait` for what changes next starts.
    fn seq(&self) -> u64 {
        match self.ask(Request::Status) {
            Response::Status { seq, .. } => seq,
            other => panic!("{other:?}"),
        }
    }

    /// Waits for a change `find` picks out, from `since`. A sign-in's last step comes this way:
    /// asking `SignInBegin` again after it ended begins a new one.
    fn changed<T>(&self, mut since: u64, what: &str, mut find: impl FnMut(&Change) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no change: {what}; chatd said:\n{}", self.stderr());
            let Response::Changes { seq, changes, .. } = self.ask(Request::Wait { since }) else { panic!("no changes") };
            since = seq;
            if let Some(found) = changes.iter().find_map(&mut find) {
                return found;
            }
        }
    }

    fn conversation(&self, conversation: &Key) -> Option<Conversation> {
        match self.ask(Request::Conversation { conversation: conversation.clone() }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn messages(&self, conversation: &Key) -> Vec<Message> {
        match self.ask(Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 100 }) {
            Response::Messages { messages, .. } => messages,
            _ => Vec::new(),
        }
    }

    /// Connected, with the listing written and the long poll open.
    fn ready(&self) {
        self.until("Google Chat to connect", || self.status().filter(|status| status.link == Link::Connected));
        self.until("the listing", || self.conversation(&ours(ORCHARD)));
        self.until("the long poll", || self.fake.polling().then_some(()));
    }

    /// Waits until no RPC has come for `quiet`, so the warms at connect are done.
    fn settled(&self, quiet: Duration) {
        let mut seen = self.fake.rpcs().len();
        let mut since = Instant::now();
        self.until("the calls at connect to end", || {
            let now = self.fake.rpcs().len();
            if now != seen {
                (seen, since) = (now, Instant::now());
            }
            (since.elapsed() >= quiet).then_some(())
        });
    }

    fn send(&self, conversation: &Key, client_id: &str, text: &str) -> Message {
        let asked = Request::Send { conversation: conversation.clone(), client_id: client_id.to_owned(), text: text.to_owned(), reply_to: None, with: Default::default() };
        match self.ask(asked) {
            Response::Sent { message } => message,
            other => panic!("{other:?}"),
        }
    }

    fn sign_in(&self, input: Option<SignInInput>) -> SignInStep {
        let request = match input {
            None => Request::SignInBegin { network: Network::GoogleChat },
            Some(input) => Request::SignInAnswer { network: Network::GoogleChat, input },
        };
        match self.ask(request) {
            Response::SignIn { network: Network::GoogleChat, step } => step,
            other => panic!("{other:?}"),
        }
    }

    /// The session chatd saved in the scratch directory.
    fn saved(&self) -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("session.googlechat")).ok()?).ok()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// An 11-character id from `[A-Za-z0-9_-]`, as the web client makes for `create_topic` (V16).
fn is_client_id(id: &str) -> bool {
    id.len() == 11 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[test]
fn connecting_lists_the_conversations_from_the_page_and_opens_one_long_poll() {
    let world = World::start();
    world.ready();

    let status = world.status().unwrap();
    assert_eq!((status.name.as_str(), status.me.as_str(), status.link), (ME_NAME, ME, Link::Connected));

    // The tree comes from the inline listing: no listing call at all (design §5.7).
    let row = |id: &str| world.conversation(&ours(id));
    let ada = world.until("the direct message", || row(DM_ADA));
    assert_eq!((ada.kind, ada.title.as_str(), ada.unread), (ConversationKind::Direct, "Ada Example", 1));
    let orchard = row(ORCHARD).unwrap();
    assert_eq!((orchard.title.as_str(), orchard.unread), ("Orchard Notes", 2));
    assert_ne!(orchard.kind, ConversationKind::Direct);
    let fernhill = row(FERNHILL).unwrap();
    assert_eq!((fernhill.title.as_str(), fernhill.unread), ("Fernhill Collective", 0));
    // Hidden, and one the user is not in, are left out (design §3.4 U5).
    assert!(row(HIDDEN).is_none_or(|row| row.hidden), "the hidden direct message is shown");
    assert!(row(OUTSIDE).is_none(), "a space I am not in is listed");
    assert!(world.fake.rpc("paginated_world").is_empty(), "the listing was asked for although the page had it");

    // Connecting is one page, one chooseServer, one init and one long poll; nothing else on
    // the channel, and no heartbeat (design §5.5).
    let calls = world.fake.calls();
    assert_eq!(world.fake.bootstraps().len(), 1);
    assert_eq!((world.fake.choose_servers().len(), world.fake.inits().len()), (1, 1));
    assert!(world.fake.forwards().is_empty(), "a watch was added beyond the events watch");
    assert!(world.fake.rpc("heartbeat").is_empty());
    assert!(world.fake.rpc("get_self_user_status").is_empty(), "who I am is on the page (V1)");
    assert_eq!(world.fake.open_polls(), 1);
    // At most five warms, each for an unread conversation.
    let warmed: Vec<String> = world.fake.rpc("list_topics").iter().filter_map(|call| call.conversation()).collect();
    assert!(warmed.len() <= 5 && warmed.iter().all(|id| id == DM_ADA || id == ORCHARD), "warmed {warmed:?}");

    for call in &calls {
        assert_eq!(call.header("user-agent"), Some(agent()), "{} was asked as another browser", call.path);
        assert!(call.header("authorization").is_none() && call.header("x-goog-authuser").is_none_or(|user| user == "0"));
    }
    let page = &world.fake.bootstraps()[0];
    assert!(page.query.is_empty(), "the bootstrap has no query (V1)");
    assert_eq!(page.header("cookie").unwrap().split("; ").count(), fake::COOKIES.len(), "every cookie is sent");

    // chooseServer and init carry the registration's key and handle (V5, V6), no XSRF.
    let chosen = &world.fake.choose_servers()[0];
    assert_eq!(chosen.param("key").as_deref(), Some(KEY));
    assert!(chosen.header("content-type").is_some_and(|kind| kind.starts_with("application/json+protobuf")));
    assert!(chosen.header("x-framework-xsrf-token").is_none());
    let body = chosen.json();
    assert_eq!(field(&body, 1).and_then(|request| field(request, 4)), Some(&json!([9, 5])));
    assert!(chosen.body.contains(HANDLE) && chosen.body.contains("user-targeted-changes"));
    let init = &world.fake.inits()[0];
    assert_eq!((init.param("VER").as_deref(), init.param("CVER").as_deref(), init.param("gsessionid").as_deref()), (Some("8"), Some("22"), Some("fakeGSESSION0001")));
    assert!(init.param("RID").and_then(|rid| rid.parse::<u32>().ok()).is_some_and(|rid| (10_000..100_000).contains(&rid)));
    assert_eq!(init.header("x-webchannel-content-type"), Some("application/json+protobuf"));
    let form = init.form();
    assert_eq!((form.get("count").map(String::as_str), form.get("ofs").map(String::as_str)), (Some("1"), Some("0")));
    let watch = &form["req0___data__"];
    assert!(watch.contains(HANDLE) && watch.contains("userTargeted") && watch.contains("events") && watch.contains("[9,5]"), "{watch}");
    let poll = &world.fake.polls()[0];
    assert_eq!((poll.param("RID").as_deref(), poll.param("SID").as_deref(), poll.param("CI").as_deref()), (Some("rpc"), Some("fakeS001"), Some("0")));
    assert!(poll.header("x-framework-xsrf-token").is_none());
}

#[test]
fn every_rpc_counts_up_carries_the_token_and_the_header_and_names_its_conversation() {
    let world = World::start();
    world.ready();
    world.until("the direct message's history", || Some(world.messages(&ours(FERNHILL))).filter(|messages| !messages.is_empty()));
    world.send(&ours(FERNHILL), "c-1", "See you at ten.");
    world.until("the send", || world.fake.rpc("create_topic").pop());
    world.settled(Duration::from_secs(1));

    let rpcs = world.fake.rpcs();
    assert!(!rpcs.is_empty());
    // `c` is 1, 2, 3... per bootstrap, shared by both threads (V3).
    let mut counters: Vec<u32> = rpcs.iter().map(|call| call.counter().expect("every call has c")).collect();
    counters.sort();
    assert_eq!(counters, (1..=rpcs.len() as u32).collect::<Vec<_>>());
    for call in &rpcs {
        let method = call.rpc().unwrap();
        assert_eq!(call.method, "POST");
        assert_eq!(call.header("x-framework-xsrf-token"), Some("fakeXSRF0001"), "{method}");
        assert!(call.header("content-type").is_some_and(|kind| kind.starts_with("application/json")), "{method}");
        // Google's own origin, or the fake's when the adapter writes the moved base [U].
        let origins = ["https://chat.google.com".to_owned(), world.fake.base.clone()];
        assert!(call.header("origin").is_some_and(|origin| origins.iter().any(|known| known == origin)), "{method}: origin");
        assert!(call.header("referer").is_some_and(|referer| origins.iter().any(|known| referer == format!("{known}/"))), "{method}: referer");
        assert_eq!(call.header("accept-language"), Some(LOCALE));
        assert!(call.header("x-goog-encode-response-if-executable").is_none() && call.param("alt").is_none() && call.param("key").is_none());
        // The header: [stamp, 3, 1, locale, capabilities] (V3); a call stamp only on writes.
        let header = call.common_fields().unwrap_or_else(|| panic!("{method} has no common header"));
        assert_eq!((field(&header, 2).and_then(int), field(&header, 3).and_then(int), field(&header, 4)), (Some(3), Some(1), Some(&json!(LOCALE))), "{method}");
        assert_eq!(field(&header, 5).and_then(Value::as_array).map(Vec::len), Some(78), "{method}: the capability array");
        // A write's call stamp is 18 to 20 digits, written as text since 20 digits pass i64.
        let stamp = field(&header, 1).cloned().unwrap_or(Value::Null);
        match method {
            "create_topic" | "mark_group_readstate" => assert!(
                stamp.as_str().is_some_and(|id| (18..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0')),
                "{method} has no call stamp: {stamp}"
            ),
            _ => assert_eq!(int(&stamp), Some(0), "{method} has a call stamp"),
        }
        // `x-goog-chat-space-id` only on calls about one conversation, and it names that one.
        match call.conversation() {
            Some(id) => assert_eq!(call.header("x-goog-chat-space-id"), Some(id.as_str()), "{method}"),
            None => assert!(call.header("x-goog-chat-space-id").is_none(), "{method}"),
        }
    }
}

#[test]
fn opening_a_conversation_asks_one_page_and_shows_it_oldest_first_without_system_lines() {
    let world = World::start();
    world.ready();
    let fernhill = ours(FERNHILL);
    let messages = world.until("Fernhill's newest page", || Some(world.messages(&fernhill)).filter(|messages| messages.len() >= 3));

    let ids: Vec<&str> = messages.iter().map(|message| message.id.as_str()).collect();
    assert_eq!(ids, ["fakeMsg0001", "fakeMsg0002", "fakeMsg0004"], "in order, without the system line");
    assert_eq!(messages[0].text, "Morning, all. The seed swap is on Saturday.");
    assert_eq!((messages[0].sender.id.as_str(), messages[0].outgoing), (ADA, false));
    assert_eq!((messages[2].sender.id.as_str(), messages[2].outgoing), (ME, true));

    let asked: Vec<fake::Call> = world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(FERNHILL)).collect();
    assert_eq!(asked.len(), 1, "one page");
    let call = &asked[0];
    // The captured fields (V13a): 2 page size, 4 the anchor at 4.5, 5 flags, 6 and 7, 8 the ref.
    assert_eq!(call.field(2).and_then(|size| int(&size)), Some(32));
    assert!(call.field(4).and_then(|anchor| field(&anchor, 5).cloned()).and_then(|time| time.as_array().and_then(|time| time.first().and_then(int))).is_some());
    assert_eq!(call.field(5), Some(json!([3, 1, 4])));
    assert_eq!((call.field(6).and_then(|n| int(&n)), call.field(7).and_then(|n| int(&n))), (Some(1000), Some(20)));
    assert_eq!(call.field(8), Some(json!([[FERNHILL]])));
    assert!(call.field(1).is_none() && call.field(3).is_none());

    // A direct message asks 40 with its own flags.
    world.until("Ada's page", || Some(world.messages(&ours(DM_ADA))).filter(|messages| messages.len() == 2));
    let direct = world.fake.rpc("list_topics").into_iter().find(|call| call.conversation().as_deref() == Some(DM_ADA)).unwrap();
    assert_eq!((direct.field(2).and_then(|size| int(&size)), direct.field(5)), (Some(40), Some(json!([3, 4]))));
    assert_eq!(direct.field(8), Some(json!([null, null, [DM_ADA]])));
}

#[test]
fn a_send_goes_as_create_topic_and_its_echo_on_the_stream_is_not_a_second_message() {
    let world = World::start();
    world.ready();
    let fernhill = ours(FERNHILL);
    world.until("Fernhill's page", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));

    let pending = world.send(&fernhill, "c-42", "Bringing the seed trays.");
    assert!(matches!(pending.state, SendState::Pending), "{pending:?}");
    let call = world.until("create_topic", || world.fake.rpc("create_topic").pop());
    let id = call.field(7).and_then(|id| id.as_str().map(str::to_owned)).unwrap();
    assert!(is_client_id(&id), "field 7 is not an 11-character id: {id}");
    assert_eq!(call.field(2), Some(json!("Bringing the seed trays.")));
    assert_eq!(call.field(5), Some(json!([[FERNHILL]])));
    assert!(call.field(4).is_none(), "field 4 is not sent (V16)");
    assert_eq!((call.field(6), call.field(9)), (Some(json!([1])), Some(json!([1]))));
    assert!(call.field(8).is_some_and(|history| history == json!(true) || history == json!(1)));
    assert_eq!(call.header("x-goog-chat-space-id"), Some(FERNHILL));

    // The reply answers the send; the echo (same id, pushed by the fake) adds nothing.
    let sent = world.until("the send to settle", || {
        world.messages(&fernhill).into_iter().find(|message| message.client_id.as_deref() == Some("c-42") && message.state == SendState::Sent)
    });
    assert_eq!((sent.id.as_str(), sent.text.as_str(), sent.outgoing), (id.as_str(), "Bringing the seed trays.", true));
    world.until("the echo to be read", || (world.fake.aid() >= 3).then_some(()));
    sleep(Duration::from_millis(500));
    let copies = world.messages(&fernhill).into_iter().filter(|message| message.text == "Bringing the seed trays.").count();
    assert_eq!(copies, 1, "the echo was shown as a second message");
    assert_eq!(world.fake.rpc("create_topic").len(), 1);
}

#[test]
fn marking_read_sends_one_mark_group_readstate_with_the_messages_time() {
    let world = World::start();
    world.ready();
    let orchard = ours(ORCHARD);
    let messages = world.until("Orchard's page", || Some(world.messages(&orchard)).filter(|messages| messages.len() == 3));
    let newest = messages.last().unwrap();
    assert_eq!(newest.id, "fakeMsg0013");

    world.ask(Request::MarkRead { conversation: orchard.clone(), message_id: newest.id.clone() });
    let call = world.until("mark_group_readstate", || world.fake.rpc("mark_group_readstate").pop());
    assert_eq!(call.field(1), Some(json!([[ORCHARD]])));
    // The message's own time in µs: fakeMsg0013 was made at T0 + 22 min.
    assert_eq!(call.field(2).and_then(|time| int(&time)), Some(fake::T0 + 22 * 60_000_000));
    assert_eq!(call.header("x-goog-chat-space-id"), Some(ORCHARD));
    world.until("the row to be read", || world.conversation(&orchard).filter(|row| row.unread == 0));
    sleep(Duration::from_millis(500));
    assert_eq!(world.fake.rpc("mark_group_readstate").len(), 1);
}

#[test]
fn a_pushed_message_appears_with_no_request_and_a_read_elsewhere_clears_the_count() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(1));
    let before = world.fake.rpcs().len();

    world.fake.push_message(ORCHARD, "fakeMsg0101", ADA, "The gate code changed.");
    let orchard = ours(ORCHARD);
    let arrived = world.until("the pushed message", || world.messages(&orchard).into_iter().find(|message| message.id == "fakeMsg0101"));
    assert_eq!((arrived.text.as_str(), arrived.sender.id.as_str(), arrived.outgoing), ("The gate code changed.", ADA, false));
    world.until("the count to rise", || world.conversation(&orchard).filter(|row| row.unread == 3));

    world.fake.push_read_elsewhere(ORCHARD, fake::now_us());
    world.until("the count to clear", || world.conversation(&orchard).filter(|row| row.unread == 0));
    assert_eq!(world.fake.rpcs().len(), before, "a push caused a request");
}

#[test]
fn idle_is_one_open_poll_and_nothing_else() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(3));
    let (rpcs, chosen, inits, polls) = (world.fake.rpcs().len(), world.fake.choose_servers().len(), world.fake.inits().len(), world.fake.polls().len());

    // Watermark batches, as a server keeps an idle stream alive (live findings 2: one every
    // 20 s; here every second). Nothing goes out.
    for _ in 0..15 {
        world.fake.push_watermark();
        sleep(Duration::from_secs(1));
        assert!(world.fake.open_polls() <= 1, "two long polls at once");
    }
    assert_eq!(world.fake.rpcs().len(), rpcs, "an idle session made an RPC: {:?}", world.fake.rpcs().last().map(|call| call.path.clone()));
    assert!(world.fake.rpc("heartbeat").is_empty(), "a heartbeat was sent");
    assert!(world.fake.forwards().is_empty(), "a forward POST was sent while idle");
    assert!(world.fake.refresh_creds().is_empty(), "refreshCreds while the poll was held: only a poll the server ends brings one");
    assert_eq!((world.fake.choose_servers().len(), world.fake.inits().len()), (chosen, inits));
    // The batches keep the one poll open: no new GET for each one.
    assert_eq!(world.fake.polls().len(), polls, "the poll was opened again while data was flowing");
    assert_eq!(world.status().unwrap().link, Link::Connected);
}

#[test]
fn silence_ends_the_poll_within_the_deadline_and_a_new_one_carries_the_same_sid_and_aid() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    // (The settle may already have outlasted one deadline; what counts is from this byte on.)
    let before = world.fake.aid();
    world.fake.push_noop();
    world.until("the noop to be read", || (world.fake.aid() > before).then_some(()));
    let aid = world.fake.aid();
    let polls = world.fake.polls().len();
    let rpcs = world.fake.rpcs().len();
    let quiet_from = Instant::now();

    // No byte at all: the read deadline (60 s; 3 s here through TINYCLIENT_GOOGLECHAT_QUIET_MS)
    // ends the poll, and the next one opens within a read tick of it.
    let again = world.within(Duration::from_secs(8), "a new long poll after the silence", || world.fake.polls().get(polls).cloned());
    assert!(quiet_from.elapsed() >= Duration::from_millis(2500), "the poll was given up before the deadline");
    assert_eq!(again.param("SID").as_deref(), Some("fakeS001"));
    assert_eq!(again.param("AID"), Some(aid.to_string()));
    assert_eq!(again.param("t").as_deref(), Some("1"));
    assert_eq!((world.fake.choose_servers().len(), world.fake.inits().len(), world.fake.bootstraps().len()), (1, 1, 1));
    // Our own deadline is not the server ending the poll: no refreshCreds, and no /api call.
    sleep(Duration::from_millis(500));
    assert!(world.fake.refresh_creds().is_empty(), "a silence brought refreshCreds");
    assert_eq!(world.fake.rpcs().len(), rpcs);
    assert_eq!(world.status().unwrap().link, Link::Connected);
}

#[test]
fn a_poll_the_server_ends_is_replaced_at_once_on_the_same_sid_with_one_refresh_creds() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    let (polls, rpcs) = (world.fake.polls().len(), world.fake.rpcs().len());
    let aid = world.fake.aid();

    // The server ends the poll (it does every ~4 min, live findings 2 V8): a new GET at once,
    // same SID and AID, no new session, then one refreshCreds with the session's token.
    let ended = Instant::now();
    world.fake.end_poll();
    let again = world.within(Duration::from_secs(2), "the poll to be replaced at once", || world.fake.polls().get(polls).cloned());
    assert!(ended.elapsed() < Duration::from_secs(2));
    assert_eq!((again.param("SID").as_deref(), again.param("AID")), (Some("fakeS001"), Some(aid.to_string())));
    let refresh = world.within(Duration::from_secs(2), "refreshCreds", || world.fake.refresh_creds().pop());
    assert!(refresh.at >= again.at, "refreshCreds went out before the poll was replaced");
    assert_eq!(refresh.json(), json!([CHANNEL_TOKEN]));
    assert_eq!((refresh.param("key").as_deref(), refresh.param("gsessionid").as_deref(), refresh.param("SID")), (Some(KEY), Some("fakeGSESSION0001"), None));
    assert!(refresh.header("content-type").is_some_and(|kind| kind.starts_with("application/json+protobuf")));
    assert!(refresh.header("x-framework-xsrf-token").is_none());

    // A second end soon after: replaced again, and no second refreshCreds so soon.
    world.fake.end_poll();
    let after = world.within(Duration::from_secs(2), "the poll to be replaced again", || world.fake.polls().get(polls + 1).cloned());
    assert_eq!(after.param("SID").as_deref(), Some("fakeS001"));
    sleep(Duration::from_secs(1));
    assert_eq!(world.fake.refresh_creds().len(), 1);
    assert_eq!((world.fake.choose_servers().len(), world.fake.inits().len(), world.fake.rpcs().len()), (1, 1, rpcs));
    assert!(world.fake.forwards().is_empty() && world.fake.rpc("heartbeat").is_empty());
    world.fake.push_message(DM_ADA, "fakeMsg0151", ADA, "Still on the same session.");
    world.until("a message on the replaced poll", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0151"));
}

#[test]
fn a_lost_session_is_chosen_again_and_resumes_the_stream_with_no_page_and_no_repair() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    // A watermark batch on the events watch: the point the next session resumes from.
    let mark = fake::now_us();
    world.fake.push(Push::Data(fake::watermark_at("1", mark)));
    world.until("the watermark to be read", || (world.fake.aid() >= 3).then_some(()));
    let rpcs = world.fake.rpcs().len();

    world.fake.lose_session();
    world.until("a new session", || (world.fake.inits().len() == 2 && world.fake.polling()).then_some(()));
    assert_eq!(world.fake.choose_servers().len(), 2);
    assert_eq!(world.fake.bootstraps().len(), 1, "a lost SID needs no new page (design §5.4)");
    let refused = world.fake.polls().iter().filter(|call| call.param("SID").as_deref() == Some("fakeS001")).count();
    assert!(refused >= 2, "the old SID was not tried once more");
    let current = world.fake.polls().last().unwrap().clone();
    assert_eq!((current.param("SID").as_deref(), current.param("gsessionid").as_deref()), (Some("fakeS002"), Some("fakeGSESSION0002")));

    // chooseServer again carries the time at field 3 (live findings 2, V10).
    let chosen = world.fake.choose_servers()[1].json();
    assert!(field(&chosen, 3).and_then(Value::as_i64).is_some_and(|at| (fake::now_us() - at).abs() < 60_000_000), "{chosen}");
    // The init resumes the same watch from the watermark: id 1, field 1 = it, 8 and 9 = 1, 2.
    assert_eq!(world.fake.inits()[1].added_watches(), [(1, mark, 1, 2)]);

    // The resume was accepted, so nothing was missed: no listing, no catch-up, no page.
    world.settled(Duration::from_secs(2));
    assert_eq!(world.fake.rpcs().len(), rpcs, "a resumed session made /api calls: {:?}", world.fake.rpcs().last().map(|call| call.path.clone()));
    assert!(world.fake.forwards().is_empty());
    assert_eq!(world.status().unwrap().link, Link::Connected);

    // Delivery works on the new session.
    world.fake.push_message(DM_ADA, "fakeMsg0201", ADA, "Back online.");
    world.until("the message after the restart", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0201"));
}

#[test]
fn a_refused_choose_server_renews_the_registration_with_one_call_and_loads_the_page_only_when_that_fails() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(1));

    // Refused once: the registration is renewed with paginated_world (field 9 = 1, live findings
    // 2 change 9), and chooseServer works with the one in its field 10. No page.
    world.fake.refuse_choose_server(1);
    world.fake.lose_session();
    world.until("a new session after the renewal", || (world.fake.inits().len() == 2 && world.fake.polling()).then_some(()));
    assert_eq!(world.fake.bootstraps().len(), 1, "a page was loaded although the renewal worked");
    assert_eq!(world.fake.choose_servers().len(), 3);
    let renewals = world.fake.rpc("paginated_world");
    assert_eq!(renewals.len(), 1);
    assert_eq!(renewals[0].field(9).and_then(|renew| int(&renew)), Some(1));
    world.settled(Duration::from_secs(2));
    assert_eq!(world.fake.rpc("paginated_world").len(), 1, "the renewal's listing was asked for again");

    // Refused twice: the renewal does not help, so one new page.
    world.fake.refuse_choose_server(2);
    world.fake.lose_session();
    world.until("a new session after a new page", || (world.fake.inits().len() == 3 && world.fake.polling()).then_some(()));
    assert_eq!(world.fake.bootstraps().len(), 2, "one new page, not more");
    assert_eq!(world.fake.choose_servers().len(), 6, "refused, renewed, refused, page, chosen");
    assert_eq!(world.fake.rpc("paginated_world").len(), 2);
    // After the new page, RPCs carry its token and count from 1 again (V3).
    world.fake.push_message(FERNHILL, "fakeMsg0301", BO, "Anyone seen my gloves?");
    world.until("the message", || world.messages(&ours(FERNHILL)).into_iter().find(|message| message.id == "fakeMsg0301"));
    world.send(&ours(FERNHILL), "c-7", "On the bench.");
    let send = world.until("the send", || world.fake.rpc("create_topic").pop());
    assert_eq!(send.header("x-framework-xsrf-token"), Some("fakeXSRF0002"));
    let after: Vec<u32> = world.fake.rpcs().iter().filter(|call| call.header("x-framework-xsrf-token") == Some("fakeXSRF0002")).filter_map(fake::Call::counter).collect();
    assert!(after.contains(&1), "c did not start again at 1 after the new page: {after:?}");
}

#[test]
fn a_registration_past_its_ttl_is_renewed_with_paginated_world_and_no_page() {
    let fake = Fake::start();
    // The page's registration was made 4000 s ago; it lives 3600 s.
    fake.set_registration_age(4000);
    let world = World::on(fake, Some(fake::session_json(agent())), &[]);
    world.ready();
    world.settled(Duration::from_secs(2));

    // TTL is looked at only when the ladder reaches it: connecting used the page's as it was.
    assert_eq!(world.fake.choose_servers().len(), 1);
    world.fake.lose_session();
    world.until("a new session on a renewed registration", || (world.fake.inits().len() == 2 && world.fake.polling()).then_some(()));
    // No chooseServer with the old registration, no page: one paginated_world with field 9 = 1.
    assert_eq!((world.fake.bootstraps().len(), world.fake.choose_servers().len()), (1, 2));
    let renewal = world.until("the renewal", || world.fake.rpc("paginated_world").pop());
    assert_eq!(renewal.field(9).and_then(|renew| int(&renew)), Some(1));
    assert!(renewal.at < world.fake.choose_servers()[1].at, "chooseServer went before the renewal");
    let sections = renewal.field(2).and_then(|sections| sections.as_array().cloned()).unwrap_or_default();
    assert_eq!(sections.len(), 4, "the browser's four-section refresh (live findings 3, D1)");
    assert!(sections.iter().all(|section| field(section, 1).and_then(int) == Some(30)));
    world.settled(Duration::from_secs(2));
    assert_eq!(world.fake.rpc("paginated_world").len(), 1, "the listing was asked for again after the renewal");
    assert!(world.fake.rpc("list_topics").iter().all(|call| call.at < renewal.at), "a history page was asked for after the renewal");
    assert_eq!(world.status().unwrap().link, Link::Connected);

    // The renewed registration is fresh: the next lost session needs no renewal.
    world.fake.lose_session();
    world.until("another new session", || (world.fake.inits().len() == 3 && world.fake.polling()).then_some(()));
    world.settled(Duration::from_secs(1));
    assert_eq!((world.fake.bootstraps().len(), world.fake.choose_servers().len(), world.fake.rpc("paginated_world").len()), (1, 3, 1));
    world.fake.push_message(DM_ADA, "fakeMsg0251", ADA, "Renewed.");
    world.until("a message on the renewed registration", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0251"));
}

#[test]
fn a_refused_resume_replaces_the_watch_and_catches_up_the_user_and_the_open_conversation_once_each() {
    let world = World::start();
    world.ready();
    let fernhill = ours(FERNHILL);
    world.until("Fernhill's page", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));
    // Fernhill is on screen, and a message there gives the revision the catch-up starts from.
    world.ask(Request::Watch(Watching { conversation: Some(fernhill.clone()), ..Watching::default() }));
    world.fake.push_message(FERNHILL, "fakeMsg0501", BO, "Before the gap.");
    world.until("the message before the gap", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0501"));
    world.settled(Duration::from_secs(2));
    let pages = world.fake.rpc("list_topics").len();

    // While there is no session: a message in the open conversation, one in a direct message,
    // and Orchard read on another device. None of it comes on the stream.
    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0502", ADA, "Said in the gap.");
    world.fake.miss_message(DM_ADA, "fakeMsg0503", ADA, "Also in the gap.");
    world.fake.miss_read(ORCHARD);
    world.fake.lose_session();

    // The resume is refused (live findings 2, V10): one forward POST removes watch 1 and adds a
    // fresh events watch, id 2, from now, with 8 and 9 = 0, 1.
    let forward = world.until("the watch to be replaced", || world.fake.forwards().pop());
    assert_eq!(forward.removed_watches(), [1]);
    let added = forward.added_watches();
    assert_eq!(added.len(), 1);
    assert_eq!((added[0].0, added[0].2, added[0].3), (2, 0, 1));
    assert!((fake::now_us() - added[0].1).abs() < 60_000_000);
    assert_eq!(forward.form().get("ofs").map(String::as_str), Some("1"));

    // Then the catch-up (live findings 2, V11): the listing with field 9 = 1, catch_up_user,
    // catch_up_group for the open conversation, in that order, once each.
    let group = world.until("catch_up_group", || world.fake.rpc("catch_up_group").pop());
    world.settled(Duration::from_secs(2));
    let (worlds, users, groups) = (world.fake.rpc("paginated_world"), world.fake.rpc("catch_up_user"), world.fake.rpc("catch_up_group"));
    assert_eq!((worlds.len(), users.len(), groups.len()), (1, 1, 1), "each repair call once");
    let (listing, user) = (&worlds[0], &users[0]);
    assert_eq!(listing.field(9).and_then(|renew| int(&renew)), Some(1));
    assert!(forward.at <= listing.at && listing.at < user.at && user.at < group.at, "out of order");

    let range = |call: &fake::Call, at: u32| {
        let range = call.field(at).unwrap();
        (field(&range, 1).and_then(Value::as_i64).expect("from, a number"), field(&range, 2).and_then(Value::as_i64).expect("to, a number"))
    };
    let (from, to) = range(user, 1);
    assert!(from < to && to <= fake::now_us(), "user range {from}..{to}");
    assert_eq!((user.field(2), user.field(3), user.field(4)), (Some(json!(2000)), Some(json!(2000)), Some(json!([8]))));
    assert!(user.header("x-goog-chat-space-id").is_none());
    let (from, to) = range(&group, 2);
    assert!(from < to, "group range {from}..{to}");
    assert_eq!(group.field(1), Some(json!([[FERNHILL]])));
    assert_eq!((group.field(3), group.field(4), group.field(5)), (Some(json!(500)), Some(json!(500)), Some(json!([1, 78]))));
    assert_eq!(group.header("x-goog-chat-space-id"), Some(FERNHILL));

    // What was missed is here, from the catch-up replies alone: no history page was asked for.
    let caught = world.until("the message in the open conversation", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0502"));
    assert_eq!((caught.text.as_str(), caught.sender.id.as_str()), ("Said in the gap.", ADA));
    world.until("the message in the direct message", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0503"));
    world.until("Orchard read elsewhere", || world.conversation(&ours(ORCHARD)).filter(|row| row.unread == 0));
    assert_eq!(world.fake.rpc("list_topics").len(), pages, "a history page was asked for although the catch-up was complete");
    assert_eq!(world.fake.bootstraps().len(), 1);
    assert_eq!(world.status().unwrap().link, Link::Connected);

    // Events now come on the fresh watch.
    world.fake.push_message(FERNHILL, "fakeMsg0504", BO, "After the gap.");
    world.until("a message on the fresh watch", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0504"));
}

#[test]
fn an_er_reply_fails_the_send_in_words_and_is_not_tried_again() {
    let world = World::start();
    world.ready();
    world.fake.script("create_topic", Reply::error(403, 7));
    let fernhill = ours(FERNHILL);
    world.send(&fernhill, "c-9", "This one will not go.");
    let reason = world.until("the send to fail", || {
        world.messages(&fernhill).into_iter().find_map(|message| match message.state {
            SendState::Failed { reason } if message.client_id.as_deref() == Some("c-9") => Some(reason),
            _ => None,
        })
    });
    assert!(!reason.is_empty() && !reason.contains("\"er\"") && !reason.contains(")]}'"), "not in words: {reason}");
    sleep(Duration::from_secs(2));
    assert_eq!(world.fake.rpc("create_topic").len(), 1, "a refused send was tried again");
    assert_eq!(world.status().unwrap().link, Link::Connected, "one refused call is not a lost sign-in");
}

#[test]
fn a_sign_in_page_expires_the_account_and_a_challenge_asks_for_the_browser() {
    let signed_out = Fake::start();
    signed_out.set_page(FakePage::SignIn);
    let world = World::on(signed_out, Some(fake::session_json(agent())), &[]);
    let status = world.until("the account to expire", || world.status().filter(|status| status.link == Link::Expired));
    assert!(!status.detail.is_empty(), "no words for the expired sign-in");
    sleep(Duration::from_secs(3));
    let calls = world.fake.calls();
    assert_eq!(calls.len(), 1, "requests after the sign-in page: {calls:#?}");

    let challenged = Fake::start();
    challenged.set_page(FakePage::Challenge);
    let world = World::on(challenged, Some(fake::session_json(agent())), &[]);
    let status = world.until("the account to need the browser", || world.status().filter(|status| !status.required.is_empty()));
    assert_ne!(status.link, Link::Connected);
    sleep(Duration::from_secs(3));
    assert_eq!(world.fake.calls().len(), 1, "a challenge was retried (rule 9)");
}

/// The failed send of `client_id` in `conversation`, and its reason.
fn failed_send(world: &World, conversation: &Key, client_id: &str) -> String {
    world.until("the send to fail", || {
        world.messages(conversation).into_iter().find_map(|message| match message.state {
            SendState::Failed { reason } if message.client_id.as_deref() == Some(client_id) => Some(reason),
            _ => None,
        })
    })
}

/// Asks for the page before the oldest stored message: the scroll-up, `Command::History`.
fn scroll_up(world: &World, conversation: &Key) {
    let oldest = world.messages(conversation).first().map(|message| message.id.clone()).expect("a stored message");
    world.ask(Request::Messages { conversation: conversation.clone(), page: Page::Before { id: oldest }, limit: 100 });
}

#[test]
fn a_lost_sign_in_on_a_command_stops_every_call_from_both_threads() {
    let world = World::start();
    world.ready();
    let orchard = ours(ORCHARD);
    world.until("Orchard's page", || Some(world.messages(&orchard)).filter(|messages| messages.len() == 3));
    world.settled(Duration::from_secs(2));

    // The scroll-up finds the sign-in gone.
    world.fake.script("list_topics", Reply::error(401, 16));
    let pages = world.fake.rpc("list_topics").len();
    scroll_up(&world, &orchard);
    world.until("the refused page", || (world.fake.rpc("list_topics").len() == pages + 1).then_some(()));
    sleep(Duration::from_millis(300));
    let rpcs = world.fake.rpcs().len();

    // From now on a send, a scroll-up and a read mark answer at once and call nothing.
    world.send(&orchard, "c-21", "Is anyone there?");
    assert_eq!(failed_send(&world, &orchard, "c-21"), "Google Chat needs you to sign in again.");
    scroll_up(&world, &orchard);
    world.ask(Request::MarkRead { conversation: orchard.clone(), message_id: "fakeMsg0013".into() });

    // The socket thread ends its session at its next wake: the account is expired.
    world.fake.push_watermark();
    world.until("the account to expire", || world.status().filter(|status| status.link == Link::Expired));
    sleep(Duration::from_secs(2));
    assert_eq!(world.fake.rpcs().len(), rpcs, "a call after the lost sign-in: {:?}", world.fake.rpcs().last().map(|call| call.path.clone()));
    assert!(world.fake.rpc("create_topic").is_empty() && world.fake.rpc("mark_group_readstate").is_empty());
}

#[test]
fn a_challenge_on_reconnect_stops_every_call_from_both_threads() {
    let world = World::start();
    world.ready();
    let orchard = ours(ORCHARD);
    world.until("Orchard's page", || Some(world.messages(&orchard)).filter(|messages| messages.len() == 3));
    world.settled(Duration::from_secs(2));

    // The session is lost and the ladder reaches a new page: Google wants the browser.
    world.fake.set_page(FakePage::Challenge);
    world.fake.refuse_choose_server(2);
    world.fake.lose_session();
    let status = world.until("the account to need the browser", || world.status().filter(|status| !status.required.is_empty()));
    assert_ne!(status.link, Link::Connected);
    let calls = world.fake.calls().len();

    // chatd itself refuses a send while the account is offline; a scroll-up and a read mark
    // reach the adapter, which calls nothing.
    scroll_up(&world, &orchard);
    world.ask(Request::MarkRead { conversation: orchard.clone(), message_id: "fakeMsg0013".into() });
    sleep(Duration::from_secs(3));
    assert_eq!(world.fake.calls().len(), calls, "a call after the challenge: {:?}", world.fake.calls().last().map(|call| call.path.clone()));
    assert!(world.fake.rpc("create_topic").is_empty() && world.fake.rpc("mark_group_readstate").is_empty());
}

#[test]
fn unread_conversations_are_warmed_once_however_often_the_first_connect_is_tried() {
    let fake = Fake::start();
    // The first two connects fail at the live channel, after the page and its listing.
    fake.refuse_choose_server(2);
    // A fetched page is not trusted for long, so a second warm would ask Google again.
    let world = World::on(fake, Some(fake::session_json(agent())), &[("TINYCLIENT_FRESH_MS", "0")]);
    world.ready();
    world.settled(Duration::from_secs(3));
    assert_eq!(world.fake.bootstraps().len(), 3, "three connects");
    // The direct message with Ada and Orchard are the unread ones (the fixture's counts 1 and 2).
    for unread in [DM_ADA, ORCHARD] {
        let pages: Vec<fake::Call> = world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(unread)).collect();
        assert_eq!(pages.len(), 1, "{unread} was warmed {} times", pages.len());
        // The listing's cursors were held before the warm: field 9 (the account revision) and
        // 10 (the conversation's revision) go with it.
        let page = &pages[0];
        assert!(page.field(9).is_some() && page.field(10).is_some(), "{unread} was warmed without the listing's cursors");
    }
    assert_eq!(world.fake.rpc("list_topics").len(), 2, "a conversation that is not unread was warmed");
}

#[test]
fn messages_for_conversations_the_tree_lacks_bring_one_listing_however_many_come() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    let (listings, aid) = (world.fake.rpc("paginated_world").len(), world.fake.aid());

    // A space the user is not in (never listed) twice, and two more the listing does not hold.
    world.fake.push_message(OUTSIDE, "fakeMsg0701", ADA, "Join us?");
    world.fake.push_message("AAAAfakeX1", "fakeMsg0702", ADA, "Over here.");
    world.fake.push_message("AAAAfakeX2", "fakeMsg0703", BO, "And here.");
    world.fake.push_message(OUTSIDE, "fakeMsg0704", ADA, "Still there?");
    world.until("the four messages to be read", || (world.fake.aid() >= aid + 4).then_some(()));
    world.settled(Duration::from_secs(2));
    assert_eq!(world.fake.rpc("paginated_world").len(), listings + 1, "one listing for all of them");
    assert!(world.conversation(&ours(OUTSIDE)).is_none(), "a space I am not in was listed");
}

#[test]
fn a_429_is_waited_out_once_and_a_second_is_given_up() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(1));
    let fernhill = ours(FERNHILL);

    world.fake.script("list_topics", Reply::too_many(2));
    world.messages(&fernhill);
    world.until("Fernhill's page after the wait", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));
    let asked: Vec<fake::Call> = world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(FERNHILL)).collect();
    assert_eq!(asked.len(), 2);
    assert!(asked[1].at - asked[0].at >= Duration::from_secs(2), "the retry did not wait for Retry-After");

    world.fake.script("create_topic", Reply::too_many(1));
    world.fake.script("create_topic", Reply::too_many(1));
    world.send(&fernhill, "c-11", "Twice limited.");
    world.until("the send to fail", || {
        world.messages(&fernhill).into_iter().find(|message| message.client_id.as_deref() == Some("c-11") && matches!(message.state, SendState::Failed { .. }))
    });
    sleep(Duration::from_secs(3));
    assert_eq!(world.fake.rpc("create_topic").len(), 2, "no third call after a second 429");
}

#[test]
fn a_reconnect_under_a_steady_429_asks_twice_says_so_and_waits_out_the_second_before_trying_again() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));

    // For as long as it lasts, each try of the ladder finds chooseServer refused and the renewal
    // limited.
    const RETRY_AFTER: Duration = Duration::from_secs(3);
    world.fake.refuse_choose_server(1000);
    for _ in 0..50 {
        world.fake.script("paginated_world", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    }
    world.fake.lose_session();
    let said = world.until("the account to say it was slowed", || world.status().map(|status| status.required).filter(|required| !required.is_empty()));
    assert!(said.contains("slow down"), "{said}");
    // Google stops limiting; the ladder has already given up.
    world.fake.refuse_choose_server(0);
    world.fake.unscript("paginated_world");

    // The next connect (keep_connected's) loads the page and works, and the words go.
    world.until("the next connect", || world.status().filter(|status| status.link == Link::Connected && status.required.is_empty()));
    world.settled(Duration::from_secs(2));
    // One try, one retry after the full Retry-After, and no more: the renewal itself does not
    // wait out a 429 of its own.
    let renewals = world.fake.rpc("paginated_world");
    assert_eq!(renewals.len(), 2, "a steady 429 was asked {} times", renewals.len());
    assert!(renewals[1].at - renewals[0].at >= RETRY_AFTER, "the retry did not wait out Retry-After");
    // The second 429's Retry-After is waited out before keep_connected tries again.
    let pages = world.fake.bootstraps();
    assert_eq!(pages.len(), 2, "one new page, from the next connect");
    assert!(pages[1].at - renewals[1].at >= RETRY_AFTER, "the next connect came before the second Retry-After");
}

#[test]
fn a_429_on_the_long_poll_is_waited_out_before_a_new_session_is_chosen() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(1));
    const RETRY_AFTER: Duration = Duration::from_secs(3);
    let polls = world.fake.polls().len();
    world.fake.limit_polls(1, RETRY_AFTER.as_secs() as u32);
    world.fake.end_poll();

    world.until("a new session", || (world.fake.choose_servers().len() == 2 && world.fake.polling()).then_some(()));
    let limited = world.fake.polls()[polls].clone();
    let chosen = world.fake.choose_servers()[1].clone();
    assert!(chosen.at - limited.at >= RETRY_AFTER, "chooseServer came {:?} after the 429", chosen.at - limited.at);
    assert_eq!(world.fake.bootstraps().len(), 1, "one 429 needs no new page");
    let status = world.status().unwrap();
    assert_eq!(status.link, Link::Connected);
    assert!(status.required.is_empty(), "one 429 was said on the account: {}", status.required);
}

/// The calls to `/api` after `after`, but for read marks, which the repair never sends.
fn calls_after(world: &World, after: Duration) -> Vec<fake::Call> {
    world.fake.rpcs().into_iter().filter(|call| call.at > after && call.rpc() != Some("mark_group_readstate")).collect()
}

/// Watches Fernhill, with its page and one message from the stream in the store.
fn watching_fernhill(world: &World) -> Key {
    world.ready();
    let fernhill = ours(FERNHILL);
    world.until("Fernhill's page", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));
    world.ask(Request::Watch(Watching { conversation: Some(fernhill.clone()), ..Watching::default() }));
    world.fake.push_message(FERNHILL, "fakeMsg0601", BO, "Before the gap.");
    world.until("the message before the gap", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0601"));
    world.settled(Duration::from_secs(2));
    fernhill
}

#[test]
fn a_429_in_a_repair_is_waited_out_then_one_page_brings_the_gap() {
    let world = World::start();
    let fernhill = watching_fernhill(&world);
    const RETRY_AFTER: Duration = Duration::from_secs(3);

    // The listing that starts the repair is limited: it is not asked again, nothing goes inside
    // its Retry-After, and then exactly one call, the open conversation's newest page, brings
    // what the gap held.
    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0602", ADA, "Said in the gap.");
    world.fake.script("paginated_world", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.lose_session();
    let listing = world.until("the limited listing", || world.fake.rpc("paginated_world").pop());
    world.until("the message from the gap", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0602"));
    world.settled(Duration::from_secs(2));
    let after = calls_after(&world, listing.at);
    assert_eq!(after.len(), 1, "after the 429: {:?}", after.iter().map(|call| call.rpc()).collect::<Vec<_>>());
    assert_eq!(after[0].rpc(), Some("list_topics"));
    assert_eq!(after[0].conversation().as_deref(), Some(FERNHILL));
    assert!(after[0].at - listing.at >= RETRY_AFTER, "the page came {:?} after the 429", after[0].at - listing.at);
    let status = world.status().unwrap();
    assert_eq!(status.link, Link::Connected);
    assert!(status.required.is_empty(), "one 429 was said on the account: {}", status.required);

    // The next repair: catch_up_user is limited, so neither catch_up_group follows nor the
    // catch-up is asked again; one page after the Retry-After brings the second gap.
    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0603", ADA, "Said in the second gap.");
    world.fake.script("catch_up_user", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.lose_session();
    let user = world.until("the limited catch_up_user", || world.fake.rpc("catch_up_user").pop());
    assert!(user.at > listing.at);
    world.until("the message from the second gap", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0603"));
    world.settled(Duration::from_secs(2));
    let after = calls_after(&world, user.at);
    assert_eq!(after.len(), 1, "after the 429: {:?}", after.iter().map(|call| call.rpc()).collect::<Vec<_>>());
    assert_eq!(after[0].rpc(), Some("list_topics"));
    assert!(after[0].at - user.at >= RETRY_AFTER, "the page came {:?} after the 429", after[0].at - user.at);

    // Delivery still works on the session.
    world.fake.push_message(FERNHILL, "fakeMsg0604", BO, "After the gaps.");
    world.until("a message after the repairs", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0604"));
}

#[test]
fn a_429_in_a_repair_and_on_its_retry_says_so_on_the_account() {
    let world = World::start();
    let fernhill = watching_fernhill(&world);
    const RETRY_AFTER: Duration = Duration::from_secs(2);

    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0602", ADA, "Said in the gap.");
    world.fake.script("paginated_world", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.script("list_topics", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.lose_session();
    let said = world.until("the account to say it was slowed", || world.status().map(|status| status.required).filter(|required| !required.is_empty()));
    assert!(said.contains("slow down"), "{said}");
    let listing = world.fake.rpc("paginated_world").pop().unwrap();
    world.settled(Duration::from_secs(2));
    // The retry was the one call, and it was not tried again.
    let after = calls_after(&world, listing.at);
    assert_eq!(after.len(), 1, "after the 429: {:?}", after.iter().map(|call| call.rpc()).collect::<Vec<_>>());
    assert_eq!(after[0].rpc(), Some("list_topics"));
    assert!(after[0].at - listing.at >= RETRY_AFTER, "the retry came {:?} after the 429", after[0].at - listing.at);
    assert!(world.messages(&fernhill).iter().all(|message| message.id != "fakeMsg0602"));
    // The next call that works (the stream's next poll) takes the words away.
    world.until("the words to go", || world.status().filter(|status| status.required.is_empty()));
}

/// Every request chatd made after `at` and within `span` of it: polls, chooseServer, the page and
/// `/api` calls alike.
fn calls_within(world: &World, at: Duration, span: Duration) -> Vec<String> {
    world
        .fake
        .calls()
        .into_iter()
        .filter(|call| call.at > at && call.at - at < span)
        .map(|call| format!("{} {} (+{:?})", call.method, call.path, call.at - at))
        .collect()
}

#[test]
fn a_long_retry_after_in_a_repair_keeps_the_stream_going_and_calls_nothing_early() {
    let world = World::start();
    let fernhill = watching_fernhill(&world);

    // Ten minutes: the stream goes on at once on the poll already open, and nothing at all is
    // asked of Google within the Retry-After, from either thread.
    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0602", ADA, "Said in the gap.");
    world.fake.script("paginated_world", Reply::too_many(600));
    world.fake.lose_session();
    let listing = world.until("the limited listing", || world.fake.rpc("paginated_world").pop());
    world.fake.push_message(FERNHILL, "fakeMsg0605", BO, "Right after.");
    world.within(Duration::from_secs(5), "the stream to go on", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0605"));
    // A healthy stream: the real server sends a watermark every 20 s, under the silence limit.
    for _ in 0..4 {
        world.fake.push_watermark();
        sleep(Duration::from_secs(1));
    }
    assert_eq!(world.status().unwrap().link, Link::Connected);
    // A command inside the Retry-After calls nothing either.
    world.messages(&ours(ORCHARD));
    scroll_up(&world, &fernhill);
    // The stream is lost inside the Retry-After, twice: no new poll, no new session, no page.
    world.fake.lose_session();
    sleep(Duration::from_secs(2));
    world.fake.lose_session();
    sleep(Duration::from_secs(2));
    let early = calls_within(&world, listing.at, Duration::from_secs(600));
    assert!(early.is_empty(), "inside the Retry-After: {early:#?}");
    assert_eq!(world.status().unwrap().link, Link::Offline);
}

#[test]
fn a_gap_left_by_a_429_is_asked_for_once_after_its_retry_after_however_often_the_stream_is_lost() {
    let world = World::start();
    let fernhill = watching_fernhill(&world);
    const RETRY_AFTER: Duration = Duration::from_secs(6);

    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0602", ADA, "Said in the gap.");
    world.fake.script("paginated_world", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.lose_session();
    let listing = world.until("the limited listing", || world.fake.rpc("paginated_world").pop());
    sleep(Duration::from_secs(1));
    world.fake.lose_session();
    sleep(Duration::from_secs(1));
    world.fake.lose_session();
    world.until("the message from the gap", || world.messages(&fernhill).into_iter().find(|message| message.id == "fakeMsg0602"));
    world.settled(Duration::from_secs(2));
    let early = calls_within(&world, listing.at, RETRY_AFTER);
    assert!(early.is_empty(), "inside the Retry-After: {early:#?}");
    // One new session (resumed, so no repair) and one page for the gap.
    assert_eq!(world.fake.choose_servers().iter().filter(|call| call.at > listing.at).count(), 1);
    let after = calls_after(&world, listing.at);
    assert_eq!(after.len(), 1, "after the 429: {:?}", after.iter().map(|call| call.rpc()).collect::<Vec<_>>());
    assert_eq!(after[0].rpc(), Some("list_topics"));
    assert_eq!(after[0].conversation().as_deref(), Some(FERNHILL));
    let status = world.status().unwrap();
    assert_eq!(status.link, Link::Connected);
    assert!(status.required.is_empty(), "one 429 was said on the account: {}", status.required);
}

#[test]
fn a_429_on_a_command_holds_the_socket_thread_until_its_retry_after() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    let fernhill = ours(FERNHILL);
    const RETRY_AFTER: Duration = Duration::from_secs(4);

    world.fake.script("list_topics", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.messages(&fernhill);
    let limited = world.until("the limited page", || world.fake.rpc("list_topics").into_iter().find(|call| call.conversation().as_deref() == Some(FERNHILL)));
    // The stream is lost right after (once chatd has read the 429): neither a poll nor a new
    // session goes inside the Retry-After the command thread met.
    sleep(Duration::from_millis(300));
    world.fake.lose_session();
    world.until("a new session", || (world.fake.choose_servers().len() == 2 && world.fake.polling()).then_some(()));
    world.until("Fernhill's page after the wait", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));
    let early = calls_within(&world, limited.at, RETRY_AFTER);
    assert!(early.is_empty(), "inside the Retry-After: {early:#?}");
    let asked: Vec<fake::Call> = world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(FERNHILL)).collect();
    assert_eq!(asked.len(), 2, "one page and its one retry");
    world.until("connected again", || world.status().filter(|status| status.link == Link::Connected));
}

#[test]
fn a_429_on_the_long_poll_holds_the_command_thread_until_its_retry_after() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    let fernhill = ours(FERNHILL);
    const RETRY_AFTER: Duration = Duration::from_secs(4);

    let polls = world.fake.polls().len();
    world.fake.limit_polls(1, RETRY_AFTER.as_secs() as u32);
    world.fake.end_poll();
    let limited = world.until("the limited poll", || world.fake.polls().get(polls).cloned());
    // Once chatd has the 429 (the link says so), a page asked for inside its Retry-After goes
    // after it, once.
    world.until("the 429 to be read", || world.status().filter(|status| status.link == Link::Offline));
    world.messages(&fernhill);
    world.until("Fernhill's page", || Some(world.messages(&fernhill)).filter(|messages| !messages.is_empty()));
    world.until("a new session", || (world.fake.choose_servers().len() == 2 && world.fake.polling()).then_some(()));
    let early = calls_within(&world, limited.at, RETRY_AFTER);
    assert!(early.is_empty(), "inside the Retry-After: {early:#?}");
    assert_eq!(world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(FERNHILL)).count(), 1);
}

#[test]
fn a_429_and_a_429_on_its_retry_say_so_and_the_next_call_that_works_clears_it() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    let fernhill = ours(FERNHILL);
    const RETRY_AFTER: Duration = Duration::from_secs(2);

    // A healthy stream meanwhile (a watermark under the silence limit), so the socket thread
    // has no call to make that would work between the 429 and its retry.
    let keep = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (feed, going) = (world.fake.clone(), keep.clone());
    let watermarks = std::thread::spawn(move || {
        while going.load(Ordering::SeqCst) {
            feed.push_watermark();
            sleep(Duration::from_millis(500));
        }
    });
    world.fake.script("list_topics", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.script("list_topics", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.messages(&fernhill);
    let said = world.until("the account to say it was slowed", || world.status().map(|status| status.required).filter(|required| !required.is_empty()));
    assert!(said.contains("slow down"), "{said}");
    keep.store(false, Ordering::SeqCst);
    watermarks.join().unwrap();
    // The words go with the next call that works, whichever thread makes it.
    world.until("the words to go", || world.status().filter(|status| status.required.is_empty()));
    world.settled(Duration::from_secs(2));
    let asked: Vec<fake::Call> = world.fake.rpc("list_topics").into_iter().filter(|call| call.conversation().as_deref() == Some(FERNHILL)).collect();
    assert_eq!(asked.len(), 2, "one page and its one retry, no third");
    assert!(asked[1].at - asked[0].at >= RETRY_AFTER, "the retry did not wait out Retry-After");
    for limited in &asked {
        let early = calls_within(&world, limited.at, RETRY_AFTER);
        assert!(early.is_empty(), "inside the Retry-After: {early:#?}");
    }
    assert_eq!(world.status().unwrap().link, Link::Connected);
}

#[test]
fn a_429_on_the_long_poll_and_on_the_reconnect_says_so_goes_offline_and_waits_out_the_second() {
    let world = World::start();
    world.ready();
    world.settled(Duration::from_secs(2));
    const RETRY_AFTER: Duration = Duration::from_secs(3);

    // The long poll is limited; after its Retry-After the ladder finds chooseServer refused and
    // the renewal limited: the second 429 with no call that worked between.
    let polls = world.fake.polls().len();
    world.fake.limit_polls(1, RETRY_AFTER.as_secs() as u32);
    world.fake.refuse_choose_server(1);
    world.fake.script("paginated_world", Reply::too_many(RETRY_AFTER.as_secs() as u32));
    world.fake.end_poll();
    let status = world.until("the account to say it was slowed", || world.status().filter(|status| !status.required.is_empty() && status.link == Link::Offline));
    assert!(status.required.contains("slow down"), "{}", status.required);
    let limited = world.fake.polls()[polls].clone();
    let renewal = world.fake.rpc("paginated_world").pop().unwrap();
    assert!(renewal.at - limited.at >= RETRY_AFTER, "the ladder went {:?} after the poll's 429", renewal.at - limited.at);
    // The ladder is not tried again: the next try is a new page, after the second Retry-After,
    // and the words go once it works.
    world.until("the next connect", || world.status().filter(|status| status.link == Link::Connected && status.required.is_empty()));
    let pages = world.fake.bootstraps();
    assert_eq!(pages.len(), 2, "one new page, from the next connect");
    assert!(pages[1].at - renewal.at >= RETRY_AFTER, "the next page came {:?} after the 429", pages[1].at - renewal.at);
    assert_eq!(world.fake.rpc("paginated_world").len(), 1);
}

#[test]
fn a_429_at_connect_is_tried_once_more_then_said_and_the_next_connect_that_works_clears_it() {
    let fake = Fake::start();
    fake.limit_pages(2, 1);
    let world = World::on(fake, Some(fake::session_json(agent())), &[]);
    let said = world.until("the account to say it was slowed", || world.status().map(|status| status.required).filter(|required| !required.is_empty()));
    assert!(said.contains("slow down"), "{said}");
    assert_eq!(world.fake.bootstraps().len(), 2, "said only after one retry");
    world.until("the connect after the limit", || world.status().filter(|status| status.link == Link::Connected && status.required.is_empty()));
    assert_eq!(world.fake.bootstraps().len(), 3);
}

#[test]
fn rotated_cookies_are_saved_and_sent_and_a_cleared_one_is_dropped() {
    let fake = Fake::start();
    fake.set_cookie_once("/", &["__Secure-3PSIDTS=fake3PSIDTS0002; Domain=.google.com; Path=/; Secure; HttpOnly"]);
    let world = World::on(fake, Some(fake::session_json(agent())), &[]);
    world.ready();
    world.settled(Duration::from_secs(1));
    world.fake.set_cookie_once("/u/0/api/", &[
        "__Secure-1PSIDTS=fake1PSIDTS0002; Domain=.google.com; Path=/; Secure; HttpOnly; SameSite=None",
        "SIDCC=fakeSIDCC0002; Domain=.google.com; Path=/; Max-Age=31536000",
        "OTZ=; Domain=chat.google.com; Path=/; Max-Age=0",
        "NID=fakeElsewhere; Domain=.example.invalid; Path=/",
    ]);
    world.messages(&ours(FERNHILL));
    world.until("Fernhill's page", || world.fake.rpc("list_topics").into_iter().find(|call| call.conversation().as_deref() == Some(FERNHILL)));

    let saved = world.until("the rotated cookies to be saved", || {
        world.saved().filter(|saved| saved["accounts"][0]["cookies"]["__Secure-1PSIDTS"] == "fake1PSIDTS0002")
    });
    let cookies = &saved["accounts"][0]["cookies"];
    assert_eq!((&cookies["SIDCC"], &cookies["__Secure-3PSIDTS"], &cookies["SID"]), (&json!("fakeSIDCC0002"), &json!("fake3PSIDTS0002"), &json!("fakeSIDcookie0001")));
    assert!(cookies.get("OTZ").is_none(), "a cookie cleared with Max-Age=0 was kept");
    assert!(cookies.get("NID").is_none(), "a cookie for another domain was taken");
    assert_eq!(saved["accounts"][0]["locale"], LOCALE);

    // The next request carries the new values.
    world.ask(Request::MarkRead { conversation: ours(FERNHILL), message_id: String::new() });
    world.send(&ours(FERNHILL), "c-12", "Fresh cookies.");
    let next = world.until("a later call", || world.fake.rpc("create_topic").pop());
    let sent = next.header("cookie").unwrap();
    assert!(sent.contains("__Secure-1PSIDTS=fake1PSIDTS0002") && sent.contains("SIDCC=fakeSIDCC0002") && !sent.contains("OTZ="), "{sent}");
}

#[test]
fn a_split_frame_reads_whole_and_an_oversized_one_restarts_the_channel() {
    let world = World::start();
    world.ready();
    world.fake.push_message_split(DM_ADA, "fakeMsg0401", ADA, "This frame came in two halves.");
    world.until("the split message", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0401"));

    let inits = world.fake.inits().len();
    world.fake.push(Push::Oversized);
    world.until("a new session after the oversized frame", || (world.fake.inits().len() > inits && world.fake.polling()).then_some(()));
    assert!(matches!(world.ask(Request::Ping), Response::Pong), "chatd is not answering");
    world.fake.push_message(DM_ADA, "fakeMsg0402", ADA, "Still here.");
    world.until("a message after the restart", || world.messages(&ours(DM_ADA)).into_iter().find(|message| message.id == "fakeMsg0402"));
}

#[test]
fn nothing_secret_reaches_the_log() {
    let world = World::with(Some(fake::session_json(agent())), &[("TINYCLIENT_TEST_LOG", "1")]);
    world.ready();
    world.until("Fernhill's page", || Some(world.messages(&ours(FERNHILL))).filter(|messages| !messages.is_empty()));
    world.send(&ours(FERNHILL), "c-13", "Logged?");
    world.until("the send", || world.fake.rpc("create_topic").pop());
    world.fake.script("list_topics", Reply::error(403, 7));
    world.messages(&ours(ORCHARD));
    // A poll the server ends (refreshCreds), then a lost session whose resume is refused (the
    // forward POST and the catch-up).
    world.fake.end_poll();
    world.until("refreshCreds", || world.fake.refresh_creds().pop());
    world.ask(Request::Watch(Watching { conversation: Some(ours(FERNHILL)), ..Watching::default() }));
    world.fake.push_message(FERNHILL, "fakeMsg0601", BO, "Before the gap.");
    world.until("the message before the gap", || world.messages(&ours(FERNHILL)).into_iter().find(|message| message.id == "fakeMsg0601"));
    world.fake.refuse_resume(true);
    world.fake.miss_message(FERNHILL, "fakeMsg0602", ADA, "In the gap.");
    world.fake.lose_session();
    world.until("a new session", || (world.fake.inits().len() == 2).then_some(()));
    world.until("the catch-up", || world.fake.rpc("catch_up_group").pop());
    sleep(Duration::from_millis(500));

    let log = world.stderr();
    for secret in fake::secrets() {
        assert!(!log.contains(&secret), "the log holds {secret}:\n{log}");
    }
    assert!(!log.contains(HANDLE), "the log holds the registration handle");
}

/// A stand-in for `tinyclient-login`: records its arguments, then prints the invented session
/// or exits with the code a test chose. A real executable, as Windows will not run a script.
fn stand_in_helper(dir: &std::path::Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let source = dir.join("login.rs");
    let helper = dir.join(format!("login{}", std::env::consts::EXE_SUFFIX));
    let program = r#"fn main() {
    let dir = std::env::var("TINYCLIENT_LOGIN_DIR").unwrap();
    let args = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    std::fs::write(format!("{dir}/args"), args).unwrap();
    if std::path::Path::new(&format!("{dir}/hold")).exists() {
        std::fs::write(format!("{dir}/pid"), std::process::id().to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
    let code: i32 = std::fs::read_to_string(format!("{dir}/code")).unwrap().trim().parse().unwrap();
    if code == 0 {
        print!("{}", std::fs::read_to_string(format!("{dir}/out")).unwrap());
    }
    std::process::exit(code);
}
"#;
    std::fs::write(&source, program).unwrap();
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let built = Command::new(rustc).arg(&source).arg("-o").arg(&helper).status().unwrap();
    assert!(built.success(), "could not build the sign-in stand-in");
    helper
}

#[test]
fn signing_in_runs_the_helper_reads_the_page_and_keeps_the_account_and_a_closed_window_keeps_nothing() {
    let scratch = std::env::temp_dir().join(format!("tinyclient-gchat-login-{}", std::process::id()));
    let helper = stand_in_helper(&scratch);
    std::fs::write(scratch.join("out"), fake::helper_output(agent())).unwrap();
    let vars = [("TINYCLIENT_LOGIN", helper.to_str().unwrap()), ("TINYCLIENT_LOGIN_DIR", scratch.to_str().unwrap())];

    // The window closed: exit 1. Nothing is saved and no account appears.
    std::fs::write(scratch.join("code"), "1").unwrap();
    let world = World::with(None, &vars);
    let begin = |world: &World| {
        assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
        let seq = world.seq();
        world.sign_in(Some(SignInInput::OpenBrowser));
        seq
    };
    let seq = begin(&world);
    world.changed(seq, "the sign-in to fail", |change| match change {
        Change::SignIn { network: Network::GoogleChat, step: SignInStep::Failed { .. } } => Some(()),
        _ => None,
    });
    assert_eq!(std::fs::read_to_string(scratch.join("args")).unwrap().trim(), "googlechat");
    assert!(world.saved().is_none() && world.status().is_none(), "a closed window kept something");
    assert!(world.fake.calls().is_empty(), "Google was asked although nobody signed in");
    drop(world);

    // Signed in: the helper's cookies open the page, the page says who I am, and that is kept.
    std::fs::write(scratch.join("code"), "0").unwrap();
    let world = World::with(None, &vars);
    let seq = begin(&world);
    let done = world.changed(seq, "the sign-in to finish", |change| match change {
        Change::SignIn { network: Network::GoogleChat, step: SignInStep::Done { account } } => Some(account.clone()),
        Change::SignIn { network: Network::GoogleChat, step: SignInStep::Failed { reason } } => panic!("sign-in failed: {reason}\n{}", world.stderr()),
        _ => None,
    });
    assert_eq!(done, Some(account()));
    assert!(!world.fake.bootstraps().is_empty(), "the page was not read");
    world.until("the account to connect", || world.status().filter(|status| status.link == Link::Connected));
    // A scratch directory keeps no session in the keychain, so what was kept shows in what the
    // account then sends: the helper's cookies, its browser and its language.
    let page = world.fake.bootstraps().last().unwrap().clone();
    assert!(page.header("cookie").is_some_and(|cookies| cookies.contains("SID=fakeSIDcookie0001")));
    assert_eq!((page.header("user-agent"), page.header("accept-language")), (Some(agent()), Some(LOCALE)));
    let _ = std::fs::remove_dir_all(&scratch);
}

#[cfg(unix)]
#[test]
fn cancelling_the_sheet_stops_the_helper_at_once_and_keeps_nothing() {
    let scratch = std::env::temp_dir().join(format!("tinyclient-gchat-cancel-{}", std::process::id()));
    let helper = stand_in_helper(&scratch);
    std::fs::write(scratch.join("out"), fake::helper_output(agent())).unwrap();
    std::fs::write(scratch.join("code"), "0").unwrap();
    std::fs::write(scratch.join("hold"), "").unwrap();
    let vars = [("TINYCLIENT_LOGIN", helper.to_str().unwrap()), ("TINYCLIENT_LOGIN_DIR", scratch.to_str().unwrap())];
    let world = World::with(None, &vars);
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.sign_in(Some(SignInInput::OpenBrowser));
    // The helper is up and holding, as one does while the user signs in.
    let pid = world.until("the helper to start", || std::fs::read_to_string(scratch.join("pid")).ok());
    let running = || Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status().is_ok_and(|status| status.success());
    assert!(running());
    world.ask(Request::SignInCancel { network: Network::GoogleChat });
    world.within(Duration::from_secs(2), "the helper to stop", || (!running()).then_some(()));
    sleep(Duration::from_millis(300));
    assert!(world.saved().is_none() && world.status().is_none(), "a cancelled sign-in kept something");
    assert!(world.fake.calls().is_empty(), "Google was asked although the sign-in was cancelled");
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn the_windows_own_helper_path_refuses_google_chat_and_runs_no_helper() {
    // The window asks for Google Chat through the sheet. A `SignIn` (the helper-window path the
    // web networks use) would keep the helper's cookies as if they were a session, so it is
    // refused before any helper runs.
    let scratch = std::env::temp_dir().join(format!("tinyclient-gchat-window-{}", std::process::id()));
    let helper = stand_in_helper(&scratch);
    std::fs::write(scratch.join("out"), fake::helper_output(agent())).unwrap();
    std::fs::write(scratch.join("code"), "0").unwrap();
    let vars = [("TINYCLIENT_LOGIN", helper.to_str().unwrap()), ("TINYCLIENT_LOGIN_DIR", scratch.to_str().unwrap())];
    let world = World::with(None, &vars);
    match world.ask(Request::SignIn { network: Network::GoogleChat, at: None }) {
        Response::Error { code: protocol::ErrorCode::Unsupported, detail } => assert!(detail.contains("sheet"), "{detail}"),
        other => panic!("{other:?}"),
    }
    assert!(!scratch.join("args").exists(), "the helper ran");
    assert!(world.status().is_none() && world.fake.calls().is_empty());
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn the_e2e_scenario_serves_the_same_fixtures_as_these_tests() {
    // `e2e/scenarios/googlechat-signin-send` runs a copy of this fake in Python beside the real
    // app, from a copy of these files (the lab ships only the scenario's folder). The copies
    // must not drift from what the adapter is tested against here.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ours = root.join("crates/chatd/tests/fixtures/googlechat");
    let theirs = root.join("e2e/scenarios/googlechat-signin-send/fixtures");
    for name in ["bootstrap.html", "registration.json", "settings.json", "world.json", "topics.AAAAfake01.json", "topics.AAAAfake02.json", "topics.AAAAfakeD1.json"] {
        let read = |dir: &std::path::Path| std::fs::read(dir.join(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert!(read(&ours) == read(&theirs), "{name} differs between the tests and the e2e scenario");
    }
}
