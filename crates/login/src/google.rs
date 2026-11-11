//! Google account sign-in in an isolated installed Chromium browser, for any Google web app.
//!
//! A [`Target`] names the app: the page the browser opens on, the page that means the app has
//! loaded signed in, and which of the browser's cookies to keep. The browser is an installed
//! Chrome, Edge or Chromium with a fresh private profile, driven over its local debugging
//! connection (the Chrome DevTools Protocol). No existing browser profile is opened or read.
//!
//! Device-bound session credentials are switched off in that browser, because cookies bound to it
//! would stop working once copied out of it. The browser is closed before the cookies are
//! printed, and its profile is deleted, so it can never rotate them behind our back.
//!
//! The helper prints one line, `{"cookies":{...},"user_agent":"...","locale":"..."}`, so the
//! adapter goes on presenting the browser that signed in: its user agent from
//! `Browser.getVersion`, and the language of the app's page (`<html lang>`, or the browser's own
//! language when the page names none). `locale` is left out when the page could not be asked.
//! Cookie values are never logged.

use serde_json::{Map, Value, json};
use std::{
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long the app's page may stay loaded without the cookies it needs.
const NO_COOKIES_AFTER: Duration = Duration::from_secs(30);

/// Which of the browser's cookies a sign-in keeps.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Keep {
    /// Only these names, from `google.com`, `accounts.google.com` or the host of `send_to`.
    Named(&'static [&'static str]),
    /// Every cookie the browser would send with a request to `send_to`, under the browser's own
    /// rules for domain, path, `Secure` and partitioning.
    AllSentTo,
}

/// One Google web app to sign in to.
pub(crate) struct Target {
    /// Where the browser opens: Google's own sign-in page, continuing to the app.
    pub start: &'static str,
    /// True for a page address that means the app is reached, signed in.
    pub done: fn(&str) -> bool,
    /// The app's address the cookies are for.
    pub send_to: &'static str,
    /// Cookies that must be present, with a value, for the sign-in to count.
    pub required: &'static [&'static str],
    pub keep: Keep,
    /// The app's name, in log lines: "Google Messages".
    pub name: &'static str,
    /// The start of the private profile's directory name in the temp directory.
    pub prefix: &'static str,
}

pub(crate) fn run(target: &Target) -> ! {
    match acquire(target) {
        Ok(session) => {
            println!("{session}");
            std::process::exit(0);
        }
        Err((code, why)) => {
            tracing::warn!("tinyclient-login: {why}");
            std::process::exit(code);
        }
    }
}

pub(crate) type Failure = (i32, String);
fn failed(why: &str) -> Failure {
    (crate::LOAD_FAILED, why.to_owned())
}

/// The cookies `target` keeps, from a `Storage.getCookies` list, or `None` while a required one
/// is missing or empty.
pub(crate) fn cookies(target: &Target, cookies: &Value) -> Option<Map<String, Value>> {
    let selected = match target.keep {
        Keep::Named(names) => named(target.send_to, names, cookies)?,
        Keep::AllSentTo => sent_to(target.send_to, cookies)?,
    };
    target
        .required
        .iter()
        .all(|name| selected.get(*name).and_then(Value::as_str).is_some_and(|v| !v.is_empty()))
        .then_some(selected)
}

fn named(send_to: &str, names: &[&str], cookies: &Value) -> Option<Map<String, Value>> {
    let host = Url::parse(send_to)?.host;
    let mut selected = Map::new();
    for cookie in cookies.as_array()? {
        let domain = cookie["domain"].as_str()?.trim_start_matches('.');
        if !(domain == "google.com" || domain == "accounts.google.com" || domain == host) {
            continue;
        }
        let name = cookie["name"].as_str()?;
        let value = cookie["value"].as_str()?;
        if names.contains(&name) && !value.is_empty() {
            selected.insert(name.to_owned(), Value::String(value.to_owned()));
        }
    }
    Some(selected)
}

