//! The sign-in sheet: a Google sign-in in a browser, then the account is read and saved.
//!
//! `tinyclient-login googlechat` opens Google's own sign-in page in a fresh private Chrome
//! profile and prints the cookies the browser would send to chat.google.com, its user agent and
//! its language (`crates/login/src/googlechat.rs`). This then loads Chat once with them
//! (`GET /`, live findings V1): the page proves the cookies sign in and names the account
//! (`S06Grb`). Only then is the session handed to `adopt`, which keeps it and starts the account.
//!
//! The sheet shows "continue in the browser" while that runs, and cancel stops the helper,
//! which closes the browser and deletes its profile. Nothing is saved unless the page loaded
//! signed in. Cookie values never reach a log line or an error: every failure is a fixed
//! sentence.

use super::http::{Api, CallError};
use super::session::Account;
use crate::hub::Hub;
use protocol::{AccountKey, Change, Network, SignInInput, SignInStep};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub type Adopt = Box<dyn Fn(&str) -> Result<Vec<AccountKey>, String> + Send + Sync>;

/// The page the browser goes on to, shown on the sheet.
const CHAT: &str = "https://chat.google.com";
/// The helper gives up after 15 minutes; this is the guard if it does not.
const GUARD: Duration = Duration::from_secs(16 * 60);
/// A whole Google cookie set is a few kilobytes. Anything past this is not a session.
const MOST: u64 = 128 * 1024;
/// What Chat sent in our capture (live findings V3), for a browser whose language the helper
/// could not read.
const LOCALE: &str = "en";

struct Flow {
    hub: Arc<Hub>,
    step: Mutex<SignInStep>,
    running: AtomicBool,
    ended: AtomicBool,
    cancelled: AtomicBool,
    /// Wakes the worker blocked on the helper when the sheet is cancelled.
    wake: Mutex<Option<Sender<Woke>>>,
}

/// What ends the worker's wait for the helper.
enum Woke {
    /// The helper closed its output: it printed what it had and is ending.
    Printed(std::io::Result<Vec<u8>>),
    /// The sheet was cancelled.
    Cancelled,
}

static FLOW: Mutex<Option<Arc<Flow>>> = Mutex::new(None);

fn current() -> MutexGuard<'static, Option<Arc<Flow>>> {
    FLOW.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn browser(waiting: bool) -> SignInStep {
    SignInStep::Browser { server: CHAT.into(), provider: "Google".into(), waiting, problem: None }
}

/// Begins the sign-in, or answers with where it is. `SignInInput::OpenBrowser` starts the
/// browser; anything else only reads the step.
pub fn step(hub: &Arc<Hub>, input: Option<SignInInput>, adopt: Adopt) -> Result<SignInStep, String> {
    let mut held = current();
    let flow = match held.as_ref().filter(|flow| !flow.ended.load(Ordering::Acquire)) {
        Some(flow) => flow.clone(),
        None if input.is_some() => return Ok(SignInStep::Failed { reason: "That sign-in is over. Start again.".into() }),
        None => {
            let flow = Arc::new(Flow {
                hub: hub.clone(), step: Mutex::new(browser(false)), running: AtomicBool::new(false),
                ended: AtomicBool::new(false), cancelled: AtomicBool::new(false), wake: Mutex::default(),
            });
            *held = Some(flow.clone());
            flow
        }
    };
    drop(held);
    if matches!(input, Some(SignInInput::OpenBrowser))
        && flow.running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
    {
        flow.show(browser(true));
        let running = flow.clone();
        if let Err(err) = std::thread::Builder::new().name("googlechat-signin".into()).spawn(move || {
            let flow = running.clone();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| running.run(adopt))).is_err() {
                flow.show(SignInStep::Failed { reason: "Google Chat sign-in stopped unexpectedly. Try again.".into() });
                flow.ended.store(true, Ordering::Release);
            }
        }) {
            flow.show(SignInStep::Failed { reason: format!("Could not start Google Chat sign-in: {err}") });
            flow.ended.store(true, Ordering::Release);
        }
    }
    let shown = flow.step().clone();
    Ok(shown)
}

