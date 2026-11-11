//! A Tiny server the owner already runs. Every server joined on this Mac shares this network's
//! one keychain item: a single object until a second server is added, then an array of them.
//! Each account is started from its own object. Sign-in is the sheet's (`signin`), never
//! `tinyclient-login`; it goes through the system browser and the server's OpenID provider. A
//! signed-in account can list members, invite, revoke an invite, change a role, remove a member,
//! and read the audit. It can rename itself and end every one of its sessions. An owner or an
//! admin can make, rename and delete rooms.
//!
//! Each account holds one live socket (`live`): presence, who is in each room's call, and the
//! events that keep the server page current. A room is a voice channel, and joining it takes a
//! seat over that socket. On a server whose audio is up the seat carries audio: chatd's one call
//! runs mediad, which holds the WebRTC stack, and the socket carries its offer and answer.
//! Text channels and direct messages are conversations (`messages`): the shell's own pane
//! draws them.

pub(crate) mod e2ee;
pub(crate) mod live;
pub(crate) mod manage;
mod browser;
mod messages;
mod sealing;
pub mod signin;

/// The lab's sealed-row proof. See `messages::prove_missing_seal`.
pub fn prove_missing_seal() -> Result<(), String> {
    messages::prove_missing_seal()
}

/// The lab's adapter backfill proof.
pub fn prove_tiny_open_backfill() -> Result<(), String> {
    messages::prove_tiny_open_backfill()
}

mod direct_prove;

/// Headless daemon scenario for a newly received DM, including its first message and history.
pub fn prove_tiny_direct_created() -> Result<(), String> {
    direct_prove::run()
}

/// The lab's sealed-preview proof. See `messages::prove_sealed_preview`.
pub fn prove_sealed_preview() -> Result<(), String> {
    messages::prove_sealed_preview()
}

/// The lab's legacy-saved-speakers proof. See `messages::prove_legacy_saved_speakers`.
pub fn prove_legacy_saved_speakers() -> Result<(), String> {
    messages::prove_legacy_saved_speakers()
}

/// The lab's keycap-reaction proof. See `messages::prove_keycap_reaction`.
pub fn prove_keycap_reaction() -> Result<(), String> {
    messages::prove_keycap_reaction()
}

/// The lab's cache-open-without-device proof. See `messages::prove_cache_open_without_device`.
pub fn prove_cache_open_without_device() -> Result<(), String> {
    messages::prove_cache_open_without_device()
}

/// The lab's sealed-cache-preview proof. See `messages::prove_sealed_cache_preview`.
pub fn prove_sealed_cache_preview() -> Result<(), String> {
    messages::prove_sealed_cache_preview()
}

/// The lab's sealed-preview-attachments proof. See `messages::prove_sealed_preview_attachments`.
pub fn prove_sealed_preview_attachments() -> Result<(), String> {
    messages::prove_sealed_preview_attachments()
}

/// The lab's cache-before-enrol proof.
pub fn prove_cache_before_enrol() -> Result<(), String> {
    messages::prove_cache_before_enrol()
}

/// The lab's cache-append-tail proof.
pub fn prove_cache_append_tail() -> Result<(), String> {
    e2ee::prove_cache_append_tail()
}

/// The lab's long-conversation sealed history proof.
pub fn prove_cache_history_limit() -> Result<(), String> {
    e2ee::prove_cache_history_limit()
}

/// The lab's durable receive/cache commit proof.
pub fn prove_opened_history_cache_commit() -> Result<(), String> {
    e2ee::prove_opened_history_cache_commit()
}

/// The lab's reauthentication history proof, using real encrypted device/cache files.
pub fn prove_reauthenticated_history() -> Result<(), String> {
    e2ee::prove_reauthenticated_history()
}

/// The lab's keep-opened-sealed proof. See `messages::prove_keep_opened_sealed`.
pub fn prove_keep_opened_sealed() -> Result<(), String> {
    messages::prove_keep_opened_sealed()
}

/// The lab's refused-list proof. See `messages::prove_refused_list`.
pub fn prove_refused_list() -> Result<(), String> {
    messages::prove_refused_list()
}

/// The lab's empty-list proof. See `messages::prove_empty_list`.
pub fn prove_empty_list() -> Result<(), String> {
    messages::prove_empty_list()
}

/// The lab's first-encrypted-message proof. See `e2ee::prove_first_encrypted_message`.
pub fn prove_first_encrypted_message() -> Result<(), String> {
    e2ee::prove_first_encrypted_message()
}

/// The lab's join-order proof. `call.join` is sent before the room's mediad settings.
pub fn prove_join_before_room() -> Result<(), &'static str> {
    let steps = live::after_offer();
    let join = steps.iter().position(|step| *step == live::AfterOffer::Join);
    let room = steps.iter().position(|step| *step == live::AfterOffer::Room);
    if join.zip(room).is_some_and(|(join, room)| join < room) {
        Ok(())
    } else {
        Err("room settings ran before call.join")
    }
}

use super::{serve_commands, Command, Context, Signed};
use crate::hub::Hub;
use crate::session;
use protocol::{
    join_host, text_or_null, tiny_allowed, tiny_name, tiny_rows, AccountKey, ErrorCode, Key, Network,
    Presence, Response, TinyAudit, TinyCode, TinyCommunity, TinyInvite, TinyMember, TinyRoom,
    TinySeat,
};
use std::sync::Arc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

/// How long one request may take. A redirect is not followed, so this is one host.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Cold DNS/TLS setup on slower computers needs more time during authentication.
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Saved {
    base_url: String,
    token: String,
    user_id: String,
    /// `null` when the provider gave the server none.
    #[serde(default)]
    email: Option<String>,
    display_name: String,
    role: String,
    /// The person was told this server is reached over plain http, off their own network, and
    /// chose to sign in anyway. Absent in a session from before there was a question: such a
    /// session is not used for a server like that, until they sign in again and confirm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plain_http_ok: bool,
    /// The keys of this install's end-to-end encryption device on this server (`e2ee`): kept in
    /// the keychain with the session and nowhere else. Absent until the device is first made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    e2ee: Option<e2ee::Secrets>,
}

struct Me {
    /// The session tests read this. The account is named by the server's host.
    #[cfg_attr(not(test), allow(dead_code))]
    display_name: String,
    email: String,
}

