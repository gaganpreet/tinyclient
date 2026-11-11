//! Google Chat (spaces, group conversations and direct messages), for personal Google accounts
//! and Workspace accounts, with the cookies of a real browser sign-in and the services the Chat
//! web client itself uses. One adapter is one Google account.
//!
//! Google documents none of this for user accounts. The public Chat API is for apps and service
//! accounts, and it cannot act as a signed-in person without OAuth scopes an organisation has to
//! grant. What follows comes from our own captures of the web client (the main source) and from a
//! clean-room protocol specification (facts only, written by people who did not write this code).
//! A fact not yet seen in our own captures is marked as from the spec.
//!
//! Bootstrap: `GET https://chat.google.com/`. The page's `WIZ_global_data` gives the XSRF token
//! and our numeric account id; its inline data gives the first conversation listing and the
//! realtime registration record (`boot.rs`). So connecting costs no listing call.
//!
//! RPC: `POST /u/0/api/<method>?c=<n>`, JSON positional arrays both ways, `)]}'` before each
//! reply, a type tag at element 0, and `er` for an error (`http.rs`, `arrays.rs`, `schema.rs`).
//!
//! Live events: Google's `/punctual/` multi-watch service on WebChannel (`channel.rs`):
//! `chooseServer` gives a session, one init POST carries the one watch held (events for this
//! user), then one long-poll GET at a time. The server ends each poll after about four minutes
//! (then one `refreshCreds`, the only call tied to the stream) and a watermark arrives every
//! 20 s, so a 60 s silence means a dead link. A lost session is chosen again and resumes the
//! watch from the last watermark; when the server refuses that, or the registration had to be
//! renewed (`paginated_world` with field 9 = 1, before any page load), the gap is caught up as
//! the browser does: the listing, `catch_up_user`, and `catch_up_group` for the conversation on
//! screen, one call each.
//!
//! What we do not send: the web client's `heartbeat` call. It reports whether the user is active
//! (field 2 is 1 while the page sees input and 2 after half an hour without), and our second
//! capture showed a message arriving 846 s after the last one, so delivery does not depend on it.
//! See [`SEND_HEARTBEAT`].
//!
//! Sign-in: `tinyclient-login googlechat` opens Chrome on Google's own sign-in page in a fresh
//! private profile, waits for chat.google.com, keeps every cookie the browser would send there,
//! and closes the browser (`signin.rs`). Cookies Google rotates are merged back from every
//! Set-Cookie and saved.
//!
//! Built: the listing, history (newest page and scrolling up), live messages, sending text, read
//! marks. Not built: thread replies, edits, deletes and reactions from here, typing, files,
//! names of people the listing does not name, presence and calls.
//!
//! For tests (`tests/googlechat.rs`), read through `net::address`: `TINYCLIENT_GOOGLECHAT_API`
//! replaces https://chat.google.com (bootstrap, /api, /punctual). The session comes from
//! `TINYCLIENT_SESSION_GOOGLECHAT`.

mod arrays;
mod boot;
mod channel;
mod convert;
mod http;
mod ids;
#[allow(dead_code, reason = "attachments are built in a later stage")]
mod media;
#[allow(dead_code, reason = "names of people the listing does not name wait on a live check (V23)")]
mod people;
mod schema;
mod send;
mod session;
pub mod signin;
mod sync;
mod wire;

use super::{keep_connected, serve_commands, About, Command, Context, Failure, Members, Signed};
use boot::Registration;
use channel::{Channel, Resume, WatchIds};
use http::{Api, CallError};
use protocol::{Capabilities, Link, Message};
use schema::{ArrayView, ConversationRef, Event, EventKind, Source};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Receiver;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use sync::Cursor;

/// The account's name until the session names it.
const NAME: &str = "Google Chat";

/// The web client's `heartbeat` RPC is never sent. It is a presence report, not something
/// delivery needs (live findings 2, V9). A choice the user can revisit: were it ever wanted, the
/// honest value is "idle" (field 2 = 2), sent after a user action, never on a timer.
const SEND_HEARTBEAT: bool = false;

/// What a command answers, with no call made, once Google Chat signed the account out.
const SIGN_IN_AGAIN: &str = "Google Chat needs you to sign in again.";

/// What the account says once the socket thread met a second 429 since the last connect that
/// worked (at a connect or in the reconnect ladder). It goes at the next connect that works.
const SLOWED: &str = "Google Chat asked tinyclient to slow down. It will try again in a while.";

/// After the live session is lost, the next attempt waits this long, doubling each time it
/// fails, up to [`RESTART_CEILING`], with up to a quarter more at random so many clients never
/// retry in step. The browser doubles from about 1 s up to about 8 minutes (live findings 2,
/// V10); 300 s is a choice the user can revisit.
const RESTART_FIRST: Duration = Duration::from_secs(1);
const RESTART_CEILING: Duration = Duration::from_secs(300);

/// The pause after a history page, to stay well inside Google's limits (design §5.7).
const PACE: Duration = Duration::from_millis(1500);
/// The pause between the calls of one repair. The browser made its three within 1.6 s (live
/// findings 2, V11).
const REPAIR_GAP: Duration = Duration::from_millis(400);
/// The longest a 429's Retry-After in a repair is waited out on the socket thread, which carries
/// the live stream. A longer one leaves the gap to the command thread ([`Live::limited_in_repair`]).
const REPAIR_WAIT_MOST: Duration = Duration::from_secs(60);
/// The most event envelopes one catch-up reply is read for: its own page size (2000 for the
/// user, 500 for a conversation, live findings 2 V11). It is never asked for a second page.
const CATCH_UP_MOST: usize = 2000;
/// The most unread conversations warmed at connect (design §5.7).
const WARM_MOST: usize = 5;
/// The most previews asked for in one `Previews` command, one a second.
const PREVIEWS_MOST: usize = 5;
const PREVIEW_GAP: Duration = Duration::from_secs(1);
/// However many conversations the tree does not hold speak on the stream, at most one listing is
/// asked for them in this long, and never two for one conversation in a run: one that stays
/// unknown (hidden, blocked, or one the user is not in) is not asked about again, so nothing
/// here can crawl. A choice the user can revisit; a message in the window is left to the next
/// listing.
const LISTING_GAP: Duration = Duration::from_secs(60);
/// The most conversations whose cursors and newest message time are held. The listing itself is
/// capped at 2000 rows (`sync`); this only bounds what an odd stream could add.
const HELD_MOST: usize = 4000;

