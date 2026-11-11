//! The live channel: Google's `/punctual/` multi-watch service on WebChannel (live findings
//! V5-V7). `chooseServer`, with the handle and key of the bootstrap's registration, gives a
//! `gsessionid`. One init POST then carries the first watch, the user's events; its reply body
//! holds the session id (SID). After that, one long-poll GET is open at a time, and a forward POST
//! adds or removes a watch (stage 2: typing for the conversation on screen). There is no register
//! call and no ping on the stream (V7).
//!
//! Idle cost. The long poll reads on our own TCP layer under the system TLS
//! (`crate::tls::agent_over`), whose socket read wakes every 5 s (`TICK`) only to see whether the
//! adapter was stopped, and gives up after 60 s with no byte at all (`SILENCE`, twice the 30000 ms
//! keepalive the init reply offers, V6). ureq's own timeouts cannot do this: they bound a whole
//! body, and a long poll's body lasts as long as the server keeps it. Nothing is sent while the
//! poll is open: no ping, no heartbeat, no timer (design §5.5).
//!
//! The reconnect ladder (design §5.4), each step only after the one before failed:
//! 1. The GET ended cleanly, went silent for 60 s, or broke mid-body: `next` opens a new GET with
//!    the same SID and AID. Not a backoff. After a clean end (the server's, about every four
//!    minutes) one `refreshCreds` follows the new GET. A GET that cannot reach the server is
//!    tried twice more on the same SID (`t` = 2 at once, `t` = 3 after 6 s).
//! 2. 400 (Unknown SID), 404 or 410 on the channel, or a broken chunk: `CallError::Restart`.
//!    The caller runs `reconnect`, which does chooseServer and init again with the same
//!    registration, resuming the events watch from the last watermark held (live findings 2,
//!    V10). If the server refuses the resume, the watch is replaced by a fresh one on a forward
//!    POST and the caller catches up (`Channel::take_resume_refused`).
//! 3. chooseServer or init refused, or the registration past its TTL: `reconnect` renews the
//!    registration with one `paginated_world` call (field 9 = 1, live findings 2 V11) and tries
//!    once more; only if that fails, one new bootstrap for a fresh registration, then once more.
//! 4. Anything else is the caller's: `keep_connected` backs off.
//!
//! Every request a session makes (chooseServer, init, each GET, a forward POST, `refreshCreds`,
//! the terminate POST) first checks the account's [`Shut`]: once Google signed the account out or
//! asked for a browser, a session made from that `Api` sends nothing more. It also asks the
//! account's [`Limiter`]: inside a Retry-After (a 429 on either thread) it sends nothing and
//! answers `Limited`, and each 429 or answer it gets is noted there (`http`, rule 7).
//!
//! Wire shapes are from our two captures (live findings V5-V10, live findings 3 F1-F10). Values
//! whose place the captures showed but not their meaning are marked [U]: field 9 of a resumed
//! watch, and chooseServer's field 2, which is left out.

use super::boot::{self, Registration};
use super::http::{Api, CallError, Halt, Limiter, Shut};
use super::schema::{self, ConversationRef, Event, WireView};
use super::arrays;
use crate::adapters::Context;
use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, Transport,
};

/// How often a blocked read wakes to see whether the adapter was stopped.
const TICK: Duration = Duration::from_secs(5);
/// No byte for this long ends the poll: twice the 30000 ms keepalive of V6. If the idle run (§8
/// L3) shows noops further apart, this becomes twice the measured gap, never shorter.
/// Source: our own second capture (live findings 2, V8): an idle poll carries a watermark batch
/// every 20.0-20.9 s, so 60 s is three missed batches and never fires on a healthy stream; the
/// init reply's keepalive is 30000 ms (live findings 2, L6).
const SILENCE: Duration = Duration::from_secs(60);
/// Opening one TCP connection.
const CONNECT: Duration = Duration::from_secs(15);
/// The largest chunk, in UTF-16 units. Larger is a protocol error: restart, never grow.
/// Source: our design (design-v2 §5.3, the long poll: "Chunk cap 1 MiB; bigger -> protocol error
/// -> `Restart`"), a bound of ours on memory, not a figure Google gives.
const CHUNK_MAX: usize = 1 << 20;
/// chooseServer, init and forward replies are a few hundred bytes.
const REPLY_MAX: u64 = 64 << 10;
/// Set-Cookie values kept for `sync_cookies` at most.
const COOKIES_MAX: usize = 64;
/// A GET that ends with no byte this many times in a row is not a working session.
const EMPTY_POLLS_MAX: u32 = 3;
/// A long poll that cannot be opened is tried this many times on its SID (`t` = 1, 2, 3) before
/// the session counts as lost, the third after this pause (the browser: 0 s, then 6.4 s, live
/// findings 2 V10).
const GET_ATTEMPTS: u32 = 3;
const GET_RETRY_PAUSE: Duration = Duration::from_secs(6);

/// The request host path when the registration's path is not `prod-dynamite-<region>` (V5).
const REGION_FALLBACK: &str = "prod-04-us";
/// `refreshCreds` goes out only when the server ends a long poll cleanly, right after the next
/// poll is open, and never more than once in this long on one session. The browser sends it every
/// 240-280 s on a timer of its own (live findings 2); the server ends each poll after 241-247 s,
/// so tying it to that end keeps the browser's pace with no timer of ours, and the gap only
/// guards against a server that ends polls far more often. A choice the user can revisit:
/// whether the channel needs it at all is not known (live check L13).
const REFRESH_CREDS_GAP: Duration = Duration::from_secs(200);
/// Field 9 of a resumed events watch. The browser sent 2 after a 30 minute outage and 3 after a
/// restart of its own (live findings 2, V10); what it means is not known [U].
const RESUME_REASON: i64 = 2;
/// The web client's own constants (live findings, "Constants from our own capture").
const VER: &str = "8";
const CVER: &str = "22";
/// `X-Goog-AuthUser`. [U] redacted in the capture, expected `0` (design §8 L1).
const AUTH_USER: &str = "0";
const EVENTS_TOPIC: &str = "user-targeted-changes";
#[allow(dead_code, reason = "typing is stage 2")]
const TYPING_TOPIC: &str = "group-state-changes";

/// The read tick and the silence limit. Tests shorten both.
#[derive(Debug, Clone, Copy)]
struct Timing {
    tick: Duration,
    silence: Duration,
}

const TIMING: Timing = Timing { tick: TICK, silence: SILENCE };

/// The silence limit, which a test may shorten with `TINYCLIENT_GOOGLECHAT_QUIET_MS`, honoured
/// only in a scratch directory (as `net::address` honours its variables).
fn timing() -> Timing {
    let quiet = (!crate::session::enabled())
        .then(|| std::env::var("TINYCLIENT_GOOGLECHAT_QUIET_MS").ok()?.parse::<u64>().ok())
        .flatten()
        .filter(|&ms| ms >= 100);
    match quiet {
        Some(ms) => {
            let silence = Duration::from_millis(ms);
            Timing { tick: TICK.min(silence / 2), silence }
        }
        None => TIMING,
    }
}

/// Where the events watch was in the stream: its id and the newest watermark of it held, the
/// server time in µs that the 20 s batches and the watch's acceptance carry (live findings 2,
/// V8). A new session's init asks to go on from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resume {
    pub watch: u32,
    pub watermark: i64,
}

/// A session made again by [`reconnect`].
pub struct Reconnected {
    pub channel: Channel,
    /// The listing that came with a new registration (the renewal's `paginated_world` reply, or
    /// the page's own copy), as the message's JSON text, so the repair need not ask again.
    pub world: Option<String>,
    /// The registration was renewed or a new page loaded: the stream's place may be lost.
    pub renewed: bool,
}

/// Watch ids: one counter per adapter run, never reused, kept across channel sessions as the
/// browser keeps one per page (live findings 3, F3). The first watch is 1.
#[derive(Debug, Clone, Default)]
pub struct WatchIds(Arc<AtomicU32>);

impl WatchIds {
    fn next(&self) -> u32 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// One open channel.
pub struct Channel {
    agent: ureq::Agent,
    stop: Arc<Stop>,
    /// The account's shut state (`Api::shut`); `None` in a unit test with no `Api`.
    shut: Option<Arc<Shut>>,
    /// The account's Retry-After and 429 count (`Api::limiter`); `None` in a unit test with no
    /// `Api`.
    limiter: Option<Arc<Limiter>>,
    base: String,
    region: String,
    key: String,
    handle: String,
    /// The browser headers, as `Api` gave them at the last call that had it.
    headers: Vec<(&'static str, String)>,
    gsessionid: String,
    sid: String,
    /// The highest array id seen.
    aid: i64,
    /// The init POST's random RID; each forward POST takes the next.
    rid: u32,
    /// Maps sent so far on this SID, the init's watch included.
    ofs: u32,
    /// Where watch ids come from: shared by every session of this adapter run.
    watches: WatchIds,
    /// The typing watch: its id and the conversation it is for.
    #[allow(dead_code, reason = "typing is stage 2")]
    typing: Option<(u32, String)>,
    /// The 8-character token of the session's `[[null,null,[S8]]]` frame, for `refreshCreds`.
    token: Option<String>,
    /// When `refreshCreds` was last sent on this session.
    refreshed: Option<Instant>,
    /// The server ended the last poll cleanly: `refreshCreds` once the next one is open.
    refresh_due: bool,
    /// The events watch's id on this session.
    events: u32,
    /// The newest watermark of the events watch, µs (memory only).
    watermark: Option<i64>,
    /// The server refused to resume the events watch and it was replaced: the caller repairs.
    resume_refused: bool,
    poll: Option<Poll>,
    /// Envelopes that arrived on the init reply, handed out by the first `next`.
    early: Vec<Vec<u8>>,
    empty_polls: u32,
    /// Set-Cookie values from requests made without `Api` at hand, for `sync_cookies`.
    cookies: Vec<String>,
}

/// The open long poll: its body and the bytes of a chunk not yet complete.
struct Poll {
    body: ureq::BodyReader<'static>,
    frames: Frames,
    got_bytes: bool,
}

impl Channel {
    /// chooseServer, the init POST with the user events watch, and the first long poll. With
    /// `resume`, the watch goes on from that point; `again` marks a chooseServer after a lost
    /// session, as the browser marks its retries (field 3 = now).
    pub fn open(api: &Api, registration: &Registration, watches: &WatchIds, resume: Option<Resume>, again: bool) -> Result<Channel, CallError> {
        let result = Channel::build(api.base(), api.browser_headers(), registration, watches, timing(), resume, again, api.halt(), Some(api.shut()), Some(api.limiter()));
        if let Ok(channel) = &result {
            let cookies: Vec<&str> = channel.cookies.iter().map(String::as_str).collect();
            if !cookies.is_empty() {
                api.absorb(&cookies);
            }
        }
        result.map(|mut channel| {
            channel.cookies.clear();
            channel
        })
    }