enum Fault {
    Unauthorized,
    Unreachable,
    /// The server asked for a pause. Nothing was checked.
    SlowDown,
    /// The server answered, and the answer was a failure of its own.
    Unavailable,
    BadAnswer,
    /// Words for the sheet, already chosen.
    Words(&'static str),
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Said when a saved session would send its token over plain http to a server off the person's
/// own network and they never agreed to it.
const PLAIN_HTTP_REFUSED: &str = "This server is reached over plain http, off your own network, and you have not agreed to that. Sign in again to choose.";

/// Whether a session may be used: its server is reached over https, or is on this computer or a
/// network of the person's own, or they confirmed plain http at sign-in. Anything else would send
/// the session's token where anyone on the way can read it.
pub(crate) fn plain_http_allowed(base_url: &str, confirmed: bool) -> bool {
    protocol::reach(base_url) != protocol::Reach::Open || confirmed
}

/// `saved`, if it may be used. This is where a session is let start making requests.
fn permitted(saved: Saved) -> Result<Saved, String> {
    if plain_http_allowed(&saved.base_url, saved.plain_http_ok) {
        Ok(saved)
    } else {
        tracing::warn!("chatd: a Tiny session over plain http outside the person's network was not used");
        Err(PLAIN_HTTP_REFUSED.to_owned())
    }
}

pub(crate) fn parse(session: &str) -> Result<Saved, String> {
    let saved: Saved = serde_json::from_str(session)
        .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
    if saved.base_url.is_empty() || saved.token.is_empty() || !safe_id(&saved.user_id) {
        return Err("the Tiny server session is incomplete".to_owned());
    }
    if !matches!(saved.role.as_str(), "owner" | "admin" | "member") {
        return Err("the Tiny server session has an unknown role".to_owned());
    }
    Ok(saved)
}

pub fn supported() -> bool {
    true
}

/// One saved server, or every server in an array. A single object is not re-encoded.
fn saved_rows(session: &str) -> Result<Vec<Saved>, String> {
    let value: Value = serde_json::from_str(session)
        .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
    match value {
        Value::Array(rows) => {
            if rows.is_empty() {
                return Err("the Tiny server session is incomplete".to_owned());
            }
            let mut saved = Vec::with_capacity(rows.len());
            for row in rows {
                let text = serde_json::to_string(&row)
                    .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
                saved.push(parse(&text)?);
            }
            Ok(saved)
        }
        _ => Ok(vec![parse(session)?]),
    }
}

pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    let value: Value = serde_json::from_str(session)
        .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
    // The name is the host. Two servers can share a display name, and the page switches by it.
    if !value.is_array() {
        let saved = parse(session)?;
        return Ok(vec![Signed {
            account: saved.user_id,
            name: join_host(&saved.base_url),
            session: session.to_owned(),
        }]);
    }
    let mut found = Vec::new();
    for saved in saved_rows(session)? {
        if found.iter().any(|signed: &Signed| signed.account == saved.user_id) {
            continue;
        }
        let one = serde_json::to_string(&saved)
            .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
        found.push(Signed {
            account: saved.user_id,
            name: join_host(&saved.base_url),
            session: one,
        });
    }
    if found.is_empty() {
        return Err("the Tiny server session is incomplete".to_owned());
    }
    Ok(found)
}

/// Exact server origins for locally saved accounts, without contacting any server or exposing tokens.
fn local_origins(session: &str) -> Result<Vec<(AccountKey, String)>, String> {
    Ok(saved_rows(session)?.into_iter().map(|saved| (
        AccountKey { network: Network::Tiny, account: saved.user_id }, saved.base_url,
    )).collect())
}

pub fn local_servers() -> Response {
    match session::read(Network::Tiny) {
        session::Stored::Found(session) => match local_origins(&session) {
            Ok(servers) => Response::TinyLocalServers { servers },
            Err(_) => error(ErrorCode::Internal, "The Tiny server session is unreadable.".to_owned()),
        },
        session::Stored::Absent => Response::TinyLocalServers { servers: Vec::new() },
        session::Stored::Unreadable(_) => error(ErrorCode::Internal, "The Tiny server session is unreadable.".to_owned()),
    }
}

/// Signing out of `account` with its encrypted history kept: each of its servers' cache keys moves
/// from the session, about to be forgotten, to a keychain item of its own (`e2ee::keep_history`).
pub fn keep_history(session: &str, account: &str) -> Result<(), String> {
    for saved in saved_rows(session)?.iter().filter(|saved| saved.user_id == account) {
        e2ee::keep_history(saved)?;
    }
    Ok(())
}

/// Signing out of `account` with its encrypted history erased from this device.
pub fn erase_history(account: &str) {
    e2ee::erase_history(account);
}

/// The session with one server removed. `None` only when that was the last one. An account that
/// is not in the blob leaves the original string untouched.
pub fn without(session: &str, account: &str) -> Option<String> {
    let Ok(value) = serde_json::from_str::<Value>(session) else {
        return Some(session.to_owned());
    };
    if !value.is_array() {
        return match parse(session) {
            Ok(saved) if saved.user_id == account => None,
            _ => Some(session.to_owned()),
        };
    }
    let Some(rows) = value.as_array() else {
        return Some(session.to_owned());
    };
    let mut kept = Vec::new();
    let mut removed = false;
    for row in rows {
        let Ok(text) = serde_json::to_string(row) else {
            return Some(session.to_owned());
        };
        match parse(&text) {
            Ok(saved) if saved.user_id == account => removed = true,
            Ok(saved) => kept.push(saved),
            Err(_) => return Some(session.to_owned()),
        }
    }
    if !removed {
        return Some(session.to_owned());
    }
    match kept.len() {
        0 => None,
        1 => serde_json::to_string(&kept[0]).ok(),
        _ => serde_json::to_string(&kept).ok(),
    }
}

/// Drops a server with the same user or the same address, then appends `fresh`. Signing in again
/// to the same account and address keeps this install's encryption keys when `fresh` has none.
/// One server stays a single object; otherwise `fresh` is kept as given.
pub(crate) fn combine(existing: &str, fresh: &str) -> Result<String, String> {
    let mut fresh_saved = parse(fresh)?;
    let mut kept = saved_rows(existing)?;
    let mut fresh_session = fresh.to_owned();
    if fresh_saved.e2ee.is_none() {
        if let Some(keys) = kept.iter()
            .find(|saved| saved.user_id == fresh_saved.user_id && saved.base_url == fresh_saved.base_url)
            .and_then(|saved| saved.e2ee.clone())
        {
            // Keep any future fields in a single fresh session, as the old replacement path did.
            let mut value: Value = serde_json::from_str(fresh)
                .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
            value["e2ee"] = serde_json::to_value(&keys)
                .map_err(|_| "the Tiny server session is unreadable".to_owned())?;
            fresh_session = value.to_string();
            fresh_saved.e2ee = Some(keys);
        }
    }
    kept.retain(|saved| saved.user_id != fresh_saved.user_id && saved.base_url != fresh_saved.base_url);
    if kept.is_empty() {
        return Ok(fresh_session);
    }
    kept.push(fresh_saved);
    serde_json::to_string(&kept).map_err(|_| "the Tiny server session is unreadable".to_owned())
}

/// The session with one server's role replaced, in the shape it was stored. `None` when that
/// server is not in it or already has the role.
pub(crate) fn with_role(session: &str, user_id: &str, role: &str) -> Option<String> {
    let value: Value = serde_json::from_str(session).ok()?;
    let mut rows = saved_rows(session).ok()?;
    let saved = rows.iter_mut().find(|saved| saved.user_id == user_id && saved.role != role)?;
    saved.role = role.to_owned();
    if value.is_array() {
        serde_json::to_string(&rows).ok()
    } else {
        serde_json::to_string(&rows[0]).ok()
    }
}

fn saved_for(session: &str, user_id: &str) -> Result<Saved, String> {
    saved_rows(session)?
        .into_iter()
        .find(|saved| saved.user_id == user_id)
        .ok_or_else(|| "the Tiny server session is for another account".to_owned())
}

fn agent() -> ureq::Agent {
    agent_with_timeout(TIMEOUT)
}

fn agent_with_timeout(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(crate::tls::config())
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("tinyclient")
        .build()
        .into()
}

/// One request. A 3xx is a failure: a sign-in code and the bearer stay on the host that was asked.
fn call(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Result<(u16, Value), Fault> {
    call_with_timeout(method, url, token, body, TIMEOUT)
}

fn call_with_timeout(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
    timeout: Duration,
) -> Result<(u16, Value), Fault> {
    let agent = agent_with_timeout(timeout);
    let bearer = token.map(|token| format!("Bearer {token}"));
    let sent = match method {
        "GET" => {
            let mut request = agent.get(url);
            if let Some(bearer) = bearer.as_deref() {
                request = request.header("Authorization", bearer);
            }
            request.call()
        }
        "DELETE" => {
            let mut request = agent.delete(url);
            if let Some(bearer) = bearer.as_deref() {
                request = request.header("Authorization", bearer);
            }
            match body {
                Some(body) => request.force_send_body().send_json(body),
                None => request.call(),
            }
        }
        "POST" => {
            let mut request = agent.post(url);
            if let Some(bearer) = bearer.as_deref() {
                request = request.header("Authorization", bearer);
            }
            match body {
                Some(body) => request.send_json(body),
                None => request.send_empty(),
            }
        }
        "PATCH" => {
            let mut request = agent.patch(url);
            if let Some(bearer) = bearer.as_deref() {
                request = request.header("Authorization", bearer);
            }
            match body {
                Some(body) => request.send_json(body),
                None => request.send_empty(),
            }
        }
        "PUT" => {
            let mut request = agent.put(url);
            if let Some(bearer) = bearer.as_deref() {
                request = request.header("Authorization", bearer);
            }
            match body {
                Some(body) => request.send_json(body),
                None => request.send_empty(),
            }
        }
        _ => return Err(Fault::Unreachable),
    };
    let mut response = sent.map_err(|_| Fault::Unreachable)?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(Fault::Unreachable);
    }
    if status == 204 {
        return Ok((status, Value::Null));
    }
    // The body is not logged: a 200 may hold the bearer.
    let parsed = response.body_mut().read_json().unwrap_or(Value::Null);
    Ok((status, parsed))
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

/// The provider's name, from `GET /v1/auth/config`. A server that does not sign in through a
/// provider (a tinyserver from before it did) is told apart from one that cannot be reached.
fn auth_config(base: &str) -> Result<String, Fault> {
    let (status, body) = call_with_timeout("GET", &endpoint(base, "/v1/auth/config"), None, None, AUTH_TIMEOUT)?;
    match status {
        200 => {
            let answer: ConfigAnswer = serde_json::from_value(body).map_err(|_| Fault::BadAnswer)?;
            if !answer.methods.iter().any(|method| method == "oidc") {
                return Err(Fault::Words(NO_BROWSER));
            }
            Ok(answer.provider_name.trim().chars().take(60).collect())
        }
        404 | 405 => Err(Fault::Words(NO_BROWSER)),
        429 => Err(Fault::SlowDown),
        500..=599 => Err(Fault::Unavailable),
        _ => Err(Fault::Unreachable),
    }
}

/// Where to send the browser: `POST /v1/auth/start`. Only the challenge goes; the verifier stays
/// here until the code comes back. The invite is the bare token, never the pasted code.
fn auth_start(base: &str, redirect_uri: &str, challenge: &str, state: &str, invite: Option<&str>) -> Result<String, Fault> {
    let mut body = serde_json::json!({
        "redirect_uri": redirect_uri,
        "code_challenge": challenge,
        "code_challenge_method": "S256",
        "state": state,
    });
    if let Some(invite) = invite {
        body["invite"] = Value::String(invite.to_owned());
    }
    let (status, body) = call_with_timeout("POST", &endpoint(base, "/v1/auth/start"), None, Some(body), AUTH_TIMEOUT)?;
    match status {
        200 => body
            .get("authorize_url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(Fault::BadAnswer),
        _ if banned(&body) => Err(Fault::Words(BANNED)),
        400 => Err(Fault::Words(CHECK)),
        429 => Err(Fault::SlowDown),
        500..=599 => Err(Fault::Unavailable),
        _ => Err(Fault::Unreachable),
    }
}

/// A server with bans refuses a banned person's invite, provider groups and sign-in alike.
fn banned(body: &Value) -> bool {
    body.get("error").and_then(Value::as_str) == Some("banned")
}

/// The one-time code the browser brought back, and the verifier it was made for, for a session:
/// `POST /v1/auth/token`. The same answer, and the same saved session, as a password once gave.
fn auth_token(base: &str, code: &str, verifier: &str) -> Result<Saved, Fault> {
    let (status, body) = call_with_timeout(
        "POST",
        &endpoint(base, "/v1/auth/token"),
        None,
        Some(serde_json::json!({ "code": code, "code_verifier": verifier })),
        AUTH_TIMEOUT,
    )?;
    match status {
        200 => saved_from(base, body),
        _ if banned(&body) => Err(Fault::Words(BANNED)),
        400 | 401 if body.get("error").and_then(Value::as_str) == Some("invalid_grant") => Err(Fault::Words(RAN_OUT)),
        400 | 401 => Err(Fault::Words("The server rejected this sign-in. Open the sign-in page again to try again.")),
        429 => Err(Fault::SlowDown),
        500..=599 => Err(Fault::Unavailable),
        _ => Err(Fault::Unreachable),
    }
}

fn saved_from(base: &str, body: Value) -> Result<Saved, Fault> {
    let answer: SessionAnswer = serde_json::from_value(body).map_err(|_| Fault::BadAnswer)?;
    if answer.token.is_empty()
        || !safe_id(&answer.user_id)
        || !matches!(answer.role.as_str(), "owner" | "admin" | "member")
    {
        return Err(Fault::BadAnswer);
    }
    Ok(Saved {
        base_url: base.to_owned(),
        token: answer.token,
        user_id: answer.user_id,
        email: answer.email.filter(|email| !email.is_empty()),
        display_name: answer.display_name,
        role: answer.role,
        // Set by the sign-in, which is the one that asked.
        plain_http_ok: false,
        e2ee: None,
    })
}

#[derive(Deserialize)]
struct ConfigAnswer {
    #[serde(default)]
    methods: Vec<String>,
    #[serde(default)]
    provider_name: String,
}

#[derive(Deserialize)]
struct SessionAnswer {
    token: String,
    user_id: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, deserialize_with = "text_or_null")]
    display_name: String,
    role: String,
}

#[derive(Deserialize, Default)]
struct MeAnswer {
    #[serde(default, deserialize_with = "text_or_null")]
    display_name: String,
    #[serde(default, deserialize_with = "text_or_null")]
    email: String,
}

fn get_me(saved: &Saved) -> Result<Me, Fault> {
    let (status, body) = call(
        "GET",
        &endpoint(&saved.base_url, "/v1/me"),
        Some(&saved.token),
        None,
    )?;
    if status == 401 {
        return Err(Fault::Unauthorized);
    }
    if status != 200 {
        return Err(Fault::Unreachable);
    }
    let answer: MeAnswer = serde_json::from_value(body).unwrap_or_default();
    Ok(Me {
        display_name: answer.display_name,
        email: answer.email,
    })
}

fn delete_session(saved: &Saved) {
    let _ = call(
        "DELETE",
        &endpoint(&saved.base_url, "/v1/session"),
        Some(&saved.token),
        None,
    );
}

const CHECK: &str = "That didn't work. Check it and try again.";
const UNREADABLE: &str = "The server's answer could not be read.";
const UNREACHABLE: &str = "Couldn't reach that server. Check the address and your connection.";
const SIGNED_OUT: &str = "Tiny server signed you out.";
const NO_BROWSER: &str = "This server doesn't sign in through a browser yet. Ask its owner to update tinyserver.";
const RAN_OUT: &str = "The server no longer accepts this sign-in code. Open the sign-in page again to try again.";
const BANNED: &str = "You're banned from this server.";
const NAME_SIZE: &str = "A name is 1 to 80 characters.";
const ROOM_NAME_SIZE: &str = "A room name is 1 to 80 characters.";
const NOT_YOURS: &str = "You can't do that.";
pub(crate) const HIERARCHY: &str = "You can only do that to people whose roles are below yours.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    Member,
    Invite,
    Room,
    Role,
    Category,
    Ban,
    Plain,
}