pub fn supported() -> bool {
    true
}

/// The accounts in a stored session: `{"accounts":[{id, name, email, cookies, user_agent,
/// locale}]}` (`session::Saved`, as `signin.rs` writes it).
pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    let saved = session::parse(session)?;
    Ok(saved
        .accounts
        .into_iter()
        .map(|account| Signed {
            name: if account.name.trim().is_empty() { NAME.to_owned() } else { account.name.clone() },
            account: account.id,
            session: session.to_owned(),
        })
        .collect())
}

/// The session with one account taken out, or `None` when none is left.
pub fn without(session: &str, account: &str) -> Option<String> {
    let mut saved = session::parse(session).ok()?;
    saved.accounts.retain(|kept| kept.id != account);
    (!saved.accounts.is_empty()).then(|| session::to_text(&saved))
}

/// Starts the socket thread (bootstrap, listing, the live channel) and the command thread.
pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    let saved = session::parse(session)?;
    let account = saved
        .accounts
        .into_iter()
        .find(|account| account.id == ctx.account.account)
        .ok_or_else(|| "the Google Chat session does not hold this account".to_owned())?;
    let live = Arc::new(Live {
        api: Api::new(&account, &http::address()),
        name: if account.name.trim().is_empty() { NAME.to_owned() } else { account.name.clone() },
        ctx,
        watches: WatchIds::default(),
        held: Mutex::default(),
        limits: AtomicU32::new(0),
        warmed: AtomicBool::new(false),
    });
    // Every wait inside a call (a 429's, the channel's retry) ends when the adapter stops.
    live.api.set_halt(Arc::new(live.ctx.clone()));
    let socket = live.clone();
    std::thread::Builder::new()
        .name("googlechat-link".into())
        .spawn(move || keep_connected(&socket.ctx, || socket.connect()))
        .map_err(|err| err.to_string())?;
    std::thread::Builder::new()
        .name("googlechat-commands".into())
        .spawn(move || {
            serve_commands(&live.ctx, inbox, PACE, |id| live.backfill(id), |command| live.serve(command));
        })
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// One account's adapter, shared by its two threads.
struct Live {
    ctx: Context,
    /// One `Api` for both threads: the XSRF token, the call counter `c` and the cookies are its.
    api: Api,
    name: String,
    watches: WatchIds,
    held: Mutex<Held>,
    /// The 429s the socket thread met since the last connect that worked, at a connect or in the
    /// reconnect ladder: the first is waited out and tried once more; from the second the account
    /// says so (rule 7).
    limits: AtomicU32,
    /// The unread conversations were warmed: once per adapter run, never on a reconnect (rule 6).
    warmed: AtomicBool,
}

/// Why no call goes to Google.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Closed {
    SignedOut(String),
    /// Google wants the user in a browser first; its words.
    Attention(String),
}

impl Closed {
    /// What a refused command tells the user.
    fn words(&self) -> &str {
        match self {
            Closed::SignedOut(_) => SIGN_IN_AGAIN,
            Closed::Attention(why) => why,
        }
    }
}

/// What later calls need from the listing and the stream. Bounded by [`HELD_MOST`].
#[derive(Default)]
struct Held {
    cursors: HashMap<String, Cursor>,
    /// The newest account revision seen, µs: `list_topics` field 9.
    account_rev: Option<i64>,
    /// Per conversation, the newest message seen and its time in µs, so a read mark sends the
    /// message's exact time (the store keeps only milliseconds).
    newest: HashMap<String, (String, i64)>,
    /// Conversations a message arrived for that the tree did not have, and the listings asked
    /// for them.
    unknown: Unknown,
    /// Per conversation, the newest conversation revision an event carried (envelope field 7),
    /// µs: where `catch_up_group` starts (live findings 2, V11).
    groups: HashMap<String, i64>,
}

/// How far one catch-up call covered its range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaughtUp {
    /// The reply says it is complete (field 3 = 1).
    Whole,
    /// Some of it, or none: the open conversation's newest page covers the rest.
    Partly,
    /// A 429, with its Retry-After: the repair stops there ([`Live::limited_in_repair`]).
    Limited(Duration),
}

/// Whether a call on the command thread's way waits out one 429 and asks again (`Api::rpc`), or
/// answers the 429 to its caller at once (`Api::rpc_once`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Once,
    Never,
}

/// The conversations already asked about with a listing refresh, and when the last one went.
#[derive(Default)]
struct Unknown {
    asked: HashSet<String>,
    last: Option<Instant>,
}

impl Unknown {
    /// Whether a listing may be asked for `id` now: once per conversation per run, at most
    /// [`HELD_MOST`] of them, and one listing per [`LISTING_GAP`] for all of them together.
    fn may_ask(&mut self, id: &str, now: Instant) -> bool {
        if self.asked.contains(id) || self.asked.len() >= HELD_MOST {
            return false;
        }
        if self.last.is_some_and(|last| now.saturating_duration_since(last) < LISTING_GAP) {
            return false;
        }
        self.asked.insert(id.to_owned());
        self.last = Some(now);
        true
    }
}

impl Live {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Why no call may go to Google now, if one may not. The `Api` holds it, so both threads and
    /// every channel session check the same thing before each request (rules 8 and 9).
    fn closed(&self) -> Option<Closed> {
        match self.api.closed()? {
            CallError::SignedOut(why) => Some(Closed::SignedOut(why)),
            CallError::NeedsAttention(why) => Some(Closed::Attention(why)),
            _ => None,
        }
    }

    /// Notes a lost sign-in or a challenge, whichever thread met it: from then on no request
    /// leaves for Google from either thread until the account is signed in again or tinyclient
    /// restarts. The first reason stays. True when `err` was one of them.
    fn close(&self, err: &CallError) -> bool {
        match err {
            CallError::SignedOut(_) => {}
            CallError::NeedsAttention(why) => self.ctx.attention(why),
            _ => return false,
        }
        self.api.close(err);
        true
    }

    /// A connect worked: the count of 429s starts again, and nothing is asked of the user any
    /// more.
    fn reopen(&self) {
        self.limits.store(0, Ordering::SeqCst);
        self.ctx.attention("");
    }