    /// As [`Channel::open`], on an address and timing of a test's, with no adapter to stop it.
    #[cfg(test)]
    fn open_at(
        base: &str,
        headers: Vec<(&'static str, String)>,
        registration: &Registration,
        watches: &WatchIds,
        timing: Timing,
        resume: Option<Resume>,
        again: bool,
    ) -> Result<Channel, CallError> {
        Channel::build(base, headers, registration, watches, timing, resume, again, None, None, None)
    }

    #[allow(clippy::too_many_arguments, reason = "one private constructor behind open and open_at")]
    fn build(
        base: &str,
        headers: Vec<(&'static str, String)>,
        registration: &Registration,
        watches: &WatchIds,
        timing: Timing,
        resume: Option<Resume>,
        again: bool,
        halt: Option<Arc<dyn Halt>>,
        shut: Option<Arc<Shut>>,
        limiter: Option<Arc<Limiter>>,
    ) -> Result<Channel, CallError> {
        let stop = Arc::new(Stop::default());
        if let Some(halt) = halt {
            stop.set(halt);
        }
        let config = ureq::Agent::config_builder()
            .tls_config(crate::tls::config())
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT))
            .build();
        let agent = crate::tls::agent_over(Tcp { stop: stop.clone(), timing }, config);
        let mut channel = Channel {
            agent,
            stop,
            shut,
            limiter,
            base: base.trim_end_matches('/').to_owned(),
            region: region(&registration.path),
            key: registration.key.clone(),
            handle: registration.handle.clone(),
            headers,
            gsessionid: String::new(),
            sid: String::new(),
            aid: 0,
            rid: 10_000 + random_u32() % 90_000,
            ofs: 0,
            watches: watches.clone(),
            typing: None,
            token: None,
            refreshed: None,
            refresh_due: false,
            events: 0,
            watermark: None,
            resume_refused: false,
            poll: None,
            early: Vec::new(),
            empty_polls: 0,
            cookies: Vec::new(),
        };
        channel.choose_server(again)?;
        channel.init(resume)?;
        channel.poll = Some(channel.open_poll()?);
        Ok(channel)
    }

    /// Blocks until events arrive. `None` when the read ended with nothing new: the poll ended or
    /// went silent (the next call opens a new one), or the adapter was stopped.
    pub fn next(&mut self, ctx: &Context) -> Result<Option<Vec<Event>>, CallError> {
        Ok(self
            .next_envelopes(ctx)?
            .map(|envelopes| envelopes.iter().flat_map(|envelope| Event::split(&WireView(envelope))).collect()))
    }

    /// As `next`, with each event envelope as the bytes it came as (base64 decoded), before the
    /// schema reads it.
    pub fn next_envelopes(&mut self, ctx: &Context) -> Result<Option<Vec<Vec<u8>>>, CallError> {
        if self.stop.get().is_none() {
            self.stop.set(Arc::new(ctx.clone()));
        }
        self.pump(&|| ctx.stopped())
    }

    fn pump(&mut self, stopped: &dyn Fn() -> bool) -> Result<Option<Vec<Vec<u8>>>, CallError> {
        if !self.early.is_empty() {
            return Ok(Some(std::mem::take(&mut self.early)));
        }
        let mut buf = vec![0u8; 16 << 10];
        loop {
            if stopped() {
                return Ok(None);
            }
            if self.poll.is_none() {
                let poll = self.open_poll()?;
                self.poll = Some(poll);
                // The poll the server ended is replaced first; the refresh does not delay it.
                if std::mem::take(&mut self.refresh_due) {
                    self.refresh_creds();
                }
            }
            let Some(poll) = self.poll.as_mut() else { continue };
            match poll.frames.next() {
                Err(why) => {
                    self.poll = None;
                    return Err(CallError::Restart(why.into()));
                }
                Ok(Some(text)) => {
                    let taken = self.take(&text)?;
                    if taken.refused {
                        self.replace_events_watch()?;
                    }
                    if !taken.envelopes.is_empty() || taken.refused {
                        return Ok(Some(taken.envelopes));
                    }
                    continue;
                }
                Ok(None) => {}
            }
            match poll.body.read(&mut buf) {
                Ok(0) => {
                    // A clean end: the server closes a poll about every four minutes. A new GET
                    // with the same SID and AID at once, unless the session keeps ending at once.
                    let got_bytes = poll.got_bytes;
                    self.poll = None;
                    if got_bytes {
                        self.empty_polls = 0;
                        self.refresh_due = true;
                    } else {
                        self.empty_polls += 1;
                        if self.empty_polls >= EMPTY_POLLS_MAX {
                            self.empty_polls = 0;
                            return Err(CallError::Restart("the channel keeps closing with nothing".into()));
                        }
                    }
                    return Ok(None);
                }
                Ok(n) => {
                    poll.got_bytes = true;
                    if let Err(why) = poll.frames.push(&buf[..n]) {
                        self.poll = None;
                        return Err(CallError::Restart(why.into()));
                    }
                }
                Err(_) if stopped() => return Ok(None),
                Err(err) => {
                    // Silence, or the connection broke mid-body: the first step of the ladder is
                    // a new GET on the same SID. If that fails too, `long_poll` says how.
                    tracing::debug!("googlechat: the long poll ended: {}", crate::adapters::net::redact(&err.to_string()));
                    self.poll = None;
                    return Ok(None);
                }
            }
        }
    }

    /// Watches typing in this conversation, in place of any conversation watched before. Stage 2.
    #[allow(dead_code, reason = "typing is stage 2")]
    pub fn watch_typing(&mut self, api: &Api, conversation: &ConversationRef) -> Result<(), CallError> {
        self.headers = api.browser_headers();
        let result = self.watch_typing_in(conversation);
        self.sync_cookies(api);
        result
    }

    /// Stops watching typing. Stage 2.
    #[allow(dead_code, reason = "typing is stage 2")]
    pub fn unwatch_typing(&mut self, api: &Api) -> Result<(), CallError> {
        self.headers = api.browser_headers();
        let result = self.unwatch_typing_in();
        self.sync_cookies(api);
        result
    }

    /// Hands the cookies the long poll was sent to `Api`, and takes its current headers for the
    /// next poll. `next` has no `Api` at hand, so the caller does this after it returns.
    pub fn sync_cookies(&mut self, api: &Api) {
        if !self.cookies.is_empty() {
            let cookies: Vec<&str> = self.cookies.iter().map(String::as_str).collect();
            api.absorb(&cookies);
            self.cookies.clear();
        }
        self.headers = api.browser_headers();
    }

    #[allow(dead_code, reason = "typing is stage 2")]
    fn watch_typing_in(&mut self, conversation: &ConversationRef) -> Result<(), CallError> {
        let id = match conversation {
            ConversationRef::Space(id) | ConversationRef::Dm(id) => id.clone(),
        };
        if self.typing.as_ref().is_some_and(|(_, watched)| *watched == id) {
            return Ok(());
        }
        let mut maps = Vec::new();
        if let Some((old, _)) = &self.typing {
            maps.push(remove_watch(*old));
        }
        let watch = self.watches.next();
        maps.push(typing_watch(watch, &id));
        self.forward(&maps)?;
        self.typing = Some((watch, id));
        Ok(())
    }

    #[allow(dead_code, reason = "typing is stage 2")]
    fn unwatch_typing_in(&mut self) -> Result<(), CallError> {
        let Some((old, _)) = self.typing.take() else { return Ok(()) };
        self.forward(&[remove_watch(old)])
    }

    /// True while a long poll is open or events are waiting: `next` then sends nothing before it
    /// has something to answer.
    pub fn polling(&self) -> bool {
        self.poll.is_some() || !self.early.is_empty()
    }

    /// Where the events watch is in the stream, for the next session's init. `None` until the
    /// watch was accepted or a watermark came.
    pub fn resume_point(&self) -> Option<Resume> {
        self.watermark.map(|watermark| Resume { watch: self.events, watermark })
    }

    /// True once after the server refused to resume the events watch: the watch was replaced by
    /// a fresh one, and what happened in the gap must be caught up.
    pub fn take_resume_refused(&mut self) -> bool {
        std::mem::take(&mut self.resume_refused)
    }

    /// The resume was refused: one forward POST removes the old watch and adds a fresh one with
    /// a new id, as the browser did after its 30 minute outage (live findings 2, V10).
    fn replace_events_watch(&mut self) -> Result<(), CallError> {
        let fresh = self.watches.next();
        self.forward(&[remove_watch(self.events), events_watch(fresh, now_us(), &self.handle)])?;
        self.events = fresh;
        self.watermark = None;
        self.resume_refused = true;
        Ok(())
    }

    /// `refreshCreds` with the session's token, after the server ended a poll, at most once in
    /// [`REFRESH_CREDS_GAP`] (live findings 2, F9). Best effort: a failure is only logged, and the
    /// ladder deals with a session that then fails.
    fn refresh_creds(&mut self) {
        let Some(token) = self.token.clone() else { return };
        if self.refreshed.is_some_and(|at| at.elapsed() < REFRESH_CREDS_GAP) {
            return;
        }
        self.refreshed = Some(Instant::now());
        let url = format!(
            "{}/punctual/{}/v1/refreshCreds?{}",
            self.base,
            self.region,
            encode_query(&[("key", self.key.clone()), ("gsessionid", self.gsessionid.clone())])
        );
        let body = json!([token]).to_string();
        if let Err(err) = self.post(&url, "application/json+protobuf", &[], body, "refreshCreds") {
            tracing::debug!("googlechat: refreshCreds failed: {}", crate::adapters::net::redact(&format!("{err:?}")));
        }
    }