/// The cookies a request to `url` carries. Of two with one name, the one with the longer path
/// wins, as the browser sends it first (RFC 6265 §5.4).
fn sent_to(url: &str, cookies: &Value) -> Option<Map<String, Value>> {
    let url = Url::parse(url)?;
    let mut chosen: Vec<(&str, &str, usize)> = Vec::new();
    for cookie in cookies.as_array()? {
        let (Some(name), Some(value), Some(domain), path) = (
            cookie["name"].as_str(),
            cookie["value"].as_str(),
            cookie["domain"].as_str(),
            cookie["path"].as_str().unwrap_or("/"),
        ) else {
            continue;
        };
        if name.is_empty()
            || !domain_matches(&url.host, domain)
            || !path_matches(url.path, path)
            || (cookie["secure"].as_bool() == Some(true) && !url.secure)
            || !partition_matches(&url.host, &cookie["partitionKey"])
        {
            continue;
        }
        match chosen.iter_mut().find(|(n, ..)| *n == name) {
            Some(held) if held.2 < path.len() => *held = (name, value, path.len()),
            Some(_) => {}
            None => chosen.push((name, value, path.len())),
        }
    }
    Some(
        chosen
            .into_iter()
            .map(|(name, value, _)| (name.to_owned(), Value::String(value.to_owned())))
            .collect(),
    )
}

/// A cookie whose domain starts with a dot is sent to that domain and every host under it; one
/// without is sent to its own host only (how the DevTools Protocol reports host-only cookies).
fn domain_matches(host: &str, domain: &str) -> bool {
    let domain = domain.to_ascii_lowercase();
    match domain.strip_prefix('.') {
        Some(parent) => host == parent || host.strip_suffix(parent).is_some_and(|sub| sub.ends_with('.')),
        None => host == domain,
    }
}

/// RFC 6265 §5.1.4.
fn path_matches(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie)
            && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/')))
}

/// A partitioned cookie goes only to pages under the top-level site it was set for. The app is
/// opened as the top-level page, so that site is the app's own, `https://<last two labels>`.
fn partition_matches(host: &str, key: &Value) -> bool {
    if key.is_null() {
        return true;
    }
    if key["hasCrossSiteAncestor"].as_bool() == Some(true) {
        return false;
    }
    let site = host.rsplitn(3, '.').take(2).collect::<Vec<_>>();
    let site = format!("https://{}", site.into_iter().rev().collect::<Vec<_>>().join("."));
    // Older Chromes report the key as the bare site string.
    key["topLevelSite"].as_str().or(key.as_str()) == Some(site.as_str())
}

/// The parts of an `https://` address the cookie rules need.
struct Url<'a> {
    secure: bool,
    host: String,
    path: &'a str,
}

impl<'a> Url<'a> {
    fn parse(url: &'a str) -> Option<Url<'a>> {
        let (secure, rest) = match url.split_once("://")? {
            ("https", rest) => (true, rest),
            ("http", rest) => (false, rest),
            _ => return None,
        };
        let rest = rest.split(['?', '#']).next()?;
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, "/"),
        };
        let host = authority.rsplit('@').next()?.split(':').next()?.to_ascii_lowercase();
        (!host.is_empty()).then_some(Url { secure, host, path })
    }
}

/// A language tag as `<html lang>` or `navigator.language` gives it, or `None` for anything
/// that is not one.
fn locale(tag: &str) -> Option<String> {
    let tag = tag.trim();
    (!tag.is_empty()
        && tag.len() <= 35
        && tag.split('-').all(|part| !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric()))
        && tag.as_bytes()[0].is_ascii_alphabetic())
    .then(|| tag.to_owned())
}

fn browser() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    for root in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Some(root) = std::env::var_os(root) {
            for relative in [
                "Google/Chrome/Application/chrome.exe",
                "Microsoft/Edge/Application/msedge.exe",
                "Chromium/Application/chrome.exe",
            ] {
                candidates.push(PathBuf::from(&root).join(relative));
            }
        }
    }
    #[cfg(target_os = "macos")]
    for app in [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "Chromium.app/Contents/MacOS/Chromium",
    ] {
        candidates.push(Path::new("/Applications").join(app));
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join("Applications").join(app));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in [
                "google-chrome",
                "google-chrome-stable",
                "chromium",
                "chromium-browser",
                "microsoft-edge",
                "chrome.exe",
                "msedge.exe",
            ] {
                candidates.push(dir.join(name));
            }
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

