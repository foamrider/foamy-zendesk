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

fn decode_record(raw: &str) -> Result<Value, Failure> {
    let decoded;
    let json = if let Some(encoded) = raw.strip_prefix(ENCODED_PREFIX) {
        if raw.len() > crate::vault::MAX_STORED {
            return Err(crate::vault::damaged());
        }
        decoded = oauth::decode(encoded);
        // Only accept our canonical encoding. A damaged escape must never
        // silently change the token used to authenticate a request.
        if oauth::encode(&decoded) != encoded {
            return Err(crate::vault::damaged());
        }
        &decoded
    } else {
        raw
    };
    serde_json::from_str(json.trim()).map_err(|_| crate::vault::damaged())
}

fn usable_access(record: &Value) -> Option<&str> {
    record["access_token"].as_str().filter(|token| {
        !token.is_empty() && token.len() <= MAX_TOKEN && token.bytes().all(|b| b.is_ascii_graphic())
    })
}

fn parse_record(raw: &str) -> Result<Value, Failure> {
    let record = decode_record(raw)?;
    if usable_access(&record).is_none()
        || record
            .get("refresh_token")
            .is_some_and(|v| v.as_str().is_none_or(str::is_empty))
        || record.get("expires_at").is_some_and(|v| !v.is_u64())
    {
        return Err(crate::vault::damaged());
    }
    Ok(record)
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
        self.vault.get()?.as_deref().map(parse_record).transpose()
    }

    // Explicit account removal or replacement can revoke a valid bearer even
    // when another field makes this record unusable for sign-in or rotation.
    fn stored_access_for_revocation(&self) -> Result<Option<String>, Failure> {
        let raw = match self.vault.get() {
            Err(failure) if failure.code == "CREDENTIAL_DAMAGED" => return Ok(None),
            result => result?,
        };
        Ok(raw.as_deref().and_then(|raw| {
            let record = decode_record(raw).ok()?;
            usable_access(&record).map(str::to_owned)
        }))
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
        if let Some(access) = usable_access(record) {
            self.revoke_access(access);
        }
    }

    fn revoke_access(&self, access: &str) {
        let _ = self.client.request(
            "DELETE",
            "/api/v2/oauth/tokens/current.json",
            Some(access),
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
                Err(failure)
                    if matches!(
                        failure.code.as_str(),
                        "KEYRING_UNAVAILABLE" | "CREDENTIAL_DAMAGED"
                    ) =>
                {
                    return Err(failure);
                }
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
                        Err(failure)
                            if matches!(
                                failure.code.as_str(),
                                "KEYRING_UNAVAILABLE" | "CREDENTIAL_DAMAGED"
                            ) =>
                        {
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
        let current = parse_record(&raw)?;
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
        let access = self.stored_access_for_revocation().map_err(still_stored)?;
        let cleared = self.vault.delete().map_err(still_stored);
        let held = lock.map(drop);
        if let Some(access) = access {
            self.revoke_access(&access);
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
        let replaced = self.stored_access_for_revocation().ok().flatten();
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
        if let Some(old) = replaced
            .as_deref()
            .filter(|old| Some(*old) != usable_access(&record))
        {
            self.revoke_access(old);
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
mod tests;