    /// Counts one 429 the socket thread met. From the second since the last connect that worked,
    /// the account says so. Answers the count.
    fn limited(&self) -> u32 {
        let count = self.limits.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if count >= 2 {
            self.ctx.attention(SLOWED);
        }
        count
    }

    /// What the socket thread does once the account is closed: a lost sign-in ends the adapter's
    /// connection for good, and a challenge waits for the user (no retry, rule 9).
    fn closed_failure(&self, closed: Closed) -> Failure {
        match closed {
            Closed::SignedOut(why) => Failure::SignedOut(why),
            Closed::Attention(why) => self.attention(&why),
        }
    }

    /// Writes rotated cookies back to the keychain, once per change.
    fn save_cookies(&self) {
        if let Some(account) = self.api.changed() {
            self.ctx.save_session(|stored| session::replace(stored, &account));
        }
    }

    fn take_listing(&self, listed: sync::Listed) {
        let mut held = self.held();
        if listed.cursors.len() <= HELD_MOST {
            held.cursors = listed.cursors.into_iter().collect();
        }
        held.account_rev = held.account_rev.max(listed.account_rev);
    }

    /// Asks the command thread for the newest page of up to [`WARM_MOST`] unread conversations,
    /// the first time this adapter run connects. A reconnect warms nothing: the stream and the
    /// repair carry what changed.
    fn warm(&self, unread: &[String]) {
        if self.warmed.swap(true, Ordering::SeqCst) {
            return;
        }
        for id in unread.iter().take(WARM_MOST) {
            let _ = self.ctx.commands.send(Command::Warm(id.clone()));
        }
    }

    // The socket thread.

    /// One connection: bootstrap, the listing from the page, the live channel, then events until
    /// the session cannot go on.
    fn connect(&self) -> Failure {
        let ctx = &self.ctx;
        let boot = match self.api.bootstrap() {
            Ok(boot) => boot,
            Err(err) => return self.failure(err),
        };
        self.save_cookies();
        tracing::debug!("googlechat: the page is build {}", boot.build);
        let _ = ctx.describe(&self.name, &ctx.account.account);
        // Text only for now: files are a later stage.
        ctx.capabilities(Capabilities { max_file_bytes: 0, ..Capabilities::default() });
        match sync::listing(&self.api, ctx, boot.world.as_deref()) {
            Ok(mut listed) => {
                // The cursors are held before a warm can reach the command thread, so its first
                // page carries them.
                let unread = std::mem::take(&mut listed.unread);
                self.take_listing(listed);
                self.warm(&unread);
            }
            Err(err) => return self.failure(err),
        }
        let Some(mut registration) = boot.registration else {
            return Failure::Dropped("Google Chat's page had no live registration".to_owned());
        };
        let mut channel = match Channel::open(&self.api, &registration, &self.watches, None, false) {
            Ok(channel) => channel,
            Err(err) => return self.failure(err),
        };
        self.save_cookies();
        if ctx.stopped() {
            channel.terminate();
            return Failure::Dropped("stopped".to_owned());
        }
        tracing::info!("googlechat: connected (heartbeat {})", if SEND_HEARTBEAT { "on" } else { "off" });
        self.reopen();
        ctx.link(Link::Connected);
        // Whether this session's gap was already repaired (a session from the page has none).
        let mut repaired = true;
        loop {
            if ctx.stopped() {
                channel.terminate();
                return Failure::Dropped("stopped".to_owned());
            }
            let next = channel.next(ctx);
            channel.sync_cookies(&self.api);
            self.save_cookies();
            match next {
                Ok(Some(events)) => events.into_iter().for_each(|event| self.apply(event)),
                Ok(None) => {}
                Err(err @ (CallError::SignedOut(_) | CallError::NeedsAttention(_))) => return self.failure(err),
                // The long poll or a forward POST met a 429: counted with the ladder's, and its
                // Retry-After waited out before any chooseServer (rule 7).
                Err(CallError::Limited { retry_after }) => {
                    tracing::info!("googlechat: the live session was limited for {} s", retry_after.as_secs());
                    if self.limited() >= 2 {
                        self.save_cookies();
                        ctx.link(Link::Offline);
                        if ctx.pause(retry_after) {
                            return Failure::Dropped("stopped".to_owned());
                        }
                        return Failure::Dropped("Google Chat limited the live session twice".to_owned());
                    }
                    ctx.link(Link::Offline);
                    if ctx.pause(retry_after) {
                        return Failure::Dropped("stopped".to_owned());
                    }
                    let resume = channel.resume_point();
                    (channel, repaired) = match self.restart(&mut registration, resume) {
                        Ok(restarted) => restarted,
                        Err(failure) => return failure,
                    };
                }
                Err(err) => {
                    tracing::info!("googlechat: the live session ended: {}", super::net::redact(&format!("{err:?}")));
                    let resume = channel.resume_point();
                    (channel, repaired) = match self.restart(&mut registration, resume) {
                        Ok(restarted) => restarted,
                        Err(failure) => return failure,
                    };
                }
            }
            // The server would not resume the stream where it was: what it missed is caught up.
            if channel.take_resume_refused() && !std::mem::replace(&mut repaired, true) {
                self.repair(None, &mut registration);
            }
            // A command, or a call above, met a lost sign-in or a challenge.
            if let Some(closed) = self.closed() {
                channel.terminate();
                return self.closed_failure(closed);
            }
        }
    }

