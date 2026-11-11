//! The bootstrap fetch, `rpc(method, space, body)`, error classes and the pacing shared by every
//! call. One `Api` is shared by the socket thread and the command thread, so everything it
//! changes (the XSRF token, the call counter `c`, the cookies) sits behind a lock or an atomic.
//!
//! The request form is the web client's own, read off our capture (live findings V3, design §4.3):
//! `POST /u/0/api/<method>?c=<n>` with a JSON body, `X-Framework-Xsrf-Token`, Origin, Referer,
//! `Accept: */*`, the browser's language and the full cookie set. Nothing else the spec mentions
//! (`alt`, `rt`, `key`, `X-Goog-AuthUser`, `Authorization`, the encode-response header) is sent,
//! because the browser does not send it. No Sec-Fetch headers until a Chrome capture shows the
//! values the sign-in browser would send (design §8 L6).
//!
//! Errors are told apart by what they ask of us (design §5.4): sign in again (`SignedOut`), act in
//! a browser (`NeedsAttention`), wait (`Limited`), try later (`Dropped`), or give up on this one
//! call (`Refused`).
//!
//! A 429 (rule 7, docs 07 §5: wait the full Retry-After, try once more, then tell the user) is
//! handled in one place, the [`Limiter`] the `Api` holds and shares with every channel session.
//! Every request to Google (the page, each `/api` call, chooseServer, init, forward,
//! refreshCreds, the long poll, the terminate POST) first asks it: inside a Retry-After nothing
//! is sent and the request answers `Limited` with the time left. A 429 from any of them starts
//! (or lengthens) that quiet time for both threads and is counted; the second since the last
//! call that worked makes the account say it was slowed, and the next call that works takes the
//! words away. [`Api::retry`] is the one retry: wait out the quiet time, then call once more.
//! The command thread's calls ([`Api::rpc`]) use it; the socket thread's ([`Api::rpc_once`], the
//! channel) never wait inside a call, and the adapter waits before it asks again.
//!
//! Once Google signed the account out or asked for a browser, [`Api::close`] shuts the account:
//! from then on no request leaves, from either thread or from a channel session made from this
//! `Api`, until the adapter is started again (rules 8 and 9).

use super::boot::{self, Boot, Page};
use super::session;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Google Chat's own address. Tests move it with `TINYCLIENT_GOOGLECHAT_API`, read through
/// `net::address` by [`address`].
pub const CHAT: &str = "https://chat.google.com";
/// What the browser sends as Origin and Referer on `/api` and `/punctual/` (V3, V5).
const ORIGIN: &str = "https://chat.google.com";
const REFERER: &str = "https://chat.google.com/";
/// The least time between two calls to Google (design §5.7).
pub const GAP: Duration = Duration::from_millis(250);
/// [`Api::retry`] waits out a Retry-After no longer than this (as Teams does); a longer one
/// answers `Limited` at once, so the command thread is never held for long.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long to wait after a 429 that names no time (design §5.4).
const LIMITED_FOR: Duration = Duration::from_secs(30);
/// The most of a reply that is read. `arrays::REPLY` refuses anything longer anyway.
const MOST_REPLY: u64 = 4 << 20;
/// The most of an error answer that is read: enough to see `er` or a sign-in page.
const MOST_ERROR: u64 = 64 << 10;

/// Where Google Chat is: `https://chat.google.com`, or a test's fake from
/// `TINYCLIENT_GOOGLECHAT_API` (honoured only in a scratch directory). The `/api`, `/punctual/`
/// and upload paths all hang off it.
pub fn address() -> String {
    super::super::net::address("TINYCLIENT_GOOGLECHAT_API", CHAT).trim_end_matches('/').to_owned()
}

/// One account's connection to Google Chat.
pub struct Api {
    agent: ureq::Agent,
    /// Where requests go, with no `/` at the end.
    base: String,
    /// Whether cookies may go to `base` at all: only to Google, or to a test's fake.
    trusted: bool,
    account: Mutex<session::Account>,
    /// Set when a response changed a cookie; cleared by [`Api::changed`].
    dirty: AtomicBool,
    /// `SMqcke` from the last bootstrap. Empty until the first.
    xsrf: Mutex<String>,
    /// The `c` of the last `/api` call: 0 after a bootstrap, so the first call is 1 (V3).
    counter: AtomicU32,
    /// When the last request went out, for [`GAP`].
    asked: Mutex<Option<Instant>>,
    /// The adapter's stop and its one interruptible wait, once the glue gives them.
    halt: OnceLock<Arc<dyn Halt>>,
    /// Set once Google signed the account out or asked for a browser.
    shut: Arc<Shut>,
    /// Google's last Retry-After and the 429s since the last call that worked.
    limiter: Arc<Limiter>,
}

/// Why no request may go to Google, once one may not. One per `Api`, shared with every channel
/// session made from it, and checked before each request leaves.
#[derive(Debug, Default)]
pub struct Shut(Mutex<Option<CallError>>);

impl Shut {
    /// The error every request answers with now, if requests are shut.
    pub fn why(&self) -> Option<CallError> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// `Err` with the reason when no request may leave.
    pub fn check(&self) -> Result<(), CallError> {
        self.why().map_or(Ok(()), Err)
    }

    /// Shuts requests after a lost sign-in or a challenge. The first reason stays; any other
    /// error changes nothing.
    pub fn close(&self, err: &CallError) {
        if matches!(err, CallError::SignedOut(_) | CallError::NeedsAttention(_)) {
            self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert_with(|| err.clone());
        }
    }
}

/// Google's Retry-After, for every request either thread or a channel session makes (rule 7).
/// One per `Api`, shared with every channel session made from it, and asked before each request
/// leaves ([`Limiter::check`]).
#[derive(Default)]
pub struct Limiter {
    state: Mutex<Limits>,
    /// Told `true` when the account is to say it was slowed, `false` when that is over.
    tell: OnceLock<Box<dyn Fn(bool) + Send + Sync>>,
}

#[derive(Debug, Default)]
struct Limits {
    /// No request goes to Google before this.
    quiet_until: Option<Instant>,
    /// 429s since the last call that worked.
    count: u32,
    /// The account says it was slowed.
    slowed: bool,
}

impl std::fmt::Debug for Limiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Limiter").field(&*self.state()).finish()
    }
}