fn error(code: ErrorCode, detail: impl ToString) -> Response {
    Response::Error {
        code,
        detail: detail.to_string(),
    }
}

fn refused(detail: &str) -> Response {
    error(ErrorCode::Refused, detail)
}

/// A file upload's refusal. Picture uploads keep [`explain`]'s picture sentences.
fn explain_media(status: u16, body: &Value) -> &'static str {
    let code = body.get("error").and_then(Value::as_str).unwrap_or("");
    match (status, code) {
        (413, "too_large") => "That file is too big for this server.",
        (415, "unsupported_media") => "That file isn't a kind this server takes.",
        _ => explain(status, body, Missing::Plain),
    }
}

fn explain(status: u16, body: &Value, missing: Missing) -> &'static str {
    let code = body.get("error").and_then(Value::as_str).unwrap_or("");
    match (status, code) {
        (401, _) => SIGNED_OUT,
        (403, "blocked") => "Tiny blocked that file",
        (503, "unavailable") => "Tiny couldn't scan that file",
        (_, "hierarchy") => HIERARCHY,
        (_, "default_role") => "@everyone can't be deleted or moved.",
        (_, "room_full") => "That room is full.",
        (_, "banned") => BANNED,
        (_, "timed_out") => "You're timed out on this server for now.",
        (_, "too_large") => "That picture is too big. The most is 256 KB.",
        (_, "unsupported_media") => "That picture isn't a PNG, JPEG or WebP.",
        (403, _) => "You can't do that.",
        (409, "last_owner") => "This server needs an owner. Make someone else the owner first.",
        (409, "already_member") => "That person is already on this server.",
        (404, _) if missing == Missing::Member => "That person is no longer on this server.",
        (404, _) if missing == Missing::Invite => "That invite is gone or was already used.",
        (404, _) if missing == Missing::Room => "That room is gone.",
        (404, _) if missing == Missing::Role => "That role is gone.",
        (404, _) if missing == Missing::Category => "That category is gone.",
        (404, _) if missing == Missing::Ban => "That person isn't banned.",
        (400, _) => CHECK,
        (429, _) => "Too many tries. Wait a minute, then try again.",
        (500..=599, _) => "The server had a problem. Try again in a moment.",
        _ => UNREACHABLE,
    }
}

/// The signed-in session for `account`, or a refusal. Nothing is asked of the server here.
fn open(account: &AccountKey) -> Result<Saved, Response> {
    if account.network != Network::Tiny {
        return Err(refused("You can't do that."));
    }
    let session = match session::read(Network::Tiny) {
        session::Stored::Found(session) => session,
        session::Stored::Absent => return Err(refused("You can't do that.")),
        session::Stored::Unreadable(why) => {
            return Err(error(
                ErrorCode::Internal,
                format!("The session could not be read from {}: {why}", session::STORE),
            ));
        }
    };
    match saved_for(&session, &account.account).and_then(permitted) {
        Ok(saved) => Ok(saved),
        Err(why) if why == PLAIN_HTTP_REFUSED => Err(refused(PLAIN_HTTP_REFUSED)),
        Err(_) => Err(refused("You can't do that.")),
    }
}

fn asked(method: &str, saved: &Saved, path: &str, body: Option<Value>) -> Result<(u16, Value), &'static str> {
    match call(method, &endpoint(&saved.base_url, path), Some(&saved.token), body) {
        Ok(answer) => Ok(answer),
        Err(_) => Err(UNREACHABLE),
    }
}

enum Listed<T> {
    Rows(T),
    /// A 403: the caller may not see this list. The load still succeeds.
    Empty,
    Failed(&'static str),
}

fn listed<T>(saved: &Saved, path: &str, parse: impl FnOnce(Value) -> Result<T, ()>) -> Listed<T> {
    match asked("GET", saved, path, None) {
        Err(detail) => Listed::Failed(detail),
        Ok((403, _)) => Listed::Empty,
        Ok((200, body)) => match parse(body) {
            Ok(rows) => Listed::Rows(rows),
            Err(()) => Listed::Failed(UNREADABLE),
        },
        Ok((status, body)) => Listed::Failed(explain(status, &body, Missing::Plain)),
    }
}

/// The rows of one list the server sent. A row that cannot be read is left out and noted, so
/// one odd row (an invite the server made itself, a field from a newer server) never empties
/// the page. Not a list at all is unreadable.
pub(crate) fn rows<T: serde::de::DeserializeOwned>(body: Value, what: &str) -> Result<Vec<T>, ()> {
    let (rows, skipped) = tiny_rows(body).ok_or(())?;
    if skipped > 0 {
        tracing::warn!("chatd: Tiny server: left out {skipped} {what} that could not be read");
    }
    Ok(rows)
}

fn members_of(saved: &Saved) -> Result<Vec<TinyMember>, &'static str> {
    match asked("GET", saved, "/v1/members", None) {
        Err(detail) => Err(detail),
        Ok((200, body)) => rows(body, "members").map_err(|()| UNREADABLE),
        Ok((status, body)) => Err(explain(status, &body, Missing::Plain)),
    }
}

/// A server older than rooms answers 404: it has none. A 403 is a refusal, not an empty list:
/// treating it as empty makes replace_tree delete every stored voice room.
fn rooms_of(saved: &Saved) -> Listed<Vec<TinyRoom>> {
    match asked("GET", saved, "/v1/rooms", None) {
        Err(detail) => Listed::Failed(detail),
        Ok((404, _)) => Listed::Empty,
        Ok((403, body)) => Listed::Failed(explain(403, &body, Missing::Plain)),
        // Who sits in each call comes from the live socket, never from this list.
        Ok((200, body)) => match rows::<TinyRoom>(body, "rooms") {
            Ok(rooms) => Listed::Rows(rooms.into_iter().map(|room| TinyRoom { participants: Vec::new(), ..room }).collect()),
            Err(()) => Listed::Failed(UNREADABLE),
        },
        Ok((status, body)) => Listed::Failed(explain(status, &body, Missing::Plain)),
    }
}

fn invites_of(saved: &Saved) -> Listed<Vec<TinyInvite>> {
    listed(saved, "/v1/invites", |body| rows(body, "invites"))
}

#[derive(Deserialize)]
struct AuditWire {
    id: i64,
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default, deserialize_with = "text_or_null")]
    action: String,
    #[serde(default, deserialize_with = "text_or_null")]
    subject: String,
    #[serde(default)]
    detail: Option<Value>,
    #[serde(default, deserialize_with = "text_or_null")]
    created_at: String,
    #[serde(default, deserialize_with = "text_or_null")]
    actor_name: String,
    #[serde(default)]
    subject_user_id: Option<String>,
    #[serde(default, deserialize_with = "text_or_null")]
    subject_name: String,
    #[serde(default, deserialize_with = "text_or_null")]
    reason: String,
}

fn detail_text(detail: Option<Value>) -> String {
    match detail {
        None | Some(Value::Null) => String::new(),
        Some(value) => serde_json::to_string(&value).unwrap_or_default(),
    }
}

/// Audit rows, each detail object kept as its JSON text.
fn audit_rows(body: Value) -> Result<Vec<TinyAudit>, ()> {
    let read: Vec<AuditWire> = rows(body, "audit rows")?;
    Ok(read
        .into_iter()
        .map(|row| TinyAudit {
            id: row.id,
            actor_id: row.actor_id,
            action: row.action,
            subject: row.subject,
            detail: detail_text(row.detail),
            created_at: row.created_at,
            actor_name: row.actor_name,
            subject_user_id: row.subject_user_id,
            subject_name: row.subject_name,
            reason: row.reason,
        })
        .collect())
}

fn audit_of(saved: &Saved) -> Listed<Vec<TinyAudit>> {
    listed(saved, "/v1/audit?limit=50", audit_rows)
}

/// The page: members, invites and the audit over REST, then the rooms with who is in each
/// call and who is online, as the live socket last told the hub.
pub(crate) fn community(hub: &Hub, account: AccountKey) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    let mut members = match members_of(&saved) {
        Ok(members) => members,
        Err(detail) => return refused(detail),
    };
    manage::remember_avatars(&saved, &account, &mut members);
    // What the server can do and what this account may, read afresh with each load. An older
    // server has no features and no access; the saved legacy role then decides, as it did.
    let known = manage::learn(&saved);
    let may = |id| tiny_allowed(known.access.as_ref(), &saved.role, id);
    // A 403 on invites or the audit is an empty list. Any other failure fails the load.
    let invites = if may("community.invites.read") {
        match invites_of(&saved) {
            Listed::Rows(rows) => rows,
            Listed::Empty => Vec::new(),
            Listed::Failed(detail) => return refused(detail),
        }
    } else {
        Vec::new()
    };
    let audit = if may("community.audit.read") {
        match audit_of(&saved) {
            Listed::Rows(rows) => rows,
            Listed::Empty => Vec::new(),
            Listed::Failed(detail) => return refused(detail),
        }
    } else {
        Vec::new()
    };
    let mut rooms = match rooms_of(&saved) {
        Listed::Rows(rows) => rows,
        Listed::Empty => Vec::new(),
        Listed::Failed(detail) => return refused(detail),
    };
    manage::remember(&saved, |kept| kept.rooms = rooms.clone());
    // A call in one of these rooms follows a change to its bitrate or push-to-talk.
    if let Some(call) = hub.calls.describe().0.filter(|call| call.conversation.account() == account) {
        if rooms.iter().any(|room| room.id == call.conversation.id) {
            let (kbps, push_to_talk) = manage::room_audio(&saved, &call.conversation.id);
            hub.calls.tiny_room(hub, &call.conversation, kbps, push_to_talk);
        }
    }
    // Who sits where is the hub's, as the live socket put it; what the server says of each seat
    // beyond mute and deafen is kept beside it.
    for room in &mut rooms {
        if let Some(inside) = hub.occupants(&Key::new(&account, &room.id)) {
            let flagged = known.seats.get(&room.id);
            room.participants = inside
                .people
                .into_iter()
                .map(|occupant| {
                    let flags = flagged.and_then(|seats| seats.iter().find(|seat| seat.user_id == occupant.person.id)).cloned().unwrap_or_default();
                    TinySeat {
                        user_id: occupant.person.id,
                        muted: occupant.muted,
                        deafened: occupant.deafened,
                        speaking: occupant.speaking,
                        server_muted: flags.server_muted,
                        server_deafened: flags.server_deafened,
                        suppressed: flags.suppressed,
                        priority: flags.priority,
                        camera: flags.camera,
                        sharing: flags.sharing,
                    }
                })
                .collect();
        }
    }
    let extras = if known.capabilities.features.is_empty() { None } else { Some(manage::extras(&saved, &account, &known)) };
    let online = members
        .iter()
        .filter(|member| hub.presence(&Key::new(&account, &member.user_id)) == Presence::Online)
        .map(|member| member.user_id.clone())
        .collect();
    let media = media_of(&saved.base_url);
    // The provider's name is asked once per server and kept: it changes only with the server's
    // own setup.
    let provider = match known.provider.clone() {
        Some(provider) => provider,
        None => {
            let provider = auth_config(&saved.base_url).unwrap_or_default();
            manage::remember(&saved, |kept| kept.provider = Some(provider.clone()));
            provider
        }
    };
    let (server, roles, categories, bans) = match extras {
        Some(extras) => (extras.server, extras.roles, extras.categories, extras.bans),
        None => (None, Vec::new(), Vec::new(), Vec::new()),
    };
    // "New device added", from what this device knows: no request.
    let new_devices = e2ee::added(&saved);
    Response::TinyCommunity {
        community: TinyCommunity {
            role: saved.role,
            members,
            invites,
            audit,
            origin: saved.base_url,
            rooms,
            online,
            media,
            capabilities: known.capabilities,
            access: known.access,
            me: saved.user_id,
            server,
            roles,
            categories,
            bans,
            provider,
            new_devices,
        },
    }
}