    /// The reconnect ladder after the live session is lost (design §5.4, `channel::reconnect`),
    /// with [`RESTART_FIRST`] to [`RESTART_CEILING`] between attempts. The new session resumes
    /// the stream from `resume`; when it cannot (nothing to resume from, or a new registration),
    /// the gap is repaired at once. Answers the session and whether it was repaired.
    ///
    /// Every 429 the socket thread meets between two connects that work is counted together
    /// ([`Live::limited`]): the live session's own (in `connect`, waited out before the ladder
    /// starts), the ladder's, and the repair's. No call in the ladder or the repair waits out a
    /// 429 of its own (`Api::rpc_once`). A first 429 here is waited out in full (its Retry-After)
    /// and the session tried once more. A second one is said on the account, its Retry-After is
    /// waited out too, and the ladder ends, so the next try is `keep_connected`'s own, after its
    /// backoff (rule 7).
    fn restart(&self, registration: &mut Registration, resume: Option<Resume>) -> Result<(Channel, bool), Failure> {
        let ctx = &self.ctx;
        let mut wait = RESTART_FIRST;
        loop {
            if ctx.stopped() {
                return Err(Failure::Dropped("stopped".to_owned()));
            }
            if let Some(closed) = self.closed() {
                return Err(self.closed_failure(closed));
            }
            let pause = match channel::reconnect(&self.api, registration, crate::hub::now(), &self.watches, resume) {
                Ok(reconnected) => {
                    self.save_cookies();
                    self.reopen();
                    ctx.link(Link::Connected);
                    // A resumed stream misses nothing (live findings 2, V10): no repair then.
                    let repair = resume.is_none() || reconnected.renewed;
                    if repair {
                        self.repair(reconnected.world.as_deref(), registration);
                    }
                    return Ok((reconnected.channel, repair));
                }
                Err(err @ (CallError::SignedOut(_) | CallError::NeedsAttention(_))) => return Err(self.failure(err)),
                Err(CallError::Limited { retry_after }) => {
                    if self.limited() >= 2 {
                        self.save_cookies();
                        ctx.link(Link::Offline);
                        if ctx.pause(retry_after) {
                            return Err(Failure::Dropped("stopped".to_owned()));
                        }
                        return Err(Failure::Dropped("Google Chat limited the reconnect twice".to_owned()));
                    }
                    retry_after.max(wait)
                }
                Err(err) => {
                    tracing::info!("googlechat: reconnecting failed: {}", super::net::redact(&format!("{err:?}")));
                    wait
                }
            };
            self.save_cookies();
            ctx.link(Link::Offline);
            if ctx.pause(jittered(pause)) {
                return Err(Failure::Dropped("stopped".to_owned()));
            }
            wait = (wait * 2).min(RESTART_CEILING);
        }
    }

    /// Catches up a gap in the stream as the browser does after it reconnects (live findings 2,
    /// V11, "Repair and catch-up"): the listing (`paginated_world` with field 9 = 1, or `world`
    /// when the new registration came with one), then `catch_up_user` from the newest user
    /// revision held to the listing's, then `catch_up_group` for the conversation on screen from
    /// its newest revision held to its listing entry's. One call each, no further pages, and no
    /// `list_topics` unless a range is unknown or a reply says it is not complete; then the open
    /// conversation's newest page instead (rules 4 and 5: no crawl). A 429 on any of them ends
    /// the repair: it is counted with the ladder's, its Retry-After waited out, and one call made
    /// after it ([`Live::limited_in_repair`]).
    fn repair(&self, world: Option<&str>, registration: &mut Registration) {
        let ctx = &self.ctx;
        if self.closed().is_some() {
            return;
        }
        let open = ctx
            .watching()
            .conversation
            .as_ref()
            .filter(|key| key.network == ctx.account.network && key.account == ctx.account.account)
            .map(|key| key.id.clone())
            .filter(|id| ids::conversation_ref(id).is_some());
        let (user_from, group_from) = {
            let held = self.held();
            let group = open.as_ref().and_then(|id| held.groups.get(id).copied().or_else(|| held.cursors.get(id).and_then(|cursor| cursor.revision)));
            (held.account_rev, group)
        };
        let refreshed = match world {
            Some(text) => sync::listing(&self.api, ctx, Some(text)).map(|listed| (listed, None)),
            None => sync::renewed_listing(&self.api, ctx),
        };
        self.save_cookies();
        let listed = match refreshed {
            Ok((listed, fresh)) => {
                if let Some(fresh) = fresh {
                    *registration = fresh;
                }
                listed
            }
            Err(CallError::Limited { retry_after }) => {
                let mut again = || {
                    let (listed, fresh) = sync::renewed_listing(&self.api, ctx)?;
                    if let Some(fresh) = fresh {
                        *registration = fresh;
                    }
                    self.take_listing(listed);
                    Ok(())
                };
                return self.limited_in_repair("the listing", retry_after, open.as_deref(), &mut again);
            }
            Err(err) => {
                self.close(&err);
                tracing::info!("googlechat: the listing after a new session failed: {}", super::net::redact(&format!("{err:?}")));
                sync::queue_open(ctx, open.as_deref());
                return;
            }
        };
        let user_to = listed.account_rev;
        let group_to = open.as_ref().and_then(|id| listed.cursors.iter().find(|(listed, _)| listed == id)).and_then(|(_, cursor)| cursor.newest);
        self.take_listing(listed);

        let mut complete = match (user_from, user_to) {
            (Some(from), Some(to)) if from < to => {
                if ctx.pause(REPAIR_GAP) {
                    return;
                }
                let body = schema::catch_up_user(&self.api.locale(), from, to);
                match self.catch_up(schema::CATCH_UP_USER, None, body.clone()) {
                    CaughtUp::Limited(retry_after) => {
                        let mut again = || match self.catch_up(schema::CATCH_UP_USER, None, body.clone()) {
                            CaughtUp::Limited(retry_after) => Err(CallError::Limited { retry_after }),
                            _ => Ok(()),
                        };
                        return self.limited_in_repair(schema::CATCH_UP_USER, retry_after, open.as_deref(), &mut again);
                    }
                    caught => caught == CaughtUp::Whole,
                }
            }
            (Some(_), Some(_)) => true,
            _ => false,
        };
        let Some(open) = open else { return };
        let conversation = ids::conversation_ref(&open).expect("checked above");
        complete &= match (group_from, group_to) {
            (Some(from), Some(to)) if from < to => {
                if ctx.pause(REPAIR_GAP) {
                    return;
                }
                let body = schema::catch_up_group(&self.api.locale(), &conversation, from, to);
                match self.catch_up(schema::CATCH_UP_GROUP, Some(conversation.id()), body) {
                    // The retry is the open conversation's page, so `again` is never asked.
                    CaughtUp::Limited(retry_after) => return self.limited_in_repair(schema::CATCH_UP_GROUP, retry_after, Some(&open), &mut || Ok(())),
                    caught => caught == CaughtUp::Whole,
                }
            }
            (Some(_), Some(_)) => true,
            _ => false,
        };
        if !complete {
            sync::queue_open(ctx, Some(&open));
        }
    }