impl Limiter {
    fn state(&self) -> MutexGuard<'_, Limits> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How long until a request may go, while a Retry-After is running.
    pub fn quiet(&self) -> Option<Duration> {
        let until = self.state().quiet_until?;
        let left = until.saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }

    /// `Err(Limited)` with the time left while a Retry-After is running: the request is not sent.
    pub fn check(&self) -> Result<(), CallError> {
        self.quiet().map_or(Ok(()), |left| Err(CallError::Limited { retry_after: left }))
    }

    /// True from the second 429 since the last call that worked.
    pub fn slowed(&self) -> bool {
        self.state().count >= 2
    }

    /// How the account's "slowed" words are shown: `tell(true)` shows them, `tell(false)` takes
    /// them away. Set once, by the adapter.
    pub fn on_slowed(&self, tell: Box<dyn Fn(bool) + Send + Sync>) {
        let _ = self.tell.set(tell);
    }

    /// What one request that was sent came back with: a 429 starts or lengthens the quiet time
    /// and is counted, an answer that worked resets the count, anything else changes nothing.
    pub fn note<T>(&self, result: &Result<T, CallError>) {
        match result {
            Ok(_) => self.answered(),
            Err(CallError::Limited { retry_after }) => self.limited(*retry_after),
            Err(_) => {}
        }
    }

    // `tell` runs while the state is still held, so two threads that change `slowed` one after
    // the other also show and take away the words in that order: the words always match
    // `slowed`. It must not call back into the `Limiter` (the adapter's only sets the account's
    // attention line).
    fn limited(&self, retry_after: Duration) {
        tracing::info!("googlechat: Google asked for a pause of {} s", retry_after.as_secs());
        let until = Instant::now() + retry_after;
        let mut state = self.state();
        state.quiet_until = Some(state.quiet_until.map_or(until, |held| held.max(until)));
        state.count = state.count.saturating_add(1);
        if state.count >= 2 && !state.slowed {
            state.slowed = true;
            self.tell(true);
        }
    }

    fn answered(&self) {
        let mut state = self.state();
        state.count = 0;
        if std::mem::take(&mut state.slowed) {
            self.tell(false);
        }
    }

    fn tell(&self, slowed: bool) {
        if let Some(tell) = self.tell.get() {
            tell(slowed);
        }
    }
}

/// The adapter's stop as the calls see it: whether it was stopped, and a wait that a stop cuts
/// short (`Context::pause`). One wakeup however long the wait: never a loop of short sleeps.
pub trait Halt: Send + Sync {
    fn stopped(&self) -> bool;
    /// Waits for `time`, or less if the adapter is stopped meanwhile. True if it was stopped.
    fn pause(&self, time: Duration) -> bool;
}

impl Halt for crate::adapters::Context {
    fn stopped(&self) -> bool {
        crate::adapters::Context::stopped(self)
    }

    fn pause(&self, time: Duration) -> bool {
        crate::adapters::Context::pause(self, time)
    }
}

/// Why a call did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The cookies no longer sign in. The user must sign in again.
    SignedOut(String),
    /// Google wants the user to do something in a browser first.
    NeedsAttention(String),
    /// Too many calls. Wait this long, then try again.
    Limited { retry_after: Duration },
    /// The connection failed. Try again later.
    Dropped(String),
    /// The server refused this call, with its status.
    Refused(u16, String),
    /// The channel session is gone (400 Unknown SID, 404, or a refused `gsessionid`). Start a new
    /// one at once: this is not a backoff.
    Restart(String),
}

impl Api {
    /// `base` replaces `https://chat.google.com` in tests.
    pub fn new(account: &session::Account, base: &str) -> Api {
        let mut account = account.clone();
        if account.user_agent.is_empty() {
            account.user_agent = super::super::net::browser().to_owned();
        }
        if account.locale.is_empty() {
            account.locale = "en".to_owned();
        }
        let base = base.trim_end_matches('/').to_owned();
        let agent = ureq::Agent::config_builder()
            .tls_config(crate::tls::config())
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            // A redirect is read here, never followed: following one could carry the cookies to
            // a host that is not Google's, and the sign-in redirect is how a lost session shows.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(&account.user_agent)
            .build()
            .into();
        Api {
            agent,
            trusted: trusted(&base, cfg!(test) || !crate::session::enabled()),
            base,
            account: Mutex::new(account),
            dirty: AtomicBool::new(false),
            xsrf: Mutex::new(String::new()),
            counter: AtomicU32::new(0),
            asked: Mutex::new(None),
            halt: OnceLock::new(),
            shut: Arc::default(),
            limiter: Arc::default(),
        }
    }

    /// Shuts the account after a lost sign-in or a challenge: no request leaves from then on.
    /// The first reason stays. Any other error changes nothing.
    pub fn close(&self, err: &CallError) {
        self.shut.close(err);
    }

    /// Why no request may go to Google, if one may not.
    pub fn closed(&self) -> Option<CallError> {
        self.shut.why()
    }

    /// The account's shut state, for a channel session to check before each of its requests.
    pub fn shut(&self) -> Arc<Shut> {
        self.shut.clone()
    }

    /// The account's Retry-After and 429 count, for a channel session to check and note each of
    /// its requests.
    pub fn limiter(&self) -> Arc<Limiter> {
        self.limiter.clone()
    }

    /// How long until a request may go to Google, while a Retry-After is running.
    pub fn quiet(&self) -> Option<Duration> {
        self.limiter.quiet()
    }

    /// Gives the calls the adapter's stop, so a wait (a 429's, the channel's) ends with it.
    pub fn set_halt(&self, halt: Arc<dyn Halt>) {
        let _ = self.halt.set(halt);
    }

    /// The adapter's stop, once given.
    pub fn halt(&self) -> Option<Arc<dyn Halt>> {
        self.halt.get().cloned()
    }

