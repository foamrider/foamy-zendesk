//! The helper as the panel runs it, with a sign-in in a locked keyring: it
//! is still stored, so no command answers `signed_out`. First with the
//! stand-in `secret-tool` (fake-secret-tool.sh), then with a real
//! gnome-keyring in a private D-Bus session of its own (real-keyring.sh;
//! skipped without dbus-run-session, gnome-keyring-daemon or secret-tool).
//! Zendesk is a closed loopback port: nothing leaves the machine. `fetch`
//! runs the same way against a loopback Zendesk: `known` on stdin and the
//! private read-state path.

#[path = "support/dir.rs"]
mod fixture;

use fixture::Dir;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const HELPER: &str = env!("CARGO_BIN_EXE_foamy-zendesk-helper");

/// The longest directory a bus can listen in: dbus-daemon refuses a socket
/// path over 99 bytes, and names its socket `dbus-` and ten random
/// characters. gnome-keyring's `keyring/control` there is as long, within
/// the kernel's 107.
const MAX_SOCKET_DIR: usize = 99 - "/dbus-0123456789".len();

impl Dir {
    fn new(tag: &str) -> Dir {
        let dir = Dir::reserve(tag, None);
        for sub in ["home", "run", "bin", "services"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.0.join(sub))
                .unwrap();
        }
        dir
    }

    /// A private directory for a bus's and a keyring's sockets: in the
    /// temporary directory, or in /tmp when a long TMPDIR leaves no room for
    /// the bus's socket name (dbus-daemon then stops with "Socket name too
    /// long" and the session runs nothing).
    fn sockets(tag: &str) -> Dir {
        Dir::reserve(tag, Some(MAX_SOCKET_DIR))
    }
}

#[test]
fn keyring_fixture_preserves_existing_marker() {
    fixture::check_fixture_collision(|| Dir::new("collision"));
}

#[test]
fn socket_fixture_preserves_existing_marker() {
    fixture::check_fixture_collision(|| {
        let dir = Dir::sockets("socket-collision");
        assert!(dir.0.as_os_str().len() <= MAX_SOCKET_DIR);
        dir
    });
}

/// A loopback URL nothing listens on: revoking fails at once, as offline.
fn closed_zendesk() -> String {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("http://127.0.0.1:{port}")
}

/// Only what the helper needs, all of it inside `dir`.
fn environment(command: &mut Command, dir: &Path, path: &str) {
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir.join("home"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_STATE_HOME", dir.join("home/state"))
        .env("FOAMY_ZENDESK_BASE_URL", closed_zendesk())
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
}

fn last_reply(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    serde_json::from_str(text.lines().last().unwrap_or("")).unwrap_or(Value::Null)
}

/// The stand-in `secret-tool` in `dir/bin`, which also holds its state.
fn fake_secret_tool(dir: &Dir) -> PathBuf {
    let bin = dir.0.join("bin");
    let tool = bin.join("secret-tool");
    fs::write(&tool, include_str!("fake-secret-tool.sh")).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    bin
}

#[test]
fn marker_check_compares_current_bytes_and_distinguishes_absence() {
    let dir = Dir::new("marker-check");
    let file = dir.0.join("read-fixture.json");
    let matches = |expected: &[u8]| {
        let mut child = Command::new(HELPER)
            .arg("check-markers")
            .arg(&file)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(expected).unwrap();
        child.wait().unwrap().success()
    };
    assert!(matches(b""));
    fs::write(&file, b"abc").unwrap();
    assert!(!matches(b""), "another process created the marker file");
    assert!(matches(b"YWJj"));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(!matches(b"YWJj"), "an unreadable marker file is preserved");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, b"abd").unwrap();
    assert!(!matches(b"YWJj"), "same-length edit");
    fs::write(&file, b"abcd").unwrap();
    assert!(!matches(b"YWJj"), "extra bytes after a matching prefix");
    fs::remove_file(&file).unwrap();
    assert!(!matches(b"YWJj"), "another process removed the marker file");
    fs::write(&file, b"").unwrap();
    assert!(!matches(b""), "an existing empty file is not absent");
}

fn run_account(dir: &Dir, bin: &Path, command: &str) -> Value {
    let mut helper = Command::new(HELPER);
    helper.args([command, "--address", "acme", "--client-id", "foamy"]);
    environment(
        &mut helper,
        &dir.0,
        &format!("{}:/usr/bin:/bin", bin.display()),
    );
    last_reply(&helper.output().unwrap().stdout)
}

#[test]
fn damaged_items_survive_status_and_fetch_until_explicit_logout() {
    let dir = Dir::new("damaged");
    let bin = fake_secret_tool(&dir);
    let run = |command: &str| run_account(&dir, &bin, command);
    // Even an empty or non-UTF-8 item is distinct from a lookup miss.
    for damaged in [
        b"".as_slice(),
        br#"{"access_token":false}"#,
        b"{\"access_token\":\"a\xff\"}",
    ] {
        fs::write(bin.join("item"), damaged).unwrap();
        for command in ["auth-status", "fetch"] {
            let reply = run(command);
            assert_eq!(reply["code"], "CREDENTIAL_DAMAGED", "{command}: {reply}");
            assert_eq!(fs::read(bin.join("item")).unwrap(), damaged);
        }
        assert_eq!(run("auth-logout")["state"], "signed_out");
        assert_eq!(run("auth-status")["state"], "signed_out");
    }
}