    /// A 429 in a repair, as rule 7 says (docs 07 §5): wait out the full Retry-After, try once
    /// more, then tell the user. The 429 is counted with the connect's and the ladder's, and the
    /// rest of the repair is not asked for. Once the full Retry-After has passed, exactly one call
    /// goes: the open conversation's newest page, which brings what the gap held there, or, with
    /// no conversation open, the limited call again (`again`). A 429 on that call is counted too,
    /// so the account says it was slowed; nothing more is tried in this repair.
    ///
    /// The socket thread carries the live stream, so it waits here at most [`REPAIR_WAIT_MOST`].
    /// A longer Retry-After is not waited out on it, and nothing is called early instead: the
    /// stream goes on at once, and the open conversation's newest page is left to the command
    /// thread, queued by a timer thread only after the full Retry-After (that page then follows
    /// the command thread's own 429 rule). With no conversation open, nothing is queued: the next
    /// repair, or opening a conversation, brings what was missed.
    fn limited_in_repair(&self, what: &str, retry_after: Duration, open: Option<&str>, again: &mut dyn FnMut() -> Result<(), CallError>) {
        let ctx = &self.ctx;
        tracing::info!("googlechat: {what} in a repair was limited for {} s", retry_after.as_secs());
        self.limited();
        if retry_after > REPAIR_WAIT_MOST {
            if let Some(open) = open {
                let (later, open) = (ctx.clone(), open.to_owned());
                let timer = std::thread::Builder::new().name("googlechat-gap".into()).spawn(move || {
                    if !later.pause(retry_after) {
                        sync::queue_open(&later, Some(&open));
                    }
                });
                if let Err(err) = timer {
                    tracing::info!("googlechat: the gap's page was not queued: {err}");
                }
            }
            return;
        }
        if ctx.pause(retry_after) || self.closed().is_some() {
            return;
        }
        let again = match open {
            Some(open) => self.newest_page(open, Wait::Never),
            None => again(),
        };
        self.save_cookies();
        match again {
            Ok(()) => {}
            Err(CallError::Limited { retry_after }) => {
                tracing::info!("googlechat: the retry after {what} in a repair was limited for {} s", retry_after.as_secs());
                self.limited();
            }
            Err(err) => {
                self.close(&err);
                tracing::info!("googlechat: the retry after {what} in a repair failed: {}", super::net::redact(&format!("{err:?}")));
            }
        }
    }

    /// One catch-up call, with no wait of its own after a 429 (`Api::rpc_once`): the 429 is
    /// answered to the repair, which counts it. Each event in its
    /// reply (field 2, envelopes as positional arrays with the binary envelope's field numbers)
    /// goes the way a stream event goes.
    fn catch_up(&self, method: &str, space: Option<&str>, body: String) -> CaughtUp {
        let text = self.api.rpc_once(method, space, body);
        self.save_cookies();
        let reply = match text.and_then(|text| arrays::reply(&text).map_err(|fault| CallError::from(schema::Bad::Fault(fault)))) {
            Ok(reply) => reply,
            Err(CallError::Limited { retry_after }) => return CaughtUp::Limited(retry_after),
            Err(err) => {
                self.close(&err);
                tracing::info!("googlechat: {method} failed: {}", super::net::redact(&format!("{err:?}")));
                return CaughtUp::Partly;
            }
        };
        if arrays::tag(&reply) != Some(schema::TAG_CAUGHT_UP) {
            tracing::info!("googlechat: {method} answered something else");
            return CaughtUp::Partly;
        }
        let view = ArrayView(&reply);
        for envelope in view.msgs(2).into_iter().take(CATCH_UP_MOST) {
            for event in Event::split(&envelope) {
                self.apply(event);
            }
        }
        if view.int(3) == Some(1) { CaughtUp::Whole } else { CaughtUp::Partly }
    }

    /// Google wants the user in a browser first. Said on the account, and nothing more is tried
    /// until tinyclient restarts or the account is signed in again (no retry, rule 9).
    fn attention(&self, why: &str) -> Failure {
        self.close(&CallError::NeedsAttention(why.to_owned()));
        self.ctx.link(Link::Offline);
        while !self.ctx.pause(Duration::from_secs(24 * 3600)) {}
        Failure::Dropped("stopped".to_owned())
    }

    fn failure(&self, err: CallError) -> Failure {
        self.save_cookies();
        match err {
            CallError::SignedOut(why) => {
                self.close(&CallError::SignedOut(why.clone()));
                Failure::SignedOut(why)
            }
            CallError::NeedsAttention(why) => self.attention(&why),
            // At a connect (the page, the listing, chooseServer): counted as in the ladder, and
            // waited out before `keep_connected` may try again.
            CallError::Limited { retry_after } => {
                self.limited();
                if self.ctx.pause(retry_after) {
                    return Failure::Dropped("stopped".to_owned());
                }
                Failure::Dropped("Google Chat asked us to slow down".to_owned())
            }
            CallError::Dropped(why) | CallError::Refused(_, why) | CallError::Restart(why) => Failure::Dropped(why),
        }
    }

    /// One event from the live channel.
    fn apply(&self, event: Event) {
        let ctx = &self.ctx;
        {
            let mut held = self.held();
            if let Some(revision) = event.account_rev {
                held.account_rev = held.account_rev.max(Some(revision.at));
            }
            if let (Some(conversation), Some(revision)) = (&event.conversation, event.conversation_revision) {
                let id = ids::conversation_id(conversation);
                if held.groups.len() < HELD_MOST || held.groups.contains_key(&id) {
                    let newest = held.groups.entry(id).or_insert(revision.at);
                    *newest = (*newest).max(revision.at);
                }
            }
        }
        let stored = match &event.kind {
            EventKind::NewMessage(message) => {
                // Our own send comes back on the stream; the `create_topic` reply gave its row.
                if send::is_echo(&message.id.id) || message.client_id.as_deref().is_some_and(send::is_echo) {
                    return;
                }
                self.incoming(message)
            }
            EventKind::Edited(message) => self.incoming(message),
            EventKind::Deleted(reference) => {
                if !ids::bare(&reference.id) || !ids::bare(&reference.thread.id) {
                    return;
                }
                ctx.deleted(&ids::conversation_id(&reference.thread.conversation), &ids::message_id(reference))
            }
            EventKind::Opened { conversation, at } => match conversation.as_ref().or(event.conversation.as_ref()) {
                Some(conversation) => self.read_elsewhere(conversation, at.unwrap_or_else(|| crate::hub::now() * 1_000_000)),
                None => Ok(()),
            },
            EventKind::ReadUpdated { conversation, last_message, last_read, .. } => {
                match (conversation.as_ref().or(event.conversation.as_ref()), last_read) {
                    // Read up to the newest message: the count clears. Anything less says only that
                    // something is unread, which the store already counts.
                    (Some(conversation), Some(read)) if last_message.is_none_or(|newest| *read >= newest) => {
                        self.read_elsewhere(conversation, *read)
                    }
                    _ => Ok(()),
                }
            }
            EventKind::Other => Ok(()),
        };
        if let Err(err) = stored {
            tracing::warn!("chatd: Google Chat: an event was not stored: {err}");
        }
    }