    /// Waits for `time`, cut short by a stop. True if the adapter was stopped. Without a stop
    /// (a unit test) it is one plain wait.
    pub fn pause(&self, time: Duration) -> bool {
        match self.halt.get() {
            Some(halt) => halt.pause(time),
            None => {
                sleep(time);
                false
            }
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// True when cookies may be sent to `url`: it is under this `Api`'s address and that address
    /// is Google's (or a test's fake). The channel asks before it sends [`Api::browser_headers`].
    pub fn trusts(&self, url: &str) -> bool {
        self.trusted && url.starts_with(&self.base) && matches!(url.as_bytes().get(self.base.len()), None | Some(b'/' | b'?'))
    }

    /// `GET /` (live findings V1). `SignedOut` for Google's sign-in page and `NeedsAttention` for
    /// any other page that is not Chat. It takes the new XSRF token and starts the counter `c`
    /// again at 1.
    pub fn bootstrap(&self) -> Result<Boot, CallError> {
        self.shut.check()?;
        let url = format!("{}/", self.base);
        self.guard(&url)?;
        self.ready()?;
        let result = self.load_page(&url);
        self.limiter.note(&result);
        result
    }

    /// Waits out [`GAP`], then asks the shut state and the [`Limiter`] just before a request
    /// leaves, so a 429 the other thread met during the wait holds this request too.
    fn ready(&self) -> Result<(), CallError> {
        self.pace();
        self.shut.check()?;
        self.limiter.check()
    }

    /// The page request itself; the caller has waited with [`Api::ready`].
    fn load_page(&self, url: &str) -> Result<Boot, CallError> {
        let (locale, cookies) = {
            let account = self.account();
            (account.locale.clone(), session::cookie_header(&account))
        };
        let request = self
            .agent
            .get(url)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", &locale)
            .header("Cookie", &cookies);
        let mut response = request.call().map_err(|err| dropped("the Google Chat page", &err))?;
        self.take_cookies(&response);
        let status = response.status().as_u16();
        let location = header(&response, "location");
        let retry = header(&response, "retry-after");
        let limit = if status == 200 { boot::MOST_PAGE as u64 } else { MOST_ERROR };
        let body = response.body_mut().with_config().limit(limit).read_to_string();
        if status != 200 {
            return Err(page_failure(status, &location, &retry, &body.unwrap_or_default()));
        }
        let body = body.map_err(|_| CallError::Dropped("the Google Chat page could not be read".to_owned()))?;
        let boot = match boot::parse(&body) {
            Ok(Page::Chat(boot)) => boot,
            Ok(Page::SignIn) => return Err(signed_out()),
            Ok(Page::Challenge) => return Err(attention()),
            Err(why) => return Err(CallError::Refused(status, why)),
        };
        // `/u/0` is the first account the cookies hold. If that is no longer the account this
        // session was made for, nothing may be read or sent as it.
        let id = self.account().id.clone();
        if !id.is_empty() && !boot.account_id.is_empty() && boot.account_id != id {
            return Err(CallError::SignedOut(
                "These Google cookies now sign in to a different account. Sign in to Google Chat again.".to_owned(),
            ));
        }
        *self.xsrf.lock().unwrap() = boot.xsrf.clone();
        self.counter.store(0, Ordering::SeqCst);
        Ok(boot)
    }

    /// Calls `/u/0/api/<method>?c=<n>` and answers with the reply's text. Both are positional JSON
    /// arrays (V3, V4): the body is the request's JSON text, and the reply starts with `)]}'`, for
    /// `arrays::reply`. `space` is the bare conversation id, sent as `x-goog-chat-space-id` on
    /// calls about one conversation.
    ///
    /// The reply is answered as it came, `)]}'` included. A reply whose top-level tag is `er` is
    /// an error here, never an answer.
    ///
    /// The command thread's calls go this way, through [`Api::retry`]: inside a Retry-After, or
    /// after a 429, the call is made once more when the Retry-After has passed.
    pub fn rpc(&self, method: &str, space: Option<&str>, body: String) -> Result<String, CallError> {
        valid(method, space)?;
        self.retry(|| self.call(method, space, &body))
    }

    /// As [`Api::rpc`], with no wait and no second try: a 429, or a Retry-After still running,
    /// answers `Limited` at once. The socket thread's calls go this way; it waits on
    /// [`Api::quiet`] itself before it asks again, so its stream is never held inside a call.
    pub fn rpc_once(&self, method: &str, space: Option<&str>, body: String) -> Result<String, CallError> {
        valid(method, space)?;
        self.call(method, space, &body)
    }

    /// The one retry after a 429 (rule 7): `call` once; if it answers `Limited` (a 429, or a
    /// Retry-After still running so nothing was sent), wait until the Retry-After has passed and
    /// call once more. Whatever that answers is the answer: a 429 on it is counted, so the
    /// account says it was slowed. A Retry-After longer than [`PATIENCE`] is not waited out here:
    /// it answers `Limited` at once, and nothing is sent early.
    pub fn retry<T>(&self, mut call: impl FnMut() -> Result<T, CallError>) -> Result<T, CallError> {
        match call() {
            Err(limited @ CallError::Limited { .. }) => {
                let left = self.quiet().unwrap_or_default();
                if left > PATIENCE {
                    return Err(limited);
                }
                if self.pause(left) {
                    return Err(CallError::Dropped("stopped".to_owned()));
                }
                call()
            }
            answer => answer,
        }
    }

    /// One `/api` request, with no retry: not sent while the account is shut or a Retry-After is
    /// running, and its answer noted by the [`Limiter`].
    fn call(&self, method: &str, space: Option<&str>, body: &str) -> Result<String, CallError> {
        self.shut.check()?;
        self.limiter.check()?;
        self.ready()?;
        let result = self.send(method, space, body);
        self.limiter.note(&result);
        result
    }

    /// The `/api` request itself; the caller has waited with [`Api::ready`].
    fn send(&self, method: &str, space: Option<&str>, body: &str) -> Result<String, CallError> {
        let xsrf = self.xsrf.lock().unwrap().clone();
        if xsrf.is_empty() {
            return Err(CallError::Dropped("Google Chat is not connected yet".to_owned()));
        }
        let (locale, cookies) = {
            let account = self.account();
            (account.locale.clone(), session::cookie_header(&account))
        };
        // Counted as the request leaves, after the wait, so `c` follows the order on the wire.
        let c = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        let url = format!("{}/u/0/api/{method}?c={c}", self.base);
        self.guard(&url)?;
        let mut request = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-Framework-Xsrf-Token", &xsrf)
            .header("Origin", ORIGIN)
            .header("Referer", REFERER)
            .header("Accept", "*/*")
            .header("Accept-Language", &locale)
            .header("Cookie", &cookies);
        if let Some(space) = space {
            request = request.header("x-goog-chat-space-id", space);
        }
        let mut response = request.send(body).map_err(|err| dropped(method, &err))?;
        self.take_cookies(&response);
        let status = response.status().as_u16();
        let location = header(&response, "location");
        let retry = header(&response, "retry-after");
        let limit = if status == 200 { MOST_REPLY } else { MOST_ERROR };
        let text = response.body_mut().with_config().limit(limit).read_to_string();
        let text = match text {
            Ok(text) => text,
            Err(_) if status == 200 => return Err(CallError::Dropped(format!("the answer to {method} could not be read"))),
            Err(_) => String::new(),
        };
        if let Some(fault) = fault(&text) {
            return Err(fault_error(method, fault.unwrap_or(status), &retry));
        }
        match status {
            200 if text.trim_start().starts_with(")]}'") => Ok(text),
            // A page instead of an answer: the sign-in page, or something worse.
            200 if text.contains(SIGN_IN_APP) => Err(signed_out()),
            200 => Err(CallError::Refused(200, format!("Google Chat answered {method} with something unexpected"))),
            _ => Err(call_failure(method, status, &location, &retry, &text)),
        }
    }

    /// The headers every request to Google carries as the browser would (user agent, cookie,
    /// Accept-Language, Origin, Referer), for the channel's own requests.
    pub fn browser_headers(&self) -> Vec<(&'static str, String)> {
        let account = self.account();
        let mut headers = vec![("User-Agent", account.user_agent.clone())];
        if self.trusted {
            headers.push(("Cookie", session::cookie_header(&account)));
        }
        headers.push(("Accept-Language", account.locale.clone()));
        headers.push(("Origin", ORIGIN.to_owned()));
        headers.push(("Referer", REFERER.to_owned()));
        headers
    }

    /// Takes in a response's Set-Cookie values and marks the session to be saved when any changed.
    pub fn absorb(&self, set_cookie: &[&str]) {
        if set_cookie.is_empty() {
            return;
        }
        if session::merge_set_cookie(&mut self.account(), set_cookie) {
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    /// The account with its cookies as they are now, once after any of them changed, for the glue
    /// to write back: `ctx.save_session(|stored| session::replace(stored, &account))`.
    pub fn changed(&self) -> Option<session::Account> {
        self.dirty.swap(false, Ordering::SeqCst).then(|| self.account().clone())
    }

    /// The XSRF token of the last bootstrap, empty before the first.
    #[cfg(test)]
    pub fn xsrf(&self) -> String {
        self.xsrf.lock().unwrap().clone()
    }

    /// The locale requests are made in: the header message's field 4 must say the same (V3).
    pub fn locale(&self) -> String {
        self.account().locale.clone()
    }

    /// Waits until the last request is [`GAP`] behind. Every request to Google, the channel's
    /// included, may call it.
    pub fn pace(&self) {
        let mut asked = self.asked.lock().unwrap();
        if let Some(since) = asked.map(|at| at.elapsed()) {
            if since < GAP {
                sleep(GAP - since);
            }
        }
        *asked = Some(Instant::now());
    }

    fn account(&self) -> MutexGuard<'_, session::Account> {
        self.account.lock().unwrap()
    }

    /// Refuses to send cookies anywhere they do not belong.
    fn guard(&self, url: &str) -> Result<(), CallError> {
        if self.trusts(url) {
            return Ok(());
        }
        Err(CallError::Refused(0, "Google Chat's address is not a Google address, so the sign-in is not sent there".to_owned()))
    }

    fn take_cookies(&self, response: &ureq::http::Response<ureq::Body>) {
        let lines: Vec<&str> = response.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()).collect();
        self.absorb(&lines);
    }
}

/// Refuses a method or a conversation id that could change the request's address or headers.
fn valid(method: &str, space: Option<&str>) -> Result<(), CallError> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(CallError::Refused(0, format!("{method:?} is not a Google Chat call")));
    }
    if let Some(space) = space {
        if space.is_empty() || !space.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(CallError::Refused(0, "not a Google Chat conversation".to_owned()));
        }
    }
    Ok(())
}

