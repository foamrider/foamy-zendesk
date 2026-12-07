//! Sign in, check and sign out: the authorization code grant with PKCE for
//! a public OAuth client (no client secret), tokens in the keyring, and
//! refresh-token rotation that saves the new pair before using it.
//!
//! Every write of a sign-in (a refreshed pair, the user's name, a new
//! sign-in) happens under the token lock, an existing one only while the
//! keyring still holds the pair it started from, and sign-out clears the
//! keyring under the same lock, so a refresh or check that was in flight
//! can't store the sign-in again after sign-out. Without the lock nothing
//! is written: a refresh fails (`LOCK_UNAVAILABLE`, `BUSY`) before it asks
//! Zendesk, and sign-out still clears and revokes but doesn't answer
//! `signed_out`.
//!
//! A sign-in in a locked keyring is still there (`KEYRING_LOCKED`, see
//! `vault.rs`): never "signed out". Sign-out then removes and revokes
//! nothing it can't read and says it didn't finish.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use foamy_helper::Failure;
use std::path::PathBuf;

use foamy_helper::lock::FileLock;
use foamy_helper::net::DeadlineStream;
use serde_json::{Value, json};

use crate::http::Client;
use crate::oauth::{self, Authorize, Callback};
use crate::vault::Vault;

/// Refresh this long before the access token expires.
const REFRESH_MARGIN: u64 = 60;
/// How long a refresh (or a check saving the user) waits for the token lock.
const REFRESH_WAIT: Duration = Duration::from_secs(15);
/// How long sign-out waits for a refresh in flight. A refresh holds the lock
/// for one keyring read, one token request (`http::TIMEOUT`, 20 s) and one
/// keyring read and write, normally well under a second.
const LOGOUT_WAIT: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 8 * 1024;
/// Cap on `user.name`, `user.email` and tokens stored in the keyring record so
/// the token fields and cached profile have bounded input sizes.
const MAX_USER_TEXT: usize = 256;
const MAX_TOKEN: usize = 16 * 1024;
const ENCODED_PREFIX: &str = "v1:";

pub struct Account<'a> {
    pub client_id: String,
    pub client: Client,
    pub vault: &'a dyn Vault,
    /// Where the login and token locks live (`$XDG_RUNTIME_DIR/foamy-zendesk`),
    /// or why there is no such directory: then nothing that needs the token
    /// lock runs.
    pub locks: Result<PathBuf, String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn expired() -> Failure {
    Failure::coded("EXPIRED", "The Zendesk sign-in has expired. Sign in again.")
}

fn signed_out() -> Value {
    json!({"ok": true, "state": "signed_out"})
}

fn not_signed_in() -> Failure {
    Failure::coded("SIGNED_OUT", "Sign in to Zendesk in the settings.")
}

/// A renewed pair the keyring didn't take (`why`). Zendesk has invalidated
/// the stored one, so the user must sign in again: `EXPIRED`, with the
/// keyring's detail when it gave one.
fn renewal_not_saved(why: &Failure) -> Failure {
    match why.message.split(crate::text::SEPARATOR).nth(1) {
        Some(detail) => Failure::coded(
            "EXPIRED",
            crate::text::message(
                "The renewed Zendesk sign-in couldn't be saved in the keyring (%1). Sign in again.",
                &[&detail],
            ),
        ),
        None => Failure::coded(
            "EXPIRED",
            "The renewed Zendesk sign-in couldn't be saved in the keyring. Sign in again.",
        ),
    }
}

/// A sign-out the locked keyring stopped: the pair is still stored.
fn still_stored(failure: Failure) -> Failure {
    if failure.code == "KEYRING_LOCKED" {
        Failure::coded(
            "KEYRING_LOCKED",
            "Sign-out didn't finish: the keyring is locked, so the Zendesk sign-in is still stored. Unlock the keyring and sign out again.",
        )
    } else {
        failure
    }
}

/// Why an account lock was not taken.
enum NoLock {
    /// Another helper holds it.
    Busy,
    /// It can't be taken at all: no runtime directory, or the lock file
    /// can't be created or opened (the detail says why).
    Unavailable(String),
}

const ACCOUNT_BUSY: &str = "A Zendesk sign-in or sign-out is in progress. Try again.";
const RENEWING: &str = "Another Zendesk request is renewing the sign-in.";

/// Why a sign-in can't be stored now.
fn no_login_lock(no: NoLock) -> Failure {
    match no {
        NoLock::Busy => Failure::coded("BUSY", RENEWING),
        NoLock::Unavailable(detail) => Failure::coded(
            "LOCK_UNAVAILABLE",
            crate::text::message(
                "Can't sign in to Zendesk: the sign-in's lock file can't be used (%1).",
                &[&detail],
            ),
        ),
    }
}

/// Decides between Cancel and the browser's answer for one sign-in: the
/// first to settle it wins, so a Cancel that crosses the browser's answer
/// has one outcome. Before the answer is accepted, Cancel stops the sign-in
/// (`CANCELLED`) and the code is never exchanged; after, Cancel changes
/// nothing and the sign-in is stored (and the pair it replaces revoked)
/// within its usual deadlines.
#[derive(Default)]
pub struct Gate(AtomicU8);

const OPEN: u8 = 0;
const ACCEPTED: u8 = 1;
const CANCELLED: u8 = 2;

impl Gate {
    /// Asks to cancel: true when the sign-in is cancelled (now or before),
    /// false when the browser's answer was accepted first.
    pub fn cancel(&self) -> bool {
        match self
            .0
            .compare_exchange(OPEN, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            Err(now) => now == CANCELLED,
        }
    }