    /// A posted or edited message from the stream.
    fn incoming(&self, wire: &schema::Message) -> rusqlite::Result<()> {
        let conversation = &wire.id.thread.conversation;
        if !ids::bare(conversation.id()) {
            return Ok(());
        }
        let id = ids::conversation_id(conversation);
        let Some(message) = convert::from_schema(&self.ctx.account, wire) else { return Ok(()) };
        if self.ctx.known(&id)?.is_none() && !self.ask_listing_for(&id) {
            return Ok(());
        }
        self.note_newest(&id, &message, wire.created);
        self.ctx.message(&id, &message)
    }

    /// A message came for a conversation the tree does not hold (one started elsewhere): one
    /// listing refresh, at most once per conversation and once per [`LISTING_GAP`] in all. True
    /// when the conversation is now known.
    fn ask_listing_for(&self, id: &str) -> bool {
        if self.closed().is_some() {
            return false;
        }
        {
            if !self.held().unknown.may_ask(id, Instant::now()) {
                return false;
            }
        }
        match sync::listing(&self.api, &self.ctx, None) {
            Ok(listed) => self.take_listing(listed),
            Err(err) => {
                self.close(&err);
                tracing::info!("googlechat: the listing for a new conversation failed: {}", super::net::redact(&format!("{err:?}")));
            }
        }
        self.save_cookies();
        self.ctx.known(id).ok().flatten().is_some()
    }

    /// Read on another device (or here) up to `at`: the count clears.
    fn read_elsewhere(&self, conversation: &ConversationRef, at: i64) -> rusqlite::Result<()> {
        let id = ids::conversation_id(conversation);
        if self.ctx.known(&id)?.is_none() {
            return Ok(());
        }
        let newest = self.ctx.newest(&id)?;
        self.ctx.counts(&id, 0, 0, newest.as_deref(), at.max(0) / 1_000_000)
    }

    fn note_newest(&self, conversation_id: &str, message: &Message, created: Option<i64>) {
        let Some(created) = created else { return };
        let mut held = self.held();
        if held.newest.len() >= HELD_MOST && !held.newest.contains_key(conversation_id) {
            return;
        }
        let entry = held.newest.entry(conversation_id.to_owned()).or_insert_with(|| (message.id.clone(), created));
        if created >= entry.1 {
            *entry = (message.id.clone(), created);
        }
    }

    // The command thread.

    /// The command thread's backfill: the newest page, unless the account is closed.
    fn backfill(&self, conversation_id: &str) {
        match self.closed() {
            Some(closed) => tracing::info!("googlechat: no page asked for: {}", closed.words()),
            None => self.report(self.newest_page(conversation_id, Wait::Once)),
        }
    }

    fn serve(&self, command: Command) {
        // Once Google signed the account out or asked for a browser, a command that would call
        // Google answers at once in words and calls nothing (rules 8 and 9).
        let command = match self.closed() {
            Some(closed) => match command {
                Command::Send { conversation_id, client_id, .. } => {
                    return self.ctx.sent(&conversation_id, &client_id, Err(closed.words().to_owned()));
                }
                Command::Backfill(_) | Command::Warm(_) | Command::History { .. } | Command::Previews(_) | Command::MarkRead { .. } | Command::AckBulk { .. } => {
                    return tracing::info!("googlechat: a command was not sent: {}", closed.words());
                }
                other => other,
            },
            None => command,
        };
        match command {
            Command::Backfill(id) | Command::Warm(id) => self.backfill(&id),
            Command::History { conversation_id, before } => self.report(self.older_page(&conversation_id, &before)),
            Command::Previews(ids) => self.previews(&ids),
            // The tree came with the page at connect, and a lost session lists again.
            Command::OpenSpace(_) | Command::OpenHome => {}
            Command::Send { conversation_id, client_id, text, reply_to: _ } => {
                let sent = send::create_topic(&self.api, &self.ctx.account, &conversation_id, &text);
                self.save_cookies();
                let sent = match sent {
                    Ok(message) => {
                        let mut held = self.held();
                        let created = message.sent * 1_000_000 + i64::from(message.sent_subsec_millis) * 1_000;
                        if held.newest.len() < HELD_MOST || held.newest.contains_key(&conversation_id) {
                            held.newest.insert(conversation_id.clone(), (message.id.clone(), created));
                        }
                        Ok(message)
                    }
                    Err(err) => {
                        self.close(&err);
                        Err(words(&err))
                    }
                };
                self.ctx.sent(&conversation_id, &client_id, sent);
            }
            Command::MarkRead { conversation_id, message_id } => self.report(self.mark_read(&conversation_id, &message_id)),
            Command::AckBulk { reads } => {
                for (conversation_id, message_id) in reads {
                    if self.closed().is_some() {
                        break;
                    }
                    self.report(self.mark_read(&conversation_id, &message_id));
                }
            }
            Command::Profile { reply, .. } | Command::ProfileIn { reply, .. } => drop(reply.send(Ok(About::default()))),
            Command::Members { reply, .. } => drop(reply.send(Ok(Members { pending: false, sections: Vec::new(), members: Vec::new() }))),
            // Nothing to end on the network: the session is forgotten.
            Command::SignOut(reply) => drop(reply.send(Ok(()))),
            // Typing and presence are a later stage.
            Command::Watch(_) | Command::Typing(_) => {}
            other => other.unsupported(&self.ctx),
        }
    }