    /// Ends the session as the browser does when it drops one that still works (live findings 2,
    /// V10): one `TYPE=terminate` POST, no body, no retry, and no `X-Goog-AuthUser`.
    pub fn terminate(&mut self) {
        if self.sid.is_empty() || self.refused().is_err() {
            self.sid.clear();
            self.poll = None;
            return;
        }
        self.poll = None;
        self.rid += 1;
        let url = self.channel_url(&[
            ("VER", VER.into()),
            ("gsessionid", self.gsessionid.clone()),
            ("key", self.key.clone()),
            ("SID", self.sid.clone()),
            ("RID", self.rid.to_string()),
            ("TYPE", "terminate".into()),
            ("zx", zx()),
        ]);
        let mut request = self.agent.post(&url).header("Content-Type", "text/plain;charset=UTF-8");
        for (name, value) in &self.headers {
            request = request.header(*name, value);
        }
        // Its answer is not needed, but a 429 on it starts the account's Retry-After as any other.
        let result = match request.send("") {
            Ok(mut response) => {
                let status = response.status().as_u16();
                if (200..300).contains(&status) {
                    Ok(())
                } else {
                    let body = response.body_mut().with_config().limit(REPLY_MAX).read_to_string().unwrap_or_default();
                    Err(classify(status, &response, &body, "terminate"))
                }
            }
            Err(err) => Err(dropped("terminate", &err)),
        };
        self.note(&result);
        self.sid.clear();
    }

    /// `Err` with the reason when no request may leave: the account is shut, or a Retry-After is
    /// running.
    fn refused(&self) -> Result<(), CallError> {
        self.shut.as_ref().map_or(Ok(()), |shut| shut.check())?;
        self.limiter.as_ref().map_or(Ok(()), |limiter| limiter.check())
    }

    /// Notes what a request that was sent came back with (a 429, or an answer that worked).
    fn note<T>(&self, result: &Result<T, CallError>) {
        if let Some(limiter) = &self.limiter {
            limiter.note(result);
        }
    }

    fn channel_url(&self, query: &[(&str, String)]) -> String {
        format!("{}/punctual/{}/multi-watch/channel?{}", self.base, self.region, encode_query(query))
    }

    /// The headers for one request. A GET carries no Origin, as a browser's same-origin GET.
    fn http_headers(&self, get: bool) -> Vec<(&'static str, String)> {
        let mut headers: Vec<_> = self
            .headers
            .iter()
            .filter(|(name, _)| !(get && name.eq_ignore_ascii_case("origin")))
            .cloned()
            .collect();
        headers.push(("X-Goog-AuthUser", AUTH_USER.to_owned()));
        headers
    }

    fn choose_server(&mut self, again: bool) -> Result<(), CallError> {
        let url = format!(
            "{}/punctual/{}/v1/chooseServer?{}",
            self.base,
            self.region,
            encode_query(&[("key", self.key.clone())])
        );
        let body = choose_server_body(&self.handle, again.then(now_us));
        let reply = self.post(&url, "application/json+protobuf", &[], body, "chooseServer")?;
        let gsessionid = super::schema::chosen_server(&reply).unwrap_or_default();
        if gsessionid.is_empty() || gsessionid.len() > 512 {
            return Err(CallError::Restart("Google Chat's live channel gave no session.".into()));
        }
        self.gsessionid = gsessionid.to_owned();
        Ok(())
    }

    fn init(&mut self, resume: Option<Resume>) -> Result<(), CallError> {
        let map = match resume {
            Some(resume) => {
                self.events = resume.watch;
                self.watermark = Some(resume.watermark);
                resumed_events_watch(resume.watch, resume.watermark, &self.handle)
            }
            None => {
                self.events = self.watches.next();
                events_watch(self.events, now_us(), &self.handle)
            }
        };
        let url = self.channel_url(&[
            ("VER", VER.into()),
            ("gsessionid", self.gsessionid.clone()),
            ("key", self.key.clone()),
            ("RID", self.rid.to_string()),
            ("CVER", CVER.into()),
            ("zx", zx()),
            ("t", "1".into()),
        ]);
        let form = form(0, &[map]);
        let reply = self.post(
            &url,
            "application/x-www-form-urlencoded",
            &[("X-WebChannel-Content-Type", "application/json+protobuf")],
            form,
            "init",
        )?;
        self.ofs = 1;
        let mut frames = Frames::default();
        frames.push(reply.as_bytes()).map_err(|why| CallError::Restart(why.into()))?;
        let mut sid = None;
        while let Some(text) = frames.next().map_err(|why| CallError::Restart(why.into()))? {
            let taken = self.take(&text)?;
            sid = sid.or(taken.sid);
            self.early.extend(taken.envelopes);
        }
        match sid {
            Some(sid) => {
                self.sid = sid;
                Ok(())
            }
            None => Err(CallError::Restart("Google Chat's live channel gave no session id.".into())),
        }
    }