    /// Takes the browser's answer: false when Cancel came first.
    fn accept(&self) -> bool {
        self.0
            .compare_exchange(OPEN, ACCEPTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == CANCELLED
    }
}

fn cancelled() -> Failure {
    Failure::coded("CANCELLED", "Sign-in was cancelled.")
}

/// Whether two records hold the same token pair.
fn same_pair(a: &Value, b: &Value) -> bool {
    a["access_token"] == b["access_token"] && a["refresh_token"] == b["refresh_token"]
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The stored record from a token reply: `{access_token, refresh_token?, expires_at?, user?}`.
fn tokens_from(reply: &Value, user: Option<&Value>) -> Result<Value, Failure> {
    let access = text(reply, "access_token")
        .ok_or_else(|| Failure::coded("HTTP", "Zendesk sent no access token."))?;
    if access.len() > MAX_TOKEN {
        return Err(Failure::coded("HTTP", "Zendesk sent an oversized reply."));
    }
    let mut record = json!({"access_token": access});
    if let Some(refresh) = text(reply, "refresh_token") {
        if refresh.len() > MAX_TOKEN {
            return Err(Failure::coded("HTTP", "Zendesk sent an oversized reply."));
        }
        record["refresh_token"] = json!(refresh);
    }
    if let Some(seconds) = reply.get("expires_in").and_then(Value::as_u64) {
        record["expires_at"] = json!(now().saturating_add(seconds));
    }
    if let Some(user) = user {
        record["user"] = user.clone();
    }
    Ok(record)
}

fn parse_record(raw: &str) -> Option<Value> {
    let decoded;
    let json = if let Some(encoded) = raw.strip_prefix(ENCODED_PREFIX) {
        if raw.len() > crate::vault::MAX_STORED {
            return None;
        }
        decoded = oauth::decode(encoded);
        // Only accept our canonical encoding. A damaged escape must never
        // silently change the token used to authenticate a request.
        if oauth::encode(&decoded) != encoded {
            return None;
        }
        &decoded
    } else {
        raw
    };
    let record: Value = serde_json::from_str(json.trim()).ok()?;
    text(&record, "access_token").map(|_| record)
}

/// The most of Zendesk's `error` a refusal shows (one line): OAuth error
/// codes are short, and the settings page shows the message whole.
const MAX_REFUSAL: usize = 80;

/// Why Zendesk refused a token request (`error`, never a token).
fn refused(reply: &crate::http::Reply) -> Failure {
    let error = text(&reply.body, "error").unwrap_or_else(|| format!("HTTP {}", reply.status));
    if error == "invalid_grant" {
        expired()
    } else {
        Failure::coded(
            "HTTP",
            crate::text::message(
                "Zendesk refused the sign-in (%1).",
                &[&crate::text::short(&error, MAX_REFUSAL)],
            ),
        )
    }
}

impl Account<'_> {
    fn me(&self, access: &str) -> Result<Value, Failure> {
        let reply = self
            .client
            .request("GET", "/api/v2/users/me.json", Some(access), None)?;
        match reply.status {
            200 => {
                let user = &reply.body["user"];
                if user["id"].as_u64().filter(|id| *id > 0).is_none() {
                    return Err(Failure::coded("HTTP", "Zendesk sent no user."));
                }
                Ok(json!({
                    "name": crate::text::short(&text(user, "name").unwrap_or_default(), MAX_USER_TEXT),
                    "email": crate::text::short(&text(user, "email").unwrap_or_default(), MAX_USER_TEXT),
                }))
            }
            401 => Err(Failure::coded("UNAUTHORIZED", "Zendesk refused the token.")),
            status => Err(Failure::coded(
                "HTTP",
                crate::text::message("Zendesk answered HTTP %1.", &[&status]),
            )),
        }
    }

    fn stored(&self) -> Result<Option<Value>, Failure> {
        Ok(self.vault.get()?.as_deref().and_then(parse_record))
    }

    /// Keep JSON escapes away from the passwordless keyring's text parser.
    fn encode_record(record: &Value) -> Option<String> {
        let json = record.to_string();
        if json.len() > crate::vault::MAX_STORED {
            return None;
        }
        let encoded = format!("{}{}", ENCODED_PREFIX, oauth::encode(&json));
        // Preserve the full usable capacity for records that need no escaping.
        // Plain JSON containing backslashes would be corrupted on restart.
        if encoded.len() > crate::vault::MAX_STORED && !json.contains('\\') {
            return Some(json);
        }
        (encoded.len() <= crate::vault::MAX_STORED).then_some(encoded)
    }

    fn store_record(&self, record: &Value) -> Result<(), Failure> {
        let encoded = Self::encode_record(record)
            .or_else(|| {
                // A newly issued pair must survive even when its offline profile cannot fit.
                let mut tokens = record.as_object()?.clone();
                tokens.remove("user")?;
                Self::encode_record(&Value::Object(tokens))
            })
            .ok_or_else(crate::vault::too_large)?;
        self.vault.put(&encoded)
    }

    /// Asks Zendesk to revoke the record's access token (best effort).
    fn revoke(&self, record: &Value) {
        let access = text(record, "access_token").unwrap_or_default();
        let _ = self.client.request(
            "DELETE",
            "/api/v2/oauth/tokens/current.json",
            Some(&access),
            None,
        );
    }

    /// Exchanges the refresh token for a new pair and stores it before
    /// returning it: Zendesk invalidates the old pair, so losing the new one
    /// would sign the user out. One refresh at a time across processes, and
    /// only while the keyring still holds `old`: `SIGNED_OUT` once sign-out
    /// has cleared it. Never without the token lock (`BUSY`,
    /// `LOCK_UNAVAILABLE`): Zendesk isn't asked, so the stored pair stays valid.
    /// A new pair the keyring doesn't take is revoked: `EXPIRED`.
    fn refresh(&self, old: &Value) -> Result<Value, Failure> {
        let refresh = text(old, "refresh_token").ok_or_else(expired)?;
        let _lock = self
            .lock("token.lock", REFRESH_WAIT)
            .map_err(|no| match no {
                NoLock::Busy => Failure::coded("BUSY", RENEWING),
                NoLock::Unavailable(detail) => Failure::coded(
                    "LOCK_UNAVAILABLE",
                    crate::text::message(
                        "Can't renew the Zendesk sign-in: its lock file can't be used (%1).",
                        &[&detail],
                    ),
                ),
            })?;
        match self.stored()? {
            // Signed out since `old` was read: don't sign in again.
            None => return Err(not_signed_in()),
            // Another helper refreshed while this one waited.
            Some(current) if !same_pair(&current, old) => return Ok(current),
            Some(_) => {}
        }
        let reply = self.client.request(
            "POST",
            "/oauth/tokens",
            None,
            Some(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh,
                "client_id": self.client_id,
                "scope": oauth::SCOPE,
            })),
        )?;
        if reply.status != 200 {
            return Err(refused(&reply));
        }
        let record = tokens_from(&reply.body, old.get("user"))?;
        // Compare again before storing: a sign-out that gave up waiting for
        // this lock may have cleared the keyring meanwhile. A keyring that
        // can't be read now (locked meanwhile) doesn't get the new pair
        // either, so it is revoked too.
        match self.stored() {
            Ok(Some(current)) if same_pair(&current, old) => {
                // Not stored, the new pair is lost: revoke it. The stored one
                // was spent at Zendesk, so this is an expired sign-in.
                if let Err(failure) = self.store_record(&record) {
                    self.revoke(&record);
                    return Err(renewal_not_saved(&failure));
                }
                Ok(record)
            }
            Ok(current) => {
                self.revoke(&record);
                current.ok_or_else(not_signed_in)
            }
            Err(failure) => {
                self.revoke(&record);
                Err(failure)
            }
        }
    }

    /// A usable access token, refreshed (and the new pair stored) when it is
    /// about to expire. `SIGNED_OUT` or `EXPIRED` when there is none.
    pub fn access_token(&self) -> Result<String, Failure> {
        let Some(mut record) = self.stored()? else {
            return Err(not_signed_in());
        };
        if record["expires_at"]
            .as_u64()
            .is_some_and(|at| now() + REFRESH_MARGIN >= at)
        {
            record = self.refresh(&record)?;
        }
        Ok(text(&record, "access_token").unwrap_or_default())
    }

    /// `signed_out`, `expired`, or `signed_in` with the user (`verified`
    /// false and an `error` when Zendesk can't be reached right now).
    pub fn status(&self) -> Result<Value, Failure> {
        let Some(mut record) = self.stored()? else {
            return Ok(signed_out());
        };
        let offline = |record: &Value, failure: Failure| {
            json!({"ok": true, "state": "signed_in", "user": record.get("user").cloned().unwrap_or(Value::Null),
                   "verified": false, "error": failure.message})
        };
        let mut refreshed = false;
        if record["expires_at"]
            .as_u64()
            .is_some_and(|at| now() + REFRESH_MARGIN >= at)
        {
            match self.refresh(&record) {
                Ok(next) => (record, refreshed) = (next, true),
                Err(failure) if failure.code == "EXPIRED" => {
                    return Ok(json!({"ok": true, "state": "expired"}));
                }
                Err(failure) if failure.code == "SIGNED_OUT" => return Ok(signed_out()),
                Err(failure) if failure.code == "KEYRING_UNAVAILABLE" => return Err(failure),
                Err(failure) => return Ok(offline(&record, failure)),
            }
        }
        loop {
            let access = text(&record, "access_token").unwrap_or_default();
            match self.me(&access) {
                Ok(user) => {
                    if record.get("user") != Some(&user) {
                        record["user"] = user.clone();
                        if !self.save_user(&record)? {
                            return Ok(signed_out());
                        }
                    }
                    return Ok(
                        json!({"ok": true, "state": "signed_in", "user": user, "verified": true}),
                    );
                }
                Err(failure)
                    if failure.code == "UNAUTHORIZED"
                        && !refreshed
                        && record.get("refresh_token").is_some() =>
                {
                    match self.refresh(&record) {
                        Ok(next) => (record, refreshed) = (next, true),
                        Err(failure) if failure.code == "EXPIRED" => {
                            return Ok(json!({"ok": true, "state": "expired"}));
                        }
                        Err(failure) if failure.code == "SIGNED_OUT" => return Ok(signed_out()),
                        Err(failure) if failure.code == "KEYRING_UNAVAILABLE" => {
                            return Err(failure);
                        }
                        Err(failure) => return Ok(offline(&record, failure)),
                    }
                }
                Err(failure) if failure.code == "UNAUTHORIZED" => {
                    return Ok(json!({"ok": true, "state": "expired"}));
                }
                Err(failure) => return Ok(offline(&record, failure)),
            }
        }
    }

    /// Stores `record` (the same pair with the user's current name) only
    /// while the keyring still holds its pair. False when signed out
    /// meanwhile; a busy or unusable lock or a newer pair just skips the save.
    fn save_user(&self, record: &Value) -> Result<bool, Failure> {
        let Ok(_lock) = self.lock("token.lock", REFRESH_WAIT) else {
            return Ok(true);
        };
        let Some(raw) = self.vault.get()? else {
            return Ok(false);
        };
        let Some(current) = parse_record(&raw) else {
            return Ok(false);
        };
        // Display the live profile without rewriting a legacy item solely
        // because the name changed. Token renewal persists the next pair.
        // An oversized profile can still be shown online with the existing pair.
        if raw.starts_with(ENCODED_PREFIX)
            && same_pair(&current, record)
            && let Some(encoded) = Self::encode_record(record)
        {
            self.vault.put(&encoded)?;
        }
        Ok(true)
    }

    /// Removes the sign-in from the keyring and revokes its token at
    /// Zendesk (best effort), under the token lock: a refresh in flight
    /// finishes first, and the pair it stored is the one removed and revoked.
    pub fn logout(&self) -> Result<Value, Failure> {
        self.logout_within(LOGOUT_WAIT)
    }

    /// [`Account::logout`], waiting at most `wait` for a refresh in flight.
    /// When it is still running by then, or the lock can't be taken at all,
    /// the keyring is cleared anyway (and a refresh, comparing before it
    /// stores, revokes its pair instead), but sign-out answers `BUSY` or
    /// `LOCK_UNAVAILABLE`, never `signed_out`: it can't promise nothing survives.
    /// A locked keyring (`KEYRING_LOCKED`) keeps the pair: unread, it is
    /// neither removed nor revoked.
    fn logout_within(&self, wait: Duration) -> Result<Value, Failure> {
        // A browser login can still store even when token.lock is free.
        // Keep login.lock until revocation finishes, as login itself does.
        let started = Instant::now();
        let login = self.lock("login.lock", wait);
        if matches!(login, Err(NoLock::Busy)) {
            return Err(Failure::coded("BUSY", ACCOUNT_BUSY));
        }
        // Both locks share the original sign-out wait budget.
        let lock = self.lock("token.lock", wait.saturating_sub(started.elapsed()));
        // Read under the lock: what a refresh just stored is what goes.
        let record = self.stored().map_err(still_stored)?;
        let cleared = self.vault.delete().map_err(still_stored);
        let held = lock.map(drop);
        if let Some(record) = &record {
            self.revoke(record);
        }
        cleared?;
        match login.and(held) {
            Ok(()) => Ok(signed_out()),
            Err(NoLock::Busy) => Err(Failure::coded(
                "BUSY",
                "Sign-out didn't finish: another Zendesk request is still renewing the sign-in. Try again.",
            )),
            Err(NoLock::Unavailable(detail)) => Err(Failure::coded(
                "LOCK_UNAVAILABLE",
                crate::text::message(
                    "Sign-out didn't finish: the Zendesk sign-in's lock file can't be used (%1). Try again.",
                    &[&detail],
                ),
            )),
        }
    }

    /// The browser flow. `authorize` receives the URL to open; the helper
    /// then waits (until `wait` passes) for the redirect to the loopback port.
    /// The code is exchanged and the new pair stored under the token lock,
    /// so a refresh of an older pair can't overwrite it; without a usable
    /// lock the browser isn't opened (`LOCK_UNAVAILABLE`). A new pair that
    /// isn't stored (users/me fails, or the keyring refuses it) is revoked,
    /// and so is a stored pair the new one replaces.
    ///
    /// `gate` decides between Cancel and the browser (see [`Gate`]):
    /// cancelled before the browser's answer is accepted, the sign-in is
    /// `CANCELLED`; once it is accepted, `accepted` is called and the sign-in
    /// finishes whatever Cancel asks.
    pub fn login(
        &self,
        port: u16,
        wait: Duration,
        gate: &Gate,
        authorize: impl FnOnce(&str),
        accepted: impl FnOnce(),
    ) -> Result<Value, Failure> {
        // Register before opening the browser. Refreshes need only token.lock
        // and may proceed throughout the browser wait.
        let _login = self
            .lock("login.lock", Duration::ZERO)
            .map_err(|no| match no {
                NoLock::Busy => Failure::coded("BUSY", ACCOUNT_BUSY),
                no => no_login_lock(no),
            })?;
        if let Err(no @ NoLock::Unavailable(_)) = self.lock("token.lock", Duration::ZERO) {
            return Err(no_login_lock(no));
        }
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|error| {
            if error.kind() == ErrorKind::AddrInUse {
                Failure::coded(
                    "PORT_IN_USE",
                    crate::text::message("Port %1 is in use. Choose another redirect port (and update the OAuth client).", &[&port]),
                )
            } else {
                Failure::coded("PORT_IN_USE", crate::text::message("Can't listen on port %1 (%2).", &[&port, &error]))
            }
        })?;
        let verifier = oauth::base64url(&random(32)?);
        let state = oauth::base64url(&random(16)?);
        let redirect = oauth::redirect_uri(port);
        // Cancelled before the browser was asked: don't open it.
        if gate.cancelled() {
            return Err(cancelled());
        }
        authorize(
            &Authorize {
                base: &self.client.base,
                client_id: &self.client_id,
                redirect_uri: &redirect,
                challenge: &oauth::challenge(&verifier),
                state: &state,
            }
            .url(),
        );
        let code = wait_for_code(&listener, &state, Instant::now() + wait, gate)?;
        drop(listener);
        accepted();
        // Not exchanged without the lock, so no tokens are left unstored.
        let _token_lock = self
            .lock("token.lock", REFRESH_WAIT)
            .map_err(no_login_lock)?;
        // The pair this sign-in replaces. Read before the exchange, so a slow
        // keyring adds no time between getting the new pair and storing it.
        // Best effort: a keyring that can't be read now leaves it unrevoked.
        let replaced = self.stored().ok().flatten();
        // Codes live for 120 seconds: exchange at once.
        let reply = self.client.request(
            "POST",
            "/oauth/tokens",
            None,
            Some(&json!({
                "grant_type": "authorization_code",
                "code": code,
                "client_id": self.client_id,
                "redirect_uri": redirect,
                "scope": oauth::SCOPE,
                "code_verifier": verifier,
            })),
        )?;
        if reply.status != 200 {
            return Err(refused(&reply));
        }
        let mut record = tokens_from(&reply.body, None)?;
        // A pair that isn't stored would stay valid at Zendesk with nobody
        // holding it: revoke it when the user can't be read, and when the
        // keyring doesn't take it.
        let user = match self.me(&text(&record, "access_token").unwrap_or_default()) {
            Ok(user) => user,
            Err(failure) => {
                self.revoke(&record);
                return Err(failure);
            }
        };
        record["user"] = user.clone();
        // Nothing changed in the keyring, so the keyring's error says why.
        if let Err(failure) = self.store_record(&record) {
            self.revoke(&record);
            return Err(failure);
        }
        // Nobody holds the replaced pair any more.
        if let Some(old) = replaced.filter(|old| !same_pair(old, &record)) {
            self.revoke(&old);
        }
        Ok(json!({"ok": true, "state": "signed_in", "user": user, "verified": true}))
    }
}