    /// A command's failure is logged. A lost sign-in or a challenge closes the account for both
    /// threads; the socket thread ends its session when it next wakes.
    fn report(&self, result: Result<(), CallError>) {
        self.save_cookies();
        if let Err(err) = result {
            self.close(&err);
            tracing::info!("googlechat: {}", super::net::redact(&format!("{err:?}")));
        }
    }

    /// The newest page of one conversation (`list_topics`, the opening call).
    fn newest_page(&self, conversation_id: &str, wait: Wait) -> Result<(), CallError> {
        let conversation = conversation(conversation_id)?;
        let (cursor, account_rev) = {
            let held = self.held();
            (held.cursors.get(conversation_id).copied().unwrap_or_default(), held.account_rev)
        };
        let query = schema::TopicsQuery {
            conversation: &conversation,
            anchor: cursor.last_read,
            account_rev,
            conversation_revision: cursor.revision,
            before: None,
        };
        self.page(conversation_id, &conversation, &query, wait)
    }

    /// The page before `before`, a stored message: the scroll-up call (live findings 3, C5).
    fn older_page(&self, conversation_id: &str, before: &str) -> Result<(), CallError> {
        let conversation = conversation(conversation_id)?;
        let stored = self.ctx.stored_message(conversation_id, before).map_err(stores)?;
        let Some(stored) = stored else { return Ok(()) };
        let (cursor, account_rev) = {
            let held = self.held();
            (held.cursors.get(conversation_id).copied().unwrap_or_default(), held.account_rev)
        };
        let query = schema::TopicsQuery {
            conversation: &conversation,
            anchor: None,
            account_rev,
            conversation_revision: cursor.revision,
            before: Some(stored.sent * 1_000_000 + i64::from(stored.sent_subsec_millis) * 1_000),
        };
        self.page(conversation_id, &conversation, &query, Wait::Once)
    }

    fn page(&self, conversation_id: &str, conversation: &ConversationRef, query: &schema::TopicsQuery, wait: Wait) -> Result<(), CallError> {
        let body = schema::list_topics(&self.api.locale(), query);
        let text = match wait {
            Wait::Once => self.api.rpc(schema::LIST_TOPICS, Some(conversation.id()), body),
            Wait::Never => self.api.rpc_once(schema::LIST_TOPICS, Some(conversation.id()), body),
        }?;
        let reply = arrays::reply(&text).map_err(|fault| CallError::from(schema::Bad::Fault(fault)))?;
        if let Some(tag) = arrays::tag(&reply).filter(|tag| *tag != schema::TAG_TOPICS) {
            return Err(CallError::from(schema::Bad::Tag(tag.to_owned())));
        }
        // Each thread's messages, head first; system notices and deleted messages are left out.
        let mut rows = Vec::new();
        let mut newest: Option<(String, i64)> = None;
        for thread in ArrayView(&reply).msgs(1) {
            for message in thread.msgs(7) {
                let Some(parts) = convert::read(&message) else { continue };
                let Some(row) = convert::to_message(&self.ctx.account, &parts) else { continue };
                if newest.as_ref().is_none_or(|(_, at)| parts.created >= *at) {
                    newest = Some((row.id.clone(), parts.created));
                }
                rows.push(row);
            }
        }
        drop(reply);
        if let Some((id, at)) = newest {
            let mut held = self.held();
            let fits = held.newest.len() < HELD_MOST || held.newest.contains_key(conversation_id);
            if fits && held.newest.get(conversation_id).is_none_or(|(_, have)| at >= *have) {
                held.newest.insert(conversation_id.to_owned(), (id, at));
            }
        }
        self.ctx.history(conversation_id, &rows).map_err(stores)
    }

    /// The newest page of a few rows on screen that have no message stored, one a second.
    fn previews(&self, conversation_ids: &[String]) {
        let wanted: Vec<&String> = conversation_ids
            .iter()
            .filter(|id| ids::conversation_ref(id).is_some())
            .filter(|id| self.ctx.newest(id).ok().flatten().is_none())
            .take(PREVIEWS_MOST)
            .collect();
        for (n, id) in wanted.into_iter().enumerate() {
            if n > 0 && (self.ctx.pause(PREVIEW_GAP) || self.closed().is_some()) {
                return;
            }
            self.report(self.newest_page(id, Wait::Once));
        }
    }

    /// `mark_group_readstate` with the time of the message read up to: its exact µs when this
    /// run saw it, else the stored time to the end of its millisecond, so the message itself is
    /// never left unread.
    fn mark_read(&self, conversation_id: &str, message_id: &str) -> Result<(), CallError> {
        let message_id = match message_id {
            "" => match self.ctx.newest(conversation_id).map_err(stores)? {
                Some(id) => id,
                None => return Ok(()),
            },
            id => id.to_owned(),
        };
        let exact = self.held().newest.get(conversation_id).filter(|(id, _)| *id == message_id).map(|(_, at)| *at);
        let micros = match exact {
            Some(at) => at,
            None => match self.ctx.stored_message(conversation_id, &message_id).map_err(stores)? {
                Some(stored) => stored.sent * 1_000_000 + i64::from(stored.sent_subsec_millis) * 1_000 + 999,
                None => return Ok(()),
            },
        };
        send::mark_read(&self.api, conversation_id, micros)
    }
}

fn conversation(conversation_id: &str) -> Result<ConversationRef, CallError> {
    ids::conversation_ref(conversation_id).ok_or_else(|| CallError::Refused(0, "That is not a Google Chat conversation.".to_owned()))
}

fn stores(err: rusqlite::Error) -> CallError {
    CallError::Dropped(format!("the store failed: {err}"))
}

/// What the user reads when a send fails.
fn words(err: &CallError) -> String {
    match err {
        CallError::SignedOut(_) => "Google Chat signed this account out. Sign in again.".to_owned(),
        CallError::NeedsAttention(why) => why.clone(),
        CallError::Limited { .. } => "Google Chat is limiting how fast messages go. Try again in a minute.".to_owned(),
        CallError::Dropped(_) | CallError::Restart(_) => "Google Chat could not be reached. Try again.".to_owned(),
        CallError::Refused(_, _) => "Google Chat did not accept the message.".to_owned(),
    }
}