/// What `/health` says of the server's audio: `off`, `up` or `down`. Empty when it did not say,
/// as an older server does not. A 503 still says it.
pub(crate) fn media_of(base: &str) -> String {
    match call("GET", &endpoint(base, "/health"), None, None) {
        Ok((_, body)) => body.get("media").and_then(Value::as_str).filter(|media| matches!(*media, "off" | "up" | "down")).unwrap_or("").to_owned(),
        Err(_) => String::new(),
    }
}

/// The signed-in session, when it may do `id`: by its permissions on a server with roles, as
/// last read, else by its saved role. Nothing is asked of the server here.
pub(crate) fn may(account: &AccountKey, id: &str) -> Result<Saved, Response> {
    let saved = open(account)?;
    if !tiny_allowed(manage::known(&saved).access.as_ref(), &saved.role, id) {
        return Err(refused(NOT_YOURS));
    }
    Ok(saved)
}

pub(crate) fn create_room(account: AccountKey, name: String) -> Response {
    let saved = match may(&account, "community.rooms.create") {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    let Some(name) = tiny_name(&name) else {
        return refused(ROOM_NAME_SIZE);
    };
    match asked("POST", &saved, "/v1/rooms", Some(serde_json::json!({ "name": name }))) {
        Err(detail) => refused(detail),
        Ok((201, _)) => Response::Ok,
        Ok((400, _)) => refused(ROOM_NAME_SIZE),
        Ok((status, body)) => refused(explain(status, &body, Missing::Room)),
    }
}

pub(crate) fn rename_room(account: AccountKey, room_id: String, name: String) -> Response {
    let saved = match may(&account, "community.rooms.rename") {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if !safe_id(&room_id) {
        return refused(CHECK);
    }
    let Some(name) = tiny_name(&name) else {
        return refused(ROOM_NAME_SIZE);
    };
    let path = format!("/v1/rooms/{room_id}");
    match asked("PATCH", &saved, &path, Some(serde_json::json!({ "name": name }))) {
        Err(detail) => refused(detail),
        Ok((200, _)) => Response::Ok,
        Ok((400, _)) => refused(ROOM_NAME_SIZE),
        Ok((status, body)) => refused(explain(status, &body, Missing::Room)),
    }
}

/// Anyone in the room's call leaves it; the server says so over the live socket.
pub(crate) fn delete_room(account: AccountKey, room_id: String) -> Response {
    let saved = match may(&account, "community.rooms.delete") {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if !safe_id(&room_id) {
        return refused(CHECK);
    }
    let path = format!("/v1/rooms/{room_id}");
    match asked("DELETE", &saved, &path, None) {
        Err(detail) => refused(detail),
        Ok((204, _)) => Response::Ok,
        Ok((status, body)) => refused(explain(status, &body, Missing::Room)),
    }
}

/// A call request's account and ids, checked before it reaches the live socket. Kicking is for
/// an owner or an admin; the server checks it again.
pub(crate) fn call_allowed(account: &AccountKey, id: &str, ids: &[&str]) -> Result<(), Response> {
    may(account, id)?;
    if ids.iter().any(|id| !safe_id(id)) {
        return Err(refused(CHECK));
    }
    Ok(())
}

pub(crate) fn invite(account: AccountKey, role: String) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if role != "admin" && role != "member" {
        return refused(CHECK);
    }
    match asked(
        "POST",
        &saved,
        "/v1/invites",
        Some(serde_json::json!({ "role": role })),
    ) {
        Err(detail) => refused(detail),
        Ok((201, body)) => match serde_json::from_value::<TinyCode>(body) {
            Ok(mut code) => {
                // The server's token stays raw. The origin is what the other tinyclient unpacks.
                code.origin = saved.base_url;
                Response::TinyCode { code }
            }
            Err(_) => refused(UNREADABLE),
        },
        Ok((status, body)) => refused(explain(status, &body, Missing::Plain)),
    }
}

pub(crate) fn set_role(account: AccountKey, user_id: String, role: String) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if !safe_id(&user_id) || !matches!(role.as_str(), "owner" | "admin" | "member") {
        return refused(CHECK);
    }
    let path = format!("/v1/members/{user_id}");
    match asked(
        "PATCH",
        &saved,
        &path,
        Some(serde_json::json!({ "role": role })),
    ) {
        Err(detail) => refused(detail),
        Ok((200, body)) => match body.get("role").and_then(Value::as_str) {
            Some(role) if matches!(role, "owner" | "admin" | "member") => Response::Ok,
            _ => refused(UNREADABLE),
        },
        Ok((status, body)) => refused(explain(status, &body, Missing::Member)),
    }
}

pub(crate) fn remove(account: AccountKey, user_id: String) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if !safe_id(&user_id) {
        return refused(CHECK);
    }
    let path = format!("/v1/members/{user_id}");
    match asked("DELETE", &saved, &path, None) {
        Err(detail) => refused(detail),
        Ok((204, _)) => Response::Ok,
        Ok((status, body)) => refused(explain(status, &body, Missing::Member)),
    }
}

pub(crate) fn revoke(account: AccountKey, invite_id: String) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    if !tiny_allowed(manage::known(&saved).access.as_ref(), &saved.role, "community.invites.revoke") {
        return refused("You can't do that.");
    }
    if !safe_id(&invite_id) {
        return refused(CHECK);
    }
    let path = format!("/v1/invites/{invite_id}");
    match asked("DELETE", &saved, &path, None) {
        Err(detail) => refused(detail),
        Ok((204, _)) => Response::Ok,
        Ok((status, body)) => refused(explain(status, &body, Missing::Invite)),
    }
}

/// The display name others on the server see. The account itself stays named by its host.
pub(crate) fn rename(account: AccountKey, display_name: String) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(error) => return error,
    };
    let Some(name) = tiny_name(&display_name) else {
        return refused(NAME_SIZE);
    };
    match asked(
        "PATCH",
        &saved,
        "/v1/me",
        Some(serde_json::json!({ "display_name": name })),
    ) {
        Err(detail) => refused(detail),
        Ok((200, body)) => match serde_json::from_value::<MeAnswer>(body) {
            Ok(me) if !me.display_name.is_empty() => Response::Ok,
            _ => refused(UNREADABLE),
        },
        Ok((400, _)) => refused(NAME_SIZE),
        Ok((status, body)) => refused(explain(status, &body, Missing::Plain)),
    }
}

/// Ends every session of this account on the server. A 401 is already the same thing: the
/// caller forgets the session either way.
/// `Request::TinyE2ee`: this account's encryption device, its people and their safety numbers.
/// `told` is called when a device link moves on by itself.
pub(crate) fn e2ee_ask(account: AccountKey, ask: protocol::E2eeAsk, told: Arc<dyn Fn() + Send + Sync>) -> Response {
    let saved = match open(&account) {
        Ok(saved) => saved,
        Err(answer) => return answer,
    };
    // Only the asks that show people need their names: a link's steps are asked often.
    let names: std::collections::HashMap<String, String> = match ask {
        protocol::E2eeAsk::Status | protocol::E2eeAsk::Person { .. } => members_of(&saved).map(|members| members.into_iter().map(|member| (member.user_id, member.display_name)).collect()).unwrap_or_default(),
        _ => std::collections::HashMap::new(),
    };
    e2ee::answer(&saved, ask, &names, told)
}

pub(crate) fn end_sessions(account: &AccountKey) -> Result<(), Response> {
    let saved = open(account)?;
    match asked("DELETE", &saved, "/v1/sessions", None) {
        Err(detail) => Err(refused(detail)),
        Ok((204, _)) | Ok((401, _)) => Ok(()),
        Ok((status, body)) => Err(refused(explain(status, &body, Missing::Plain))),
    }
}

pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    start_with(ctx, session, inbox, live::SERVER)
}

pub(crate) fn start_with(ctx: Context, session: &str, inbox: Receiver<Command>, timing: live::Timing) -> Result<(), String> {
    let saved = permitted(parse(session)?)?;
    if saved.user_id != ctx.account.account {
        return Err("the Tiny server session is for another account".to_owned());
    }
    let live = Arc::new(live::Live::new().map_err(|err| err.to_string())?);
    let (socket, socket_ctx, socket_live) = (saved.clone(), ctx.clone(), live.clone());
    std::thread::Builder::new()
        .name("tiny-live".into())
        .spawn(move || live::keep_live(&socket_ctx, &socket, &socket_live, &timing))
        .map_err(|err| err.to_string())?;
    std::thread::Builder::new()
        .name("tiny-commands".into())
        .spawn(move || {
            // This install as an encryption device of the person, before any conversation is read:
            // made, registered, key packages up. Never stops the account.
            e2ee::begin(&saved, ctx.commands.clone());
            messages::refresh(&ctx, &saved);
            serve_inbox(&ctx, &saved, &live, inbox);
            // The socket thread sleeps on the socket; this is how it hears the adapter stopped.
            live.wake();
        })
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// One read. A timeout is not the end of the request: the body can arrive in a later packet.
fn read_some(stream: &mut std::net::TcpStream, got: &mut Vec<u8>, deadline: Instant) -> bool {
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        match std::io::Read::read(stream, &mut buf) {
            Ok(0) => return false,
            Err(err)
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                continue
            }
            Err(_) => return false,
            Ok(read) => {
                got.extend_from_slice(&buf[..read]);
                return true;
            }
        }
    }
    false
}