impl Account<'_> {
    /// The named account lock, waiting at most `wait`: `Busy` while another helper
    /// still holds it, `Unavailable` when there is no lock directory or the
    /// lock file can't be used. Never "go on without it".
    fn lock(&self, name: &str, wait: Duration) -> Result<FileLock, NoLock> {
        let dir = self
            .locks
            .as_ref()
            .map_err(|detail| NoLock::Unavailable(detail.clone()))?;
        match FileLock::exclusive_within(&dir.join(name), wait) {
            Ok(Some(lock)) => Ok(lock),
            Ok(None) => Err(NoLock::Busy),
            Err(error) => Err(NoLock::Unavailable(error.to_string())),
        }
    }
}

fn random(bytes: usize) -> Result<Vec<u8>, Failure> {
    let mut data = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut data))
        .map_err(|error| {
            Failure::coded(
                "INTERNAL",
                crate::text::message("No randomness available (%1).", &[&error]),
            )
        })?;
    Ok(data)
}

fn page(status: &str, title: &str, body: &str) -> Vec<u8> {
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>{title}</title>\
         <body style=\"font:16px system-ui;margin:4em auto;max-width:28em;text-align:center\">\
         <h1 style=\"font-size:1.4em\">{title}</h1><p>{body}</p>"
    );
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
    .into_bytes()
}

/// Reads one request head (bounded in size and time) and answers it. The
/// browser's answer for this sign-in settles `gate`, unless Cancel did first.
fn handle(stream: TcpStream, state: &str, gate: &Gate) -> Option<Result<String, Failure>> {
    let mut stream = DeadlineStream::new(stream, Instant::now() + Duration::from_secs(5));
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_HEAD {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buffer[..n]),
        }
    }
    let (reply, outcome) = match oauth::parse_callback(&String::from_utf8_lossy(&head)) {
        Callback::Code { state: got, .. } | Callback::Denied { state: got, .. }
            if got == state && !gate.accept() =>
        {
            (
                page(
                    "200 OK",
                    "Sign-in cancelled",
                    "The sign-in was cancelled on the desktop. You can close this tab.",
                ),
                Some(Err(cancelled())),
            )
        }
        Callback::Code { code, state: got } if got == state => (
            page(
                "200 OK",
                "Signed in to Zendesk",
                "You can close this tab and go back to your desktop.",
            ),
            Some(Ok(code)),
        ),
        Callback::Denied { error, state: got } if got == state => (
            page(
                "200 OK",
                "Sign-in cancelled",
                "Zendesk didn't grant access. You can close this tab.",
            ),
            Some(Err(if error == "access_denied" {
                Failure::coded("ACCESS_DENIED", "Sign-in was cancelled in the browser.")
            } else {
                Failure::coded(
                    "HTTP",
                    "Zendesk refused the sign-in. Check the OAuth client's settings.",
                )
            })),
        ),
        // A stale tab from an earlier attempt: refuse it, keep waiting.
        Callback::Code { .. } | Callback::Denied { .. } => (
            page(
                "400 Bad Request",
                "Sign-in link expired",
                "Start again from the Zendesk settings.",
            ),
            None,
        ),
        Callback::Other => (page("404 Not Found", "Not found", ""), None),
    };
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
    outcome
}