/// `pause` and up to a quarter more, at random.
fn jittered(pause: Duration) -> Duration {
    let mut bytes = [0u8; 2];
    let _ = getrandom::fill(&mut bytes);
    pause + pause.mul_f64(f64::from(u16::from_le_bytes(bytes)) / f64::from(u16::MAX) / 4.)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = r#"{"accounts":[{"id":"1000000001","name":"Ada Example","email":"ada@example.invalid","cookies":{"SID":"fake01"},"user_agent":"Mozilla/5.0","locale":"en"},{"id":"1000000002","name":"","email":"","cookies":{"SID":"fake02"},"user_agent":"Mozilla/5.0","locale":"en"}]}"#;

    #[test]
    fn a_session_lists_each_account_and_one_can_be_taken_out() {
        let found = accounts(SESSION).unwrap();
        let listed: Vec<(&str, &str)> = found.iter().map(|signed| (signed.account.as_str(), signed.name.as_str())).collect();
        assert_eq!(listed, [("1000000001", "Ada Example"), ("1000000002", NAME)]);
        let rest = without(SESSION, "1000000001").unwrap();
        assert_eq!(accounts(&rest).unwrap().len(), 1);
        assert_eq!(without(&rest, "1000000002"), None);
        assert!(accounts("{}").is_err());
    }

    /// A `Live` for Ada Example on an address nothing answers, its adapter (dropping it stops the
    /// run) and its command inbox.
    fn live() -> (crate::adapters::Adapter, Live, Receiver<Command>) {
        live_at("http://127.0.0.1:9")
    }

    fn live_at(base: &str) -> (crate::adapters::Adapter, Live, Receiver<Command>) {
        let hub = Arc::new(crate::hub::Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap()));
        let account = protocol::AccountKey { network: protocol::Network::GoogleChat, account: "1000000001".into() };
        let (adapter, ctx, inbox) = crate::adapters::local(account, hub);
        let saved = session::parse(SESSION).unwrap();
        let live = Live {
            api: Api::new(&saved.accounts[0], base),
            name: NAME.to_owned(),
            ctx,
            watches: WatchIds::default(),
            held: Mutex::default(),
            limits: AtomicU32::new(0),
            warmed: AtomicBool::new(false),
        };
        (adapter, live, inbox)
    }

    #[test]
    fn unread_conversations_are_warmed_at_the_first_connect_only() {
        let (_adapter, live, inbox) = live();
        let unread: Vec<String> = (1..=7).map(|n| format!("s.AAAAfake0{n}")).collect();
        live.warm(&unread);
        // Two reconnects of the same run.
        live.warm(&unread);
        live.warm(&unread[..2]);
        let warmed: Vec<String> = inbox.try_iter().filter_map(|command| match command {
            Command::Warm(id) => Some(id),
            _ => None,
        }).collect();
        assert_eq!(warmed, unread[..WARM_MOST]);
    }

    #[test]
    fn once_the_account_is_closed_no_step_of_the_socket_thread_sends_a_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let (_adapter, live, _inbox) = live_at(&format!("http://{}", listener.local_addr().unwrap()));
        // The command thread met a lost sign-in.
        assert!(live.close(&CallError::SignedOut("fake".into())));
        let mut registration = Registration {
            id: "00000000-0000-4000-8000-00000000fa01".into(),
            path: "/punctual/prod-dynamite-prod-09-xx/user-targeted-changes".into(),
            topics: Vec::new(),
            created: (crate::hub::now(), 0),
            ttl_s: 3600,
            handle: "0123456789abcdef0123456789abcdef".into(),
            key: "AAAAfakekey01".into(),
        };
        let gone = |result: Result<(), CallError>| matches!(result, Err(CallError::SignedOut(_)));
        // The page, the listing, a renewal, chooseServer and the whole ladder.
        assert!(matches!(live.connect(), Failure::SignedOut(_)));
        assert!(gone(sync::listing(&live.api, &live.ctx, None).map(drop)));
        assert!(gone(channel::renew(&live.api).map(drop)));
        assert!(gone(Channel::open(&live.api, &registration, &live.watches, None, true).map(drop)));
        assert!(gone(channel::reconnect(&live.api, &mut registration, crate::hub::now(), &live.watches, None).map(drop)));
        // Expired, so the ladder would go straight to a renewal and then a page.
        registration.ttl_s = 1;
        registration.created.0 -= 10;
        assert!(gone(channel::reconnect(&live.api, &mut registration, crate::hub::now(), &live.watches, None).map(drop)));
        assert!(matches!(live.restart(&mut registration, None), Err(Failure::SignedOut(_))));
        live.repair(None, &mut registration);
        assert!(!live.ask_listing_for("s.AAAAfakeX9"));
        assert!(
            matches!(listener.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock),
            "a request left after the account was closed"
        );
    }

    #[test]
    fn an_unknown_conversation_is_asked_about_once_and_all_of_them_once_a_window() {
        let mut unknown = Unknown::default();
        let start = Instant::now();
        assert!(unknown.may_ask("s.AAAAfakeX1", start));
        // Others inside the window wait; none of them is counted as asked.
        assert!(!unknown.may_ask("s.AAAAfakeX2", start + LISTING_GAP / 2));
        assert!(!unknown.may_ask("s.AAAAfakeX1", start + LISTING_GAP / 2));
        // After it, each is asked about once, and one asked about already never again.
        assert!(unknown.may_ask("s.AAAAfakeX2", start + LISTING_GAP));
        assert!(!unknown.may_ask("s.AAAAfakeX1", start + LISTING_GAP * 3));
        assert!(!unknown.may_ask("s.AAAAfakeX2", start + LISTING_GAP * 3));
        assert!(unknown.may_ask("s.AAAAfakeX3", start + LISTING_GAP * 3));

        // Bounded: past the cap, nothing new is asked about.
        let mut full = Unknown::default();
        full.asked.extend((0..HELD_MOST).map(|n| format!("s.fake{n}")));
        assert!(!full.may_ask("s.AAAAfakeX4", start));
    }

    #[test]
    fn the_restart_pause_grows_by_at_most_a_quarter() {
        for _ in 0..100 {
            let pause = jittered(RESTART_CEILING);
            assert!(pause >= RESTART_CEILING && pause <= RESTART_CEILING + RESTART_CEILING / 4);
        }
    }
}