/// Stops the sign-in: the worker wakes at once and kills the helper, which closes the browser
/// and deletes its profile, and nothing it found is kept.
pub fn cancel() {
    if let Some(flow) = current().take() {
        flow.cancelled.store(true, Ordering::Release);
        flow.ended.store(true, Ordering::Release);
        if let Some(wake) = flow.wake().take() {
            let _ = wake.send(Woke::Cancelled);
        }
    }
}

impl Flow {
    fn step(&self) -> MutexGuard<'_, SignInStep> {
        self.step.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wake(&self) -> MutexGuard<'_, Option<Sender<Woke>>> {
        self.wake.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn show(&self, step: SignInStep) {
        let held = current();
        if !held.as_ref().is_some_and(|flow| std::ptr::eq(flow.as_ref(), self)) || self.cancelled.load(Ordering::Acquire) { return; }
        self.publish(step);
    }

    // Caller holds the lifecycle lock, so cancel/restart cannot overtake publication.
    fn publish(&self, step: SignInStep) {
        let changed = {
            let mut held = self.step();
            let changed = *held != step;
            *held = step.clone();
            changed
        };
        if changed { self.hub.changed(Change::SignIn { network: Network::GoogleChat, step }); }
    }

    /// Runs `tinyclient-login googlechat` and answers what it printed.
    fn helper(&self) -> Result<Vec<u8>, String> {
        if !crate::session::enabled() && std::env::var_os("TINYCLIENT_LOGIN").is_none() {
            return Err("Sign-in is off while TINYCLIENT_DIR is set.".into());
        }
        let mut command = std::process::Command::new(crate::server::login_path().map_err(|e| e.to_string())?);
        protocol::log_policy::share_session(&mut command);
        protocol::launch::no_console(&mut command).arg("googlechat")
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit());
        // One wait, woken by whichever comes first: the helper closing its output (it prints its
        // result and exits; the browser it starts writes nowhere), a cancel, or the guard.
        let (wake, woken) = mpsc::channel();
        *self.wake() = Some(wake.clone());
        let mut child = command.spawn().map_err(|_| "Could not open the Google sign-in browser. Reinstall tinyclient and try again.")?;
        let stdout = child.stdout.take().ok_or("Could not read the Google sign-in result.")?;
        // Drain while it runs: a full cookie set can be more than a pipe holds.
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = wake.send(Woke::Printed(stdout.take(MOST).read_to_end(&mut bytes).map(|_| bytes)));
        });
        // A cancel that came before the wake was in place is seen here.
        let woke = if self.cancelled.load(Ordering::Acquire) { Ok(Woke::Cancelled) } else { woken.recv_timeout(GUARD) };
        self.wake().take();
        let printed = match woke {
            Ok(Woke::Printed(printed)) => printed,
            Ok(Woke::Cancelled) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                let _ = child.kill(); let _ = child.wait(); let _ = reader.join();
                return Err("Google sign-in was cancelled or timed out. Try again.".into());
            }
        };
        let _ = reader.join();
        let status = child.wait().map_err(|_| "The Google sign-in browser stopped unexpectedly.")?;
        let bytes = printed.map_err(|_| "Could not read the Google sign-in result.")?;
        if !status.success() {
            return Err(ended(status.code()).into());
        }
        Ok(bytes)
    }

    fn run(&self, adopt: Adopt) {
        if self.cancelled.load(Ordering::Acquire) { return; }
        let outcome = self.helper().and_then(|printed| {
            if self.cancelled.load(Ordering::Acquire) { return Err("cancelled".into()); }
            let base = crate::adapters::net::address("TINYCLIENT_GOOGLECHAT_API", CHAT);
            signed_in(&printed, |account| Api::new(account, &base).bootstrap().map(|boot| boot.account_id))
        });
        self.finish(outcome, adopt);
    }

    fn finish(&self, outcome: Result<String, String>, adopt: Adopt) {
        let held = current();
        if !held.as_ref().is_some_and(|flow| std::ptr::eq(flow.as_ref(), self)) || self.cancelled.load(Ordering::Acquire) { return; }
        let step = match outcome {
            Ok(session) => match adopt(&session) {
                Ok(accounts) => SignInStep::Done { account: accounts.into_iter().next() },
                Err(why) => SignInStep::Failed { reason: format!("Signed in to Google Chat, but tinyclient could not keep the session: {why}") },
            },
            Err(reason) => SignInStep::Failed { reason },
        };
        self.publish(step);
        self.ended.store(true, Ordering::Release);
    }
}