/// Waits for the browser's answer. Cancel is seen within one 50 ms poll,
/// or once a request being read (at most 5 seconds) is answered.
fn wait_for_code(
    listener: &TcpListener,
    state: &str,
    deadline: Instant,
    gate: &Gate,
) -> Result<String, Failure> {
    listener
        .set_nonblocking(true)
        .map_err(|error| Failure::coded("INTERNAL", error.to_string()))?;
    loop {
        if gate.cancelled() {
            return Err(cancelled());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if let Some(outcome) = handle(stream, state, gate) {
                    return outcome;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => return Err(Failure::coded("INTERNAL", error.to_string())),
        }
        if Instant::now() >= deadline {
            return Err(Failure::coded(
                "TIMEOUT",
                "Sign-in wasn't finished in the browser in time.",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::Memory;
    use std::io::BufRead;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Barrier, Mutex};

    type Route = Box<dyn Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync>;
    /// (method, path, authorization, body) per request.
    type Log = Arc<Mutex<Vec<(String, String, String, Value)>>>;

    /// A fake Zendesk on loopback: answers every request with `route` (each
    /// connection on its own thread, so one held reply doesn't hold the
    /// others), recording (method, path, authorization, body).
    fn fake(route: Route) -> (String, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let route = Arc::new(route);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (log, route) = (Arc::clone(&log), Arc::clone(&route));
                std::thread::spawn(move || {
                    let mut stream = std::io::BufReader::new(stream.unwrap());
                    let mut line = String::new();
                    stream.read_line(&mut line).unwrap();
                    let mut parts = line.split_whitespace();
                    let (method, path) = (
                        parts.next().unwrap_or("").to_string(),
                        parts.next().unwrap_or("").to_string(),
                    );
                    let (mut length, mut auth) = (0usize, String::new());
                    loop {
                        let mut header = String::new();
                        stream.read_line(&mut header).unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        let (name, value) = header.split_once(": ").unwrap_or((header, ""));
                        match name.to_ascii_lowercase().as_str() {
                            "content-length" => length = value.parse().unwrap(),
                            "authorization" => auth = value.into(),
                            _ => {}
                        }
                    }
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let (status, reply) = route(&method, &path, &body);
                    log.lock().unwrap().push((method, path, auth, body));
                    let reply = reply.to_string();
                    let mut stream = stream.into_inner();
                    write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
                });
            }
        });
        (base, seen)
    }

    /// A directory that is removed when dropped, also when the test fails.
    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An [`Account`] that owns its lock directory: the directory goes when
    /// the account does, so no test run leaves one behind.
    struct Helper<'a> {
        account: Account<'a>,
        _locks: Dir,
    }

    impl<'a> std::ops::Deref for Helper<'a> {
        type Target = Account<'a>;
        fn deref(&self) -> &Account<'a> {
            &self.account
        }
    }

    impl std::ops::DerefMut for Helper<'_> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.account
        }
    }

    /// Like one helper process: its own account, with a lock directory of
    /// its own, so tests running in parallel don't wait for each other
    /// (tests that race helpers share one, see `locked`).
    fn account<'a>(base: &str, vault: &'a Memory) -> Helper<'a> {
        let locks = lock_dir("account");
        Helper {
            account: Account {
                client_id: "foamy".into(),
                client: Client::new(base.into(), Duration::from_secs(5)),
                vault,
                locks: Ok(locks.clone()),
            },
            _locks: Dir(locks),
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn query(url: &str, key: &str) -> String {
        url.split(['?', '&'])
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .unwrap()
            .to_string()
    }

    fn browser(port: u16, path: String) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).unwrap();
        page
    }

    #[test]
    fn login_runs_pkce_and_stores_the_tokens() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": "A1", "refresh_token": "R1", "expires_in": 1800, "token_type": "bearer"}),
            ),
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
            ),
            _ => (404, json!({})),
        }));
        let vault = Memory::default();
        let port = free_port();
        let mut challenge = String::new();
        let result = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(10),
                &Gate::default(),
                |url| {
                    assert!(url.starts_with(&format!("{base}/oauth/authorizations/new?")));
                    assert_eq!(query(url, "code_challenge_method"), "S256");
                    let state = query(url, "state");
                    challenge = query(url, "code_challenge");
                    std::thread::spawn(move || {
                        // A stray request and a stale tab first: both refused, the wait goes on.
                        assert!(browser(port, "/favicon.ico".into()).starts_with("HTTP/1.1 404"));
                        assert!(
                            browser(port, "/callback?code=old&state=stale".into())
                                .starts_with("HTTP/1.1 400")
                        );
                        assert!(
                            browser(port, format!("/callback?code=C1&state={state}"))
                                .contains("Signed in to Zendesk")
                        );
                    });
                },
                || {},
            )
            .unwrap();
        assert_eq!(result["state"], "signed_in");
        assert_eq!(result["user"]["name"], "Alex");
        let seen = seen.lock().unwrap();
        let exchange = &seen[0].3;
        assert_eq!(exchange["grant_type"], "authorization_code");
        assert_eq!(exchange["code"], "C1");
        assert_eq!(
            exchange["redirect_uri"],
            format!("http://127.0.0.1:{port}/callback")
        );
        assert!(exchange.get("client_secret").is_none());
        let verifier = exchange["code_verifier"].as_str().unwrap();
        assert_eq!(verifier.len(), 43);
        // Zendesk refuses the exchange unless the two belong together.
        assert_eq!(
            challenge,
            oauth::challenge(verifier),
            "the URL's challenge is the S256 of the exchanged verifier"
        );
        assert_eq!(seen[1].2, "Bearer A1");
        let stored: Value = parse_record(&vault.get().unwrap().unwrap()).unwrap();
        assert_eq!(
            (
                stored["access_token"].as_str(),
                stored["refresh_token"].as_str()
            ),
            (Some("A1"), Some("R1"))
        );
        assert!(stored["expires_at"].as_u64().unwrap() > now());
    }

    /// The keyring takes no new sign-in: the exchanged pair would stay valid
    /// at Zendesk with nobody holding it, so it is revoked, and the
    /// keyring's error is the answer.
    #[test]
    fn a_login_the_keyring_does_not_store_is_revoked() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": "A1", "refresh_token": "R1", "expires_in": 1800}),
            ),
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
            ),
            _ => (204, Value::Null),
        }));
        let vault = Memory::default();
        vault.read_only.store(true, Ordering::SeqCst);
        let port = free_port();
        let failure = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(10),
                &Gate::default(),
                |url| {
                    let state = query(url, "state");
                    std::thread::spawn(move || {
                        browser(port, format!("/callback?code=C1&state={state}"))
                    });
                },
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "KEYRING_UNAVAILABLE");
        assert_eq!(revoked(&seen), ["Bearer A1"]);
        assert!(vault.held().is_none());
    }

    /// Zendesk issued the pair but users/me fails (Zendesk is down, or it
    /// refuses the token): the sign-in fails with that error, and the pair,
    /// never stored, is revoked.
    #[test]
    fn a_login_whose_user_check_fails_revokes_the_new_pair() {
        for (status, code) in [(503u16, "HTTP"), (401, "UNAUTHORIZED")] {
            let (base, seen) = fake(Box::new(move |method, path, _| match (method, path) {
                ("POST", "/oauth/tokens") => (
                    200,
                    json!({"access_token": "A1", "refresh_token": "R1", "expires_in": 1800}),
                ),
                ("GET", "/api/v2/users/me.json") => (status, json!({})),
                _ => (204, Value::Null),
            }));
            let vault = Memory::default();
            let port = free_port();
            let failure = account(&base, &vault)
                .login(
                    port,
                    Duration::from_secs(10),
                    &Gate::default(),
                    |url| {
                        let state = query(url, "state");
                        std::thread::spawn(move || {
                            browser(port, format!("/callback?code=C1&state={state}"))
                        });
                    },
                    || {},
                )
                .unwrap_err();
            assert_eq!(failure.code, code, "HTTP {status}");
            assert_eq!(revoked(&seen), ["Bearer A1"], "HTTP {status}");
            assert!(vault.held().is_none(), "HTTP {status}");
        }
    }

    /// A sign-in over a stored one (the panel offered Sign in because the
    /// check failed): once the new pair is stored, the replaced pair would
    /// stay valid at Zendesk with nobody holding it, so it is revoked. When
    /// the new pair isn't stored, the old one stays and only the new is revoked.
    #[test]
    fn a_login_over_a_stored_pair_revokes_the_pair_it_replaces() {
        for (case, me_status, read_only, result, revokes, kept) in [
            ("stored", 200u16, false, "signed_in", "Bearer A1", "A2"),
            (
                "keyring refuses",
                200,
                true,
                "KEYRING_UNAVAILABLE",
                "Bearer A2",
                "A1",
            ),
            ("missing user", 200, false, "HTTP", "Bearer A2", "A1"),
            ("invalid id", 200, false, "HTTP", "Bearer A2", "A1"),
            ("user check fails", 503, false, "HTTP", "Bearer A2", "A1"),
        ] {
            let (base, seen) = fake(Box::new(move |method, path, _| match (method, path) {
                ("POST", "/oauth/tokens") => (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                ),
                ("GET", "/api/v2/users/me.json") => (
                    me_status,
                    match case {
                        "missing user" => json!({}),
                        "invalid id" => json!({"user": {"id": -1, "name": "Alex"}}),
                        _ => json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
                    },
                ),
                _ => (204, Value::Null),
            }));
            let vault = Memory::default();
            vault
                .put(&json!({"access_token": "A1", "refresh_token": "R1"}).to_string())
                .unwrap();
            vault.read_only.store(read_only, Ordering::SeqCst);
            let port = free_port();
            let answer = account(&base, &vault).login(
                port,
                Duration::from_secs(10),
                &Gate::default(),
                |url| {
                    let state = query(url, "state");
                    std::thread::spawn(move || {
                        browser(port, format!("/callback?code=C1&state={state}"))
                    });
                },
                || {},
            );
            match answer {
                Ok(reply) => assert_eq!(reply["state"], result, "{case}"),
                Err(failure) => assert_eq!(failure.code, result, "{case}"),
            }
            assert_eq!(revoked(&seen), [revokes], "{case}");
            let stored: Value = parse_record(&vault.held().unwrap()).unwrap();
            assert_eq!(stored["access_token"], kept, "{case}");
        }
    }

    #[test]
    fn a_denied_login_reports_it() {
        let (base, _) = fake(Box::new(|_, _, _| (500, json!({}))));
        let vault = Memory::default();
        let port = free_port();
        let failure = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(10),
                &Gate::default(),
                |url| {
                    let state = query(url, "state");
                    std::thread::spawn(move || {
                        browser(port, format!("/callback?error=access_denied&state={state}"))
                    });
                },
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "ACCESS_DENIED");
        assert!(vault.get().unwrap().is_none());
    }

    #[test]
    fn a_login_nobody_finishes_times_out() {
        let (base, _) = fake(Box::new(|_, _, _| (500, json!({}))));
        let vault = Memory::default();
        let failure = account(&base, &vault)
            .login(
                free_port(),
                Duration::from_millis(200),
                &Gate::default(),
                |_| {},
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "TIMEOUT");
    }

    /// Cancel while the browser is open: the helper stops within a poll,
    /// asks Zendesk nothing, stores nothing and stops listening.
    #[test]
    fn a_login_cancelled_while_it_waits_stops_without_asking_zendesk() {
        let (base, seen) = fake(Box::new(|_, _, _| (500, json!({}))));
        let vault = Memory::default();
        let port = free_port();
        let gate = Gate::default();
        let started = Instant::now();
        let failure = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(10),
                &gate,
                |_| assert!(gate.cancel(), "nothing was accepted yet"),
                || panic!("a cancelled sign-in is never accepted"),
            )
            .unwrap_err();
        assert_eq!(failure.code, "CANCELLED");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(seen.lock().unwrap().is_empty());
        assert!(vault.held().is_none());
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    }

    /// Cancelled before the listener is up: the browser is never opened.
    #[test]
    fn a_login_cancelled_before_it_starts_does_not_open_the_browser() {
        let vault = Memory::default();
        let gate = Gate::default();
        assert!(gate.cancel());
        let failure = account("http://127.0.0.1:1", &vault)
            .login(
                free_port(),
                Duration::from_secs(10),
                &gate,
                |_| panic!("the browser was opened"),
                || panic!("accepted"),
            )
            .unwrap_err();
        assert_eq!(failure.code, "CANCELLED");
    }

    /// Cancel and the browser's answer cross: whichever settles the gate
    /// first wins. The browser's answer after Cancel is refused and its
    /// code never exchanged; Cancel after the answer changes nothing.
    #[test]
    fn cancel_and_the_browser_s_answer_have_one_winner() {
        for (case, callback) in [
            ("code", "/callback?code=C1&state=S1"),
            ("denied", "/callback?error=access_denied&state=S1"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let tab = std::thread::spawn(move || browser(port, callback.into()));
            let (stream, _) = listener.accept().unwrap();
            let gate = Gate::default();
            assert!(gate.cancel());
            let outcome = handle(stream, "S1", &gate).unwrap();
            assert_eq!(outcome.unwrap_err().code, "CANCELLED", "{case}");
            assert!(tab.join().unwrap().contains("Sign-in cancelled"), "{case}");
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let tab = std::thread::spawn(move || browser(port, "/callback?code=C1&state=S1".into()));
        let (stream, _) = listener.accept().unwrap();
        let gate = Gate::default();
        assert_eq!(handle(stream, "S1", &gate).unwrap().unwrap(), "C1");
        assert!(tab.join().unwrap().contains("Signed in to Zendesk"));
        assert!(!gate.cancel(), "the accepted answer wins");
        // A stale tab settles nothing: Cancel still wins after it.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let tab = std::thread::spawn(move || browser(port, "/callback?code=C0&state=old".into()));
        let (stream, _) = listener.accept().unwrap();
        let gate = Gate::default();
        assert!(handle(stream, "S1", &gate).is_none());
        tab.join().unwrap();
        assert!(gate.cancel());
    }

    /// Cancel after the browser's answer was accepted: the sign-in is stored
    /// and the pair it replaces revoked, as without Cancel.
    #[test]
    fn a_login_cancelled_after_the_browser_answered_finishes() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
            ),
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
            ),
            _ => (204, Value::Null),
        }));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1", "refresh_token": "R1"}).to_string())
            .unwrap();
        let port = free_port();
        let gate = Gate::default();
        let reply = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(10),
                &gate,
                |url| {
                    let state = query(url, "state");
                    std::thread::spawn(move || {
                        browser(port, format!("/callback?code=C1&state={state}"))
                    });
                },
                || assert!(!gate.cancel(), "Cancel after the answer changes nothing"),
            )
            .unwrap();
        assert_eq!(reply["state"], "signed_in");
        let stored: Value = parse_record(&vault.held().unwrap()).unwrap();
        assert_eq!(stored["access_token"], "A2");
        assert_eq!(revoked(&seen), ["Bearer A1"]);
    }

    #[test]
    fn sign_out_cannot_succeed_between_callback_acceptance_and_the_token_lock() {
        let (base, seen) = fake(Box::new(|method, _, _| match method {
            "POST" => (200, json!({"access_token": "NEW", "refresh_token": "R2"})),
            "GET" => (200, json!({"user": {"id": 7, "name": "Alex"}})),
            _ => (204, Value::Null),
        }));
        let dir = Dir(lock_dir("accepted-signout"));
        let vault = Memory::default();
        let old = json!({"access_token": "OLD", "refresh_token": "R1"}).to_string();
        vault.put(&old).unwrap();
        let login = locked(&base, &vault, &dir.0);
        let other = locked(&base, &vault, &dir.0);
        let port = free_port();
        let reply = login.login(
            port,
            Duration::from_secs(5),
            &Gate::default(),
            |url| {
                let state = query(url, "state");
                std::thread::spawn(move || {
                    browser(port, format!("/callback?code=C1&state={state}"))
                });
            },
            || {
                let failure = other
                    .logout_within(Duration::ZERO)
                    .expect_err("an accepted login can still store its pair after this sign-out");
                assert_eq!(failure.code, "BUSY");
                assert_eq!(vault.held().as_deref(), Some(old.as_str()));
            },
        );
        assert_eq!(reply.unwrap()["state"], "signed_in");
        assert_eq!(other.status().unwrap()["state"], "signed_in");
        assert_eq!(revoked(&seen), ["Bearer OLD"]);
        assert_eq!(other.logout().unwrap()["state"], "signed_out");
        assert_eq!(other.status().unwrap()["state"], "signed_out");
        assert_eq!(revoked(&seen), ["Bearer OLD", "Bearer NEW"]);
    }

    #[test]
    fn login_cannot_open_a_browser_during_sign_out() {
        let hold = Hold::new();
        let held = Arc::clone(&hold);
        let (base, seen) = fake(Box::new(move |_, _, _| {
            held.pause();
            (204, Value::Null)
        }));
        let dir = Dir(lock_dir("signout-first"));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "OLD"}).to_string())
            .unwrap();
        let overlap = locked(&base, &vault, &dir.0);
        let (logout, failure) = std::thread::scope(|scope| {
            let logout = scope.spawn(|| locked(&base, &vault, &dir.0).logout());
            hold.entered.wait();
            let gate = Gate::default();
            let login = overlap.login(
                free_port(),
                Duration::ZERO,
                &gate,
                |_| {
                    gate.cancel();
                },
                || {},
            );
            hold.released.wait();
            (logout.join().unwrap(), login.unwrap_err())
        });
        assert_eq!(
            failure.code, "BUSY",
            "sign-out already owns the account change"
        );
        assert_eq!(logout.unwrap()["state"], "signed_out");
        assert_eq!(overlap.status().unwrap()["state"], "signed_out");
        assert_eq!(revoked(&seen), ["Bearer OLD"]);
    }

    #[test]
    fn an_unusable_login_lock_refuses_login_and_prevents_confirmed_sign_out() {
        let dir = Dir(lock_dir("broken-login-lock"));
        std::fs::create_dir(dir.0.join("login.lock")).unwrap();
        let vault = Memory::default();
        let helper = locked("http://127.0.0.1:1", &vault, &dir.0);
        let gate = Gate::default();
        let failure = helper
            .login(
                free_port(),
                Duration::ZERO,
                &gate,
                |_| {
                    gate.cancel();
                },
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "LOCK_UNAVAILABLE");
        assert_eq!(helper.logout().unwrap_err().code, "LOCK_UNAVAILABLE");
    }

    #[test]
    fn a_second_login_is_busy_while_one_waits() {
        let dir = lock_dir("busy-login");
        let held = FileLock::try_exclusive(&dir.join("login.lock")).unwrap();
        assert!(held.is_some());
        let vault = Memory::default();
        let mut second = account("http://127.0.0.1:1", &vault);
        second.locks = Ok(dir.clone());
        let failure = second
            .login(
                free_port(),
                Duration::from_secs(1),
                &Gate::default(),
                |_| {},
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "BUSY");
        drop(held);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_busy_port_is_reported() {
        let (base, _) = fake(Box::new(|_, _, _| (500, json!({}))));
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let vault = Memory::default();
        let failure = account(&base, &vault)
            .login(
                port,
                Duration::from_secs(1),
                &Gate::default(),
                |_| {},
                || {},
            )
            .unwrap_err();
        assert_eq!(failure.code, "PORT_IN_USE");
    }

    #[test]
    fn status_refreshes_an_expiring_token_and_stores_the_new_pair_first() {
        let (base, seen) = fake(Box::new(|method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") if body["refresh_token"] == "R1" => (
                200,
                json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
            ),
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
            ),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let vault = Memory::default();
        vault
            .put(
                &json!({"access_token": "A1", "refresh_token": "R1", "expires_at": now() + 10})
                    .to_string(),
            )
            .unwrap();
        let status = account(&base, &vault).status().unwrap();
        assert_eq!(
            (status["state"].as_str(), status["verified"].as_bool()),
            (Some("signed_in"), Some(true))
        );
        let stored: Value = parse_record(&vault.get().unwrap().unwrap()).unwrap();
        assert_eq!(
            (
                stored["access_token"].as_str(),
                stored["refresh_token"].as_str()
            ),
            (Some("A2"), Some("R2"))
        );
        assert_eq!(stored["user"]["email"], "alex@acme.com");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].3["grant_type"], "refresh_token");
        assert_eq!(seen[1].2, "Bearer A2");
    }

    #[test]
    fn a_revoked_refresh_token_means_sign_in_again() {
        let (base, _) = fake(Box::new(|method, path, _| match (method, path) {
            ("GET", "/api/v2/users/me.json") => (401, json!({"error": "invalid_token"})),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let vault = Memory::default();
        vault
            .put(
                &json!({"access_token": "A1", "refresh_token": "R1", "expires_at": now() + 3600})
                    .to_string(),
            )
            .unwrap();
        assert_eq!(account(&base, &vault).status().unwrap()["state"], "expired");
    }

    #[test]
    fn keyring_size_limit_preserves_a_working_credential() {
        let vault = Memory::default();
        let helper = account("http://127.0.0.1:1", &vault);
        // A safe legacy JSON record can fit even if percent-encoding would not.
        let record = json!({"access_token": "%".repeat(8000)});
        helper.store_record(&record).unwrap();
        let original = vault.held().unwrap();
        assert!(
            original.len() <= 8192,
            "secret-tool truncates stdin after 8192 bytes"
        );
        assert_eq!(helper.stored().unwrap(), Some(record));
        for token in ["a".repeat(8192), format!("{}\\", "%".repeat(3000))] {
            let oversized = json!({"access_token": token});
            assert_eq!(
                helper.store_record(&oversized).unwrap_err().code,
                "KEYRING_UNAVAILABLE"
            );
            assert_eq!(vault.held().unwrap(), original);
        }
    }

    #[test]
    fn oversized_offline_profile_does_not_discard_renewed_tokens() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({
                    "access_token": "A".repeat(4000), "refresh_token": "R".repeat(4000),
                    "expires_in": 3600
                }),
            ),
            _ => (204, Value::Null),
        }));
        let vault = Memory::default();
        let helper = account(&base, &vault);
        helper
            .store_record(&json!({
                "access_token": "old", "refresh_token": "old-refresh", "expires_at": 1,
                "user": {"name": "Alex \"M\"", "email": "alex@acme.com"}
            }))
            .unwrap();
        assert_eq!(helper.access_token().unwrap(), "A".repeat(4000));
        let stored = helper.stored().unwrap().unwrap();
        assert_eq!(stored["refresh_token"], "R".repeat(4000));
        assert!(stored["expires_at"].as_u64().unwrap() > now());
        assert!(stored.get("user").is_none());
        assert!(revoked(&seen).is_empty());
    }

    #[test]
    fn damaged_versioned_credentials_are_unusable() {
        let canonical = format!("v1:{}", oauth::encode(r#"{"access_token":"sample/value"}"#));
        assert!(parse_record(&canonical).is_some());
        for damage in ["%2f", "%2", "+", "%FF"] {
            assert!(
                parse_record(&canonical.replace("%2F", damage)).is_none(),
                "{damage}"
            );
        }
        let oversized = canonical.replace("sample", &"x".repeat(8192));
        assert!(parse_record(&oversized).is_none());
    }

    #[test]
    fn a_profile_that_outgrows_the_keyring_keeps_the_verified_sign_in() {
        let user = json!({"id": 7, "name": "Alex \"M\"", "email": "alex@acme.com"});
        let (base, _) = fake(Box::new(move |_, _, _| (200, json!({"user": user}))));
        let vault = Memory::default();
        let helper = account(&base, &vault);
        helper
            .store_record(&json!({
                "access_token": "A".repeat(4000), "refresh_token": "R".repeat(4000),
                "expires_at": now() + 3600,
                "user": {"name": "Alex", "email": "alex@acme.com"}
            }))
            .unwrap();
        let prior = vault.held().unwrap();
        assert!(prior.starts_with(ENCODED_PREFIX));
        let status = helper.status().unwrap();
        assert_eq!(status["state"], "signed_in");
        assert_eq!(status["verified"], true);
        assert_eq!(status["user"]["name"], "Alex \"M\"");
        assert_eq!(vault.held().unwrap(), prior);
    }

    #[test]
    fn offline_status_keeps_the_stored_user() {
        let vault = Memory::default();
        vault
            .put(
                &json!({"access_token": "A1", "user": {"name": "Alex", "email": "alex@acme.com"}})
                    .to_string(),
            )
            .unwrap();
        let status = account(&format!("http://127.0.0.1:{}", free_port()), &vault)
            .status()
            .unwrap();
        assert_eq!(
            (status["state"].as_str(), status["verified"].as_bool()),
            (Some("signed_in"), Some(false))
        );
        assert_eq!(status["user"]["name"], "Alex");
        assert_eq!(
            account("http://127.0.0.1:1", &Memory::default())
                .status()
                .unwrap()["state"],
            "signed_out"
        );
    }

    /// A keyring that answers its first `readable` reads and then can't be
    /// read at all (say, secret-tool stopped answering).
    struct Fading {
        memory: Memory,
        readable: usize,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl Vault for Fading {
        fn get(&self) -> Result<Option<String>, Failure> {
            if self.reads.fetch_add(1, Ordering::SeqCst) >= self.readable {
                return Err(crate::vault::unavailable("the keyring didn't answer"));
            }
            self.memory.get()
        }
        fn put(&self, secret: &str) -> Result<(), Failure> {
            self.memory.put(secret)
        }
        fn delete(&self) -> Result<(), Failure> {
            self.memory.delete()
        }
    }

    /// The keyring stops answering before a renewal reads it again: the
    /// check fails with the keyring's error, whether the renewal was due or
    /// followed a refused token, and Zendesk is never asked for a new pair.
    #[test]
    fn a_keyring_that_stops_answering_during_a_check_is_one_error() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
            ),
            ("GET", "/api/v2/users/me.json") => (401, json!({"error": "invalid_token"})),
            _ => (204, Value::Null),
        }));
        for (what, expires_in) in [("due", 10), ("refused", 3600)] {
            let pair =
                json!({"access_token": "A1", "refresh_token": "R1", "expires_at": now() + expires_in})
                    .to_string();
            let vault = Fading {
                memory: Memory::default(),
                readable: 1,
                reads: Default::default(),
            };
            vault.memory.put(&pair).unwrap();
            let unused = Memory::default();
            let mut helper = account(&base, &unused);
            helper.vault = &vault;
            let failure = helper.status().expect_err(what);
            assert_eq!(failure.code, "KEYRING_UNAVAILABLE", "{what}");
            assert_eq!(
                vault.memory.held().as_deref(),
                Some(pair.as_str()),
                "{what}"
            );
        }
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.0 == "POST"),
            "no pair was spent"
        );
    }

    #[test]
    fn fetch_lists_mine_and_unassigned_in_my_groups() {
        let (base, seen) = fake(Box::new(|method, path, _| {
            assert_eq!(method, "GET");
            let path = path.to_string();
            if path == "/api/v2/users/me.json" {
                (200, json!({"user": {"id": 7, "name": "Alex"}}))
            } else if path == "/api/v2/users/7/groups.json" {
                (200, json!({"groups": [{"id": 30, "name": "IT support"}]}))
            } else if path.starts_with("/api/v2/groups.json") {
                (
                    200,
                    json!({"groups": [{"id": 30, "name": "IT support"}, {"id": 31, "name": "Billing"}]}),
                )
            } else if path.contains("assignee%3Ame") {
                (
                    200,
                    json!({"results": [{"id": 1, "result_type": "ticket", "subject": "VPN", "status": "open", "priority": "high",
                    "assignee_id": 7, "group_id": 31, "requester_id": 9, "updated_at": "2026-11-06T09:40:00Z"}]}),
                )
            } else if path.contains("assignee%3Anone%20group%3A30") {
                (
                    200,
                    json!({"results": [{"id": 2, "result_type": "ticket", "subject": "Display", "status": "hold", "priority": null,
                    "assignee_id": null, "group_id": 30, "requester_id": 9, "updated_at": "2026-11-06T09:28:00Z"}]}),
                )
            } else if path.starts_with("/api/v2/tickets/2/comments.json") {
                (
                    200,
                    json!({"comments": [
                    {"id": 502, "author_id": 7, "public": false, "plain_body": "Checking", "created_at": "2026-11-06T09:28:00Z"},
                    {"id": 501, "author_id": 9, "public": true, "plain_body": "Screen is black", "created_at": "2026-11-06T09:20:00Z"}]}),
                )
            } else if path.starts_with("/api/v2/users/show_many.json?ids=7,9") {
                (
                    200,
                    json!({"users": [{"id": 7, "name": "Alex"}, {"id": 9, "name": "Maria"}]}),
                )
            } else {
                (404, json!({"error": path}))
            }
        }));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        let mut known = serde_json::Map::new();
        known.insert("1".into(), json!("2026-11-06T09:40:00Z"));
        let reply = crate::tickets::fetch(&account(&base, &vault), &known).unwrap();
        let tickets = reply["tickets"].as_array().unwrap();
        assert_eq!(tickets.len(), 2);
        assert_eq!(tickets[0]["id"], "1");
        assert_eq!(tickets[0]["unchanged"], true);
        assert_eq!(
            (
                tickets[0]["status"].as_str(),
                tickets[0]["priority"].as_str()
            ),
            (Some("Open"), Some("High"))
        );
        assert_eq!(
            (tickets[0]["group"].as_str(), tickets[0]["mine"].as_bool()),
            (Some("Billing"), Some(true))
        );
        let display = &tickets[1];
        assert_eq!(
            (
                display["status"].as_str(),
                display["assignee"].as_str(),
                display["requester"].as_str()
            ),
            (Some("On-hold"), Some(""), Some("Maria"))
        );
        assert_eq!(
            (
                tickets[0]["unassigned"].as_bool(),
                display["unassigned"].as_bool()
            ),
            (Some(false), Some(true))
        );
        let comments = display["comments"].as_array().unwrap();
        assert_eq!(
            comments[0],
            json!({"id": 502, "author": "Alex", "mine": true, "public": false, "created": 1_793_957_280_000_i64, "body": "Checking"})
        );
        assert_eq!(comments[1]["author"], "Maria");
        assert_eq!(
            reply["truncated"],
            json!({"tickets": false, "groups": false})
        );
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|request| request.2 == "Bearer A1"));
        assert!(
            !seen
                .iter()
                .any(|request| request.1.starts_with("/api/v2/tickets/1/")),
            "no comments for an unchanged ticket"
        );
    }

    /// An agent in `groups` groups whose own search has 100 results (more
    /// when `more_mine`); with `extra`, one newer unassigned ticket in the
    /// first group.
    fn crowded(more_mine: bool, groups: usize, extra: bool) -> (String, Log) {
        fake(Box::new(move |_, path, _| {
            let path = path.to_string();
            let ticket = |id: u64| {
                json!({"id": id, "result_type": "ticket", "subject": "T", "status": "open",
                                         "assignee_id": 7, "requester_id": 7, "updated_at": format!("2026-11-06T09:{:02}:00Z", id % 60)})
            };
            if path == "/api/v2/users/me.json" {
                (200, json!({"user": {"id": 7, "name": "Alex"}}))
            } else if path == "/api/v2/users/7/groups.json" {
                let list: Vec<Value> = (0..groups as u64)
                    .map(|id| json!({"id": 100 + id, "name": format!("G{id}")}))
                    .collect();
                (200, json!({"groups": list}))
            } else if path.starts_with("/api/v2/groups.json") {
                (200, json!({"groups": []}))
            } else if path.contains("assignee%3Ame") {
                let page: Vec<Value> = (1..=100).map(ticket).collect();
                if more_mine {
                    (
                        200,
                        json!({"results": page, "count": 130, "next_page": "https://acme.zendesk.com/api/v2/search.json?page=2"}),
                    )
                } else {
                    (
                        200,
                        json!({"results": page, "count": 100, "next_page": null}),
                    )
                }
            } else if extra && path.contains("assignee%3Anone%20group%3A100&") {
                (
                    200,
                    json!({"results": [{"id": 1000, "result_type": "ticket", "subject": "New", "status": "new",
                    "assignee_id": null, "group_id": 100, "requester_id": 7, "updated_at": "2026-11-07T00:00:00Z"}],
                    "count": 1, "next_page": null}),
                )
            } else if path.contains("assignee%3Anone") {
                (200, json!({"results": [], "count": 0, "next_page": null}))
            } else if path.contains("/comments.json") {
                (200, json!({"comments": []}))
            } else if path.starts_with("/api/v2/users/show_many.json") {
                (200, json!({"users": [{"id": 7, "name": "Alex"}]}))
            } else {
                (404, json!({"error": path}))
            }
        }))
    }

    #[test]
    fn fetch_says_when_the_inbox_is_cut_short() {
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        let none = serde_json::Map::new();
        // (more_mine, groups, extra, truncated): complete; own search with
        // more pages; past 20 groups; one page each but 101 in the merged list.
        for (more_mine, groups, extra, expected) in [
            (false, 20, false, json!({"tickets": false, "groups": false})),
            (true, 20, false, json!({"tickets": true, "groups": false})),
            (false, 25, false, json!({"tickets": false, "groups": true})),
            (false, 20, true, json!({"tickets": true, "groups": false})),
        ] {
            let row = format!("{more_mine} {groups} {extra}");
            let (base, seen) = crowded(more_mine, groups, extra);
            let reply = crate::tickets::fetch(&account(&base, &vault), &none).unwrap();
            let tickets = reply["tickets"].as_array().unwrap();
            assert_eq!(tickets.len(), 100, "{row}");
            assert_eq!(reply["truncated"], expected, "{row}");
            if extra {
                let ids: Vec<&str> = tickets.iter().map(|t| t["id"].as_str().unwrap()).collect();
                assert_eq!(ids[0], "1000", "the newest first");
                // Ticket 60 is the only one updated at minute 00: the oldest.
                assert!(!ids.contains(&"60"), "the oldest one is the one cut");
            }
            let seen = seen.lock().unwrap();
            let searches = seen
                .iter()
                .filter(|request| request.1.contains("assignee%3Anone"))
                .count();
            assert_eq!(searches, 20, "at most 20 group searches, {row}");
            let fetches = seen
                .iter()
                .filter(|request| request.1.contains("/comments.json"))
                .count();
            assert_eq!(fetches, 25, "at most 25 comment fetches per run, {row}");
            let deferred = tickets.iter().filter(|t| t["deferred"] == true).count();
            assert_eq!(deferred, 75, "the rest come next run, {row}");
        }
    }

    #[test]
    fn one_run_sends_about_8_mb_of_comments_and_defers_the_rest() {
        // Ten changed tickets with 20 comments of 16384 four-byte characters
        // each: about 1.3 MB of comments per ticket, 13 MB in all. A higher id
        // is a newer ticket, so only the helper's sort puts ticket 10 first.
        let (base, _) = fake(Box::new(|_, path, _| {
            let path = path.to_string();
            if path == "/api/v2/users/me.json" {
                (200, json!({"user": {"id": 7, "name": "Alex"}}))
            } else if path.contains("groups.json") {
                (200, json!({"groups": []}))
            } else if path.contains("assignee%3Ame") {
                let page: Vec<Value> = (1..=10u64)
                    .map(|id| json!({"id": id, "result_type": "ticket", "subject": "T", "status": "open", "assignee_id": 7,
                                     "requester_id": 7, "updated_at": format!("2026-11-06T09:{:02}:00Z", 40 + id)}))
                    .collect();
                (200, json!({"results": page, "count": 10}))
            } else if path.contains("/comments.json") {
                let list: Vec<Value> = (0..20)
                    .map(|n| json!({"id": n, "author_id": 7, "public": true, "plain_body": "😀".repeat(16 * 1024),
                                    "created_at": "2026-11-06T09:00:00Z"}))
                    .collect();
                (200, json!({"comments": list}))
            } else if path.starts_with("/api/v2/users/show_many.json") {
                (200, json!({"users": [{"id": 7, "name": "Alex"}]}))
            } else {
                (404, json!({"error": path}))
            }
        }));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        let reply =
            crate::tickets::fetch(&account(&base, &vault), &serde_json::Map::new()).unwrap();
        let tickets = reply["tickets"].as_array().unwrap();
        let with: Vec<&str> = tickets
            .iter()
            .filter(|t| t["comments"].is_array())
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(with, ["10", "9", "8", "7", "6", "5"], "the newest first");
        assert!(tickets[6..].iter().all(|t| t["deferred"] == true));
        let size = reply.to_string().len();
        assert!(
            size <= 8 * 1024 * 1024 + 64 * 1024,
            "{size} bytes in one reply"
        );
        assert_eq!(tickets[0]["comments"].as_array().unwrap().len(), 20);
    }

    #[test]
    fn an_agent_named_unassigned_is_an_assignee() {
        let (base, _) = fake(Box::new(|_, path, _| {
            let path = path.to_string();
            if path == "/api/v2/users/me.json" {
                (200, json!({"user": {"id": 7, "name": "Alex"}}))
            } else if path.contains("groups.json") {
                (200, json!({"groups": []}))
            } else if path.contains("assignee%3Ame") {
                (
                    200,
                    json!({"results": [
                    {"id": 1, "result_type": "ticket", "status": "open", "assignee_id": 8, "requester_id": 9, "updated_at": "2026-11-06T09:40:00Z"},
                    {"id": 2, "result_type": "ticket", "status": "open", "assignee_id": null, "requester_id": 9, "updated_at": "2026-11-06T09:30:00Z"}]}),
                )
            } else if path.contains("/comments.json") {
                (200, json!({"comments": []}))
            } else if path.starts_with("/api/v2/users/show_many.json") {
                (
                    200,
                    json!({"users": [{"id": 8, "name": "Unassigned"}, {"id": 9, "name": "Maria"}]}),
                )
            } else {
                (404, json!({"error": path}))
            }
        }));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        let reply =
            crate::tickets::fetch(&account(&base, &vault), &serde_json::Map::new()).unwrap();
        let tickets = reply["tickets"].as_array().unwrap();
        let who = |t: &Value| (t["assignee"].clone(), t["unassigned"].clone());
        assert_eq!(who(&tickets[0]), (json!("Unassigned"), json!(false)));
        assert_eq!(who(&tickets[1]), (json!(""), json!(true)));
    }

    #[test]
    fn a_refusal_shows_one_short_line_of_zendesk_s_error() {
        let refusal = |error: Value| {
            refused(&crate::http::Reply {
                status: 400,
                body: json!({ "error": error }),
            })
            .message
        };
        assert_eq!(
            refusal(json!("invalid_client")),
            "Zendesk refused the sign-in (%1).\u{1f}invalid_client"
        );
        let long = refusal(json!(format!("{}\nmore", "x".repeat(10_000))));
        let value = long.split('\u{1f}').nth(1).unwrap();
        assert_eq!(value, format!("{}…", "x".repeat(80)));
        assert_eq!(
            refused(&crate::http::Reply {
                status: 400,
                body: json!({"error": "invalid_grant"})
            })
            .code,
            "EXPIRED"
        );
    }

    #[test]
    fn fetch_without_a_sign_in_says_so() {
        let vault = Memory::default();
        let failure = crate::tickets::fetch(
            &account("http://127.0.0.1:1", &vault),
            &serde_json::Map::new(),
        )
        .unwrap_err();
        assert_eq!(failure.code, "SIGNED_OUT");
    }

    /// On `EXPIRED` the panel asks for a new sign-in; the other refusals are
    /// shown as they are.
    #[test]
    fn fetch_maps_zendesk_s_refusals_to_codes() {
        for (status, code) in [
            (401u16, "EXPIRED"),
            (403, "FORBIDDEN"),
            (429, "RATE_LIMITED"),
            (503, "HTTP"),
        ] {
            let (base, _) = fake(Box::new(move |_, _, _| (status, json!({}))));
            let vault = Memory::default();
            // No `expires_at`: no renewal, so the first request (users/me) gets the status.
            vault
                .put(&json!({"access_token": "A1"}).to_string())
                .unwrap();
            let failure = crate::tickets::fetch(&account(&base, &vault), &serde_json::Map::new())
                .unwrap_err();
            assert_eq!(failure.code, code, "HTTP {status}");
            if status == 503 {
                assert_eq!(failure.message, "Zendesk answered HTTP %1.\u{1f}503");
            }
        }
    }

    #[test]
    fn logout_revokes_and_forgets() {
        let (base, seen) = fake(Box::new(|_, _, _| (204, Value::Null)));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        assert_eq!(
            account(&base, &vault).logout().unwrap()["state"],
            "signed_out"
        );
        assert!(vault.get().unwrap().is_none());
        let seen = seen.lock().unwrap();
        assert_eq!(
            (seen[0].0.as_str(), seen[0].1.as_str(), seen[0].2.as_str()),
            ("DELETE", "/api/v2/oauth/tokens/current.json", "Bearer A1")
        );
    }

    /// The reported case: the sign-in is in a locked keyring and its unlock
    /// prompt is dismissed. It is still stored, so nothing says signed out.
    #[test]
    fn a_locked_keyring_is_not_a_sign_out() {
        let (base, seen) = fake(Box::new(|_, _, _| (204, Value::Null)));
        let vault = Memory::default();
        vault
            .put(&json!({"access_token": "A1"}).to_string())
            .unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        let helper = account(&base, &vault);
        let failure = helper.logout().unwrap_err();
        assert_eq!(failure.code, "KEYRING_LOCKED");
        assert!(
            failure
                .message
                .starts_with("Sign-out didn't finish: the keyring is locked"),
            "{}",
            failure.message
        );
        assert_eq!(helper.status().unwrap_err().code, "KEYRING_LOCKED");
        assert_eq!(helper.access_token().unwrap_err().code, "KEYRING_LOCKED");
        assert!(vault.held().is_some(), "the pair is still stored");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing is revoked or asked"
        );
        // Unlocked, sign-out finishes.
        vault.locked.store(false, Ordering::SeqCst);
        assert_eq!(helper.logout().unwrap()["state"], "signed_out");
        assert!(vault.held().is_none());
        assert_eq!(revoked(&seen), ["Bearer A1"]);
    }

    /// The keyring doesn't take a renewed pair: Zendesk has spent the stored
    /// one, so the new one is revoked and the sign-in has expired.
    #[test]
    fn a_renewal_the_keyring_does_not_store_is_revoked_and_expires() {
        let (base, seen) = fake(Box::new(|method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": format!("new-{}", body["refresh_token"].as_str().unwrap_or("")),
                       "refresh_token": "R2", "expires_in": 1800}),
            ),
            _ => (204, Value::Null),
        }));
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        vault.read_only.store(true, Ordering::SeqCst);
        let helper = account(&base, &vault);
        let failure = helper.access_token().unwrap_err();
        assert_eq!(failure.code, "EXPIRED");
        assert_eq!(
            failure.message,
            "The renewed Zendesk sign-in couldn't be saved in the keyring (%1). Sign in again.\u{1f}No space left on device"
        );
        assert_eq!(revoked(&seen), ["Bearer new-R1"]);
        let stored: Value = parse_record(&vault.held().unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "R1");
        // A check renewing the same way says so too.
        assert_eq!(helper.status().unwrap()["state"], "expired");
        assert_eq!(revoked(&seen), ["Bearer new-R1", "Bearer new-R1"]);
    }

    /// Locked while Zendesk answered a renewal: the new pair can't be
    /// stored, so it is revoked, and the keyring keeps the old one.
    #[test]
    fn a_keyring_locked_during_a_renewal_revokes_the_new_pair() {
        let vault = Arc::new(Memory::default());
        vault.put(&expiring("A1", "R1")).unwrap();
        let locking = Arc::clone(&vault);
        let (base, seen) = fake(Box::new(move |method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => {
                locking.locked.store(true, Ordering::SeqCst);
                (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                )
            }
            _ => (204, Value::Null),
        }));
        let failure = account(&base, &vault).access_token().unwrap_err();
        assert_eq!(failure.code, "KEYRING_LOCKED");
        assert_eq!(revoked(&seen), ["Bearer A2"]);
        let stored: Value = parse_record(&vault.held().unwrap()).unwrap();
        assert_eq!(stored["access_token"], "A1");
    }
    /// A reply the test holds: the route calls `pause`, which returns once
    /// the test has seen the request arrive (`entered`) and let it go
    /// (`released`).
    struct Hold {
        entered: Barrier,
        released: Barrier,
    }

    impl Hold {
        fn new() -> Arc<Hold> {
            Arc::new(Hold {
                entered: Barrier::new(2),
                released: Barrier::new(2),
            })
        }
        fn pause(&self) {
            self.entered.wait();
            self.released.wait();
        }
    }

    /// A fresh lock directory for one test (like `$XDG_RUNTIME_DIR/foamy-zendesk`).
    fn lock_dir(name: &str) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        for _ in 0..100 {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "foamy-zendesk-test-{}-{name}-{n}",
                std::process::id()
            ));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("failed to create private fixture: {error}"),
            }
        }
        panic!("could not reserve a unique fixture directory");
    }

    /// Another helper process: its own account, the same keyring and locks.
    fn locked<'a>(base: &str, vault: &'a Memory, dir: &Path) -> Helper<'a> {
        let mut account = account(base, vault);
        account.locks = Ok(dir.to_owned());
        account
    }

    fn expiring(access: &str, refresh: &str) -> String {
        json!({"access_token": access, "refresh_token": refresh, "expires_at": now() + 10})
            .to_string()
    }

    fn revoked(seen: &Log) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|request| request.0 == "DELETE")
            .map(|request| request.2.clone())
            .collect()
    }

    /// The reported race: a fetch's refresh has spent A1/R1 at Zendesk and
    /// not yet stored A2/R2 when sign-out runs.
    #[test]
    fn sign_out_waits_for_a_renewal_in_flight_and_revokes_the_new_pair() {
        let hold = Hold::new();
        let held = Arc::clone(&hold);
        let (base, seen) = fake(Box::new(move |method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") if body["refresh_token"] == "R1" => {
                held.pause();
                (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                )
            }
            ("DELETE", "/api/v2/oauth/tokens/current.json") => (204, Value::Null),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let dir = lock_dir("signout-waits");
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        let (fetched, waited, logout) = std::thread::scope(|scope| {
            let fetch = scope.spawn(|| locked(&base, &vault, &dir).access_token());
            hold.entered.wait();
            let logout = scope.spawn(|| locked(&base, &vault, &dir).logout());
            std::thread::sleep(Duration::from_millis(300));
            let waited = !logout.is_finished();
            hold.released.wait();
            (fetch.join().unwrap(), waited, logout.join().unwrap())
        });
        assert!(waited, "sign-out waits for the renewal");
        assert_eq!(fetched.unwrap(), "A2");
        assert_eq!(logout.unwrap()["state"], "signed_out");
        assert!(
            vault.get().unwrap().is_none(),
            "no sign-in survives sign-out"
        );
        assert_eq!(revoked(&seen), ["Bearer A2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_renewal_after_sign_out_neither_asks_zendesk_nor_stores() {
        let (base, seen) = fake(Box::new(|_, _, _| {
            (200, json!({"access_token": "A2", "refresh_token": "R2"}))
        }));
        let vault = Memory::default();
        // The fetch read A1/R1 before sign-out cleared the keyring.
        let old: Value = serde_json::from_str(&expiring("A1", "R1")).unwrap();
        let failure = account(&base, &vault).refresh(&old).unwrap_err();
        assert_eq!(failure.code, "SIGNED_OUT");
        assert!(vault.get().unwrap().is_none());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_check_running_across_sign_out_does_not_store_the_sign_in_again() {
        let hold = Hold::new();
        let held = Arc::clone(&hold);
        let (base, _) = fake(Box::new(move |method, path, _| match (method, path) {
            ("GET", "/api/v2/users/me.json") => {
                held.pause();
                (
                    200,
                    json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
                )
            }
            _ => (204, Value::Null),
        }));
        let dir = lock_dir("status-signout");
        let vault = Memory::default();
        vault
            .put(
                &json!({"access_token": "A1", "refresh_token": "R1", "expires_at": now() + 3600})
                    .to_string(),
            )
            .unwrap();
        let (status, logout) = std::thread::scope(|scope| {
            let status = scope.spawn(|| locked(&base, &vault, &dir).status());
            hold.entered.wait();
            let logout = locked(&base, &vault, &dir).logout();
            hold.released.wait();
            (status.join().unwrap(), logout)
        });
        assert_eq!(logout.unwrap()["state"], "signed_out");
        assert_eq!(status.unwrap()["state"], "signed_out");
        assert!(vault.get().unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn a_sign_out_that_cannot_wait_longer_clears_the_keyring_but_says_it_did_not_finish() {
        let (base, seen) = fake(Box::new(|_, _, _| (204, Value::Null)));
        let dir = lock_dir("signout-timeout");
        // A refresh that hangs with the lock.
        let hung = FileLock::try_exclusive(&dir.join("token.lock"))
            .unwrap()
            .unwrap();
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        let started = Instant::now();
        let failure = locked(&base, &vault, &dir)
            .logout_within(Duration::from_millis(200))
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(failure.code, "BUSY");
        assert!(vault.get().unwrap().is_none());
        assert_eq!(revoked(&seen), ["Bearer A1"]);
        drop(hung);
        // Once the lock is free, signing out again finishes.
        assert_eq!(
            locked(&base, &vault, &dir).logout().unwrap()["state"],
            "signed_out"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_renewal_that_outlives_a_sign_out_revokes_its_new_pair_instead_of_storing_it() {
        let hold = Hold::new();
        let held = Arc::clone(&hold);
        let (base, seen) = fake(Box::new(move |method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") if body["refresh_token"] == "R1" => {
                held.pause();
                (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                )
            }
            ("DELETE", "/api/v2/oauth/tokens/current.json") => (204, Value::Null),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let dir = lock_dir("renewal-outlives");
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        let (fetched, logout) = std::thread::scope(|scope| {
            let fetch = scope.spawn(|| locked(&base, &vault, &dir).access_token());
            hold.entered.wait();
            let logout = locked(&base, &vault, &dir).logout_within(Duration::from_millis(100));
            hold.released.wait();
            (fetch.join().unwrap(), logout)
        });
        assert_eq!(logout.unwrap_err().code, "BUSY");
        assert_eq!(fetched.unwrap_err().code, "SIGNED_OUT");
        assert!(vault.get().unwrap().is_none());
        assert_eq!(revoked(&seen), ["Bearer A1", "Bearer A2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_renewal_uses_the_pair_another_helper_just_stored() {
        let (base, seen) = fake(Box::new(|_, _, _| (500, json!({}))));
        let dir = lock_dir("renewal-newer");
        let vault = Memory::default();
        vault.put(&expiring("A2", "R2")).unwrap();
        let old: Value = serde_json::from_str(&expiring("A1", "R1")).unwrap();
        let current = locked(&base, &vault, &dir).refresh(&old).unwrap();
        assert_eq!(current["access_token"], "A2");
        assert!(seen.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_renewal_waits_its_turn_and_signs_out_cleanly_after() {
        let (base, seen) = fake(Box::new(|method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") if body["refresh_token"] == "R1" => (
                200,
                json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
            ),
            ("DELETE", _) => (204, Value::Null),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let dir = lock_dir("renewal-normal");
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        let helper = locked(&base, &vault, &dir);
        assert_eq!(helper.access_token().unwrap(), "A2");
        let stored: Value = parse_record(&vault.get().unwrap().unwrap()).unwrap();
        assert_eq!(stored["refresh_token"], "R2");
        // The lock was released: the next helper doesn't wait.
        let started = Instant::now();
        assert_eq!(helper.logout().unwrap()["state"], "signed_out");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(vault.get().unwrap().is_none());
        assert_eq!(revoked(&seen), ["Bearer A2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `Account::locks`.
    type Locks = Result<PathBuf, String>;

    /// Lock directories where `token.lock` can't be created or opened, like
    /// a runtime directory on a full or read-only filesystem, or none at all.
    /// Each case is (what, locks); `cleanup(root)` removes them.
    fn unusable_locks(name: &str) -> (PathBuf, Vec<(&'static str, Locks)>) {
        use std::os::unix::fs::PermissionsExt;
        let root = lock_dir(name);
        let file = root.join("a-file");
        std::fs::write(&file, b"").unwrap();
        let read_only = root.join("read-only");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut cases = vec![
            (
                "no runtime directory",
                Err("XDG_RUNTIME_DIR is not set".to_string()),
            ),
            ("not a directory", Ok(file)),
            ("removed", Ok(root.join("gone"))),
        ];
        // Root writes there anyway.
        if std::fs::File::create(read_only.join("probe")).is_err() {
            cases.push(("read-only", Ok(read_only)));
        }
        (root, cases)
    }

    fn cleanup(root: PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            root.join("read-only"),
            std::fs::Permissions::from_mode(0o700),
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn without_locks<'a>(base: &str, vault: &'a Memory, locks: &Locks) -> Helper<'a> {
        let mut account = account(base, vault);
        account.locks = locks.clone();
        account
    }

    #[test]
    fn without_its_lock_a_renewal_asks_nothing_and_keeps_the_pair() {
        let (base, seen) = fake(Box::new(|_, _, _| {
            (
                200,
                json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
            )
        }));
        let (root, cases) = unusable_locks("renewal-unlocked");
        for (what, locks) in &cases {
            let vault = Memory::default();
            let pair = expiring("A1", "R1");
            vault.put(&pair).unwrap();
            let failure = without_locks(&base, &vault, locks)
                .access_token()
                .unwrap_err();
            assert_eq!(failure.code, "LOCK_UNAVAILABLE", "{what}");
            assert!(
                failure.message.starts_with(
                    "Can't renew the Zendesk sign-in: its lock file can't be used (%1).\u{1f}"
                ),
                "{what}: {}",
                failure.message
            );
            assert_eq!(
                vault.get().unwrap().as_deref(),
                Some(pair.as_str()),
                "{what}"
            );
            // `fetch` goes through the same renewal.
            let failure = crate::tickets::fetch(
                &without_locks(&base, &vault, locks),
                &serde_json::Map::new(),
            )
            .unwrap_err();
            assert_eq!(failure.code, "LOCK_UNAVAILABLE", "{what}");
        }
        assert!(seen.lock().unwrap().is_empty(), "Zendesk was never asked");
        cleanup(root);
    }

    /// The reviewed interleaving with a lock nobody can take: a fetch's
    /// renewal and sign-out at once. The renewal never spends the pair,
    /// sign-out clears and revokes it but doesn't say `signed_out`, and
    /// nothing is stored afterwards.
    #[test]
    fn sign_out_without_the_lock_clears_and_revokes_but_does_not_report_success() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => {
                std::thread::sleep(Duration::from_millis(300));
                (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                )
            }
            ("DELETE", "/api/v2/oauth/tokens/current.json") => (204, Value::Null),
            _ => (404, json!({})),
        }));
        let (root, cases) = unusable_locks("signout-unlocked");
        for (what, locks) in &cases {
            let vault = Memory::default();
            vault.put(&expiring("A1", "R1")).unwrap();
            let (fetched, logout) = std::thread::scope(|scope| {
                let fetch = scope.spawn(|| without_locks(&base, &vault, locks).access_token());
                let logout = scope.spawn(|| without_locks(&base, &vault, locks).logout());
                (fetch.join().unwrap(), logout.join().unwrap())
            });
            let logout = logout.unwrap_err();
            assert_eq!(logout.code, "LOCK_UNAVAILABLE", "{what}");
            assert!(
                logout.message.starts_with("Sign-out didn't finish: "),
                "{what}"
            );
            // Either it found nothing left, or it refused for want of the lock.
            let fetched = fetched.unwrap_err().code;
            assert!(
                fetched == "LOCK_UNAVAILABLE" || fetched == "SIGNED_OUT",
                "{what}: {fetched}"
            );
            assert!(
                vault.get().unwrap().is_none(),
                "{what}: no sign-in survives"
            );
            assert_eq!(
                without_locks(&base, &vault, locks)
                    .access_token()
                    .unwrap_err()
                    .code,
                "SIGNED_OUT",
                "{what}"
            );
            assert_eq!(
                without_locks(&base, &vault, locks).status().unwrap()["state"],
                "signed_out"
            );
        }
        let seen = seen.lock().unwrap();
        assert!(
            !seen.iter().any(|request| request.0 == "POST"),
            "no pair was ever spent"
        );
        assert_eq!(
            seen.iter().filter(|request| request.0 == "DELETE").count(),
            cases.len(),
            "each sign-out revoked what it read"
        );
        drop(seen);
        cleanup(root);
    }

    /// A renewal that holds the lock while a sign-out can't use it (say, a
    /// helper started without `$XDG_RUNTIME_DIR`): sign-out clears and
    /// revokes but answers `LOCK_UNAVAILABLE`, and the renewal revokes its
    /// new pair instead of storing it.
    #[test]
    fn a_sign_out_that_cannot_lock_does_not_claim_success_over_a_renewal_in_flight() {
        let hold = Hold::new();
        let held = Arc::clone(&hold);
        let (base, seen) = fake(Box::new(move |method, path, body| match (method, path) {
            ("POST", "/oauth/tokens") if body["refresh_token"] == "R1" => {
                held.pause();
                (
                    200,
                    json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 1800}),
                )
            }
            ("DELETE", "/api/v2/oauth/tokens/current.json") => (204, Value::Null),
            _ => (400, json!({"error": "invalid_grant"})),
        }));
        let dir = lock_dir("signout-split");
        let vault = Memory::default();
        vault.put(&expiring("A1", "R1")).unwrap();
        let unusable: Locks = Err("XDG_RUNTIME_DIR is not set".to_string());
        let (fetched, logout) = std::thread::scope(|scope| {
            let fetch = scope.spawn(|| locked(&base, &vault, &dir).access_token());
            hold.entered.wait();
            let logout = without_locks(&base, &vault, &unusable).logout();
            hold.released.wait();
            (fetch.join().unwrap(), logout)
        });
        assert_eq!(logout.unwrap_err().code, "LOCK_UNAVAILABLE");
        assert_eq!(fetched.unwrap_err().code, "SIGNED_OUT");
        assert!(vault.get().unwrap().is_none());
        assert_eq!(revoked(&seen), ["Bearer A1", "Bearer A2"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_check_without_the_lock_does_not_write_the_keyring() {
        let (base, seen) = fake(Box::new(|method, path, _| match (method, path) {
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}),
            ),
            _ => (200, json!({"access_token": "A2", "refresh_token": "R2"})),
        }));
        let (root, cases) = unusable_locks("status-unlocked");
        for (what, locks) in &cases {
            // A fresh token with no saved name: verified, but the name isn't saved.
            let vault = Memory::default();
            let helper = account(&base, &vault);
            helper
                .store_record(&json!({"access_token": "A1", "refresh_token": "R1",
                "expires_at": now() + 3600}))
                .unwrap();
            let fresh = vault.held().unwrap();
            let status = without_locks(&base, &vault, locks).status().unwrap();
            assert_eq!(
                (
                    status["state"].as_str(),
                    status["verified"].as_bool(),
                    status["user"]["name"].as_str()
                ),
                (Some("signed_in"), Some(true), Some("Alex")),
                "{what}"
            );
            assert_eq!(
                vault.get().unwrap().as_deref(),
                Some(fresh.as_str()),
                "{what}"
            );
            let verified = helper.status().unwrap();
            assert_eq!(verified["verified"], true);
            assert_eq!(helper.stored().unwrap().unwrap()["user"]["name"], "Alex");
            // An expiring one: not renewed, shown with the reason.
            let pair = expiring("A1", "R1");
            vault.put(&pair).unwrap();
            let status = without_locks(&base, &vault, locks).status().unwrap();
            assert_eq!(
                (status["state"].as_str(), status["verified"].as_bool()),
                (Some("signed_in"), Some(false)),
                "{what}"
            );
            assert!(
                status["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("Can't renew the Zendesk sign-in"),
                "{what}"
            );
            assert_eq!(
                vault.get().unwrap().as_deref(),
                Some(pair.as_str()),
                "{what}"
            );
        }
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.0 == "POST")
        );
        cleanup(root);
    }

    #[test]
    fn a_login_without_the_lock_does_not_open_the_browser() {
        let (base, seen) = fake(Box::new(|_, _, _| (500, json!({}))));
        let (root, cases) = unusable_locks("login-unlocked");
        for (what, locks) in &cases {
            let vault = Memory::default();
            let mut opened = false;
            let failure = without_locks(&base, &vault, locks)
                .login(
                    free_port(),
                    Duration::from_secs(1),
                    &Gate::default(),
                    |_| opened = true,
                    || {},
                )
                .unwrap_err();
            assert_eq!(failure.code, "LOCK_UNAVAILABLE", "{what}");
            assert!(!opened, "{what}");
            assert!(vault.get().unwrap().is_none(), "{what}");
        }
        assert!(seen.lock().unwrap().is_empty());
        cleanup(root);
    }

    #[test]
    fn oversized_user_fields_are_capped_within_the_keyring_secret_limit() {
        use std::os::unix::fs::PermissionsExt;
        let huge_name = "N".repeat(50_000);
        let huge_email = format!("{}@acme.com", "e".repeat(50_000));
        let (base, _) = fake(Box::new(move |method, path, _| match (method, path) {
            ("POST", "/oauth/tokens") => (
                200,
                json!({"access_token": "A1", "refresh_token": "R1", "expires_in": 1800}),
            ),
            ("GET", "/api/v2/users/me.json") => (
                200,
                json!({"user": {"id": 7, "name": huge_name, "email": huge_email}}),
            ),
            _ => (404, json!({})),
        }));
        let dir = Dir(lock_dir("huge-user"));
        let script = dir.0.join("secret-tool");
        std::fs::write(&script, include_str!("../tests/fake-secret-tool.sh")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tool =
            crate::vault::SecretTool::with_program(script.into(), "acme.zendesk.com", "foamy");
        let acc = Account {
            client_id: "foamy".into(),
            client: Client::new(base, Duration::from_secs(5)),
            vault: &tool,
            locks: Ok(dir.0.clone()),
        };
        let port = free_port();
        let reply = acc
            .login(
                port,
                Duration::from_secs(5),
                &Gate::default(),
                |url| {
                    let state = query(url, "state");
                    std::thread::spawn(move || {
                        browser(port, format!("/callback?code=c1&state={state}"));
                    });
                },
                || {},
            )
            .unwrap();
        let expected_name = format!("{}…", "N".repeat(256));
        let expected_email = format!("{}…", "e".repeat(256));
        assert_eq!(reply["user"]["name"].as_str(), Some(expected_name.as_str()));
        assert_eq!(
            reply["user"]["email"].as_str(),
            Some(expected_email.as_str())
        );
        // Stored JSON fits within the keyring limit, so status() and access_token() succeed.
        assert_eq!(acc.access_token().unwrap(), "A1");
        let checked = acc.status().unwrap();
        assert_eq!(checked["state"], "signed_in");
        assert_eq!(
            checked["user"]["name"].as_str(),
            Some(expected_name.as_str())
        );
    }
}