/// The app name Google's sign-in pages carry (spec §2.3).
const SIGN_IN_APP: &str = "AccountsSignInUi";

/// Whether cookies may go to `base`: an `https` address on `google.com` or under it, or, in a
/// test or a scratch directory (`moved`), any address a test named.
fn trusted(base: &str, moved: bool) -> bool {
    if moved {
        return true;
    }
    let Some(rest) = base.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    // A user part or a port would make the host above something else.
    if host.contains(['@', ':', '\\']) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    host == "google.com" || host.ends_with(".google.com")
}

fn header(response: &ureq::http::Response<ureq::Body>, name: &str) -> String {
    response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned()
}

/// The library's error, in words, with no address in it (an address may carry a token).
fn dropped(what: &str, err: &ureq::Error) -> CallError {
    let why = match err {
        ureq::Error::Timeout(_) => "timed out".to_owned(),
        ureq::Error::Io(err) => err.kind().to_string(),
        ureq::Error::HostNotFound => "host not found".to_owned(),
        ureq::Error::ConnectionFailed => "could not connect".to_owned(),
        _ => "the connection failed".to_owned(),
    };
    CallError::Dropped(format!("{what}: {why}"))
}

fn signed_out() -> CallError {
    CallError::SignedOut("Google Chat signed this account out. Sign in again.".to_owned())
}

fn attention() -> CallError {
    CallError::NeedsAttention(
        "Google wants you to confirm something before Google Chat works. Open chat.google.com in a browser and do what it \
         asks. Then sign in to Google Chat again in tinyclient, or restart tinyclient."
            .to_owned(),
    )
}

/// `Retry-After` in seconds; the date form is rare and gets the default.
fn retry_after(value: &str) -> Duration {
    value.trim().parse::<u64>().map_or(LIMITED_FOR, |s| Duration::from_secs(s.min(3600)))
}

/// A redirect to Google's sign-in service is the lost-session answer.
fn to_sign_in(location: &str) -> bool {
    let rest = location.strip_prefix("https://").unwrap_or("");
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase();
    host == "accounts.google.com" || location.contains("ServiceLogin")
}

/// What a bootstrap that did not answer 200 means.
fn page_failure(status: u16, location: &str, retry: &str, body: &str) -> CallError {
    match status {
        300..=399 if to_sign_in(location) => signed_out(),
        300..=399 => attention(),
        401 | 403 => signed_out(),
        429 => CallError::Limited { retry_after: retry_after(retry) },
        _ if body.contains("RESOURCE_EXHAUSTED") => CallError::Limited { retry_after: retry_after(retry) },
        500..=599 => CallError::Dropped(format!("Google Chat is not answering ({status})")),
        _ => CallError::Refused(status, format!("Google Chat refused to load ({status})")),
    }
}