struct Browser {
    child: Child,
    profile: PathBuf,
    #[cfg(windows)]
    _job: job::Job,
    cleanup: Option<(Child, std::process::ChildStdin)>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(windows)]
        self._job.terminate();
        // Chrome subprocesses can briefly retain profile files after the main process exits.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some((mut worker, pipe)) = self.cleanup.take() {
            drop(pipe);
            let _ = worker.wait();
        }
    }
}

/// The flag `main.rs` passes to the cleanup watcher this helper starts of itself.
pub(crate) const CLEANUP_FLAG: &str = "--google-browser-cleanup";

fn launch(exe: &Path, target: &Target) -> Result<Browser, Failure> {
    // create_dir (rather than create_dir_all) refuses collisions, including pre-existing links.
    let profile = (0..100)
        .find_map(|counter| {
            let path = std::env::temp_dir().join(format!(
                "{}{}-{}-{counter}",
                target.prefix,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).ok().map(|_| path)
        })
        .ok_or(failed("could not create a private browser profile"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).is_err() {
            let _ = std::fs::remove_dir(&profile);
            return Err(failed("could not protect the private browser profile"));
        }
    }
    let mut command = Command::new(exe);
    command
        .arg(format!("--user-data-dir={}", profile.display()))
        .args([
            "--remote-debugging-port=0",
            "--remote-debugging-address=127.0.0.1",
            "--disable-features=DeviceBoundSessions,EnableBoundSessionCredentials",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-mode",
            "--new-window",
            target.start,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW (browser still shows its GUI).
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_dir_all(&profile);
            return Err(failed("could not start Chrome, Edge or Chromium"));
        }
    };
    #[cfg(windows)]
    let job = match job::Job::attach(&child) {
        Ok(job) => job,
        Err(_) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&profile);
            return Err(failed("could not supervise the sign-in browser"));
        }
    };
    let mut browser = Browser {
        child,
        profile,
        #[cfg(windows)]
        _job: job,
        cleanup: None,
    };
    // A separate process owns no credentials and waits for EOF. OS termination of this helper
    // closes the pipe too, so cancel/daemon shutdown still removes the private profile.
    let mut watcher = Command::new(
        std::env::current_exe()
            .map_err(|_| failed("could not locate the browser cleanup helper"))?,
    );
    watcher
        .arg(CLEANUP_FLAG)
        .arg(browser.child.id().to_string())
        .arg(&browser.profile)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        watcher.creation_flags(0x08000000);
    }
    let mut worker = watcher
        .spawn()
        .map_err(|_| failed("could not start the browser cleanup helper"))?;
    let pipe = worker
        .stdin
        .take()
        .ok_or(failed("could not supervise browser cleanup"))?;
    browser.cleanup = Some((worker, pipe));
    Ok(browser)
}