/// How the helper ended, in the user's words (exit codes in `crates/login/src/main.rs`).
fn ended(code: Option<i32>) -> &'static str {
    match code {
        Some(1) => "The Google sign-in browser was closed.",
        Some(3) => "Could not open Google sign-in. Install Chrome, Edge or Chromium, check your connection and try again.",
        Some(4) => "Your organization does not allow signing in to Google Chat this way.",
        Some(5) => "Google sign-in finished, but Google Chat did not open signed in. Try again.",
        _ => "Google sign-in did not finish. Try again.",
    }
}

/// What the helper prints.
#[derive(serde::Deserialize)]
struct Printed {
    cookies: BTreeMap<String, String>,
    user_agent: String,
    #[serde(default)]
    locale: Option<String>,
}

/// From what the helper printed to the session to keep: loads Chat once with the cookies
/// (`bootstrap`, answering the account id) and writes the session. Every error is a sentence
/// with no cookie, header or page text in it.
fn signed_in(printed: &[u8], bootstrap: impl FnOnce(&Account) -> Result<String, CallError>) -> Result<String, String> {
    const UNREADABLE: &str = "The Google sign-in browser returned an unreadable session.";
    let printed: Printed = serde_json::from_slice(printed).map_err(|_| UNREADABLE)?;
    if printed.cookies.is_empty() || printed.user_agent.trim().is_empty() {
        return Err(UNREADABLE.into());
    }
    let mut account = Account {
        cookies: printed.cookies,
        user_agent: printed.user_agent,
        locale: printed.locale.filter(|locale| !locale.trim().is_empty()).unwrap_or_else(|| LOCALE.into()),
        ..Account::default()
    };
    let id = bootstrap(&account).map_err(refused)?;
    // `S06Grb` is a 21-digit number (live findings V1). It names directories, so nothing else
    // passes.
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Google Chat opened but did not say which account it is. Try again.".into());
    }
    account.id = id;
    Ok(session(&account))
}

/// Why loading Chat with the new cookies failed. The error's own text is left out: it may
/// quote what Google answered.
fn refused(error: CallError) -> String {
    match error {
        CallError::SignedOut(_) => "Google did not accept this sign-in. Try again.".into(),
        CallError::NeedsAttention(_) => "Google wants you to confirm something first. Open chat.google.com in your browser, then try again.".into(),
        CallError::Limited { .. } => "Google asked tinyclient to slow down. Try again in a few minutes.".into(),
        CallError::Dropped(_) | CallError::Restart(_) => "Could not reach Google Chat. Check your connection and try again.".into(),
        CallError::Refused(status, _) => format!("Google Chat refused the sign-in ({status}). Try again later."),
    }
}