/// What an `/api` status other than 200, with no `er` body, means (design §5.4).
fn call_failure(method: &str, status: u16, location: &str, retry: &str, body: &str) -> CallError {
    match status {
        300..=399 if to_sign_in(location) => signed_out(),
        // The sign-in has gone: Google answers a lost session this way, not with `er`.
        401 | 403 => signed_out(),
        429 => CallError::Limited { retry_after: retry_after(retry) },
        _ if body.contains("RESOURCE_EXHAUSTED") => CallError::Limited { retry_after: retry_after(retry) },
        500..=599 => CallError::Dropped(format!("Google Chat could not answer {method} ({status})")),
        _ => CallError::Refused(status, format!("Google Chat refused {method} ({status})")),
    }
}

/// What an `er` reply means. Its status is an HTTP status (V4: 403 with HTTP 403).
fn fault_error(method: &str, status: u16, retry: &str) -> CallError {
    match status {
        401 => signed_out(),
        429 => CallError::Limited { retry_after: retry_after(retry) },
        500..=599 => CallError::Dropped(format!("Google Chat could not answer {method} ({status})")),
        // A 403 with `er` is about this call (the one in our capture was a lookup the account
        // may not make), not about the sign-in.
        403 => CallError::Refused(403, format!("Google Chat does not allow {method} for this account")),
        _ => CallError::Refused(status, format!("Google Chat refused {method} ({status})")),
    }
}