/// Internal lifetime watcher. Only accepts a direct, non-symlink temporary profile directory
/// whose name starts with one of `prefixes`.
pub(crate) fn cleanup_worker(args: &[String], prefixes: &[&str]) {
    if args.len() != 3 {
        return;
    }
    let Ok(pid) = args[1].parse::<u32>() else {
        return;
    };
    let profile = Path::new(&args[2]);
    if profile.parent() != Some(std::env::temp_dir().as_path())
        || !profile
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| prefixes.iter().any(|prefix| s.starts_with(prefix)))
        || std::fs::symlink_metadata(profile)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
    {
        return;
    }
    use std::io::Read;
    let _ = std::io::stdin().read(&mut [0u8; 1]);
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // Each sign-in browser has its own process group, including its renderer children.
        if pid > 1 && pid <= i32::MAX as u32 {
            kill(-(pid as i32), 9);
        }
    }
    #[cfg(not(unix))]
    let _ = pid; // Windows kill-on-close Job Object owns the browser tree.
    for _ in 0..100 {
        if !profile.exists() || std::fs::remove_dir_all(profile).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub(crate) struct Cdp {
    pub(crate) socket: tungstenite::WebSocket<TcpStream>,
    pub(crate) next: u64,
}
impl Cdp {
    pub(crate) fn command(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        self.send(None, method, params)
    }

    /// A command to one page, through a session `Target.attachToTarget` opened with `flatten`.
    fn command_in(&mut self, session: &str, method: &str, params: Value) -> Result<Value, Failure> {
        self.send(Some(session), method, params)
    }

    fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value, Failure> {
        self.next += 1;
        let mut request = json!({"id":self.next,"method":method,"params":params});
        if let Some(session) = session {
            request["sessionId"] = Value::String(session.to_owned());
        }
        self.socket
            .send(tungstenite::Message::Text(request.to_string().into()))
            .map_err(|_| failed("the sign-in browser disconnected"))?;
        loop {
            let message = self
                .socket
                .read()
                .map_err(|_| failed("the sign-in browser disconnected"))?;
            let tungstenite::Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(text.as_ref())
                .map_err(|_| failed("invalid browser response"))?;
            if value["id"].as_u64() != Some(self.next) {
                continue;
            }
            if value.get("error").is_some() {
                return Err(failed("the sign-in browser refused a debugging command"));
            }
            return Ok(value["result"].clone());
        }
    }

    /// Asks one page whether it has finished loading and which language it is in. `None` when
    /// the page could not be asked (it was navigating away, say).
    fn page(&mut self, target: &str) -> Option<(bool, Option<String>)> {
        let attached = self
            .command("Target.attachToTarget", json!({"targetId": target, "flatten": true}))
            .ok()?;
        let session = attached["sessionId"].as_str()?.to_owned();
        let answer = self.command_in(
            &session,
            "Runtime.evaluate",
            json!({
                "expression": "[document.readyState, document.documentElement.lang || '', navigator.language || '']",
                "returnByValue": true,
            }),
        );
        let _ = self.command("Target.detachFromTarget", json!({"sessionId": session}));
        let value = answer.ok()?;
        let value = value["result"]["value"].as_array()?;
        let ready = value.first()?.as_str()? == "complete";
        let locale = value[1..]
            .iter()
            .filter_map(Value::as_str)
            .find_map(locale);
        Some((ready, locale))
    }
}

fn acquire(target: &Target) -> Result<Value, Failure> {
    let name = target.name;
    let exe = browser().ok_or_else(|| {
        failed(&format!(
            "{name} sign-in requires installed Google Chrome, Microsoft Edge or Chromium"
        ))
    })?;
    let cancelled = || (crate::CLOSED, format!("{name} sign-in was cancelled"));
    let mut browser = launch(&exe, target)?;
    let started = Instant::now();
    let port_file = browser.profile.join("DevToolsActivePort");
    let (port, endpoint) = loop {
        if browser.child.try_wait().ok().flatten().is_some() {
            return Err(cancelled());
        }
        if let Ok(contents) = std::fs::read_to_string(&port_file) {
            let mut lines = contents.lines();
            if let (Some(port), Some(endpoint)) = (
                lines.next().and_then(|s| s.parse::<u16>().ok()),
                lines.next(),
            ) {
                if endpoint.starts_with("/devtools/browser/") {
                    break (port, endpoint.to_owned());
                }
            }
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err(failed(
                "the sign-in browser did not start its local connection",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stream = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(5),
    )
    .map_err(|_| failed("could not connect to the sign-in browser"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| failed("could not configure the browser connection"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| failed("could not configure the browser connection"))?;
    let (socket, _) = tungstenite::client(format!("ws://127.0.0.1:{port}{endpoint}"), stream)
        .map_err(|_| failed("could not open the browser debugging connection"))?;
    let mut cdp = Cdp { socket, next: 0 };
    let version = cdp.command("Browser.getVersion", json!({}))?;
    let user_agent = version["userAgent"]
        .as_str()
        .filter(|ua| !ua.is_empty())
        .ok_or(failed("the browser did not report its user agent"))?
        .to_owned();
    let mut reached = None;
    loop {
        if started.elapsed() > TIMEOUT {
            return Err((crate::CLOSED, format!("{name} sign-in timed out")));
        }
        if browser.child.try_wait().ok().flatten().is_some() {
            return Err(cancelled());
        }
        let targets = cdp.command("Target.getTargets", json!({}))?;
        let pages: Vec<_> = targets["targetInfos"]
            .as_array()
            .ok_or(failed("the browser did not report its open pages"))?
            .iter()
            .filter(|t| t["type"] == "page")
            .collect();
        if pages.is_empty() {
            return Err(cancelled());
        }
        if let Some(page) = pages
            .iter()
            .find(|t| t["url"].as_str().is_some_and(target.done))
        {
            let since = *reached.get_or_insert_with(Instant::now);
            // A page that cannot be asked counts as loaded: the cookies decide.
            let (ready, language) = page["targetId"]
                .as_str()
                .and_then(|id| cdp.page(id))
                .unwrap_or((true, None));
            if ready {
                let result = cdp.command("Storage.getCookies", json!({}))?;
                if let Some(cookies) = cookies(target, &result["cookies"]) {
                    // Close before returning the credentials: this profile must never rotate them.
                    let _ = cdp.command("Browser.close", json!({}));
                    let mut session = json!({"cookies": cookies, "user_agent": user_agent});
                    if let Some(language) = language {
                        session["locale"] = Value::String(language);
                    }
                    return Ok(session);
                }
            }
            if since.elapsed() > NO_COOKIES_AFTER {
                return Err((
                    crate::NO_TOKEN,
                    format!("Google sign-in completed without the cookies required by {name}"),
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(windows)]
mod job {
    use std::{ffi::c_void, os::windows::io::AsRawHandle, process::Child};
    type Handle = *mut c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Basic {
        process_time: i64,
        job_time: i64,
        flags: u32,
        min_working: usize,
        max_working: usize,
        active: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Extended {
        basic: Basic,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process: usize,
        peak_job: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    pub(super) struct Job(Handle);
    impl Job {
        pub(super) fn attach(child: &Child) -> Result<Self, ()> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(());
                }
                let job = Self(handle);
                let mut info = Extended::default();
                info.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                if SetInformationJobObject(
                    handle,
                    9,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<Extended>() as u32,
                ) == 0
                    || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
                {
                    return Err(());
                }
                Ok(job)
            }
        }
        pub(super) fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }
    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CHAT_LIKE: Target = Target {
        start: "https://accounts.example.invalid/",
        done: |_| true,
        send_to: "https://app.example.com/u/0/api/",
        required: &["SID"],
        keep: Keep::AllSentTo,
        name: "Example App",
        prefix: "tinyclient-example-",
    };

    fn cookie(name: &str, domain: &str, path: &str) -> Value {
        json!({"name": name, "value": format!("v-{name}-{domain}-{path}"), "domain": domain, "path": path, "secure": true})
    }

    #[test]
    fn all_sent_to_keeps_what_the_browser_would_send_and_nothing_else() {
        let list = json!([
            cookie("SID", ".example.com", "/"),
            cookie("HOSTONLY", "app.example.com", "/"),
            cookie("UNDER", "app.example.com", "/u/0/"),
            cookie("OTHERPATH", "app.example.com", "/elsewhere"),
            cookie("PREFIXPATH", "app.example.com", "/u/0/apiary"),
            cookie("SIBLING", "mail.example.com", "/"),
            cookie("HOSTONLYPARENT", "example.com", "/"),
            cookie("LOOKALIKE", ".notexample.com", "/"),
            cookie("DEEPER", ".sub.app.example.com", "/"),
        ]);
        let kept = cookies(&CHAT_LIKE, &list).unwrap();
        let mut names: Vec<_> = kept.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["HOSTONLY", "SID", "UNDER"]);
        assert_eq!(kept["SID"], "v-SID-.example.com-/");
    }

    #[test]
    fn of_two_cookies_with_one_name_the_longer_path_wins_whatever_the_order() {
        for order in [[0, 1], [1, 0]] {
            let both = [cookie("COMPASS", "app.example.com", "/"), cookie("COMPASS", "app.example.com", "/u/0/api")];
            let list = json!([cookie("SID", ".example.com", "/"), both[order[0]].clone(), both[order[1]].clone()]);
            assert_eq!(cookies(&CHAT_LIKE, &list).unwrap()["COMPASS"], "v-COMPASS-app.example.com-/u/0/api");
        }
    }

    #[test]
    fn a_secure_cookie_is_not_sent_over_http_and_a_partitioned_one_only_to_its_own_site() {
        let mut plain = CHAT_LIKE;
        plain.send_to = "http://app.example.com/u/0/api/";
        plain.required = &[];
        assert!(cookies(&plain, &json!([cookie("SID", ".example.com", "/")])).unwrap().is_empty());

        let mut ours = cookie("OURS", "app.example.com", "/");
        ours["partitionKey"] = json!({"topLevelSite": "https://example.com", "hasCrossSiteAncestor": false});
        let mut theirs = cookie("THEIRS", "app.example.com", "/");
        theirs["partitionKey"] = json!({"topLevelSite": "https://example.org", "hasCrossSiteAncestor": false});
        let mut framed = cookie("FRAMED", "app.example.com", "/");
        framed["partitionKey"] = json!({"topLevelSite": "https://example.com", "hasCrossSiteAncestor": true});
        let list = json!([cookie("SID", ".example.com", "/"), ours, theirs, framed]);
        let kept = cookies(&CHAT_LIKE, &list).unwrap();
        assert!(kept.contains_key("OURS"));
        assert!(!kept.contains_key("THEIRS") && !kept.contains_key("FRAMED"));
    }

    #[test]
    fn all_sent_to_still_needs_every_required_cookie_with_a_value() {
        assert!(cookies(&CHAT_LIKE, &json!([cookie("HOSTONLY", "app.example.com", "/")])).is_none());
        let mut empty = cookie("SID", ".example.com", "/");
        empty["value"] = json!("");
        assert!(cookies(&CHAT_LIKE, &json!([empty])).is_none());
        assert!(cookies(&CHAT_LIKE, &json!({"not": "a list"})).is_none());
    }

    #[test]
    fn a_locale_is_a_plain_language_tag_or_nothing() {
        assert_eq!(locale("en").as_deref(), Some("en"));
        assert_eq!(locale(" en-GB ").as_deref(), Some("en-GB"));
        assert_eq!(locale("zh-Hant-TW").as_deref(), Some("zh-Hant-TW"));
        for bad in ["", "en_GB", "en-", "1en", "en;q=0.9", "<b>", "abcdefghi"] {
            assert_eq!(locale(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn addresses_split_into_host_and_path() {
        let url = Url::parse("https://Chat.Example.com/u/0/api/?c=1#x").unwrap();
        assert!(url.secure);
        assert_eq!((url.host.as_str(), url.path), ("chat.example.com", "/u/0/api/"));
        assert_eq!(Url::parse("https://chat.example.com").unwrap().path, "/");
        assert!(Url::parse("ftp://chat.example.com/").is_none());
        assert!(path_matches("/u/0/api/", "/u/0"));
        assert!(path_matches("/u/0/api/", "/u/0/"));
        assert!(!path_matches("/u/0/api/", "/u/0/apix"));
        assert!(!path_matches("/u/01", "/u/0"));
    }

    fn serve(answers: impl FnOnce(&mut tungstenite::WebSocket<TcpStream>) + Send + 'static) -> (Cdp, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            answers(&mut socket);
        });
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (socket, _) = tungstenite::client(format!("ws://{address}/"), stream).unwrap();
        (Cdp { socket, next: 0 }, server)
    }

    fn read(socket: &mut tungstenite::WebSocket<TcpStream>) -> Value {
        serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
    }

    fn answer(socket: &mut tungstenite::WebSocket<TcpStream>, value: Value) {
        socket
            .send(tungstenite::Message::Text(value.to_string().into()))
            .unwrap();
    }

    #[test]
    fn cdp_ignores_events_and_correlates_response() {
        let (mut cdp, server) = serve(|socket| {
            let request = read(socket);
            assert_eq!(request["method"], "Browser.getVersion");
            for response in [
                json!({"method":"Target.targetCreated"}),
                json!({"id":99,"result":{}}),
                json!({"id":request["id"],"result":{"userAgent":"test-browser"}}),
            ] {
                answer(socket, response);
            }
        });
        assert_eq!(
            cdp.command("Browser.getVersion", json!({})).unwrap()["userAgent"],
            "test-browser"
        );
        server.join().unwrap();
    }

    #[test]
    fn cdp_errors_do_not_expose_browser_payload() {
        let (mut cdp, server) = serve(|socket| {
            socket.read().unwrap();
            answer(socket, json!({"id":1,"error":{"message":"private-cookie"}}));
        });
        assert!(
            !cdp.command("Storage.getCookies", json!({}))
                .unwrap_err()
                .1
                .contains("private-cookie")
        );
        server.join().unwrap();
    }

    #[test]
    fn a_page_is_asked_through_its_own_session_and_let_go() {
        let (mut cdp, server) = serve(|socket| {
            let attach = read(socket);
            assert_eq!(attach["method"], "Target.attachToTarget");
            assert_eq!(attach["params"], json!({"targetId": "PAGE1", "flatten": true}));
            answer(socket, json!({"id": attach["id"], "result": {"sessionId": "S1"}}));
            let evaluate = read(socket);
            assert_eq!(evaluate["method"], "Runtime.evaluate");
            assert_eq!(evaluate["sessionId"], "S1");
            answer(socket, json!({"id": evaluate["id"], "sessionId": "S1", "result": {"result": {"type": "object", "value": ["complete", "", "en-GB"]}}}));
            let detach = read(socket);
            assert_eq!(detach["method"], "Target.detachFromTarget");
            assert_eq!(detach["params"]["sessionId"], "S1");
            answer(socket, json!({"id": detach["id"], "result": {}}));
        });
        assert_eq!(cdp.page("PAGE1"), Some((true, Some("en-GB".into()))));
        server.join().unwrap();
    }

    #[test]
    fn a_page_still_loading_or_with_a_bad_language_says_so() {
        let (mut cdp, server) = serve(|socket| {
            let attach = read(socket);
            answer(socket, json!({"id": attach["id"], "result": {"sessionId": "S2"}}));
            let evaluate = read(socket);
            answer(socket, json!({"id": evaluate["id"], "result": {"result": {"value": ["loading", "x;y", ""]}}}));
            let detach = read(socket);
            answer(socket, json!({"id": detach["id"], "result": {}}));
        });
        assert_eq!(cdp.page("PAGE2"), Some((false, None)));
        server.join().unwrap();
    }

    #[test]
    fn cleanup_refuses_a_profile_outside_the_temp_directory_or_with_another_name() {
        // Each returns at once, before reading stdin: a refused path is never waited on or removed.
        let outside = std::env::current_dir().unwrap().join("tinyclient-example-1");
        cleanup_worker(&["x".into(), "1".into(), outside.display().to_string()], &["tinyclient-example-"]);
        let stranger = std::env::temp_dir().join("someone-else-1");
        cleanup_worker(&["x".into(), "1".into(), stranger.display().to_string()], &["tinyclient-example-"]);
        cleanup_worker(&["x".into(), "not-a-pid".into(), "y".into()], &["tinyclient-example-"]);
    }

    #[cfg(windows)]
    #[test]
    fn closing_job_terminates_browser_process() {
        use std::os::windows::process::CommandExt;
        let mut child = Command::new("C:\\Windows\\System32\\ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let job = job::Job::attach(&child).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(job);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("closing the job did not terminate the browser process");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