    /// Opens the next long poll. A GET that cannot reach the server is tried again on the same
    /// SID and AID with `t` = 2 at once and `t` = 3 after [`GET_RETRY_PAUSE`], as the browser did
    /// (live findings 2, V10); only then does the session count as lost.
    fn open_poll(&mut self) -> Result<Poll, CallError> {
        let mut attempt = 1;
        loop {
            match self.long_poll(attempt) {
                Err(CallError::Dropped(why)) if attempt < GET_ATTEMPTS => {
                    tracing::debug!("googlechat: the long poll could not be opened (attempt {attempt}): {why}");
                    if attempt >= 2 && self.pause(GET_RETRY_PAUSE) {
                        return Err(CallError::Dropped("stopped".into()));
                    }
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// Waits on the adapter's own interruptible wait (`Context::pause`), so a stop ends it at
    /// once. True when the adapter was stopped. With no adapter (a unit test), one plain wait.
    fn pause(&self, wait: Duration) -> bool {
        match self.stop.get() {
            Some(halt) => halt.pause(wait),
            None => {
                std::thread::sleep(wait);
                false
            }
        }
    }

    fn long_poll(&mut self, attempt: u32) -> Result<Poll, CallError> {
        self.refused()?;
        let result = self.send_poll(attempt);
        self.note(&result);
        result
    }

    fn send_poll(&mut self, attempt: u32) -> Result<Poll, CallError> {
        let url = self.channel_url(&[
            ("VER", VER.into()),
            ("gsessionid", self.gsessionid.clone()),
            ("key", self.key.clone()),
            ("RID", "rpc".into()),
            ("SID", self.sid.clone()),
            ("AID", self.aid.to_string()),
            ("CI", "0".into()),
            ("TYPE", "xmlhttp".into()),
            ("zx", zx()),
            ("t", attempt.to_string()),
        ]);
        let mut request = self.agent.get(&url);
        for (name, value) in self.http_headers(true) {
            request = request.header(name, &value);
        }
        let mut response = request.call().map_err(|err| dropped("long poll", &err))?;
        self.keep_cookies(&response);
        let status = response.status().as_u16();
        if status != 200 {
            let body = response.body_mut().with_config().limit(REPLY_MAX).read_to_string().unwrap_or_default();
            return Err(classify(status, &response, &body, "long poll"));
        }
        Ok(Poll { body: response.into_body().into_reader(), frames: Frames::default(), got_bytes: false })
    }

    /// One forward POST with these maps (design §5.3 item 5). The reply is not needed.
    fn forward(&mut self, maps: &[String]) -> Result<(), CallError> {
        self.rid += 1;
        let url = self.channel_url(&[
            ("VER", VER.into()),
            ("gsessionid", self.gsessionid.clone()),
            ("key", self.key.clone()),
            ("SID", self.sid.clone()),
            ("RID", self.rid.to_string()),
            ("AID", self.aid.to_string()),
            ("zx", zx()),
            ("t", "1".into()),
        ]);
        let body = form(self.ofs, maps);
        // Only the init POST carries `X-WebChannel-Content-Type` (live findings 3, F5).
        self.post(&url, "application/x-www-form-urlencoded", &[], body, "forward")?;
        self.ofs += maps.len() as u32;
        Ok(())
    }

    fn post(
        &mut self,
        url: &str,
        content_type: &str,
        extra: &[(&'static str, &str)],
        body: String,
        what: &str,
    ) -> Result<String, CallError> {
        self.refused()?;
        let result = self.send_post(url, content_type, extra, body, what);
        self.note(&result);
        result
    }

    fn send_post(
        &mut self,
        url: &str,
        content_type: &str,
        extra: &[(&'static str, &str)],
        body: String,
        what: &str,
    ) -> Result<String, CallError> {
        let mut request = self.agent.post(url).header("Content-Type", content_type);
        for (name, value) in self.http_headers(false) {
            request = request.header(name, &value);
        }
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let mut response = request.send(body).map_err(|err| dropped(what, &err))?;
        self.keep_cookies(&response);
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(REPLY_MAX)
            .read_to_string()
            .map_err(|err| dropped(what, &err))?;
        if !(200..300).contains(&status) {
            return Err(classify(status, &response, &text, what));
        }
        Ok(text)
    }

    fn keep_cookies(&mut self, response: &ureq::http::Response<ureq::Body>) {
        for value in response.headers().get_all("set-cookie") {
            if let Ok(value) = value.to_str() {
                if self.cookies.len() < COOKIES_MAX {
                    self.cookies.push(value.to_owned());
                }
            }
        }
    }

    /// Reads one chunk's array of `[array id, data]` pairs (V8).
    fn take(&mut self, text: &str) -> Result<Taken, CallError> {
        let value = arrays::parse(text, arrays::CHUNK)
            .ok_or_else(|| CallError::Restart("Google Chat's live channel sent a chunk that could not be read.".into()))?;
        let mut taken = Taken::default();
        for pair in value.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(id) = pair.get(0).and_then(whole_number) else { continue };
            self.aid = self.aid.max(id);
            let Some(data) = pair.get(1) else { continue };
            read_data(data, &mut taken);
        }
        if let Some(token) = taken.token.take() {
            self.token = Some(token);
        }
        let ours = i64::from(self.events);
        if let Some(newest) = taken.marks.iter().filter(|(watch, _)| *watch == ours).map(|(_, at)| *at).max() {
            self.watermark = Some(self.watermark.map_or(newest, |held| held.max(newest)));
        }
        taken.refused = taken.refusals.contains(&ours);
        Ok(taken)
    }

    #[cfg(test)]
    fn state(&self) -> (&str, &str, i64, u32, u32) {
        (&self.gsessionid, &self.sid, self.aid, self.rid, self.ofs)
    }
}

/// The later steps of the ladder (§5.4), after `next` answered `CallError::Restart`: chooseServer
/// and init again with the same registration, resuming from `resume`; if those are refused, or the
/// registration is past its TTL, the registration is renewed with one `paginated_world` call and
/// tried once more (live findings 2, change 9); only if that fails, one new bootstrap for a fresh
/// registration and one more try. `registration` is replaced when either gave a new one. Any other
/// error is for the caller's backoff. The caller repairs the gap afterwards when it must.
pub fn reconnect(api: &Api, registration: &mut Registration, now_s: i64, watches: &WatchIds, resume: Option<Resume>) -> Result<Reconnected, CallError> {
    if !expired(registration, now_s) {
        match Channel::open(api, registration, watches, resume, true) {
            Ok(channel) => return Ok(Reconnected { channel, world: None, renewed: false }),
            Err(CallError::Restart(_) | CallError::Refused(..)) => {}
            Err(other) => return Err(other),
        }
    }
    match renew(api) {
        Ok((fresh, world)) => {
            *registration = fresh;
            match Channel::open(api, registration, watches, resume, true) {
                Ok(channel) => return Ok(Reconnected { channel, world: Some(world), renewed: true }),
                Err(CallError::Restart(_) | CallError::Refused(..)) => {}
                Err(other) => return Err(other),
            }
        }
        Err(err @ (CallError::SignedOut(_) | CallError::NeedsAttention(_) | CallError::Limited { .. })) => return Err(err),
        Err(err) => tracing::info!("googlechat: renewing the live registration failed: {}", crate::adapters::net::redact(&format!("{err:?}"))),
    }
    let boot = api.bootstrap()?;
    let Some(fresh) = boot.registration else {
        return Err(CallError::Dropped("Google Chat's page had no live registration.".into()));
    };
    *registration = fresh;
    Channel::open(api, registration, watches, resume, true).map(|channel| Reconnected { channel, world: boot.world, renewed: true })
}

/// A fresh registration without loading the page: `paginated_world` with field 9 = 1, whose reply
/// holds one at field 10 (live findings 2, V11; live findings 3, D3). Also answers the reply's
/// message as JSON text, a listing as current as the page's. A 429 is not waited out here
/// (`Api::rpc_once`): the `Limiter` counts it, and the ladder waits before it tries again.
pub fn renew(api: &Api) -> Result<(Registration, String), CallError> {
    let text = api.rpc_once(schema::PAGINATED_WORLD, None, schema::paginated_world(&api.locale(), true))?;
    let reply = arrays::reply(&text).map_err(|fault| CallError::from(schema::Bad::Fault(fault)))?;
    let fresh = boot::registration_in(&reply)
        .ok_or_else(|| CallError::Dropped("Google Chat's listing held no new live registration.".into()))?;
    Ok((fresh, reply.to_string()))
}

/// True when the registration has outlived its TTL (3600 s in the capture). Checked only when the
/// ladder reaches it, never on a timer.
pub fn expired(registration: &Registration, now_s: i64) -> bool {
    registration.ttl_s > 0 && now_s >= registration.created.0.saturating_add(registration.ttl_s)
}

/// What one chunk carried.
#[derive(Debug, Default, PartialEq, Eq)]
struct Taken {
    /// From the init reply's `["c", SID, "", 8, 15, 30000]`.
    sid: Option<String>,
    envelopes: Vec<Vec<u8>>,
    /// From `[[null,null,[S8]]]`, once per session: what `refreshCreds` sends back.
    token: Option<String>,
    /// `(watch, µs)` from an accepted watch `[T,[["<TS>"]]]` and from a watermark batch
    /// `[T,[null,null,["<TS>"]]]` (live findings 2, V8).
    marks: Vec<(i64, i64)>,
    /// Watches whose resume was refused: `[T,[null,null,null,null,[[1]]]]` (live findings 2, V8).
    refusals: Vec<i64>,
    /// The refusals include this session's events watch (set by `Channel::take`).
    refused: bool,
}

/// One data array (V8). `["c", …]` opens the session; `["noop"]` carries nothing, and
/// `[[null,null,[S8]]]` (once per session) the token for `refreshCreds`. Otherwise element 0
/// holds the watch entries `[T, payload, …]`: an accepted watch is `[["<TS>"]]` (its start
/// watermark), a removed one `null`, a watermark batch entry `[null,null,["<TS>"]]`, a refused
/// resume `[null,null,null,null,[[1]]]`, and an event `[null, [item, …]]` whose items start with
/// `[null, "<base64 envelope>", …]` (live findings 2, V8).
fn read_data(data: &Value, taken: &mut Taken) {
    match data.get(0) {
        Some(Value::String(tag)) if tag == "c" => {
            if let Some(sid) = data.get(1).and_then(Value::as_str).filter(|sid| !sid.is_empty() && sid.len() <= 256) {
                taken.sid = Some(sid.to_owned());
            }
        }
        // `[[null,null,["<S8>"]]]`: the session's token (live findings 2, F8).
        Some(Value::Array(outer)) if outer.first().is_some_and(Value::is_null) && outer.get(1).is_some_and(Value::is_null) => {
            if let Some(token) = outer.get(2).and_then(|t| t.get(0)).and_then(Value::as_str).filter(|t| !t.is_empty() && t.len() <= 64) {
                taken.token = Some(token.to_owned());
            }
        }
        Some(Value::Array(outer)) => {
            for group in outer.iter().filter_map(Value::as_array) {
                for entry in group.iter().filter_map(Value::as_array) {
                    let watch = entry.first().and_then(whole_number);
                    let payload = entry.get(1).and_then(Value::as_array);
                    let Some(items) = payload.and_then(|payload| payload.get(1)).and_then(Value::as_array) else {
                        let (Some(watch), Some(payload)) = (watch, payload) else { continue };
                        let accepted = payload.first().and_then(|value| value.get(0)).and_then(whole_number);
                        let batch = payload.get(2).and_then(|value| value.get(0)).and_then(whole_number);
                        if let Some(at) = accepted.or(batch).filter(|at| *at > 0) {
                            taken.marks.push((watch, at));
                        } else if payload.get(4).is_some_and(|refusal| !refusal.is_null()) {
                            taken.refusals.push(watch);
                        }
                        continue;
                    };
                    for item in items {
                        let Some(text) = item.get(0).and_then(|head| head.get(1)).and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some(bytes) = super::wire::from_base64(text) {
                            taken.envelopes.push(bytes);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// A whole number as the channel writes it: a frame's number, a watch's, or a time in µs. The
/// positional form writes one as a JSON number or as decimal text, so both are read.
fn whole_number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}


/// The request host path's region: the registration's `prod-dynamite-<region>` segment (V5).
fn region(path: &str) -> String {
    let found = path
        .split('/')
        .find_map(|segment| segment.strip_prefix("prod-dynamite-"))
        .filter(|region| !region.is_empty() && region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    match found {
        Some(region) => region.to_owned(),
        None => {
            tracing::info!("googlechat: the live registration's path has an unexpected form; using {REGION_FALLBACK}");
            REGION_FALLBACK.to_owned()
        }
    }
}

/// The three segments that name the user's event feed.
fn events_path(handle: &str) -> Value {
    json!([["userTargeted"], [handle], ["events"]])
}

/// chooseServer's body (V5). After a lost session field 3 is the time in µs, as on the browser's
/// retries (live findings 2, V10); its field 2, a float of unknown meaning, is left out [U].
fn choose_server_body(handle: &str, again_at: Option<i64>) -> String {
    json!([[null, null, null, [9, 5], null, [[EVENTS_TOPIC], [null, 1], [events_path(handle)]]], null, again_at, 0, 0])
        .to_string()
}

/// The user events watch, on the init POST (live findings 3, F2):
/// `[[[n,[now_us,null,null,[9,5],null,[[topic],[null,1],[path]],null,0,1],null,1]]]`. The id and
/// field 1 (now, in µs) are JSON numbers; fields 8 and 9 are `0, 1` on a fresh watch, and the
/// entry has two more elements, `null, 1`.
fn events_watch(id: u32, now_us: i64, handle: &str) -> String {
    events_map(id, now_us, 0, 1, handle)
}

/// The events watch resumed on a new session (live findings 2, V10): the same id, field 1 = the
/// last watermark held, fields 8 and 9 = `1, 2`.
fn resumed_events_watch(id: u32, watermark: i64, handle: &str) -> String {
    events_map(id, watermark, 1, RESUME_REASON, handle)
}

fn events_map(id: u32, from_us: i64, f8: i64, f9: i64, handle: &str) -> String {
    json!([[[id, [from_us, null, null, [9, 5], null, [[EVENTS_TOPIC], [null, 1], [events_path(handle)]], null, f8, f9], null, 1]]])
        .to_string()
}

/// Typing in one conversation (live findings 3, F2): mode `[1]`, field 1 and 8 empty, 9 = 1, and
/// no tail.
#[allow(dead_code, reason = "typing is stage 2")]
fn typing_watch(id: u32, conversation: &str) -> String {
    let path = json!([["state"], ["group"], [conversation], ["typing"]]);
    json!([[[id, [null, null, null, [9, 5], null, [[TYPING_TOPIC], [1], [path]], null, null, 1]]]]).to_string()
}

fn remove_watch(id: u32) -> String {
    json!([[[id, null, []]]]).to_string()
}

fn now_us() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
}

/// `count=<k>&ofs=<maps sent before>&req0___data__=…` (V6, V7).
fn form(ofs: u32, maps: &[String]) -> String {
    let mut out = format!("count={}&ofs={ofs}", maps.len());
    for (n, map) in maps.iter().enumerate() {
        out.push_str(&format!("&req{n}___data__={}", encode(map)));
    }
    out
}

fn encode_query(pairs: &[(&str, String)]) -> String {
    pairs.iter().map(|(name, value)| format!("{name}={}", encode(value))).collect::<Vec<_>>().join("&")
}

/// Percent-encodes everything but the unreserved characters.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3 / 2);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn random_u32() -> u32 {
    let mut bytes = [0u8; 4];
    // Without an OS random source the numbers are only less varied; nothing secret rides on them.
    let _ = getrandom::fill(&mut bytes);
    u32::from_le_bytes(bytes) ^ (std::process::id().rotate_left(16))
}

/// The cache-buster: two random 31-bit numbers, each written in base 36 with the digits first
/// (`0-9`, then `a-z`), one after the other. A browser script writes a number in base 36 that
/// way, so ours looks like the web client's (our captures replaced the value itself).
fn zx() -> String {
    let mut text = digits_and_letters(random_u32() & 0x7fff_ffff);
    text.push_str(&digits_and_letters(random_u32() & 0x7fff_ffff));
    text
}

/// `n` in base 36, lowercase, digits first: 35 is `z`, 36 is `10`.
fn digits_and_letters(mut n: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII digits")
}

fn dropped(what: &str, err: &dyn std::fmt::Display) -> CallError {
    CallError::Dropped(format!(
        "Google Chat's live channel ({what}) could not be reached: {}",
        crate::adapters::net::redact(&err.to_string())
    ))
}

/// The error class for a channel status (§5.4). 401 and 403 are not taken as signed out here:
/// a wrong punctual key looks the same, and the bootstrap that follows tells the two apart.
fn classify(status: u16, response: &ureq::http::Response<ureq::Body>, body: &str, what: &str) -> CallError {
    match status {
        400 | 404 | 410 => CallError::Restart(format!("Google Chat ended the live session ({what}, {status}).")),
        429 => {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(30);
            CallError::Limited { retry_after: Duration::from_secs(retry_after.min(3600)) }
        }
        500..=599 => CallError::Dropped(format!("Google Chat's live channel is failing ({what}, {status}).")),
        _ => {
            let words: String = body.chars().take(200).collect();
            CallError::Refused(status, format!("Google Chat refused the live channel ({what}): {}", crate::adapters::net::redact(words.trim())))
        }
    }
}

/// WebChannel framing (V8): `<decimal length>\n<payload>`, the length in UTF-16 units. Reads may
/// split a chunk anywhere, even inside a character; only complete chunks come out.
#[derive(Default)]
struct Frames {
    buf: Vec<u8>,
    /// The chunk being read: where its payload starts and how many UTF-16 units it has.
    head: Option<(usize, usize)>,
    /// How far the payload has been counted: bytes after its start, and units in them.
    seen: (usize, usize),
}

impl Frames {
    fn push(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        // A chunk of CHUNK_MAX units is at most three bytes a unit in UTF-8.
        if self.buf.len() + bytes.len() > CHUNK_MAX * 3 + 64 {
            return Err("Google Chat's live channel sent a chunk that is too large.");
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn next(&mut self) -> Result<Option<String>, &'static str> {
        let (start, units) = match self.head {
            Some(head) => head,
            None => {
                let skip = self.buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
                if skip > 0 {
                    self.buf.drain(..skip);
                }
                let Some(newline) = self.buf.iter().take(16).position(|b| *b == b'\n') else {
                    return if self.buf.len() >= 16 { Err(GARBLED) } else { Ok(None) };
                };
                let digits = std::str::from_utf8(&self.buf[..newline]).map_err(|_| GARBLED)?.trim_end_matches('\r');
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(GARBLED);
                }
                let units: usize = digits.parse().map_err(|_| TOO_LARGE)?;
                if units > CHUNK_MAX {
                    return Err(TOO_LARGE);
                }
                self.head = Some((newline + 1, units));
                self.seen = (0, 0);
                (newline + 1, units)
            }
        };
        let (mut at, mut counted) = self.seen;
        let payload = &self.buf[start..];
        while counted < units {
            let Some(&lead) = payload.get(at) else { break };
            let (width, weight) = match lead {
                0x00..=0x7f => (1, 1),
                0xc0..=0xdf => (2, 1),
                0xe0..=0xef => (3, 1),
                0xf0..=0xf7 => (4, 2),
                _ => return Err(GARBLED),
            };
            if at + width > payload.len() {
                break;
            }
            if counted + weight > units {
                return Err(GARBLED);
            }
            at += width;
            counted += weight;
        }
        self.seen = (at, counted);
        if counted < units {
            return Ok(None);
        }
        let text = std::str::from_utf8(&payload[..at]).map_err(|_| GARBLED)?.to_owned();
        self.buf.drain(..start + at);
        self.head = None;
        self.seen = (0, 0);
        Ok(Some(text))
    }
}

const GARBLED: &str = "Google Chat's live channel sent a chunk that could not be read.";
const TOO_LARGE: &str = "Google Chat's live channel sent a chunk that is too large.";

/// The adapter's stop, as the read tick and the channel's waits see it. `open` takes it from
/// `Api` (the glue gives it there) and `next` from its `Context`; with neither (a unit test),
/// nothing stops a read but the silence limit.
#[derive(Default)]
struct Stop(Mutex<Option<Arc<dyn Halt>>>);

impl Stop {
    fn set(&self, halt: Arc<dyn Halt>) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(halt);
    }

    fn get(&self) -> Option<Arc<dyn Halt>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn stopped(&self) -> bool {
        self.get().is_some_and(|halt| halt.stopped())
    }
}

impl std::fmt::Debug for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stop")
    }
}

/// The TCP layer under the channel's TLS: a read blocks for at most one tick, then looks at the
/// stop flag and the silence limit before it blocks again.
#[derive(Debug)]
struct Tcp {
    stop: Arc<Stop>,
    timing: Timing,
}

impl Connector<()> for Tcp {
    type Out = TickingTcp;

    fn connect(&self, details: &ConnectionDetails, _chained: Option<()>) -> Result<Option<TickingTcp>, ureq::Error> {
        let budget = details.timeout.not_zero().map(|after| *after).unwrap_or(CONNECT).min(CONNECT);
        let mut last = None;
        for addr in &details.addrs {
            match TcpStream::connect_timeout(addr, budget) {
                Ok(stream) => {
                    stream.set_nodelay(true)?;
                    stream.set_read_timeout(Some(self.timing.tick))?;
                    let buffers =
                        LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
                    return Ok(Some(TickingTcp {
                        stream,
                        buffers,
                        stop: self.stop.clone(),
                        timing: self.timing,
                        read_timeout: self.timing.tick,
                    }));
                }
                Err(err) => last = Some(err),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "no address to connect to")).into())
    }
}

struct TickingTcp {
    stream: TcpStream,
    buffers: LazyBuffers,
    stop: Arc<Stop>,
    timing: Timing,
    read_timeout: Duration,
}

impl std::fmt::Debug for TickingTcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TickingTcp").field("addr", &self.stream.peer_addr().ok()).finish()
    }
}

impl TickingTcp {
    fn read_timeout(&mut self, wanted: Duration) -> io::Result<()> {
        let wanted = wanted.max(Duration::from_millis(1));
        if wanted != self.read_timeout {
            self.stream.set_read_timeout(Some(wanted))?;
            self.read_timeout = wanted;
        }
        Ok(())
    }
}

impl Transport for TickingTcp {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let limit = timeout.not_zero().map(|after| *after).unwrap_or(SILENCE).min(SILENCE);
        self.stream.set_write_timeout(Some(limit))?;
        let output = &self.buffers.output()[..amount];
        match self.stream.write_all(output) {
            Ok(()) => Ok(()),
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                Err(ureq::Error::Timeout(timeout.reason))
            }
            Err(err) => Err(err.into()),
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let start = Instant::now();
        let limit = timeout.not_zero().map(|after| *after);
        loop {
            let waited = start.elapsed();
            let mut next = self.timing.tick;
            if let Some(limit) = limit {
                next = next.min(limit.saturating_sub(waited));
            }
            self.read_timeout(next.min(self.timing.silence.saturating_sub(waited)))?;
            let input = self.buffers.input_append_buf();
            match self.stream.read(input) {
                Ok(amount) => {
                    self.buffers.input_appended(amount);
                    return Ok(amount > 0);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if self.stop.stopped() {
                        return Err(io::Error::other("the adapter stopped").into());
                    }
                    let waited = start.elapsed();
                    if limit.is_some_and(|limit| waited >= limit) {
                        return Err(ureq::Error::Timeout(timeout.reason));
                    }
                    if waited >= self.timing.silence {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "no data on the live channel").into());
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        // The same probe as ureq's own: a pooled connection is reused only if nothing is waiting.
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0u8];
        let open = matches!(self.stream.read(&mut byte), Err(err) if err.kind() == io::ErrorKind::WouldBlock);
        open && self.stream.set_nonblocking(false).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver, Sender};

    /// An invented registration, as `boot.rs` reads `dfe.cr.rr`.
    fn registration() -> Registration {
        Registration {
            id: "00000000-0000-4000-8000-00000000fa01".into(),
            path: "/punctual/prod-dynamite-prod-09-xx/user-targeted-changes".into(),
            topics: vec!["".into(), "user-state-changes".into(), "group-state-changes".into()],
            created: (1_700_000_000, 250_000_000),
            ttl_s: 3600,
            handle: "0123456789abcdef0123456789abcdef".into(),
            key: "AAAAfakekey01".into(),
        }
    }

    fn headers() -> Vec<(&'static str, String)> {
        vec![
            ("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) Example/1.0".into()),
            ("Cookie", "SID=fake01; HSID=fake02".into()),
            ("Accept-Language", "en".into()),
            ("Origin", "https://chat.google.com".into()),
            ("Referer", "https://chat.google.com/".into()),
        ]
    }

    const QUICK: Timing = Timing { tick: Duration::from_millis(50), silence: Duration::from_millis(400) };

    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        query: BTreeMap<String, String>,
        headers: BTreeMap<String, String>,
        body: String,
    }

    impl Seen {
        fn form(&self) -> BTreeMap<String, String> {
            parse_pairs(&self.body)
        }
    }

    fn decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else if bytes[i] == b'+' {
                out.push(b' ');
                i += 1;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn parse_pairs(text: &str) -> BTreeMap<String, String> {
        text.split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(name), decode(value))
            })
            .collect()
    }

    /// What the fake does with one request: write the whole response to the stream.
    type Answer = Box<dyn Fn(&Seen, &mut TcpStream) + Send + Sync>;

    /// A fake punctual server on 127.0.0.1: every request is recorded in the order it came and
    /// answered by `answer` on its own thread, one request per connection, so a held poll does
    /// not keep a forward POST waiting.
    fn fake(answer: Answer) -> (String, Receiver<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sender, seen): (Sender<Seen>, Receiver<Seen>) = channel();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let Some(request) = read_request(&mut stream) else { continue };
                let _ = sender.send(request.clone());
                let answer = answer.clone();
                std::thread::spawn(move || answer(&request, &mut stream));
            }
        });
        (base, seen)
    }