#[test]
fn sign_out_with_a_locked_keyring_keeps_the_sign_in_and_says_so() {
    let dir = Dir::new("fake");
    let bin = fake_secret_tool(&dir);
    let run = |command: &str| run_account(&dir, &bin, command);
    fs::write(bin.join("item"), r#"{"access_token":"A1"}"#).unwrap();
    fs::write(bin.join("locked"), "").unwrap();

    let logout = run("auth-logout");
    assert_eq!(logout["ok"], false, "{logout}");
    assert_eq!(logout["code"], "KEYRING_LOCKED", "{logout}");
    assert!(bin.join("item").exists(), "the sign-in is still stored");
    let status = run("auth-status");
    assert_eq!(status["code"], "KEYRING_LOCKED", "{status}");

    // Unlocked, it signs out.
    fs::remove_file(bin.join("locked")).unwrap();
    assert_eq!(run("auth-logout")["state"], "signed_out");
    assert!(!bin.join("item").exists());
    assert_eq!(run("auth-status")["state"], "signed_out");
    let state_mode = fs::metadata(dir.0.join("home/state/foamy-zendesk"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(
        state_mode & 0o777,
        0o700,
        "auth-status creates state dir as 0700"
    );

    // Leading `-` in `--client-id` is rejected before reaching secret-tool.
    let mut bad = Command::new(HELPER);
    bad.args(["auth-status", "--address", "acme", "--client-id", "--help"]);
    environment(
        &mut bad,
        &dir.0,
        &format!("{}:/usr/bin:/bin", bin.display()),
    );
    let bad_reply = last_reply(&bad.output().unwrap().stdout);
    assert_eq!(bad_reply["code"], "INVALID_ARGUMENT", "{bad_reply}");
}

/// A Zendesk on loopback with one ticket (5, by Maria, assigned to Alex)
/// and its one comment, recording each request's path. One connection at a
/// time; every reply closes its connection.
fn zendesk(user_name: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&paths);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let path = head.split(' ').nth(1).unwrap_or("").to_string();
            let body = if path == "/oauth/tokens" {
                json!({"access_token": "renewed", "refresh_token": "next", "expires_in": 3600})
            } else if path == "/api/v2/users/me.json" {
                json!({"user": {"id": 7, "name": user_name}})
            } else if path.contains("groups.json") {
                json!({"groups": []})
            } else if path.starts_with("/api/v2/search.json") {
                json!({"results": [{"id": 5, "result_type": "ticket", "subject": "VPN", "status": "open",
                "assignee_id": 7, "requester_id": 9, "updated_at": "2026-11-06T09:40:00Z"}], "count": 1})
            } else if path.starts_with("/api/v2/tickets/5/comments.json") {
                json!({"comments": [{"id": 51, "author_id": 9, "public": true, "plain_body": "Hi",
                "created_at": "2026-11-06T09:40:00Z"}]})
            } else if path.starts_with("/api/v2/users/show_many.json") {
                json!({"users": [{"id": 7, "name": "Alex"}, {"id": 9, "name": "Maria"}]})
            } else {
                json!({"error": path})
            }
            .to_string();
            seen.lock().unwrap().push(path);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, paths)
}

/// The panel sends the tickets it has comments for on stdin; the reply
/// names the read-state file in a private state directory.
#[test]
fn fetch_takes_known_on_stdin_and_names_a_private_read_file() {
    let dir = Dir::new("fetch");
    let bin = fake_secret_tool(&dir);
    // No `expires_at`: nothing is renewed.
    fs::write(bin.join("item"), r#"{"access_token":"A1"}"#).unwrap();
    let (base, paths) = zendesk("Alex");
    let fetch = |state: &Path, stdin: &str| -> Value {
        let mut helper = Command::new(HELPER);
        helper.args(["fetch", "--address", "acme", "--client-id", "foamy"]);
        environment(
            &mut helper,
            &dir.0,
            &format!("{}:/usr/bin:/bin", bin.display()),
        );
        // A relative state directory, if it were used, lands in `dir`.
        helper
            .env("FOAMY_ZENDESK_BASE_URL", &base)
            .env("XDG_STATE_HOME", state)
            .current_dir(&dir.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = helper.spawn().unwrap();
        // Closed after writing: the helper reads stdin to its end.
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        last_reply(&child.wait_with_output().unwrap().stdout)
    };
    let private = dir.0.join("home/state");

    // Known at this `updated_at`: no comments are asked for.
    let reply = fetch(&private, r#"{"known":{"5":"2026-11-06T09:40:00Z"}}"#);
    assert_eq!(reply["tickets"][0]["unchanged"], true, "{reply}");
    assert!(
        !paths
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains("/comments.json")),
        "no comments for a known ticket"
    );

    // Not JSON: nothing is known, so the comments come.
    let reply = fetch(&private, "not json");
    assert_eq!(reply["tickets"][0]["comments"][0]["body"], "Hi", "{reply}");
    assert_eq!(
        reply["state_path"],
        private
            .join("foamy-zendesk/read-acme.zendesk.com.json")
            .to_string_lossy()
            .as_ref()
    );
    let mode = fs::metadata(private.join("foamy-zendesk"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(
        format!("{:o}", mode & 0o777),
        "700",
        "the read state is private"
    );
    // A read-state directory that others can enter is refused, not used. This
    // holds under any umask, also one that makes every new directory 0700.
    let open = dir.0.join("open-state");
    fs::create_dir_all(open.join("foamy-zendesk")).unwrap();
    fs::set_permissions(
        open.join("foamy-zendesk"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let reply = fetch(&open, "{}");
    assert_eq!(
        (&reply["ok"], &reply["code"]),
        (&json!(false), &json!("INTERNAL")),
        "{reply}"
    );

    // A relative XDG_STATE_HOME is ignored, as the spec says.
    let reply = fetch(Path::new("relative/state"), "{}");
    assert_eq!(
        reply["state_path"],
        dir.0
            .join("home/.local/state/foamy-zendesk/read-acme.zendesk.com.json")
            .to_string_lossy()
            .as_ref(),
        "{reply}"
    );
    assert!(!dir.0.join("relative").exists());
}

fn installed(program: &str) -> bool {
    ["/usr/bin", "/bin"]
        .iter()
        .any(|dir| Path::new(dir).join(program).is_file())
}

fn real_keyring(mode: &str, online: Option<&str>) -> Option<String> {
    let missing: Vec<_> = ["dbus-run-session", "gnome-keyring-daemon", "secret-tool"]
        .into_iter()
        .filter(|program| !installed(program))
        .collect();
    if !missing.is_empty() {
        eprintln!("skipped: no {}", missing.join(", "));
        return None;
    }
    let dir = Dir::new("real");
    // The session's runtime directory, where the bus and the keyring listen.
    let run = Dir::sockets("real-run");
    // A session bus of its own: no activatable services (an empty service
    // directory), so no unlock prompter can start, and nothing reaches the
    // desktop's bus or keyring.
    let config = dir.0.join("bus.conf");
    fs::write(
        &config,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:dir={run}</listen><servicedir>{services}</servicedir>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>
"#,
            run = run.0.display(),
            services = dir.0.join("services").display(),
        ),
    )
    .unwrap();
    let script = dir.0.join("real-keyring.sh");
    fs::write(&script, include_str!("real-keyring.sh")).unwrap();
    let mut session = Command::new("dbus-run-session");
    session
        .arg(format!("--config-file={}", config.display()))
        .args(["--", "/bin/sh"])
        .arg(&script)
        .arg(HELPER)
        .arg(mode);
    environment(&mut session, &dir.0, "/usr/bin:/bin");
    session.env("XDG_RUNTIME_DIR", &run.0);
    // The keyrings live here.
    session
        .env("XDG_DATA_HOME", dir.0.join("home/data"))
        .env("XDG_CONFIG_HOME", dir.0.join("home/config"));
    if let Some(base) = online {
        session.env("FIXTURE_ZENDESK", base);
    }
    let output = session.output().unwrap();
    assert!(
        output.status.success(),
        "keyring fixture failed: {}",
        output.status
    );
    Some(String::from_utf8(output.stdout).unwrap())
}

#[test]
fn a_quoted_profile_survives_a_passwordless_keyring_restart() {
    let name = r#"Alex "M" Back\slash"#;
    let (base, _) = zendesk(name);
    let Some(text) = real_keyring("restart", Some(&base)) else {
        return;
    };
    let after = last_reply(text.as_bytes());
    assert_eq!(after["state"], "signed_in", "lost credential after restart");
    assert_eq!(after["verified"], false);
    assert_eq!(after["user"]["name"], name);
}

#[test]
fn a_real_locked_gnome_keyring_is_not_a_sign_out() {
    let Some(text) = real_keyring("locked", None) else {
        return;
    };
    let step = |name: &str| -> Value {
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no {name} in:\n{text}"));
        serde_json::from_str(line).unwrap_or(Value::Null)
    };

    // Unlocked: read (Zendesk unreachable, so not verified).
    let status = step("status-unlocked");
    assert_eq!(status["state"], "signed_in", "{text}");
    // Locked, no prompter: still stored, and said so.
    let logout = step("logout-locked");
    assert_eq!(logout["code"], "KEYRING_LOCKED", "{text}");
    assert_eq!(step("left-after-locked-logout"), 1, "{text}");
    assert_eq!(step("status-locked")["code"], "KEYRING_LOCKED", "{text}");
    // Locked without an item: signed out.
    assert_eq!(step("status-locked-none")["state"], "signed_out", "{text}");
    assert_eq!(step("logout-locked-none")["state"], "signed_out", "{text}");
    // Unlocked again: sign-out removes it.
    assert_eq!(step("logout-unlocked")["state"], "signed_out", "{text}");
    assert_eq!(step("left-after-logout"), 0, "{text}");
    assert_eq!(step("status-after")["state"], "signed_out", "{text}");
}