/// The stored session for one account: `{"accounts":[{id, name, email, cookies, user_agent,
/// locale}]}`, written by `session` so it is the shape `session::parse` reads. Name and email
/// stay empty until Chat names them (design v2 §8 L7).
fn session(account: &Account) -> String {
    super::session::to_text(&super::session::Saved { accounts: vec![account.clone()] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) ExampleBrowser/1.0";

    fn printed(locale: Option<&str>) -> Vec<u8> {
        let mut value = json!({
            "cookies": {"SID": "fake-sid-AAAAfake01", "HSID": "fake-hsid", "SSID": "fake-ssid", "COMPASS": "fake-compass"},
            "user_agent": AGENT,
        });
        if let Some(locale) = locale {
            value["locale"] = json!(locale);
        }
        value.to_string().into_bytes()
    }

    #[test]
    fn a_page_that_loads_signed_in_gives_a_session_with_the_browsers_identity() {
        let mut seen = None;
        let session = signed_in(&printed(Some("en-GB")), |account| {
            seen = Some(account.clone());
            Ok("100000000000000000001".into())
        })
        .unwrap();
        let seen = seen.unwrap();
        assert_eq!(seen.cookies.len(), 4);
        assert_eq!(seen.user_agent, AGENT);
        assert_eq!(seen.locale, "en-GB");
        let saved: Value = serde_json::from_str(&session).unwrap();
        assert_eq!(saved, json!({"accounts": [{
            "id": "100000000000000000001", "name": "", "email": "",
            "cookies": {"COMPASS": "fake-compass", "HSID": "fake-hsid", "SID": "fake-sid-AAAAfake01", "SSID": "fake-ssid"},
            "user_agent": AGENT, "locale": "en-GB",
        }]}));
    }

    #[test]
    fn a_browser_whose_language_is_unknown_says_what_chat_says() {
        for locale in [None, Some(""), Some("  ")] {
            let session = signed_in(&printed(locale), |account| {
                assert_eq!(account.locale, "en");
                Ok("1000000001".into())
            })
            .unwrap();
            assert!(session.contains(r#""locale":"en""#));
        }
    }

    #[test]
    fn nothing_is_kept_when_chat_does_not_load_signed_in_and_no_secret_is_in_the_reason() {
        let failures = [
            CallError::SignedOut("fake-sid-AAAAfake01".into()),
            CallError::NeedsAttention("fake-sid-AAAAfake01".into()),
            CallError::Limited { retry_after: Duration::from_secs(2) },
            CallError::Dropped("fake-sid-AAAAfake01".into()),
            CallError::Restart("fake-sid-AAAAfake01".into()),
            CallError::Refused(403, "fake-sid-AAAAfake01".into()),
        ];
        for failure in failures {
            let why = signed_in(&printed(None), |_| Err(failure.clone())).unwrap_err();
            assert!(!why.contains("fake"), "{why}");
            assert!(why.ends_with('.'), "{why}");
        }
    }

    #[test]
    fn an_account_id_that_is_not_a_number_is_refused() {
        for id in ["", "12a", "../1", "1234567890123456789012345678901234"] {
            assert!(signed_in(&printed(None), |_| Ok(id.into())).is_err(), "{id:?}");
        }
    }

    #[test]
    fn unreadable_helper_output_is_refused_without_quoting_it_or_loading_chat() {
        for bytes in [
            &b"not json fake-sid-AAAAfake01"[..],
            br#"{"cookies":{},"user_agent":"x"}"#,
            br#"{"cookies":{"SID":"fake-sid-AAAAfake01"},"user_agent":""}"#,
            br#"{"cookies":{"SID":"fake-sid-AAAAfake01"}}"#,
        ] {
            let why = signed_in(bytes, |_| panic!("loaded Chat with no session")).unwrap_err();
            assert!(!why.contains("fake"), "{why}");
        }
    }

    #[test]
    fn every_helper_ending_is_a_sentence() {
        for code in [Some(1), Some(3), Some(4), Some(5), Some(64), None] {
            assert!(ended(code).ends_with('.'));
        }
        assert_ne!(ended(Some(1)), ended(Some(3)));
    }

    // One test owns the process-wide flow, so no other test races it.
    #[test]
    fn the_sheet_starts_waits_and_cancels_and_a_stale_worker_changes_nothing() {
        let hub = Arc::new(Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap()));
        assert_eq!(step(&hub, None, Box::new(|_| Ok(Vec::new()))).unwrap(), browser(false));
        // Asked again, the same flow answers.
        assert_eq!(step(&hub, None, Box::new(|_| Ok(Vec::new()))).unwrap(), browser(false));
        let old = current().as_ref().unwrap().clone();
        cancel();
        assert_eq!(
            step(&hub, Some(SignInInput::OpenBrowser), Box::new(|_| Ok(Vec::new()))).unwrap(),
            SignInStep::Failed { reason: "That sign-in is over. Start again.".into() }
        );
        step(&hub, None, Box::new(|_| Ok(Vec::new()))).unwrap();
        let seq = hub.seq();
        let adopted = Arc::new(AtomicBool::new(false));
        let flag = adopted.clone();
        old.finish(Ok("late-session".into()), Box::new(move |_| {
            flag.store(true, Ordering::Release);
            Ok(Vec::new())
        }));
        old.show(SignInStep::Failed { reason: "late".into() });
        assert!(!adopted.load(Ordering::Acquire));
        assert_eq!(hub.seq(), seq, "a cancelled worker published");
        assert_eq!(*old.step(), browser(false));
        cancel();
    }
}