    fn read_request(stream: &mut TcpStream) -> Option<Seen> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':')?;
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
        let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).ok()?;
        Some(Seen {
            method,
            path: path.to_owned(),
            query: parse_pairs(query),
            headers,
            body: String::from_utf8(body).ok()?,
        })
    }

    fn reply(stream: &mut TcpStream, status: u16, body: &str) {
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    /// Starts a chunked 200 and leaves the stream open for `chunk`.
    fn stream_head(stream: &mut TcpStream) {
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nTransfer-Encoding: chunked\r\n\r\n");
    }

    fn chunk(stream: &mut TcpStream, bytes: &[u8]) {
        let _ = write!(stream, "{:x}\r\n", bytes.len());
        let _ = stream.write_all(bytes);
        let _ = write!(stream, "\r\n");
        let _ = stream.flush();
    }

    fn end(stream: &mut TcpStream) {
        let _ = write!(stream, "0\r\n\r\n");
    }

    /// One WebChannel chunk: the payload's length in UTF-16 units, a newline, the payload.
    fn frame(payload: &str) -> String {
        format!("{}\n{payload}", payload.encode_utf16().count())
    }

    fn event_data(watch: &str, envelope: &[u8]) -> String {
        let b64 = base64::engine::general_purpose::STANDARD.encode(envelope);
        format!(r#"[[[["{watch}",[null,[[[null,"{b64}",1,1700000000000000],[[["group"],["AAAAfake01x"],[null,1700000000000000]]],0,1]]]]]]]"#)
    }

    const INIT: &str = r#"[[0,["c","SIDfake1","",8,15,30000]]]"#;

    fn never() -> bool {
        false
    }

    /// The standard fake: chooseServer, init, and then `polls` long polls in turn.
    fn standard(mut polls: Vec<Answer>) -> (String, Receiver<Seen>) {
        polls.reverse();
        let polls = Mutex::new(polls);
        fake(Box::new(move |seen, stream| {
            if seen.path.ends_with("/v1/chooseServer") {
                reply(stream, 200, r#"["gsessfake01",1,null,"1700000000000000","1700000000000000"]"#);
            } else if seen.method == "POST" && !seen.query.contains_key("SID") {
                reply(stream, 200, &frame(INIT));
            } else if seen.method == "POST" {
                reply(stream, 200, &frame("[1,3,7]"));
            } else if let Some(poll) = polls.lock().unwrap().pop() {
                poll(seen, stream);
            } else {
                // Nothing more scripted: hold the poll open in silence until the client leaves.
                stream_head(stream);
                let mut byte = [0u8];
                let _ = stream.read(&mut byte);
            }
        }))
    }

    fn all(seen: &Receiver<Seen>) -> Vec<Seen> {
        seen.try_iter().collect()
    }

    #[test]
    fn frames_come_out_whole_however_the_reads_split_them() {
        let text = format!("{}{}{}", frame(r#"[[1,["noop"]]]"#), frame(r#"[[2,["é😀x"]]]"#), frame("[[3,[1]]]"));
        let mut frames = Frames::default();
        let mut out = Vec::new();
        for byte in text.as_bytes() {
            frames.push(&[*byte]).unwrap();
            while let Some(chunk) = frames.next().unwrap() {
                out.push(chunk);
            }
        }
        assert_eq!(out, vec![r#"[[1,["noop"]]]"#, r#"[[2,["é😀x"]]]"#, "[[3,[1]]]"]);
        // The emoji is two UTF-16 units: a byte count would have cut the chunk short.
        assert_ne!(frame(r#"[[2,["é😀x"]]]"#).split_once('\n').unwrap().0, r#"[[2,["é😀x"]]]"#.len().to_string());
    }

    #[test]
    fn a_chunk_over_the_cap_or_with_a_garbled_length_is_refused() {
        let mut frames = Frames::default();
        frames.push(format!("{}\n[", CHUNK_MAX + 1).as_bytes()).unwrap();
        assert_eq!(frames.next(), Err(TOO_LARGE));
        let mut frames = Frames::default();
        frames.push(b"12x\n[]").unwrap();
        assert_eq!(frames.next(), Err(GARBLED));
        let mut frames = Frames::default();
        frames.push(b"99999999999999999999").unwrap();
        assert!(frames.next().is_err());
        let mut frames = Frames::default();
        frames.push(b"5\n[1,").unwrap();
        assert_eq!(frames.next(), Ok(None));
    }

    #[test]
    fn choose_server_names_the_handle_and_the_region_comes_from_the_registration() {
        assert_eq!(
            choose_server_body("0123456789abcdef0123456789abcdef", None),
            r#"[[null,null,null,[9,5],null,[["user-targeted-changes"],[null,1],[[["userTargeted"],["0123456789abcdef0123456789abcdef"],["events"]]]]],null,null,0,0]"#
        );
        assert_eq!(region("/punctual/prod-dynamite-prod-09-xx/user-targeted-changes"), "prod-09-xx");
        assert_eq!(region("/punctual/elsewhere/user-targeted-changes"), REGION_FALLBACK);
        // Live findings 3, F2: numbers for the id and the time, 8 and 9 = 0, 1, and a tail.
        assert_eq!(
            events_watch(1, 1_700_000_000_250_000, "0123456789abcdef0123456789abcdef"),
            r#"[[[1,[1700000000250000,null,null,[9,5],null,[["user-targeted-changes"],[null,1],[[["userTargeted"],["0123456789abcdef0123456789abcdef"],["events"]]]],null,0,1],null,1]]]"#
        );
        assert_eq!(remove_watch(2), r#"[[[2,null,[]]]]"#);
        // Resumed: the same id, the watermark, 8 and 9 = 1, 2 (live findings 2, V10).
        assert_eq!(
            resumed_events_watch(3, 1_700_000_000_250_000, "0123456789abcdef0123456789abcdef"),
            r#"[[[3,[1700000000250000,null,null,[9,5],null,[["user-targeted-changes"],[null,1],[[["userTargeted"],["0123456789abcdef0123456789abcdef"],["events"]]]],null,1,2],null,1]]]"#
        );
        // After a lost session chooseServer carries the time at field 3, as a number.
        assert!(choose_server_body("0123456789abcdef0123456789abcdef", Some(1_700_000_000_250_000)).ends_with("]]]],null,1700000000250000,0,0]"));
    }

    #[test]
    fn every_data_form_is_read_and_only_events_give_envelopes() {
        let mut taken = Taken::default();
        for data in [
            r#"["c","SIDfake1","",8,15,30000]"#,
            r#"["noop"]"#,
            r#"[[null,null,["AAAAfake"]]]"#,
            r#"[[[["1",[["AAAAfake"]]]]]]"#,
            r#"[[[["2",null,[[]]]]]]"#,
            r#"[[[["3",[null,null,["AAAAfake"]]],["4",[null,null,["AAAAfake"]]]]]]"#,
        ] {
            read_data(&serde_json::from_str(data).unwrap(), &mut taken);
        }
        assert_eq!((taken.sid.as_deref(), taken.token.as_deref(), taken.envelopes.len()), (Some("SIDfake1"), Some("AAAAfake"), 0));
        assert!(taken.marks.is_empty() && taken.refusals.is_empty(), "a value that is not a time is no watermark");
        // Live findings 2, V8: an acceptance and a batch carry the server time; a refusal its own form.
        let mut taken = Taken::default();
        for data in [
            r#"[[[["1",[["1700000000000001"]]]]]]"#,
            r#"[[[["1",[null,null,["1700000000000005"]]],["4",[null,null,["1700000000000005"]]]]]]"#,
            r#"[[[["6",[null,null,null,null,[[1]]]]]]]"#,
        ] {
            read_data(&serde_json::from_str(data).unwrap(), &mut taken);
        }
        assert_eq!(taken.marks, [(1, 1_700_000_000_000_001), (1, 1_700_000_000_000_005), (4, 1_700_000_000_000_005)]);
        assert_eq!(taken.refusals, [6]);
        assert!(taken.envelopes.is_empty());
        read_data(&serde_json::from_str(&event_data("1", b"\x0a\x03abc")).unwrap(), &mut taken);
        assert_eq!(taken.envelopes, vec![b"\x0a\x03abc".to_vec()]);
    }

    #[test]
    fn open_sends_choose_server_init_and_one_long_poll_then_an_event_arrives_split() {
        let envelope = b"\x0a\x0bAAAAfake01x\x10\x01".to_vec();
        let body = frame(&format!(r#"[[1,[[null,null,["AAAAfak1"]]]],[2,{}]]"#, event_data("1", &envelope)));
        let (base, seen) = standard(vec![Box::new(move |_, stream| {
            stream_head(stream);
            let (a, b) = body.as_bytes().split_at(body.len() / 2);
            chunk(stream, a);
            std::thread::sleep(Duration::from_millis(30));
            chunk(stream, b);
            let mut byte = [0u8];
            let _ = stream.read(&mut byte);
        })]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        let got = channel.pump(&never).unwrap();
        assert_eq!(got, Some(vec![envelope]));
        let (gsessionid, sid, aid, rid, ofs) = channel.state();
        assert_eq!((gsessionid, sid, aid, ofs), ("gsessfake01", "SIDfake1", 2, 1));
        assert!((10_000..100_000).contains(&rid));

        let calls = all(&seen);
        assert_eq!(calls.len(), 3);
        let choose = &calls[0];
        assert_eq!((choose.method.as_str(), choose.path.as_str()), ("POST", "/punctual/prod-09-xx/v1/chooseServer"));
        assert_eq!(choose.query.get("key").map(String::as_str), Some("AAAAfakekey01"));
        assert_eq!(choose.headers.get("content-type").map(String::as_str), Some("application/json+protobuf"));
        assert_eq!(choose.headers.get("x-goog-authuser").map(String::as_str), Some("0"));
        assert_eq!(choose.headers.get("origin").map(String::as_str), Some("https://chat.google.com"));
        assert!(!choose.headers.contains_key("x-framework-xsrf-token"));
        assert_eq!(choose.body, choose_server_body("0123456789abcdef0123456789abcdef", None));

        let init = &calls[1];
        assert_eq!((init.method.as_str(), init.path.as_str()), ("POST", "/punctual/prod-09-xx/multi-watch/channel"));
        for (name, value) in [("VER", "8"), ("CVER", "22"), ("t", "1"), ("gsessionid", "gsessfake01"), ("key", "AAAAfakekey01")] {
            assert_eq!(init.query.get(name).map(String::as_str), Some(value), "{name}");
        }
        assert_eq!(init.query.get("RID"), Some(&rid.to_string()));
        assert!(!init.query.contains_key("SID"));
        assert_eq!(init.headers.get("content-type").map(String::as_str), Some("application/x-www-form-urlencoded"));
        assert_eq!(init.headers.get("x-webchannel-content-type").map(String::as_str), Some("application/json+protobuf"));
        let form = init.form();
        assert_eq!(form.get("count").map(String::as_str), Some("1"));
        assert_eq!(form.get("ofs").map(String::as_str), Some("0"));
        // The events watch, id 1, made just now (field 1 is now, not the registration's time).
        let watch: Value = serde_json::from_str(&form["req0___data__"]).unwrap();
        let at = watch.pointer("/0/0/1/0").and_then(Value::as_i64).unwrap();
        assert!((now_us() - at).abs() < 60_000_000);
        assert_eq!(form.get("req0___data__"), Some(&events_watch(1, at, "0123456789abcdef0123456789abcdef")));

        let poll = &calls[2];
        assert_eq!((poll.method.as_str(), poll.path.as_str()), ("GET", "/punctual/prod-09-xx/multi-watch/channel"));
        for (name, value) in [("RID", "rpc"), ("SID", "SIDfake1"), ("AID", "0"), ("CI", "0"), ("TYPE", "xmlhttp"), ("VER", "8"), ("t", "1")] {
            assert_eq!(poll.query.get(name).map(String::as_str), Some(value), "{name}");
        }
        // Two random numbers in base 36: 2 to 12 characters, not always 12.
        let zx = poll.query.get("zx").cloned().unwrap_or_default();
        assert!((2..=12).contains(&zx.len()), "{zx}");
        assert!(zx.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()), "{zx}");
        assert!(!poll.headers.contains_key("origin"));
        assert_eq!(poll.headers.get("referer").map(String::as_str), Some("https://chat.google.com/"));
        assert_eq!(poll.headers.get("cookie").map(String::as_str), Some("SID=fake01; HSID=fake02"));
    }

    #[test]
    fn silence_ends_the_poll_and_the_next_one_keeps_the_sid_and_aid() {
        let (base, seen) = standard(vec![Box::new(|_, stream| {
            stream_head(stream);
            chunk(stream, frame(r#"[[1,["noop"]],[5,["noop"]]]"#).as_bytes());
            // Then nothing at all, for longer than the silence limit.
            let mut byte = [0u8];
            let _ = stream.read(&mut byte);
        })]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        let started = Instant::now();
        assert_eq!(channel.pump(&never).unwrap(), None);
        assert!(started.elapsed() >= QUICK.silence);
        assert_eq!(channel.state().2, 5);
        let _ = all(&seen);
        // The next call opens one new GET, on the same session, from the last array id.
        let _ = channel.pump(&|| started.elapsed() > Duration::from_secs(2));
        let calls = all(&seen);
        assert!(!calls.is_empty());
        assert!(calls.iter().all(|call| call.method == "GET"), "no chooseServer, no init: {calls:?}");
        assert_eq!(calls[0].query.get("SID").map(String::as_str), Some("SIDfake1"));
        assert_eq!(calls[0].query.get("AID").map(String::as_str), Some("5"));
    }

    #[test]
    fn a_clean_end_answers_nothing_new_and_opens_a_new_poll() {
        let (base, seen) = standard(vec![
            Box::new(|_, stream| {
                stream_head(stream);
                chunk(stream, frame(r#"[[3,["noop"]]]"#).as_bytes());
                end(stream);
            }),
            Box::new(move |_, stream| {
                stream_head(stream);
                chunk(stream, frame(&format!("[[4,{}]]", event_data("1", b"\x08\x06"))).as_bytes());
                let mut byte = [0u8];
                let _ = stream.read(&mut byte);
            }),
        ]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        assert_eq!(channel.pump(&never).unwrap(), None);
        assert_eq!(channel.pump(&never).unwrap(), Some(vec![b"\x08\x06".to_vec()]));
        let polls: Vec<_> = all(&seen).into_iter().filter(|call| call.method == "GET").collect();
        assert_eq!(polls.len(), 2);
        assert_eq!(polls[1].query.get("AID").map(String::as_str), Some("3"));
    }

    #[test]
    fn unknown_sid_asks_for_a_restart_and_a_huge_chunk_does_too() {
        let (base, _seen) = standard(vec![
            Box::new(|_, stream| reply(stream, 400, "Unknown SID")),
            Box::new(|_, stream| {
                stream_head(stream);
                chunk(stream, format!("{}\n[[", CHUNK_MAX * 2).as_bytes());
                let mut byte = [0u8];
                let _ = stream.read(&mut byte);
            }),
        ]);
        // The first poll is opened by `open` and is refused there.
        match Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false) {
            Err(CallError::Restart(_)) => {}
            other => panic!("expected a restart, got {:?}", other.err()),
        }
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        assert!(matches!(channel.pump(&never), Err(CallError::Restart(_))));
    }

    #[test]
    fn once_the_account_is_shut_a_session_sends_nothing_more() {
        let (base, seen) = standard(vec![]);
        let shut = Arc::new(Shut::default());
        let mut channel =
            Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false, None, Some(shut.clone()), None).unwrap();
        assert_eq!(all(&seen).len(), 3, "chooseServer, init and the first poll");
        // The command thread meets a lost sign-in while the poll is open.
        shut.close(&CallError::SignedOut("fake".into()));
        channel.poll = None;
        channel.token = Some("AAAAfak1".into());
        let gone = |result: Result<(), CallError>| matches!(result, Err(CallError::SignedOut(_)));
        // The next poll, a forward POST, refreshCreds and the terminate POST send nothing.
        assert!(matches!(channel.pump(&never), Err(CallError::SignedOut(_))));
        assert!(gone(channel.forward(&[typing_watch(2, "AAAAfake01")])));
        channel.refresh_creds();
        channel.terminate();
        // A new session from the same account: no chooseServer, no init.
        let again = Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, true, None, Some(shut), None);
        assert!(matches!(again, Err(CallError::SignedOut(_))));
        std::thread::sleep(Duration::from_millis(200));
        let sent: Vec<String> = all(&seen).into_iter().map(|call| format!("{} {}", call.method, call.path)).collect();
        assert!(sent.is_empty(), "requests after the account was shut: {sent:?}");
    }

    #[test]
    fn inside_a_retry_after_a_session_sends_nothing_and_a_429_starts_one() {
        let (base, seen) = standard(vec![]);
        let limiter = Arc::new(Limiter::default());
        let mut channel =
            Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false, None, None, Some(limiter.clone())).unwrap();
        assert_eq!(all(&seen).len(), 3, "chooseServer, init and the first poll");
        // The command thread met a 429 while the poll was open.
        limiter.note::<()>(&Err(CallError::Limited { retry_after: Duration::from_secs(30) }));
        channel.poll = None;
        channel.token = Some("AAAAfak1".into());
        let quiet = |result: Result<(), CallError>| matches!(result, Err(CallError::Limited { retry_after }) if retry_after > Duration::from_secs(25));
        // The next poll, a forward POST, refreshCreds and the terminate POST send nothing.
        assert!(quiet(channel.pump(&never).map(drop)));
        assert!(quiet(channel.forward(&[typing_watch(2, "AAAAfake01")])));
        channel.refresh_creds();
        channel.terminate();
        // A new session from the same account: no chooseServer, no init.
        let again = Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, true, None, None, Some(limiter.clone()));
        assert!(quiet(again.map(drop)));
        std::thread::sleep(Duration::from_millis(200));
        let sent: Vec<String> = all(&seen).into_iter().map(|call| format!("{} {}", call.method, call.path)).collect();
        assert!(sent.is_empty(), "requests inside the Retry-After: {sent:?}");

        // A 429 on a channel request starts the quiet time for every other request.
        let (base, _) = fake(Box::new(|_, stream| {
            let _ = write!(stream, "HTTP/1.1 429 X\r\nRetry-After: 9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }));
        let limiter = Arc::new(Limiter::default());
        let limited = Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false, None, None, Some(limiter.clone()));
        assert!(matches!(limited, Err(CallError::Limited { retry_after }) if retry_after == Duration::from_secs(9)));
        assert!(limiter.quiet().is_some_and(|left| left > Duration::from_secs(8)));
    }

    #[test]
    fn a_429_on_the_terminate_post_starts_the_retry_after() {
        let (base, seen) = fake(Box::new(|seen, stream| {
            if seen.path.ends_with("/v1/chooseServer") {
                reply(stream, 200, r#"["gsessfake01",1,null,"1700000000000000","1700000000000000"]"#);
            } else if seen.method == "POST" && seen.query.get("TYPE").is_some_and(|t| t == "terminate") {
                let _ = write!(stream, "HTTP/1.1 429 X\r\nRetry-After: 11\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            } else if seen.method == "POST" {
                reply(stream, 200, &frame(INIT));
            } else {
                stream_head(stream);
                let mut byte = [0u8];
                let _ = stream.read(&mut byte);
            }
        }));
        let limiter = Arc::new(Limiter::default());
        let mut channel =
            Channel::build(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false, None, None, Some(limiter.clone())).unwrap();
        assert!(limiter.quiet().is_none());
        channel.terminate();
        assert!(all(&seen).iter().any(|call| call.query.get("TYPE").is_some_and(|t| t == "terminate")));
        assert!(limiter.quiet().is_some_and(|left| left > Duration::from_secs(10)), "{limiter:?}");
    }

    #[test]
    fn a_refused_choose_server_and_a_rate_limit_keep_their_class() {
        let (base, _) = fake(Box::new(|_, stream| reply(stream, 403, r#"{"error":"fake"}"#)));
        assert!(matches!(Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false), Err(CallError::Refused(403, _))));
        let (base, _) = fake(Box::new(|_, stream| {
            let _ = write!(stream, "HTTP/1.1 429 X\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }));
        assert!(matches!(
            Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false),
            Err(CallError::Limited { retry_after }) if retry_after == Duration::from_secs(7)
        ));
    }

    #[test]
    fn typing_watches_go_on_forward_posts_one_at_a_time() {
        let (base, seen) = standard(vec![]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        let rid = channel.state().3;
        let _ = all(&seen);

        channel.watch_typing_in(&ConversationRef::Space("AAAAfake01".into())).unwrap();
        // The same conversation again sends nothing.
        channel.watch_typing_in(&ConversationRef::Space("AAAAfake01".into())).unwrap();
        channel.watch_typing_in(&ConversationRef::Dm("AAAAfake02".into())).unwrap();
        channel.unwatch_typing_in().unwrap();
        channel.unwatch_typing_in().unwrap();

        let posts: Vec<_> = all(&seen).into_iter().filter(|call| call.method == "POST").collect();
        assert_eq!(posts.len(), 3);
        let expect = [
            (rid + 1, "1", "1", vec![typing_watch(2, "AAAAfake01")]),
            (rid + 2, "2", "2", vec![remove_watch(2), typing_watch(3, "AAAAfake02")]),
            (rid + 3, "1", "4", vec![remove_watch(3)]),
        ];
        for (post, (rid, count, ofs, maps)) in posts.iter().zip(expect) {
            assert_eq!(post.query.get("RID"), Some(&rid.to_string()));
            assert_eq!(post.query.get("SID").map(String::as_str), Some("SIDfake1"));
            assert!(post.query.contains_key("AID"));
            assert!(!post.query.contains_key("CI"));
            let form = post.form();
            assert_eq!(form.get("count").map(String::as_str), Some(count));
            assert_eq!(form.get("ofs").map(String::as_str), Some(ofs));
            for (n, map) in maps.iter().enumerate() {
                assert_eq!(form.get(&format!("req{n}___data__")), Some(map));
            }
        }
        // Live findings 3, F2: mode [1], no tail.
        assert_eq!(
            typing_watch(2, "AAAAfake01"),
            r#"[[[2,[null,null,null,[9,5],null,[["group-state-changes"],[1],[[["state"],["group"],["AAAAfake01"],["typing"]]]],null,null,1]]]]"#
        );
        // No forward POST carries `X-WebChannel-Content-Type` (F5).
        assert!(posts.iter().all(|post| !post.headers.contains_key("x-webchannel-content-type")));
    }

    #[test]
    fn a_stop_wakes_a_silent_read_within_a_tick() {
        let (base, _) = standard(vec![]);
        let timing = Timing { tick: Duration::from_millis(50), silence: Duration::from_secs(30) };
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), timing, None, false).unwrap();
        let started = Instant::now();
        channel.stop.set(Arc::new(StopsAfter(started + Duration::from_millis(200))));
        assert_eq!(channel.pump(&|| started.elapsed() > Duration::from_millis(200)).unwrap(), None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_stop_cuts_the_channels_own_wait_short() {
        let (base, _) = standard(vec![]);
        let channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap()));
        let account = protocol::AccountKey { network: protocol::Network::GoogleChat, account: "1000000001".into() };
        let (adapter, ctx, _inbox) = crate::adapters::local(account, hub);
        channel.stop.set(Arc::new(ctx));
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(adapter);
        });
        let started = Instant::now();
        assert!(channel.pause(GET_RETRY_PAUSE * 5), "the wait did not see the stop");
        assert!(started.elapsed() < Duration::from_secs(3), "the wait ran on after the stop: {:?}", started.elapsed());
        stopper.join().unwrap();
    }

    /// Stops once its time has come; its wait is one wait to then at most.
    struct StopsAfter(Instant);

    impl Halt for StopsAfter {
        fn stopped(&self) -> bool {
            Instant::now() >= self.0
        }

        fn pause(&self, time: Duration) -> bool {
            std::thread::sleep(time.min(self.0.saturating_duration_since(Instant::now())));
            self.stopped()
        }
    }

    #[test]
    fn the_cache_buster_is_two_numbers_in_digits_then_letters() {
        assert_eq!((digits_and_letters(0), digits_and_letters(9), digits_and_letters(10), digits_and_letters(35), digits_and_letters(36)), ("0".into(), "9".into(), "a".into(), "z".into(), "10".into()));
        assert_eq!(digits_and_letters(0x7fff_ffff), "zik0zj");
        for _ in 0..100 {
            let zx = zx();
            assert!((2..=12).contains(&zx.len()), "{zx}");
            assert!(zx.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()), "{zx}");
        }
    }

    #[test]
    fn the_registration_expires_at_its_ttl() {
        let registration = registration();
        assert!(!expired(&registration, 1_700_000_000 + 3599));
        assert!(expired(&registration, 1_700_000_000 + 3600));
    }

    #[test]
    fn a_server_ended_poll_is_replaced_at_once_and_refreshes_the_credentials_once() {
        let body = |aid: u32| frame(&format!(r#"[[{aid},["noop"]]]"#));
        let (base, seen) = standard(vec![
            Box::new(move |_, stream| {
                stream_head(stream);
                chunk(stream, frame(r#"[[1,[[null,null,["AAAAfak1"]]]]]"#).as_bytes());
                end(stream);
            }),
            Box::new(move |_, stream| {
                stream_head(stream);
                chunk(stream, body(2).as_bytes());
                end(stream);
            }),
        ]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        // The silence of the third poll ends the last pump; it is ours, so it sends nothing.
        for n in 0..3 {
            match channel.pump(&never) {
                Ok(None) => {}
                other => panic!("pump {n}: {other:?}"),
            }
        }
        let calls = all(&seen);
        let refreshes: Vec<&Seen> = calls.iter().filter(|call| call.path.ends_with("/v1/refreshCreds")).collect();
        assert_eq!(refreshes.len(), 1, "one refreshCreds for two ended polls");
        let refresh = refreshes[0];
        assert_eq!(refresh.body, r#"["AAAAfak1"]"#);
        assert_eq!((refresh.query.get("key").map(String::as_str), refresh.query.get("gsessionid").map(String::as_str)), (Some("AAAAfakekey01"), Some("gsessfake01")));
        assert!(!refresh.query.contains_key("SID"));
        assert_eq!(refresh.headers.get("content-type").map(String::as_str), Some("application/json+protobuf"));
        // It went out after the poll that replaced the ended one was opened.
        let order: Vec<&str> = calls.iter().map(|call| if call.method == "GET" { "poll" } else if call.path.ends_with("refreshCreds") { "refresh" } else { "other" }).collect();
        let first_refresh = order.iter().position(|kind| *kind == "refresh").unwrap();
        assert_eq!(order.iter().filter(|kind| **kind == "poll").count(), 3);
        assert!(order[..first_refresh].iter().filter(|kind| **kind == "poll").count() >= 2, "{order:?}");
    }

    #[test]
    fn a_new_session_resumes_the_events_watch_and_a_refusal_replaces_it() {
        let (base, seen) = standard(vec![Box::new(|_, stream| {
            stream_head(stream);
            chunk(stream, frame(r#"[[1,[[[["7",[null,null,null,null,[[1]]]]]]]]]"#).as_bytes());
            let mut byte = [0u8];
            let _ = stream.read(&mut byte);
        })]);
        let watches = WatchIds::default();
        // Ids 1 to 7 went to earlier watches of this run, 7 to the events watch now resumed.
        for _ in 0..7 {
            watches.next();
        }
        let resume = Resume { watch: 7, watermark: 1_700_000_000_123_456 };
        let mut channel = Channel::open_at(&base, headers(), &registration(), &watches, QUICK, Some(resume), true).unwrap();
        assert_eq!(channel.resume_point(), Some(resume));
        let calls = all(&seen);
        let choose: Value = serde_json::from_str(&calls[0].body).unwrap();
        assert!(choose[2].as_i64().is_some_and(|at| (now_us() - at).abs() < 60_000_000), "chooseServer field 3: {choose}");
        assert_eq!(calls[1].form().get("req0___data__"), Some(&resumed_events_watch(7, 1_700_000_000_123_456, "0123456789abcdef0123456789abcdef")));

        // Refused: one forward POST removes watch 7 and adds a fresh 8, and the caller is told once.
        assert_eq!(channel.pump(&never).unwrap(), Some(vec![]));
        assert!(channel.take_resume_refused());
        assert!(!channel.take_resume_refused());
        assert_eq!(channel.resume_point(), None);
        let posts: Vec<Seen> = all(&seen).into_iter().filter(|call| call.method == "POST").collect();
        assert_eq!(posts.len(), 1);
        let form = posts[0].form();
        assert_eq!((form.get("count").map(String::as_str), form.get("ofs").map(String::as_str)), (Some("2"), Some("1")));
        assert_eq!(form.get("req0___data__"), Some(&remove_watch(7)));
        let fresh: Value = serde_json::from_str(&form["req1___data__"]).unwrap();
        assert_eq!((fresh.pointer("/0/0/0"), fresh.pointer("/0/0/1/7"), fresh.pointer("/0/0/1/8")), (Some(&json!(8)), Some(&json!(0)), Some(&json!(1))));
    }

    #[test]
    fn the_watermark_follows_the_events_watch_only() {
        let (base, _seen) = standard(vec![Box::new(|_, stream| {
            stream_head(stream);
            chunk(stream, frame(r#"[[1,[[[["1",[["1700000000000010"]]]]]]],[2,[[[["1",[null,null,["1700000000000020"]]],["2",[null,null,["1700000000000090"]]]]]]]]"#).as_bytes());
            let mut byte = [0u8];
            let _ = stream.read(&mut byte);
        })]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        assert_eq!(channel.resume_point(), None, "no point before the watch is accepted");
        assert_eq!(channel.pump(&never).unwrap(), None);
        assert_eq!(channel.resume_point(), Some(Resume { watch: 1, watermark: 1_700_000_000_000_020 }));
    }

    #[test]
    fn a_poll_that_cannot_be_opened_is_tried_again_on_the_same_session_with_t_2() {
        let (base, seen) = standard(vec![
            // The connection closes before any answer, as a dropped network does.
            Box::new(|_, stream| {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }),
            Box::new(|_, stream| {
                stream_head(stream);
                chunk(stream, frame(r#"[[1,["noop"]]]"#).as_bytes());
                let mut byte = [0u8];
                let _ = stream.read(&mut byte);
            }),
        ]);
        let mut channel = Channel::open_at(&base, headers(), &registration(), &WatchIds::default(), QUICK, None, false).unwrap();
        assert_eq!(channel.pump(&never).unwrap(), None);
        let polls: Vec<Seen> = all(&seen).into_iter().filter(|call| call.method == "GET").collect();
        assert!(polls.len() >= 2, "{polls:?}");
        assert_eq!((polls[0].query.get("t").map(String::as_str), polls[1].query.get("t").map(String::as_str)), (Some("1"), Some("2")));
        assert_eq!(polls[1].query.get("SID").map(String::as_str), Some("SIDfake1"));
        assert_eq!(channel.state().2, 1, "the retried poll was read");
    }
}
