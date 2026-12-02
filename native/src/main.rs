//! foamy-zendesk-helper: Zendesk sign-in for the foamy-zendesk plugin.
//!
//! OAuth only: the authorization code grant with PKCE for a **public** OAuth
//! client (no client secret), created once by a Zendesk admin with the
//! redirect URL `http://127.0.0.1:<port>/callback`. Tokens live in the
//! Secret Service keyring (through `secret-tool`); nothing secret is printed,
//! logged or written to a file. The account address and client are always
//! given by the caller; nothing is hard-coded.
//!
//! ```text
//! foamy-zendesk-helper auth-status --address <acme|acme.zendesk.com> --client-id <id>
//! foamy-zendesk-helper auth-login  --address <…> --client-id <id> --port <1024-65535>
//! foamy-zendesk-helper auth-logout --address <…> --client-id <id>
//! foamy-zendesk-helper fetch       --address <…> --client-id <id>   < {"known":{"<id>":"<updated_at>"}}
//! ```
//!
//! `fetch` replies `{"ok":true,"me":{…},"tickets":[…],"truncated":{…},"state_path":…}`:
//! unsolved tickets assigned to the agent and unassigned ones in the agent's
//! groups, each with its latest comments (newest first) unless `known` already
//! has that `updated_at` (`"unchanged":true`) or the run's comment budget (25
//! tickets, about 8 MB) is spent (`"deferred":true`: they follow next run). `truncated` is `{"tickets":bool,"groups":bool}`:
//! true when the 100 most recently updated tickets (one search page each) or
//! the first 20 groups left some out. `state_path` is the plugin's read-state
//! file in a private `$XDG_STATE_HOME/foamy-zendesk/` (created here; the panel
//! writes it). A ticket's `assignee` is the assignee's name ("" for none or
//! unknown) and `unassigned` says whether it has one.
//!
//! Every command prints one JSON reply as its last line:
//!
//! - `{"ok":true,"state":"signed_in","user":{"name":…,"email":…},"verified":true}`
//!   (`verified` false plus `error` when Zendesk can't be reached right now),
//! - `{"ok":true,"state":"signed_out"}`, `{"ok":true,"state":"expired"}`,
//! - `{"ok":false,"code":…,"error":…}` with code `INVALID_ARGUMENT`,
//!   `KEYRING_UNAVAILABLE`, `KEYRING_LOCKED`, `PORT_IN_USE`, `BUSY`,
//!   `LOCK_UNAVAILABLE`, `TIMEOUT`, `ACCESS_DENIED`, `EXPIRED`, `SIGNED_OUT`,
//!   `NETWORK`, `HTTP`, `TLS_UNSUPPORTED` or `INTERNAL`.
//!
//! Every `error` is a catalog key of the plugin's `i18n/en.json`; varying
//! details follow it after U+001F separators and fill its `%1`, `%2`… (see
//! `text.rs`).
//!
//! `auth-login` first prints `{"event":"authorize","url":…}`: the caller opens
//! that URL in the browser. The helper then waits up to five minutes for the
//! redirect, exchanges the code and stores the tokens. Access tokens are
//! refreshed (and the rotated pair stored before use) when they expire.
//! `FOAMY_ZENDESK_BASE_URL` (a loopback `http://` URL only) replaces
//! `https://<address>` in tests.
//!
//! Every keyring write and sign-out is serialized by
//! `$XDG_RUNTIME_DIR/foamy-zendesk/token.lock` (the directory owner-only),
//! so a sign-out can't be undone by a `fetch` or `auth-status` in flight.
//! Nothing writes without that lock:
//!
//! - A refresh holds the lock from reading the keyring to storing the new
//!   pair, and stores it only while the keyring still holds the pair it
//!   started from: none left (signed out) is `SIGNED_OUT` without asking
//!   Zendesk; cleared while Zendesk answered, it revokes the new pair
//!   instead of storing it. Waiting over 15 seconds for the lock is `BUSY`;
//!   a lock that can't be taken at all (no usable `$XDG_RUNTIME_DIR`, or
//!   `token.lock` can't be created or opened, say on a full filesystem) is
//!   `LOCK_UNAVAILABLE`. Either way Zendesk isn't asked, so the stored pair
//!   stays valid, and `fetch` fails with that code (`auth-status` answers
//!   `signed_in` with `verified` false and the error). When the keyring
//!   doesn't store the new pair, it is revoked and the refresh is `EXPIRED`
//!   (`auth-status`: `expired`): Zendesk already invalidated the stored one.
//! - `auth-status` saves the user's name under the lock the same way, skips
//!   the save without it, and answers `signed_out` when the sign-in went
//!   meanwhile.
//! - `auth-login` checks the lock before opening the browser
//!   (`LOCK_UNAVAILABLE`), and exchanges the code and stores the new pair
//!   holding it, so a refresh of an older pair can't overwrite it. When
//!   Zendesk doesn't give the user for it, or the keyring doesn't store it,
//!   the new pair is revoked and that error is the answer. Once the new pair
//!   is stored, the pair it replaced (read before the exchange) is revoked.
//! - `auth-logout` waits up to 30 seconds for the lock, then reads, clears
//!   and revokes whatever is stored (a refresh that just finished: its new
//!   pair). Without the lock, still held by then (a refresh hung on Zendesk
//!   or the keyring) or not usable at all, it clears the keyring and revokes
//!   anyway but answers `BUSY` or `LOCK_UNAVAILABLE`, never `signed_out`,
//!   since a refresh could still store; signing out again finishes once the
//!   lock can be taken. `KEYRING_UNAVAILABLE` when the keyring can't be read
//!   or cleared (the token is still revoked when it was read).
//! - A sign-in in a locked keyring (its unlock prompt dismissed or not
//!   shown) is `KEYRING_LOCKED` for every command, never `signed_out`:
//!   `auth-logout` then removes and revokes nothing, and the sign-in works
//!   again once the keyring is unlocked. No item at all is `signed_out`.
//! - There is no fallback lock directory: helpers that disagree on where
//!   the lock lives wouldn't exclude each other.