/// If the reply is an `er` reply, in either form `arrays::reply` reads (`)]}'` then
/// `[["er", …]]`, V4, or the message unwrapped, `["er", …]`): `Some` of the status it names,
/// which is `None` when it names none. `arrays::fault` is the one test, so a reply the readers
/// would take as a fault is always one here, and its 429 is noted as `Limited`.
fn fault(text: &str) -> Option<Option<u16>> {
    let fault = super::arrays::fault(text)?;
    Some(fault.status.and_then(|n| u16::try_from(n).ok()).filter(|n| (100..=599).contains(n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// One request the fake saw.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
        at: Instant,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
        }
    }

    /// A local HTTP server answering each request with the next scripted answer, and keeping
    /// every request for the test to read.
    struct Fake {
        base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    /// A status, extra header lines, and a body.
    type Answer = (u16, Vec<String>, String);

    impl Fake {
        fn start(answers: Vec<Answer>) -> Fake {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = seen.clone();
            let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let answers = answers.clone();
                    let log = log.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut words = line.split_whitespace();
                        let method = words.next().unwrap_or("").to_owned();
                        let path = words.next().unwrap_or("").to_owned();
                        let mut headers = Vec::new();
                        loop {
                            let mut line = String::new();
                            reader.read_line(&mut line).unwrap();
                            let line = line.trim_end();
                            if line.is_empty() {
                                break;
                            }
                            let (name, value) = line.split_once(':').unwrap();
                            headers.push((name.trim().to_owned(), value.trim().to_owned()));
                        }
                        let length = headers
                            .iter()
                            .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, v)| v.parse().unwrap());
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        let body = String::from_utf8(body).unwrap();
                        log.lock().unwrap().push(Seen { method, path, headers, body, at: Instant::now() });
                        let (status, extra, text) = answers.lock().unwrap().pop_front().unwrap_or((500, vec![], String::new()));
                        let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", text.len());
                        for line in extra {
                            out.push_str(&line);
                            out.push_str("\r\n");
                        }
                        out.push_str("\r\n");
                        out.push_str(&text);
                        let _ = stream.write_all(out.as_bytes());
                    });
                }
            });
            Fake { base, seen }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    // Invented data only.
    fn ada() -> session::Account {
        let mut account = session::Account {
            id: "100000000000000000001".into(),
            name: "Ada Example".into(),
            email: "ada@example.invalid".into(),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) Example/1.0".into(),
            locale: "en".into(),
            ..session::Account::default()
        };
        account.cookies.insert("SID".into(), "fakesid01".into());
        account.cookies.insert("__Secure-1PSIDTS".into(), "fakets01".into());
        account
    }

    fn chat_page(xsrf: &str) -> String {
        format!(
            "<html><script>window.WIZ_global_data = {{\"qwAQke\":\"DynamiteWebUi\",\"SMqcke\":\"{xsrf}\",\
             \"S06Grb\":\"100000000000000000001\",\"cfb2h\":\"boq_example\"}};</script>\
             <script>AF_initDataCallback({{key: 'ds:0', hash: '1', data:[[\"dfe.w.pw\",[],\"t\",[\"1\"],[]]], sideChannel: {{}}}});</script></html>"
        )
    }

    fn ok(text: &str) -> Answer {
        (200, vec![], text.to_owned())
    }

    fn connected(answers: Vec<Answer>) -> (Fake, Api) {
        let mut all = vec![ok(&chat_page("fakexsrf01"))];
        all.extend(answers);
        let fake = Fake::start(all);
        let api = Api::new(&ada(), &fake.base);
        api.bootstrap().unwrap();
        (fake, api)
    }

    #[test]
    fn bootstrap_reads_the_page_with_the_cookies_and_language() {
        let (fake, api) = connected(vec![]);
        let seen = &fake.seen()[0];
        assert_eq!(seen.method, "GET");
        assert_eq!(seen.path, "/");
        assert_eq!(seen.header("cookie"), Some("SID=fakesid01; __Secure-1PSIDTS=fakets01"));
        assert_eq!(seen.header("accept-language"), Some("en"));
        assert_eq!(seen.header("user-agent"), Some("Mozilla/5.0 (X11; Linux x86_64) Example/1.0"));
        assert_eq!(seen.header("x-framework-xsrf-token"), None);
        assert_eq!(api.xsrf(), "fakexsrf01");
    }

    #[test]
    fn every_call_carries_the_browsers_headers_and_counts_from_one() {
        let (fake, api) = connected(vec![ok(")]}'\n[[\"dfe.t.lt\"]]"), ok(")]}'\n[[\"dfe.w.pw\"]]")]);
        let reply = api.rpc("list_topics", Some("AAAAfake01"), "[null,40]".into()).unwrap();
        assert_eq!(reply, ")]}'\n[[\"dfe.t.lt\"]]");
        api.rpc("paginated_world", None, "[[0,3,1,\"en\"]]".into()).unwrap();
        let seen = fake.seen();
        let first = &seen[1];
        assert_eq!(first.method, "POST");
        assert_eq!(first.path, "/u/0/api/list_topics?c=1");
        assert_eq!(first.body, "[null,40]");
        for (name, value) in [
            ("content-type", "application/json"),
            ("x-framework-xsrf-token", "fakexsrf01"),
            ("origin", "https://chat.google.com"),
            ("referer", "https://chat.google.com/"),
            ("accept", "*/*"),
            ("accept-language", "en"),
            ("cookie", "SID=fakesid01; __Secure-1PSIDTS=fakets01"),
            ("user-agent", "Mozilla/5.0 (X11; Linux x86_64) Example/1.0"),
            ("x-goog-chat-space-id", "AAAAfake01"),
        ] {
            assert_eq!(first.header(name), Some(value), "{name}");
        }
        for absent in ["x-goog-authuser", "authorization", "x-goog-encode-response-if-executable"] {
            assert_eq!(first.header(absent), None, "{absent}");
        }
        assert_eq!(seen[2].path, "/u/0/api/paginated_world?c=2");
        assert_eq!(seen[2].header("x-goog-chat-space-id"), None);
    }

    #[test]
    fn the_counter_is_shared_by_both_threads_and_starts_again_at_each_bootstrap() {
        let answers = (0..4).map(|_| ok(")]}'\n[[\"dfe.x\"]]")).collect::<Vec<_>>();
        let (fake, api) = connected(answers);
        let api = Arc::new(api);
        let other = api.clone();
        let thread = std::thread::spawn(move || {
            other.rpc("a", None, "[]".into()).unwrap();
            other.rpc("a", None, "[]".into()).unwrap();
        });
        api.rpc("b", None, "[]".into()).unwrap();
        api.rpc("b", None, "[]".into()).unwrap();
        thread.join().unwrap();
        let mut counts: Vec<u32> =
            fake.seen()[1..].iter().map(|s| s.path.rsplit_once("c=").unwrap().1.parse().unwrap()).collect();
        counts.sort_unstable();
        assert_eq!(counts, [1, 2, 3, 4]);

        let fake = Fake::start(vec![ok(&chat_page("x1")), ok(")]}'\n[[]]"), ok(&chat_page("x2")), ok(")]}'\n[[]]")]);
        let api = Api::new(&ada(), &fake.base);
        api.bootstrap().unwrap();
        api.rpc("a", None, "[]".into()).unwrap();
        api.bootstrap().unwrap();
        api.rpc("a", None, "[]".into()).unwrap();
        let seen = fake.seen();
        assert_eq!(seen[1].path, "/u/0/api/a?c=1");
        assert_eq!(seen[3].path, "/u/0/api/a?c=1");
        assert_eq!(seen[3].header("x-framework-xsrf-token"), Some("x2"));
    }

    #[test]
    fn calls_are_spaced_by_the_gap() {
        let (fake, api) = connected(vec![ok(")]}'\n[[]]"), ok(")]}'\n[[]]")]);
        api.rpc("a", None, "[]".into()).unwrap();
        api.rpc("a", None, "[]".into()).unwrap();
        let seen = fake.seen();
        for pair in seen.windows(2) {
            assert!(pair[1].at.duration_since(pair[0].at) >= GAP - Duration::from_millis(20));
        }
    }

    #[test]
    fn an_er_reply_is_refused_with_words_and_not_retried() {
        let er = ")]}'\n[[\"er\",null,null,null,null,403,null,null,null,7]]";
        let (fake, api) = connected(vec![(403, vec![], er.to_owned())]);
        let err = api.rpc("search_integration_actions", Some("AAAAfake01"), "[]".into()).unwrap_err();
        assert!(matches!(&err, CallError::Refused(403, words) if words.contains("search_integration_actions")), "{err:?}");
        assert_eq!(fake.seen().len(), 2);
        // The same with HTTP 200 and the status only in the body.
        let (_, api) = connected(vec![ok(er)]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Refused(403, _))));
        // An `er` naming 401 is a lost sign-in.
        let (_, api) = connected(vec![ok(")]}'\n[[\"er\",null,null,null,null,401]]")]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::SignedOut(_))));
        // One naming 503 is a try-later.
        let (_, api) = connected(vec![(503, vec![], ")]}'\n[[\"er\",,,,,503]]".into())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Dropped(_))));
    }

    #[test]
    fn a_lost_sign_in_on_a_call_is_signed_out() {
        let (_, api) = connected(vec![(401, vec![], String::new())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::SignedOut(_))));
        let (_, api) = connected(vec![(403, vec![], "<html>Forbidden</html>".into())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::SignedOut(_))));
        let moved = vec!["Location: https://accounts.google.com/ServiceLogin?continue=x".to_owned()];
        let (_, api) = connected(vec![(302, moved, String::new())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::SignedOut(_))));
        let page = "<html><script>window.WIZ_global_data = {\"qwAQke\":\"AccountsSignInUi\"};</script></html>";
        let (_, api) = connected(vec![ok(page)]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::SignedOut(_))));
    }

    #[test]
    fn other_failures_say_what_to_do() {
        let (_, api) = connected(vec![(500, vec![], String::new())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Dropped(_))));
        let (_, api) = connected(vec![(400, vec![], "Bad Request".into())]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Refused(400, _))));
        let (_, api) = connected(vec![ok("not an answer")]);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Refused(200, _))));
        // Nothing is asked before the page gave a token.
        let fake = Fake::start(vec![]);
        let api = Api::new(&ada(), &fake.base);
        assert!(matches!(api.rpc("a", None, "[]".into()), Err(CallError::Dropped(_))));
        assert!(fake.seen().is_empty());
        // A method or space that would change the address is refused before anything is sent.
        let (fake, api) = connected(vec![]);
        assert!(matches!(api.rpc("a/../../x", None, "[]".into()), Err(CallError::Refused(0, _))));
        assert!(matches!(api.rpc("a", Some("x\r\nEvil: 1"), "[]".into()), Err(CallError::Refused(0, _))));
        assert_eq!(fake.seen().len(), 1);
    }

    #[test]
    fn a_429_is_waited_out_once() {
        let limited = || (429, vec!["Retry-After: 1".to_owned()], String::new());
        let (fake, api) = connected(vec![limited(), ok(")]}'\n[[\"dfe.x\"]]")]);
        let started = Instant::now();
        assert!(api.rpc("a", None, "[]".into()).is_ok());
        assert!(started.elapsed() >= Duration::from_secs(1));
        let seen = fake.seen();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[2].path, "/u/0/api/a?c=2");

        let (fake, api) = connected(vec![limited(), limited(), ok("never")]);
        let err = api.rpc("a", None, "[]".into()).unwrap_err();
        assert_eq!(err, CallError::Limited { retry_after: Duration::from_secs(1) });
        assert_eq!(fake.seen().len(), 3);

        // Too long a wait is the caller's to tell, not waited here.
        let (fake, api) = connected(vec![(429, vec!["Retry-After: 120".to_owned()], String::new())]);
        let err = api.rpc("a", None, "[]".into()).unwrap_err();
        assert_eq!(err, CallError::Limited { retry_after: Duration::from_secs(120) });
        assert_eq!(fake.seen().len(), 2);
    }

    #[test]
    fn a_429_holds_every_request_until_its_retry_after_and_the_second_since_an_answer_says_so() {
        let limited = || (429, vec!["Retry-After: 1".to_owned()], String::new());
        let (fake, api) = connected(vec![limited(), ok(")]}'\n[[]]"), limited(), limited(), ok(")]}'\n[[]]")]);
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = told.clone();
        api.limiter().on_slowed(Box::new(move |slowed| heard.lock().unwrap().push(slowed)));

        // One 429: nothing more is sent, from any path, until its Retry-After has passed.
        let limited_at = Instant::now();
        assert_eq!(api.rpc_once("a", None, "[]".into()), Err(CallError::Limited { retry_after: Duration::from_secs(1) }));
        assert!(matches!(api.rpc_once("b", None, "[]".into()), Err(CallError::Limited { .. })));
        assert!(matches!(api.bootstrap(), Err(CallError::Limited { .. })));
        assert_eq!(fake.seen().len(), 2);
        // The retry waits it out, then the call works and the count starts again.
        assert!(api.rpc("c", None, "[]".into()).is_ok());
        let seen = fake.seen();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].at - limited_at >= Duration::from_secs(1) - Duration::from_millis(20), "the retry went early");
        assert!(told.lock().unwrap().is_empty(), "one 429 was said");

        // A 429 and a 429 on its retry: said once; the next call that works takes it away.
        assert!(matches!(api.rpc("d", None, "[]".into()), Err(CallError::Limited { .. })));
        assert_eq!(fake.seen().len(), 5);
        assert!(api.limiter().slowed());
        assert_eq!(*told.lock().unwrap(), [true]);
        std::thread::sleep(api.quiet().unwrap_or_default());
        assert!(api.rpc_once("e", None, "[]".into()).is_ok());
        assert!(!api.limiter().slowed());
        assert_eq!(*told.lock().unwrap(), [true, false]);
    }

    /// A test account's context in a store in memory, and the adapter whose drop stops it.
    fn stoppable() -> (crate::adapters::Adapter, crate::adapters::Context) {
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap()));
        let account = protocol::AccountKey { network: protocol::Network::GoogleChat, account: "1000000001".into() };
        let (adapter, ctx, _inbox) = crate::adapters::local(account, hub);
        (adapter, ctx)
    }

    #[test]
    fn a_stop_cuts_a_429_wait_short() {
        let (fake, api) = connected(vec![(429, vec!["Retry-After: 25".to_owned()], String::new()), ok("never")]);
        let (adapter, ctx) = stoppable();
        api.set_halt(Arc::new(ctx));
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(adapter);
        });
        let started = Instant::now();
        let err = api.rpc("a", None, "[]".into()).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "the wait was not cut short: {:?}", started.elapsed());
        assert!(matches!(err, CallError::Dropped(_)), "{err:?}");
        assert_eq!(fake.seen().len(), 2, "a stopped adapter called again");
        stopper.join().unwrap();
    }

    #[test]
    fn rotated_cookies_are_taken_in_and_offered_for_saving_once() {
        let rotated = vec![
            "Set-Cookie: __Secure-1PSIDTS=fakets02; Domain=.google.com; Path=/; Secure".to_owned(),
            "Set-Cookie: SIDCC=fakecc01; Domain=.google.com; Path=/".to_owned(),
            "Set-Cookie: NID=other; Domain=.youtube.com".to_owned(),
        ];
        let deleted = vec!["Set-Cookie: SIDCC=; Max-Age=0; Domain=.google.com".to_owned()];
        let fake = Fake::start(vec![(200, rotated, chat_page("fakexsrf01")), (200, deleted, ")]}'\n[[]]".into()), ok(")]}'\n[[]]")]);
        let api = Api::new(&ada(), &fake.base);
        assert!(api.changed().is_none());
        api.bootstrap().unwrap();
        let account = api.changed().unwrap();
        assert_eq!(account.cookies["__Secure-1PSIDTS"], "fakets02");
        assert_eq!(account.cookies["SIDCC"], "fakecc01");
        assert!(!account.cookies.contains_key("NID"));
        assert!(api.changed().is_none());
        api.rpc("a", None, "[]".into()).unwrap();
        let account = api.changed().unwrap();
        assert!(!account.cookies.contains_key("SIDCC"));
        api.rpc("a", None, "[]".into()).unwrap();
        // The next request sends what was taken in.
        assert_eq!(fake.seen()[2].header("cookie"), Some("SID=fakesid01; __Secure-1PSIDTS=fakets02"));
        assert!(api.changed().is_none());
    }

    #[test]
    fn bootstrap_tells_a_lost_sign_in_from_a_challenge() {
        let sign_in = "<script>window.WIZ_global_data = {\"qwAQke\":\"AccountsSignInUi\"};</script>";
        let fake = Fake::start(vec![ok(sign_in)]);
        assert!(matches!(Api::new(&ada(), &fake.base).bootstrap(), Err(CallError::SignedOut(_))));
        let fake = Fake::start(vec![ok("<html>Verify it's you</html>")]);
        assert!(matches!(Api::new(&ada(), &fake.base).bootstrap(), Err(CallError::NeedsAttention(_))));
        let moved = vec!["Location: https://accounts.google.com/v3/signin/identifier".to_owned()];
        let fake = Fake::start(vec![(302, moved, String::new())]);
        assert!(matches!(Api::new(&ada(), &fake.base).bootstrap(), Err(CallError::SignedOut(_))));
        let moved = vec!["Location: https://elsewhere.example.invalid/".to_owned()];
        let fake = Fake::start(vec![(302, moved, String::new())]);
        assert!(matches!(Api::new(&ada(), &fake.base).bootstrap(), Err(CallError::NeedsAttention(_))));
        // The redirect is not followed: one request only.
        assert_eq!(fake.seen().len(), 1);
        let fake = Fake::start(vec![(503, vec![], String::new())]);
        assert!(matches!(Api::new(&ada(), &fake.base).bootstrap(), Err(CallError::Dropped(_))));
        let fake = Fake::start(vec![(429, vec!["Retry-After: 7".to_owned()], String::new())]);
        let err = Api::new(&ada(), &fake.base).bootstrap().unwrap_err();
        assert_eq!(err, CallError::Limited { retry_after: Duration::from_secs(7) });
    }

    #[test]
    fn a_page_for_another_account_is_not_used() {
        let page = chat_page("fakexsrf01").replace("100000000000000000001", "100000000000000000002");
        let fake = Fake::start(vec![ok(&page)]);
        let api = Api::new(&ada(), &fake.base);
        assert!(matches!(api.bootstrap(), Err(CallError::SignedOut(_))));
        assert_eq!(api.xsrf(), "");
    }

    #[test]
    fn the_channel_gets_the_same_identity() {
        let api = Api::new(&ada(), "https://chat.google.com/");
        assert_eq!(api.base(), "https://chat.google.com");
        let headers = api.browser_headers();
        let get = |name: &str| headers.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
        assert_eq!(get("User-Agent"), Some("Mozilla/5.0 (X11; Linux x86_64) Example/1.0"));
        assert_eq!(get("Cookie"), Some("SID=fakesid01; __Secure-1PSIDTS=fakets01"));
        assert_eq!(get("Accept-Language"), Some("en"));
        assert_eq!(get("Origin"), Some("https://chat.google.com"));
        assert_eq!(get("Referer"), Some("https://chat.google.com/"));
        assert!(api.trusts("https://chat.google.com/punctual/prod-04-us/v1/chooseServer?key=x"));
        assert!(!api.trusts("https://chat.google.com.example.invalid/"));
        assert!(!api.trusts("https://example.invalid/"));
    }

    #[test]
    fn an_empty_agent_or_locale_falls_back() {
        let mut account = ada();
        account.user_agent.clear();
        account.locale.clear();
        let api = Api::new(&account, CHAT);
        assert_eq!(api.locale(), "en");
        assert!(!api.browser_headers()[0].1.is_empty());
    }

    #[test]
    fn credentials_go_only_to_google() {
        assert!(trusted("https://chat.google.com", false));
        assert!(trusted("https://google.com", false));
        assert!(!trusted("http://chat.google.com", false));
        assert!(!trusted("https://chat.google.com.example.invalid", false));
        assert!(!trusted("https://notgoogle.com", false));
        assert!(!trusted("https://chat.google.com@example.invalid", false));
        assert!(!trusted("https://example.invalid:443", false));
        assert!(!trusted("http://127.0.0.1:9", false));
        // A test's fake, only where a test may point the adapter.
        assert!(trusted("http://127.0.0.1:9", true));
    }

    #[test]
    fn an_er_reply_is_found_only_at_the_top() {
        // The status is field 5 and nowhere else (live findings 3, B2).
        assert_eq!(fault(")]}'\n[[\"er\",null,null,null,null,403,null,null,null,7]]"), Some(Some(403)));
        assert_eq!(fault(")]}'\n[[\"er\",null,null,null,403]]"), Some(None));
        assert_eq!(fault(")]}'\n[[\"er\"]]"), Some(None));
        assert_eq!(fault(")]}'\n[[\"dfe.t.lt\",[\"er\",1,2,3,403]]]"), None);
        assert_eq!(fault("[\"er\"]"), None);
        // The message on its own, as `arrays::reply` also reads it.
        assert_eq!(fault(")]}'\n[\"er\",null,null,null,null,429]"), Some(Some(429)));
    }

    #[test]
    fn an_unwrapped_er_429_is_noted_as_limited() {
        let (fake, api) = connected(vec![ok(")]}'\n[\"er\",null,null,null,null,429]"), ok(")]}'\n[[]]")]);
        assert!(matches!(api.rpc_once("a", None, "[]".into()), Err(CallError::Limited { .. })));
        assert!(api.quiet().is_some(), "the er 429 started no Retry-After");
        assert!(matches!(api.rpc_once("b", None, "[]".into()), Err(CallError::Limited { .. })));
        assert_eq!(fake.seen().len(), 2, "the page and the one call");
    }

    #[test]
    fn a_429_met_during_the_gap_holds_the_request_waiting_on_it() {
        let (fake, api) = connected(vec![ok(")]}'\n[[]]"), ok(")]}'\n[[]]")]);
        assert!(api.rpc_once("a", None, "[]".into()).is_ok());
        let api = Arc::new(api);
        let other = api.clone();
        // The other thread meets a 429 while this one waits out the gap after "a".
        let noted = std::thread::spawn(move || {
            std::thread::sleep(GAP / 3);
            other.limiter().note::<()>(&Err(CallError::Limited { retry_after: Duration::from_secs(5) }));
        });
        assert!(matches!(api.rpc_once("b", None, "[]".into()), Err(CallError::Limited { .. })));
        noted.join().unwrap();
        assert_eq!(fake.seen().len(), 2, "the page and \"a\" only");
        assert!(!api.limiter().slowed(), "the request that was not sent was counted");
    }

    #[test]
    fn the_slowed_words_always_match_the_last_change() {
        let limiter = Arc::new(Limiter::default());
        let told = Arc::new(Mutex::new(false));
        let heard = told.clone();
        limiter.on_slowed(Box::new(move |slowed| {
            // Widen the window between deciding and telling.
            std::thread::yield_now();
            *heard.lock().unwrap() = slowed;
        }));
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let limiter = limiter.clone();
                std::thread::spawn(move || {
                    for i in 0..2000 {
                        if (i + n) % 3 == 0 {
                            limiter.note::<()>(&Ok(()));
                        } else {
                            limiter.note::<()>(&Err(CallError::Limited { retry_after: Duration::ZERO }));
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|thread| thread.join().unwrap());
        assert_eq!(*told.lock().unwrap(), limiter.state().slowed);
    }
}