/// A JSON response for the in-process fake tinyserver (unit tests and lab proves).
pub(crate) fn http(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Bind a one-shot HTTP listener for the in-process fake tinyserver (unit tests and lab proves).
pub(crate) fn serve(handler: impl Fn(&str) -> Vec<u8> + Send + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        // Long enough for a test that waits its turn for the session lock.
        let deadline = Instant::now() + Duration::from_secs(30);
        listener.set_nonblocking(true).expect("nonblocking");
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
                    let mut got = Vec::new();
                    let header_end = loop {
                        if let Some(at) = got.windows(4).position(|window| window == b"\r\n\r\n") {
                            break Some(at + 4);
                        }
                        if !read_some(&mut stream, &mut got, deadline) {
                            break None;
                        }
                    };
                    if let Some(header_end) = header_end {
                        let head = String::from_utf8_lossy(&got[..header_end]);
                        let length = head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        });
                        if let Some(length) = length {
                            while got.len() < header_end + length && read_some(&mut stream, &mut got, deadline) {}
                        }
                    }
                    let request = String::from_utf8_lossy(&got).into_owned();
                    let _ = std::io::Write::write_all(&mut stream, &handler(&request));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// The account's commands, until it stops. A conversation opened (`Backfill`) or warmed reads
/// its newest page from the server, as every other command that reads one does.
fn serve_inbox(ctx: &Context, saved: &Saved, live: &live::Live, inbox: Receiver<Command>) {
    serve_commands(
        ctx,
        inbox,
        Duration::from_millis(200),
        |id| messages::serve(ctx, saved, live, Command::Backfill(id.to_owned())),
        |command| match command {
            Command::Tiny(ask) => live.ask(ask),
            // A direct call's join is a ring, or an accept when one is already ringing in.
            // Media starts only once the server says the ring was accepted.
            Command::CallJoin(id) => {
                let key = ctx.key(&id);
                let (call, _) = ctx.hub.calls.describe();
                let incoming = call.as_ref().is_some_and(|call| {
                    call.conversation == key
                        && matches!(call.state, protocol::CallState::RingingIn { .. })
                }) || ctx.hub.calls.aside().is_some_and(|call| {
                    call.conversation == key
                        && matches!(call.state, protocol::CallState::RingingIn { .. })
                });
                let (reply, _) = std::sync::mpsc::channel();
                if incoming {
                    live.ask(live::Ask::Accept {
                        direct_id: id,
                        reply,
                    });
                } else {
                    live.ask(live::Ask::Ring {
                        direct_id: id,
                        attempt: None,
                        reply,
                    });
                }
            }
            // chatd's call in a room ended (hung up, or failed), or its mute changed.
            Command::CallLeave(room_id) => live.ask(live::Ask::Hangup { room_id }),
            Command::CallAudio { muted, deafened } => live.ask(live::Ask::State { muted, deafened }),
            Command::SignOut(reply) => {
                // This install stops being a device of the person: revoked on the server
                // while the session still works, its keys and cache forgotten here.
                e2ee::sign_out(saved);
                delete_session(saved);
                let _ = reply.send(Ok(()));
            }
            other => messages::serve(ctx, saved, live, other),
        },
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) use super::{http, serve};

    fn session() -> &'static str {
        r#"{"base_url":"http://127.0.0.1:8080","token":"t","user_id":"11111111-1111-1111-1111-111111111111","email":"ada@example.com","display_name":"Ada","role":"owner"}"#
    }

    #[test]
    fn a_blocked_upload_and_a_missed_scan_are_said_in_words() {
        let body = |code: &str| serde_json::json!({ "error": code });
        assert_eq!(explain(403, &body("blocked"), Missing::Plain), "Tiny blocked that file");
        assert_eq!(explain(503, &body("unavailable"), Missing::Plain), "Tiny couldn't scan that file");
        assert_eq!(explain_media(413, &body("too_large")), "That file is too big for this server.");
        assert_eq!(explain_media(415, &body("unsupported_media")), "That file isn't a kind this server takes.");
        assert_eq!(explain(413, &body("too_large"), Missing::Plain), "That picture is too big. The most is 256 KB.");
        assert_eq!(explain(415, &body("unsupported_media"), Missing::Plain), "That picture isn't a PNG, JPEG or WebP.");
    }

    fn session_at(base: &str, confirmed: Option<bool>) -> String {
        let flag = confirmed.map(|yes| format!(r#","plain_http_ok":{yes}"#)).unwrap_or_default();
        format!(r#"{{"base_url":"{base}","token":"t","user_id":"11111111-1111-1111-1111-111111111111","email":null,"display_name":"Ada","role":"owner"{flag}}}"#)
    }

    #[test]
    fn a_session_is_used_over_plain_http_only_where_the_person_can_stand_it_or_said_yes() {
        // Never asked, never said: a session from before the question, or one made over https.
        for allowed in [
            "https://chat.example",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://192.168.1.120:8080",
            "http://10.0.0.5",
            "http://100.73.171.76:8080",
            "http://atomicstudio:8080",
            "http://atomicstudio.tail1234.ts.net",
        ] {
            let saved = parse(&session_at(allowed, None)).unwrap();
            assert!(permitted(saved).is_ok(), "{allowed}");
        }
        // Plain http to anything else is not used, until the person agreed to it.
        for refused in ["http://chat.example", "http://203.0.113.9:8080", "http://chat.example:80"] {
            let saved = parse(&session_at(refused, None)).unwrap();
            assert_eq!(permitted(saved).err().as_deref(), Some(PLAIN_HTTP_REFUSED), "{refused}");
            let saved = parse(&session_at(refused, Some(false))).unwrap();
            assert!(permitted(saved).is_err(), "{refused} with a no");
            let saved = parse(&session_at(refused, Some(true))).unwrap();
            assert!(permitted(saved).is_ok(), "{refused} with a yes");
        }
        assert!(plain_http_allowed("http://chat.example", true) && !plain_http_allowed("http://chat.example", false));
        // The yes survives being saved and read back, and its absence is not written.
        let saved = parse(&session_at("http://chat.example", Some(true))).unwrap();
        let again = serde_json::to_string(&saved).unwrap();
        assert!(again.contains("\"plain_http_ok\":true") && parse(&again).unwrap().plain_http_ok);
        let plain = parse(&session_at("https://chat.example", None)).unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("plain_http_ok"));
    }

    #[test]
    fn a_session_that_may_not_be_used_is_still_listed_and_can_be_signed_out_of() {
        // Refusing to use it must not hide it or trap it: the other accounts in the blob and the
        // person's way to remove this one stay as they were.
        let one = session_at("http://chat.example", None);
        let accounts = accounts(&one).unwrap();
        assert_eq!(accounts.len(), 1);
        assert!(without(&one, &accounts[0].account).is_none(), "signing out of it empties the session");
        let both = format!("[{one},{}]", session_at("https://other.example", None).replace("1111", "2222"));
        assert_eq!(super::accounts(&both).unwrap().len(), 2);
        let left = without(&both, "11111111-1111-1111-1111-111111111111").unwrap();
        assert_eq!(super::accounts(&left).unwrap().len(), 1);
    }

    #[test]
    fn a_session_is_one_account_and_a_bad_one_is_an_error() {
        let signed = accounts(session()).unwrap();
        assert_eq!(signed.len(), 1);
        assert_eq!(signed[0].account, "11111111-1111-1111-1111-111111111111");
        assert_eq!(signed[0].name, "127.0.0.1:8080");
        assert_eq!(signed[0].session, session());
        assert!(without(session(), &signed[0].account).is_none());
        assert_eq!(
            without(session(), "someone-else").as_deref(),
            Some(session())
        );
        assert!(accounts("not json").is_err());
        assert!(accounts(r#"{"base_url":"http://127.0.0.1:8080","token":"t","user_id":"../x","email":"a@b.co","display_name":"A","role":"owner"}"#).is_err());
        let saved = parse(session()).unwrap();
        assert_eq!(saved.role, "owner");
        assert_eq!(saved.base_url, "http://127.0.0.1:8080");
        assert_eq!(saved.email.as_deref(), Some("ada@example.com"));
        // Someone whose provider gave no email: the session still reads, and says so.
        let none = r#"{"base_url":"http://127.0.0.1:8080","token":"t","user_id":"u1","email":null,"display_name":"Ada","role":"member"}"#;
        assert_eq!(parse(none).unwrap().email, None);
        assert!(serde_json::to_string(&parse(none).unwrap()).unwrap().contains(r#""email":null"#));
    }

    fn other() -> &'static str {
        r#"{"base_url":"https://other.example","token":"u","user_id":"22222222-2222-2222-2222-222222222222","email":"bea@example.com","display_name":"Bea","role":"member"}"#
    }

    #[test]
    fn local_servers_return_origins_without_session_credentials() {
        let both = combine(session(), other()).unwrap();
        let origins = local_origins(&both).unwrap();
        assert_eq!(origins.len(), 2);
        assert_eq!(origins[0].1, "http://127.0.0.1:8080");
        assert_eq!(origins[1].1, "https://other.example");
        let wire = serde_json::to_string(&origins).unwrap();
        assert!(!wire.contains("\"token\""));
        assert!(local_origins("not json").is_err());
    }

    #[test]
    fn signing_in_again_keeps_this_devices_encryption_keys() {
        let mut old: Value = serde_json::from_str(session()).unwrap();
        old["e2ee"] = serde_json::to_value(e2ee::Secrets::generate().unwrap()).unwrap();
        let mut fresh: Value = serde_json::from_str(session()).unwrap();
        fresh["token"] = serde_json::json!("renewed-token");
        fresh["display_name"] = serde_json::json!("Ada renamed");
        fresh["future_field"] = serde_json::json!("keep this too");
        for existing in [old.to_string(), format!("[{},{}]", old, other())] {
            let merged = combine(&existing, &fresh.to_string()).unwrap();
            let rows = saved_rows(&merged).unwrap();
            let renewed = rows.iter().find(|row| row.user_id == old["user_id"].as_str().unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(&renewed.e2ee).unwrap(), old["e2ee"],
                "renewing the token must retain the install's existing state and cache keys"
            );
            assert_eq!(renewed.token, "renewed-token");
            assert_eq!(renewed.display_name, "Ada renamed");
            if rows.len() == 1 {
                let value: Value = serde_json::from_str(&merged).unwrap();
                assert_eq!(value["future_field"], "keep this too");
            } else {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].base_url, "https://other.example");
            }
        }
    }

    #[test]
    fn signing_in_only_reuses_keys_for_the_same_account_and_address() {
        let mut old: Value = serde_json::from_str(session()).unwrap();
        old["e2ee"] = serde_json::to_value(e2ee::Secrets::generate().unwrap()).unwrap();
        for field in ["user_id", "base_url"] {
            let mut fresh: Value = serde_json::from_str(session()).unwrap();
            fresh[field] = if field == "user_id" {
                serde_json::json!("33333333-3333-3333-3333-333333333333")
            } else {
                serde_json::json!("https://another.example")
            };
            let merged = combine(&old.to_string(), &fresh.to_string()).unwrap();
            assert!(parse(&merged).unwrap().e2ee.is_none(), "different {field} must not inherit keys");
        }
        let mut fresh: Value = serde_json::from_str(session()).unwrap();
        fresh["e2ee"] = serde_json::to_value(e2ee::Secrets::generate().unwrap()).unwrap();
        let merged: Value = serde_json::from_str(&combine(&old.to_string(), &fresh.to_string()).unwrap()).unwrap();
        assert_eq!(merged["e2ee"], fresh["e2ee"], "explicitly supplied keys are retained");
        fresh["e2ee"] = Value::Null;
        let merged: Value = serde_json::from_str(&combine(&old.to_string(), &fresh.to_string()).unwrap()).unwrap();
        assert_eq!(merged["e2ee"], old["e2ee"], "null keys also mean no new keys supplied");
    }

    #[test]
    fn a_second_server_stays_beside_the_first_and_the_same_one_replaces() {
        let both = combine(session(), other()).unwrap();
        assert!(both.starts_with('['));
        let signed = accounts(&both).unwrap();
        assert_eq!(signed.len(), 2);
        assert_eq!(signed[0].account, "11111111-1111-1111-1111-111111111111");
        assert_eq!(signed[0].name, "127.0.0.1:8080");
        assert_eq!(signed[0].session, session());
        assert_eq!(signed[1].account, "22222222-2222-2222-2222-222222222222");
        assert_eq!(signed[1].name, "other.example");
        assert_eq!(signed[1].session, other());
        let second = saved_for(&both, "22222222-2222-2222-2222-222222222222").unwrap();
        assert_eq!(second.base_url, "https://other.example");
        assert!(saved_for(&both, "no-such-person").is_err());

        assert_eq!(without(&both, "someone-else").as_deref(), Some(both.as_str()));
        assert_eq!(
            without(&both, "22222222-2222-2222-2222-222222222222").as_deref(),
            Some(session())
        );
        assert!(without(session(), "11111111-1111-1111-1111-111111111111").is_none());

        let moved = r#"{"base_url":"http://127.0.0.1:8080","token":"n","user_id":"33333333-3333-3333-3333-333333333333","email":"cy@example.com","display_name":"Cy","role":"admin"}"#;
        assert_eq!(combine(session(), moved).as_deref(), Ok(moved));
        assert_eq!(combine(session(), session()).as_deref(), Ok(session()));
        let replaced = combine(&both, session()).unwrap();
        let signed = accounts(&replaced).unwrap();
        assert_eq!(signed.len(), 2);
        assert_eq!(signed[0].account, "22222222-2222-2222-2222-222222222222");
        assert_eq!(signed[1].session, session());
        assert!(combine("not json", other()).is_err());
    }

    #[test]
    fn authentication_allows_a_server_slower_than_ten_seconds() {
        let base = serve(|_| {
            std::thread::sleep(Duration::from_secs(11));
            http(200, "OK", r#"{"methods":["oidc"],"provider_name":"Slow provider"}"#)
        });
        assert_eq!(auth_config(&base).ok().as_deref(), Some("Slow provider"));
    }

    /// Speaks the sign-in and session routes on a local socket: the provider's name, where to
    /// send the browser, the code for a session, me, delete, and a redirect that must not be
    /// followed.
    #[test]
    fn session_routes_against_a_local_server() {
        let base = serve(|request| {
            let first = request.lines().next().unwrap_or("");
            let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
            if first.starts_with("GET /v1/auth/config ") {
                return http(200, "OK", r#"{"methods":["oidc"],"provider_name":"Tinyauth"}"#);
            }
            if first.starts_with("POST /v1/auth/start ") {
                if body.contains("slow") {
                    return http(429, "Too Many Requests", r#"{"error":"slow_down"}"#);
                }
                if body.contains("boom") {
                    return http(500, "Internal Server Error", r#"{"error":"unavailable"}"#);
                }
                if body.contains("bad") {
                    return http(400, "Bad Request", r#"{"error":"bad_request"}"#);
                }
                return http(200, "OK", r#"{"authorize_url":"https://auth.example/authorize?state=s"}"#);
            }
            if first.starts_with("POST /v1/auth/token ") {
                if body.contains("rejected") {
                    return http(401, "Unauthorized", r#"{"error":"invalid_client"}"#);
                }
                if body.contains("used") {
                    return http(400, "Bad Request", r#"{"error":"invalid_grant"}"#);
                }
                return http(
                    200,
                    "OK",
                    r#"{"token":"tok_value","user_id":"11111111-1111-1111-1111-111111111111","email":null,"display_name":"Ada","role":"owner"}"#,
                );
            }
            if first.starts_with("GET /v1/me ") {
                if request.contains("Bearer tok_value") {
                    return http(
                        200,
                        "OK",
                        r#"{"user_id":"11111111-1111-1111-1111-111111111111","email":null,"display_name":"Ada","role":"owner"}"#,
                    );
                }
                return http(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
            }
            if first.starts_with("DELETE /v1/session ") {
                return http(204, "No Content", "");
            }
            if first.starts_with("POST /v1/bounce ") {
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                http(404, "Not Found", "{}")
            }
        });

        assert_eq!(auth_config(&base).ok().as_deref(), Some("Tinyauth"));
        let start = |state: &str| auth_start(&base, "http://127.0.0.1:5/callback", "challenge", state, None);
        assert!(matches!(start("slow"), Err(Fault::SlowDown)));
        assert!(matches!(start("boom"), Err(Fault::Unavailable)));
        assert!(matches!(start("bad"), Err(Fault::Words(CHECK))));
        assert_eq!(start("fine").ok().as_deref(), Some("https://auth.example/authorize?state=s"));
        assert!(matches!(auth_token(&base, "used", "verifier"), Err(Fault::Words(RAN_OUT))));
        assert!(matches!(auth_token(&base, "rejected", "verifier"), Err(Fault::Words(words)) if words != RAN_OUT));
        let saved = match auth_token(&base, "one-time", "verifier") {
            Ok(saved) => saved,
            Err(_) => panic!("token failed"),
        };
        assert_eq!(saved.user_id, "11111111-1111-1111-1111-111111111111");
        assert_eq!(saved.role, "owner");
        assert_eq!(saved.email, None);
        assert_eq!(saved.base_url, base);
        assert_eq!(saved.token, "tok_value");

        let me = match get_me(&saved) {
            Ok(me) => me,
            Err(_) => panic!("me failed"),
        };
        assert_eq!(me.display_name, "Ada");
        assert_eq!(me.email, "");
        delete_session(&saved);

        let bounced = call(
            "POST",
            &endpoint(&base, "/v1/bounce"),
            None,
            Some(serde_json::json!({"code": "one-time", "code_verifier": "verifier"})),
        );
        assert!(matches!(bounced, Err(Fault::Unreachable)));

        // A tinyserver from before the browser sign-in has no config route.
        let barred = serve(|_| http(403, "Forbidden", r#"{"error":"banned"}"#));
        assert!(matches!(auth_start(&barred, "http://127.0.0.1:5/callback", "c", "s", Some("invite")), Err(Fault::Words(BANNED))));
        assert!(matches!(auth_token(&barred, "code", "verifier"), Err(Fault::Words(BANNED))));
        let older = serve(|_| http(404, "Not Found", r#"{"error":"not_found"}"#));
        assert!(matches!(auth_config(&older), Err(Fault::Words(NO_BROWSER))));
        let passwords = serve(|_| http(200, "OK", r#"{"methods":["password"]}"#));
        assert!(matches!(auth_config(&passwords), Err(Fault::Words(NO_BROWSER))));
    }

    /// A session from a tinyserver that is already serving: `TINY_LIVE_SESSION` holds one saved
    /// session (sign in once with the sheet, then copy it). Not part of `cargo test`.
    fn live_session() -> Saved {
        let session = std::env::var("TINY_LIVE_SESSION").expect("TINY_LIVE_SESSION");
        parse(&session).expect("a saved Tiny session")
    }

    #[test]
    #[ignore]
    fn live_owner_round_trip() {
        let saved = live_session();
        let me = match get_me(&saved) {
            Ok(me) => me,
            Err(_) => panic!("me failed"),
        };
        assert_eq!(Some(me.email).filter(|email| !email.is_empty()), saved.email);
        assert!(auth_config(&saved.base_url).is_ok(), "the server signs in through a browser");
    }

    /// The account routes against a tinyserver that is already serving, with the same variable.
    /// The name is put back. It ends every session of that account, this one too.
    #[test]
    #[ignore]
    fn live_account_round_trip() {
        let saved = live_session();
        let session = serde_json::to_string(&saved).unwrap();
        let name = saved.display_name.clone();
        let user_id = saved.user_id.clone();
        with_saved(&session, &user_id, |account| {
            assert_eq!(rename(account.clone(), "tinyclient live test".into()), Response::Ok);
            assert_eq!(rename(account.clone(), name.clone()), Response::Ok);
            assert_eq!(rename(account.clone(), "a".repeat(81)), refused(NAME_SIZE));

            let code = match invite(account.clone(), "member".into()) {
                Response::TinyCode { code } => code,
                other => panic!("invite: {other:?}"),
            };
            assert_eq!(revoke(account.clone(), code.id.clone()), Response::Ok);
            assert_eq!(revoke(account.clone(), code.id), refused("That invite is gone or was already used."));

            assert!(end_sessions(&account).is_ok());
        });
        assert!(matches!(get_me(&saved), Err(Fault::Unauthorized)));
    }

    pub(crate) fn with_session(base: &str, role: &str, run: impl FnOnce(AccountKey)) {
        let user_id = "11111111-1111-1111-1111-111111111111";
        let session = format!(
            r#"{{"base_url":{base:?},"token":"t","user_id":{user_id:?},"email":"ada@example.com","display_name":"Ada","role":{role:?}}}"#
        );
        with_saved(&session, user_id, run);
    }

    fn with_saved(session: &str, user_id: &str, run: impl FnOnce(AccountKey)) {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let name = format!("TINYCLIENT_SESSION_{}", Network::Tiny.slug().to_uppercase());
        // Not the temp root. A file there is one the user picked, and anything under
        // TINYCLIENT_DIR is refused. These tests share a process with that check.
        let scratch = std::env::temp_dir().join(format!("tinyclient-tiny-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&scratch);
        let _dir = Restore::set("TINYCLIENT_DIR", &scratch);
        let _session = Restore::set(&name, session);
        match crate::session::read(Network::Tiny) {
            crate::session::Stored::Found(_) => {}
            crate::session::Stored::Absent => panic!("tiny session was absent ({name})"),
            crate::session::Stored::Unreadable(why) => panic!("tiny session was unreadable: {why}"),
        }
        run(AccountKey {
            network: Network::Tiny,
            account: user_id.to_owned(),
        });
    }

    /// Puts one environment variable back when the test ends, including on a panic.
    struct Restore {
        key: String,
        previous: Option<std::ffi::OsString>,
    }

    impl Restore {
        fn set(key: &str, value: impl AsRef<std::ffi::OsStr>) -> Restore {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Restore { key: key.to_owned(), previous }
        }
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(&self.key, value),
                None => std::env::remove_var(&self.key),
            }
        }
    }

    #[test]
    fn a_session_scratch_does_not_hide_a_file_the_user_picked() {
        let picked = std::env::temp_dir().join(format!("tinyclient-beside-{}.txt", std::process::id()));
        std::fs::write(&picked, b"hello").unwrap();
        with_session("http://127.0.0.1:9", "member", |_| {
            let answer = crate::blobs::upload::allowed(&picked.to_string_lossy());
            assert!(answer.is_ok(), "{answer:?}");
        });
        let _ = std::fs::remove_file(&picked);
    }

    #[test]
    fn a_member_loads_members_and_does_not_ask_for_invites_or_the_audit() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let base = serve(move |request| {
            seen.lock().unwrap().push(request.to_owned());
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/members ") {
                return http(
                    200,
                    "OK",
                    r#"[{"user_id":"11111111-1111-1111-1111-111111111111","email":"ada@example.com","display_name":"Ada","role":"owner","created_at":"2020-01-01T00:00:00Z"}]"#,
                );
            }
            if first.starts_with("GET /v1/rooms ") {
                return http(200, "OK", "[]");
            }
            http(500, "Internal Server Error", r#"{"error":"no"}"#)
        });
        with_session(&base, "member", |account| match community(&test_hub(), account) {
            Response::TinyCommunity { community } => {
                assert_eq!(community.role, "member");
                assert_eq!(community.origin, base);
                assert_eq!(community.members.len(), 1);
                assert_eq!(community.members[0].display_name, "Ada");
                assert_eq!(community.members[0].email, "ada@example.com");
                assert_eq!(community.members[0].role, "owner");
                assert!(community.invites.is_empty());
                assert!(community.audit.is_empty());
            }
            other => panic!("load: {other:?}"),
        });
        let lines = log.lock().unwrap();
        assert!(lines.iter().any(|line| line.contains("GET /v1/members ")));
        assert!(lines
            .iter()
            .all(|line| !line.contains("/v1/invites") && !line.contains("/v1/audit")));
    }

    #[test]
    fn a_forbidden_invite_list_still_returns_the_members() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let base = serve(move |request| {
            seen.lock().unwrap().push(request.to_owned());
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/members ") {
                return http(
                    200,
                    "OK",
                    r#"[{"user_id":"11111111-1111-1111-1111-111111111111","email":"ada@example.com","display_name":"Ada","role":"member","created_at":"2020-01-01T00:00:00Z"}]"#,
                );
            }
            if first.starts_with("GET /v1/invites ") {
                return http(403, "Forbidden", r#"{"error":"forbidden"}"#);
            }
            if first.starts_with("GET /v1/audit") {
                return http(
                    200,
                    "OK",
                    r#"[{"id":7,"actor_id":"11111111-1111-1111-1111-111111111111","action":"member.role","subject":"22222222-2222-2222-2222-222222222222","detail":{"to":"admin"},"created_at":"2020-01-02T00:00:00Z"},{"id":8,"actor_id":null,"action":"member.remove","subject":"x","detail":null,"created_at":"2020-01-03T00:00:00Z"}]"#,
                );
            }
            if first.starts_with("GET /v1/rooms ") {
                return http(200, "OK", "[]");
            }
            http(500, "Internal Server Error", r#"{"error":"no"}"#)
        });
        with_session(&base, "admin", |account| match community(&test_hub(), account) {
            Response::TinyCommunity { community } => {
                assert_eq!(community.role, "admin");
                assert_eq!(community.members.len(), 1);
                assert_eq!(community.members[0].role, "member");
                assert!(community.invites.is_empty());
                assert_eq!(community.audit.len(), 2);
                assert_eq!(community.audit[0].id, 7);
                assert_eq!(community.audit[0].detail, r#"{"to":"admin"}"#);
                assert_eq!(community.audit[1].detail, "");
                assert_eq!(community.audit[1].actor_id, None);
            }
            other => panic!("load: {other:?}"),
        });
        let lines = log.lock().unwrap();
        assert!(lines.iter().any(|line| line.contains("GET /v1/members ")));
        assert!(lines.iter().any(|line| line.contains("GET /v1/invites ")));
        assert!(lines.iter().any(|line| line.contains("GET /v1/audit?limit=50")));
    }

    /// The server's own owner invite has no creator, and a newer server sends fields this
    /// client does not know. Neither fails the page; a row that cannot be read is left out.
    #[test]
    fn an_invite_without_a_creator_and_one_bad_row_still_load_the_page() {
        let base = serve(move |request| {
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/members ") {
                return http(
                    200,
                    "OK",
                    r#"[{"user_id":"11111111-1111-1111-1111-111111111111","email":null,"display_name":"Ada","role":"owner","created_at":"2020-01-01T00:00:00Z","owner":true,"roles":[],"last_seen_at":null},{"display_name":"No id"}]"#,
                );
            }
            if first.starts_with("GET /v1/invites ") {
                return http(
                    200,
                    "OK",
                    r#"[{"id":"inv1","role":"owner","created_by":null,"created_by_name":null,"expires_at":"2030-01-01T00:00:00Z","label":null,"uses":0},{"id":7},{"role":"member"},{"id":"inv2","role":"member","created_by":"11111111-1111-1111-1111-111111111111","expires_at":"2030-01-01T00:00:00Z"}]"#,
                );
            }
            if first.starts_with("GET /v1/audit") {
                return http(200, "OK", r#"[{"id":1,"actor_id":null,"action":"server.bootstrap","subject":null,"detail":null,"created_at":"t","actor_name":null},{"id":"two"}]"#);
            }
            if first.starts_with("GET /v1/rooms ") {
                return http(200, "OK", r#"[{"id":"r1","name":"Lobby","position":0,"topic":null},{"name":"No id"}]"#);
            }
            http(404, "Not Found", r#"{"error":"not_found"}"#)
        });
        with_session(&base, "owner", |account| match community(&test_hub(), account) {
            Response::TinyCommunity { community } => {
                assert_eq!(community.members.len(), 1);
                assert_eq!(community.members[0].email, "");
                assert_eq!(community.invites.iter().map(|invite| invite.id.as_str()).collect::<Vec<_>>(), ["inv1", "inv2"]);
                assert_eq!(community.invites[0].created_by, "", "the server's own invite has no creator");
                assert_eq!(community.audit.len(), 1);
                assert_eq!(community.audit[0].subject, "");
                assert_eq!(community.rooms.len(), 1);
            }
            other => panic!("load: {other:?}"),
        });
    }

    pub(crate) fn test_hub() -> Arc<Hub> {
        Arc::new(Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).expect("a store in memory")))
    }

    const BEA: &str = "22222222-2222-2222-2222-222222222222";
    const LOBBY: &str = "33333333-3333-3333-3333-333333333333";

    /// The rooms come from REST; who sits in each and who is online come from the hub, where
    /// the live socket put them.
    #[test]
    fn the_page_lists_rooms_with_who_is_in_each_call_and_who_is_online() {
        let members = format!(
            r#"[{{"user_id":"11111111-1111-1111-1111-111111111111","email":"ada@example.com","display_name":"Ada","role":"owner","created_at":"2020-01-01T00:00:00Z"}},{{"user_id":"{BEA}","email":"bea@example.com","display_name":"Bea","role":"member","created_at":"2020-01-01T00:00:00Z"}}]"#
        );
        let rooms = format!(r#"[{{"id":"{LOBBY}","name":"Lobby","created_by":"x","created_at":"t"}},{{"id":"44444444-4444-4444-4444-444444444444","name":"Quiet","created_by":"x","created_at":"t"}}]"#);
        let base = serve(move |request| {
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/members ") {
                return http(200, "OK", &members);
            }
            if first.starts_with("GET /v1/rooms ") {
                return http(200, "OK", &rooms);
            }
            if first.starts_with("GET /health ") {
                assert!(!request.contains("Bearer"), "health is asked without the session");
                return http(200, "OK", r#"{"ok":true,"media":"up"}"#);
            }
            http(200, "OK", "[]")
        });
        let hub = test_hub();
        with_session(&base, "owner", |account| {
            let seat = protocol::Occupant { person: Key::new(&account, BEA), name: "Bea".into(), muted: true, deafened: false, speaking: false, streaming: false };
            hub.set_occupants(Key::new(&account, LOBBY), protocol::Occupants { people: vec![seat], total: 1 });
            hub.set_presence(Key::new(&account, BEA), Presence::Online, "", true);
            match community(&hub, account) {
                Response::TinyCommunity { community } => {
                    assert_eq!(community.rooms.len(), 2);
                    assert_eq!(community.rooms[0].name, "Lobby");
                    assert_eq!(community.rooms[0].participants, [TinySeat { user_id: BEA.into(), muted: true, ..TinySeat::default() }]);
                    assert_eq!(community.media, "up");
                    assert!(community.rooms[1].participants.is_empty());
                    assert_eq!(community.online, [BEA]);
                }
                other => panic!("load: {other:?}"),
            }
        });
        // A server older than rooms answers 404: no rooms, and the page still loads.
        let older = serve(|request| {
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/rooms ") {
                return http(404, "Not Found", "{}");
            }
            http(200, "OK", "[]")
        });
        with_session(&older, "member", |account| match community(&test_hub(), account) {
            Response::TinyCommunity { community } => {
                assert!(community.rooms.is_empty());
                assert_eq!(community.media, "", "an older server says nothing of audio");
            }
            other => panic!("load: {other:?}"),
        });
    }

    #[test]
    fn an_owner_or_an_admin_makes_renames_and_deletes_rooms_and_a_member_cannot() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let base = serve(move |request| {
            seen.lock().unwrap().push(request.to_owned());
            let first = request.lines().next().unwrap_or("");
            let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
            if first.starts_with("POST /v1/rooms ") {
                if body.contains("Refused") {
                    return http(400, "Bad Request", r#"{"error":"invalid"}"#);
                }
                return http(201, "Created", &format!(r#"{{"id":"{LOBBY}","name":"Lobby","created_by":"x","created_at":"t"}}"#));
            }
            if first.starts_with(&format!("PATCH /v1/rooms/{LOBBY} ")) {
                return http(200, "OK", &format!(r#"{{"id":"{LOBBY}","name":"Den","created_by":"x","created_at":"t"}}"#));
            }
            if first.starts_with(&format!("DELETE /v1/rooms/{LOBBY} ")) {
                return http(204, "No Content", "");
            }
            http(404, "Not Found", r#"{"error":"not_found"}"#)
        });
        let last = || log.lock().unwrap().last().cloned().unwrap_or_default();
        let count = || log.lock().unwrap().len();
        with_session(&base, "admin", |account| {
            assert_eq!(create_room(account.clone(), "  Lobby  ".into()), Response::Ok);
            assert!(last().starts_with("POST /v1/rooms "));
            assert_eq!(json_body(&last())["name"], "Lobby");
            assert!(last().contains("Bearer t"));
            assert_eq!(create_room(account.clone(), "Refused".into()), refused(ROOM_NAME_SIZE));
            assert_eq!(rename_room(account.clone(), LOBBY.into(), "Den".into()), Response::Ok);
            assert!(last().starts_with(&format!("PATCH /v1/rooms/{LOBBY} ")));
            assert_eq!(json_body(&last())["name"], "Den");
            assert_eq!(rename_room(account.clone(), "44444444".into(), "Den".into()), refused("That room is gone."));
            assert_eq!(delete_room(account.clone(), LOBBY.into()), Response::Ok);
            assert!(last().starts_with(&format!("DELETE /v1/rooms/{LOBBY} ")));
            assert_eq!(delete_room(account.clone(), "44444444".into()), refused("That room is gone."));
            let before = count();
            assert_eq!(create_room(account.clone(), "   ".into()), refused(ROOM_NAME_SIZE));
            assert_eq!(rename_room(account.clone(), LOBBY.into(), "a".repeat(81)), refused(ROOM_NAME_SIZE));
            assert_eq!(rename_room(account.clone(), "a/b".into(), "Den".into()), refused(CHECK));
            assert_eq!(delete_room(account.clone(), "../x".into()), refused(CHECK));
            assert_eq!(count(), before);
            assert!(call_allowed(&account, "community.calls.kick", &[LOBBY, BEA]).is_ok());
            assert_eq!(call_allowed(&account, "community.calls.join", &["a/b"]).unwrap_err(), refused(CHECK));
        });
        with_session(&base, "member", |account| {
            let before = count();
            assert_eq!(create_room(account.clone(), "Lobby".into()), refused(NOT_YOURS));
            assert_eq!(rename_room(account.clone(), LOBBY.into(), "Den".into()), refused(NOT_YOURS));
            assert_eq!(delete_room(account.clone(), LOBBY.into()), refused(NOT_YOURS));
            assert_eq!(call_allowed(&account, "community.calls.kick", &[LOBBY, BEA]).unwrap_err(), refused(NOT_YOURS));
            assert!(call_allowed(&account, "community.calls.join", &[LOBBY]).is_ok());
            assert_eq!(count(), before, "nothing a member may not do is asked of the server");
        });
    }

    #[test]
    fn a_new_role_is_written_into_the_session_it_came_from() {
        let changed = with_role(session(), "11111111-1111-1111-1111-111111111111", "admin").unwrap();
        assert!(!changed.starts_with('['));
        assert_eq!(parse(&changed).unwrap().role, "admin");
        assert_eq!(parse(&changed).unwrap().token, "t");
        assert_eq!(with_role(session(), "11111111-1111-1111-1111-111111111111", "owner"), None, "the same role writes nothing");
        assert_eq!(with_role(session(), "someone-else", "admin"), None);
        let both = combine(session(), other()).unwrap();
        let changed = with_role(&both, "22222222-2222-2222-2222-222222222222", "admin").unwrap();
        assert!(changed.starts_with('['));
        assert_eq!(saved_for(&changed, "22222222-2222-2222-2222-222222222222").unwrap().role, "admin");
        assert_eq!(saved_for(&changed, "11111111-1111-1111-1111-111111111111").unwrap().role, "owner");
    }

    #[test]
    fn an_invite_a_role_and_a_removal_use_the_member_routes() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let base = serve(move |request| {
            seen.lock().unwrap().push(request.to_owned());
            let first = request.lines().next().unwrap_or("");
            if first.starts_with("POST /v1/invites ") {
                return http(
                    201,
                    "Created",
                    r#"{"id":"inv1","token":"invite-token","role":"member","expires_at":"2026-01-01T00:00:00Z"}"#,
                );
            }
            if first.starts_with("PATCH /v1/members/last-owner ") {
                return http(409, "Conflict", r#"{"error":"last_owner"}"#);
            }
            if first.starts_with("PATCH /v1/members/") {
                return http(200, "OK", r#"{"role":"admin"}"#);
            }
            if first.starts_with("DELETE /v1/members/") {
                return http(204, "No Content", "");
            }
            http(404, "Not Found", r#"{"error":"missing"}"#)
        });
        let refused = |detail: &str| Response::Error {
            code: ErrorCode::Refused,
            detail: detail.to_owned(),
        };
        with_session(&base, "owner", |account| {
            let quiet = || log.lock().unwrap().len();
            let before = quiet();
            assert_eq!(
                set_role(account.clone(), "not a user".into(), "admin".into()),
                refused("That didn't work. Check it and try again.")
            );
            assert_eq!(quiet(), before);
            assert_eq!(
                invite(account.clone(), "owner".into()),
                refused("That didn't work. Check it and try again.")
            );
            assert_eq!(quiet(), before);
            match invite(account.clone(), "member".into()) {
                Response::TinyCode { code } => {
                    assert_eq!(code.token, "invite-token");
                    assert_eq!(code.origin, base);
                    assert_eq!(code.id, "inv1");
                    assert_eq!(code.role, "member");
                    assert_eq!(code.expires_at, "2026-01-01T00:00:00Z");
                }
                other => panic!("invite: {other:?}"),
            }
            let posted = log.lock().unwrap().last().cloned().unwrap_or_default();
            assert!(posted.lines().next().unwrap_or("").starts_with("POST /v1/invites "));
            assert_eq!(json_body(&posted)["role"], "member");
            let id = "22222222-2222-2222-2222-222222222222";
            assert_eq!(set_role(account.clone(), id.into(), "admin".into()), Response::Ok);
            let patched = log.lock().unwrap().last().cloned().unwrap_or_default();
            assert!(patched
                .lines()
                .next()
                .unwrap_or("")
                .starts_with(&format!("PATCH /v1/members/{id} ")));
            assert_eq!(json_body(&patched)["role"], "admin");
            assert_eq!(
                set_role(account.clone(), "last-owner".into(), "member".into()),
                refused("This server needs an owner. Make someone else the owner first.")
            );
            assert_eq!(remove(account.clone(), id.into()), Response::Ok);
            let deleted = log.lock().unwrap().last().cloned().unwrap_or_default();
            assert!(deleted.contains(&format!("DELETE /v1/members/{id} ")), "{deleted}");
            let before = quiet();
            assert_eq!(
                remove(account, "a/b".into()),
                refused("That didn't work. Check it and try again.")
            );
            assert_eq!(quiet(), before);
        });
    }

    /// Revoke, rename, and every session, with each error the server can give.
    #[test]
    fn the_account_routes_and_what_their_errors_say() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let base = serve(move |request| {
            seen.lock().unwrap().push(request.to_owned());
            let first = request.lines().next().unwrap_or("");
            let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
            if first.starts_with("DELETE /v1/invites/gone ") {
                return http(404, "Not Found", r#"{"error":"not_found"}"#);
            }
            if first.starts_with("DELETE /v1/invites/theirs ") {
                return http(403, "Forbidden", r#"{"error":"forbidden"}"#);
            }
            if first.starts_with("DELETE /v1/invites/") {
                return http(204, "No Content", "");
            }
            if first.starts_with("PATCH /v1/me ") {
                if body.contains("Long") {
                    return http(400, "Bad Request", r#"{"error":"invalid"}"#);
                }
                if body.contains("Late") {
                    return http(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
                }
                return http(
                    200,
                    "OK",
                    r#"{"user_id":"11111111-1111-1111-1111-111111111111","email":"ada@example.com","display_name":"Ada L","role":"owner"}"#,
                );
            }
            if first.starts_with("DELETE /v1/sessions ") {
                return http(204, "No Content", "");
            }
            http(500, "Internal Server Error", r#"{"error":"no"}"#)
        });
        let refused = |detail: &str| Response::Error {
            code: ErrorCode::Refused,
            detail: detail.to_owned(),
        };
        let last = || log.lock().unwrap().last().cloned().unwrap_or_default();
        let count = || log.lock().unwrap().len();
        with_session(&base, "owner", |account| {
            let id = "33333333-3333-3333-3333-333333333333";
            assert_eq!(revoke(account.clone(), id.into()), Response::Ok);
            assert!(last().starts_with(&format!("DELETE /v1/invites/{id} ")), "{}", last());
            assert!(last().contains("Bearer t"));
            assert_eq!(
                revoke(account.clone(), "gone".into()),
                refused("That invite is gone or was already used.")
            );
            assert_eq!(revoke(account.clone(), "theirs".into()), refused("You can't do that."));
            let before = count();
            assert_eq!(revoke(account.clone(), "a/b".into()), refused(CHECK));
            assert_eq!(count(), before);

            assert_eq!(rename(account.clone(), "  Ada L  ".into()), Response::Ok);
            assert!(last().starts_with("PATCH /v1/me "));
            assert_eq!(json_body(&last())["display_name"], "Ada L");
            assert_eq!(rename(account.clone(), "Long".into()), refused(NAME_SIZE));
            assert_eq!(rename(account.clone(), "Late".into()), refused(SIGNED_OUT));
            let before = count();
            assert_eq!(rename(account.clone(), "   ".into()), refused(NAME_SIZE));
            assert_eq!(rename(account.clone(), "a".repeat(81)), refused(NAME_SIZE));
            assert_eq!(count(), before);

            assert!(end_sessions(&account).is_ok());
            assert!(last().starts_with("DELETE /v1/sessions "));
            assert!(last().contains("Bearer t"));
        });
        with_session(&base, "member", |account| {
            let before = count();
            assert_eq!(revoke(account.clone(), "33333333".into()), refused("You can't do that."));
            assert_eq!(count(), before);
        });
    }

    /// A session the server already ended is still forgotten; a failure is not.
    #[test]
    fn signing_out_everywhere_forgets_an_ended_session_and_keeps_one_on_a_failure() {
        let ended = serve(|_| http(401, "Unauthorized", r#"{"error":"unauthorized"}"#));
        with_session(&ended, "member", |account| assert!(end_sessions(&account).is_ok()));
        let broken = serve(|_| http(500, "Internal Server Error", r#"{"error":"no"}"#));
        with_session(&broken, "member", |account| {
            assert_eq!(
                end_sessions(&account).unwrap_err(),
                refused("The server had a problem. Try again in a moment.")
            );
        });
        with_session("http://127.0.0.1:9", "member", |account| {
            assert_eq!(end_sessions(&account).unwrap_err(), refused(UNREACHABLE));
        });
    }

    pub(crate) fn json_body(request: &str) -> serde_json::Value {
        let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
        serde_json::from_str(body).unwrap_or_else(|err| panic!("body {err}"))
    }
}