mod auth;
mod http;
mod oauth;
mod text;
mod tickets;
mod vault;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use foamy_helper::{Failure, json};
use serde_json::{Value, json as value};

const LOGIN_WAIT: Duration = Duration::from_secs(300);

fn usage() -> Failure {
    Failure::coded(
        "INVALID_ARGUMENT",
        "usage: foamy-zendesk-helper auth-status|auth-login|auth-logout|fetch --address <address> --client-id <id> [--port <port>]",
    )
}

fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
}

/// `$XDG_STATE_HOME/foamy-zendesk` (else `~/.local/state/foamy-zendesk`), private.
fn state_dir() -> Result<PathBuf, Failure> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or_else(|| Failure::coded("INTERNAL", "No home directory for the read state."))?;
    let dir = base.join("foamy-zendesk");
    foamy_helper::fs::ensure_private_dir(&dir).map_err(|error| {
        Failure::coded(
            "INTERNAL",
            text::message("Can't use %1 (%2).", &[&dir.display(), &error]),
        )
    })?;
    Ok(dir)
}

fn known_from_stdin() -> serde_json::Map<String, Value> {
    let input = foamy_helper::io::read_stdin_limited(1 << 20).unwrap_or_default();
    serde_json::from_slice::<Value>(&input)
        .ok()
        .and_then(|request| request.get("known").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn run(args: Vec<String>) -> Result<Value, Failure> {
    let command = args.first().ok_or_else(usage)?.as_str();
    let rest = &args[1..];
    let host = oauth::normalize_address(option(rest, "--address").ok_or_else(usage)?)?;
    let client_id = oauth::validate_client_id(option(rest, "--client-id").ok_or_else(usage)?)?;
    let keyring = vault::SecretTool::new(&host, &client_id);
    let account = auth::Account {
        client: http::Client::new(http::base_for(&host)?, http::TIMEOUT),
        client_id,
        vault: &keyring,
        locks: foamy_helper::lock::runtime_dir("foamy-zendesk").map_err(|error| error.to_string()),
    };
    match command {
        "auth-status" => {
            let _ = state_dir();
            account.status()
        }
        "auth-logout" => account.logout(),
        "fetch" => {
            let mut reply = tickets::fetch(&account, &known_from_stdin())?;
            let file = state_dir()?.join(format!("read-{host}.json"));
            reply["state_path"] = value!(file.to_string_lossy());
            Ok(reply)
        }
        "auth-login" => {
            let port = oauth::validate_port(option(rest, "--port").ok_or_else(usage)?)?;
            let _ = state_dir();
            account.login(port, LOGIN_WAIT, |url| {
                let _ = json::print_line(&value!({"event": "authorize", "url": url}));
            })
        }
        _ => Err(usage()),
    }
}

fn main() -> ExitCode {
    // A shell restart while the browser is open must not leave the listener behind.
    let _ = foamy_helper::process::die_with_parent();
    json::run(
        || run(std::env::args().skip(1).collect()),
        json::error_reply,
    )
}
