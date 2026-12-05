"""Regression tests for lifecycle, process start failures, cursor stops and state dir permissions."""

import json
import os
import socket
import sys
import threading
from pathlib import Path

plugin = Path(__file__).resolve().parents[1]
kit = Path(
    os.environ.get("FOAMY_KIT")
    or next(
        (p for p in (plugin.parent / "foamy-kit", Path.home() / "GitHub/Personal/foamy-kit") if p.is_dir()),
        plugin.parent / "foamy-kit",
    )
)
os.environ.setdefault("FOAMY_HOST_45", "/usr/share/omarchy/shell")
sys.path.insert(0, str(kit / "preview"))
import harness

FAKE_SECRET_TOOL = """#!/bin/sh
case $1 in
  lookup)
    printf '%s' '{"access_token":"A1"}'
    exit 0
    ;;
  search)
    echo "[/1]"
    exit 0
    ;;
  store|clear)
    exit 0
    ;;
esac
exit 1
"""

SNOOZE_QML = r"""
import QtQuick
import Quickshell
import Quickshell.Io
import "harness"
import "plugin" as Plugin
ShellRoot {
  id: shell
  property int stage: 0
  FoamyWait { id: wait }
  FileView {
    id: overrideProbe
    path: Plugin.TicketStore.overridePath
    blockAllReads: true
    printErrors: false
  }
  function savedOverride() {
    overrideProbe.reload()
    return overrideProbe.text()
  }
  function fail(msg) {
    console.log("FOAMY FAIL " + msg)
    Qt.quit()
  }
  Component.onCompleted: {
    Plugin.TicketStore.toggleSnooze()
    wait.waitFor(function() {
      return Plugin.TicketStore.snoozed && !Plugin.TicketStore.snoozeSaveFailed && shell.savedOverride().indexOf("until") >= 0
    }, 5000, function(ok) {
      if (!ok) {
        shell.fail("initial snooze did not save to fresh XDG_STATE_HOME (saveFailed=" + Plugin.TicketStore.snoozeSaveFailed + ")")
        return
      }
      Plugin.TicketStore.toggleSnooze()
      wait.waitFor(function() {
        return !Plugin.TicketStore.snoozed && shell.savedOverride().indexOf('"override":null') >= 0
      }, 5000, function(resumed) {
        if (!resumed) {
          shell.fail("resuming snooze did not save")
          return
        }
        Plugin.ZendeskAccount.configure({ address: "acme", clientId: "foamy", port: 47823 })
        wait.waitFor(function() {
          return Plugin.TicketStore.loaded || (Plugin.TicketStore.failures > 0 && !Plugin.TicketStore.loading)
        }, 15000, function(done) {
          if (!done || !Plugin.TicketStore.loaded || Plugin.TicketStore.count !== 1 || Plugin.TicketStore.error !== "") {
            shell.fail("fetch after initial snooze failed: loaded=" + Plugin.TicketStore.loaded + " error=" + Plugin.TicketStore.error)
            return
          }
          console.log("FOAMY DONE snooze before fetch passed")
          Qt.quit()
        })
      })
    })
  }
}
"""

REGRESSIONS_QML = r"""
import QtQuick
import QtTest
import Quickshell
import Quickshell.Io
import "harness"
import "plugin" as Plugin
import "plugin/kit" as Kit
import "plugin/preview/Fixtures.js" as Fixtures
ShellRoot {
  id: shell
  property var failures: []
  property bool sawTransientSaveFailure: false
  property int step: 0
  TestEvent { id: ev }
  FoamyWait { id: wait }
  FileView {
    id: gateFile
    path: Quickshell.env("FOAMY_OUT") + "/gate.go"
    blockWrites: true
    printErrors: false
  }
  FileView {
    id: logoutGateFile
    path: Quickshell.env("FOAMY_OUT") + "/logout-gate.go"
    blockWrites: true
    printErrors: false
  }
  Connections {
    target: Plugin.TicketStore
    function onReadSaveFailedChanged() {
      if (Plugin.TicketStore.readSaveFailed)
        shell.sawTransientSaveFailure = true
    }
  }
  function check(ok, label) {
    if (!ok)
      shell.failures = shell.failures.concat([label])
  }
  function find(item, name) {
    if (!item) return null
    if (item.objectName === name) return item
    for (var i = 0; i < item.children.length; i++) {
      var hit = find(item.children[i], name)
      if (hit) return hit
    }
    return null
  }
  function gatedHelper(name, reply) {
    var script = "i=0; while [ ! -e \"$FOAMY_OUT/" + name + "\" ] && [ \"$i\" -lt 200 ]; do sleep 0.02; i=$((i + 1)); done; printf '%s\\n' \"$1\""
    return ["sh", "-c", script, "fake", JSON.stringify(reply)]
  }
  FloatingWindow {
    implicitWidth: 1920
    implicitHeight: 1080
    ScreenSim {}
    Plugin.Panel {
      id: panel
      settings: ({ panelWidth: "standard" })
      x: 1400
      y: 4
      width: 45
      height: 26
    }
  }
  MockBar {
    id: bar
    onSavedChanged: if (saved.length) panel.settings = saved[saved.length - 1].settings
  }
  Component.onCompleted: {
    panel.bar = bar
    panel.moduleName = "foamy.zendesk"
    Qt.callLater(nextStep)
  }
  function checkCancelledLogin(prior, done) {
    var account = Plugin.ZendeskAccount
    account.user = {name: "previous user"}
    account.verified = true
    account.state = "signed_in"
    account.apply(JSON.stringify(prior === "error" ? {ok: false, code: "HTTP", error: "offline"} : {ok: true, state: "expired"}), 1)
    var previousError = account.error
    account.helperCommand = function() { return ["sh", "-c", "trap 'exit 143' TERM; sleep 10 & wait"] }
    account.signIn()
    wait.waitFor(function() { return account.loginProcess.running }, 3000, function(started) {
      check(started, "login from " + prior + " started")
      account.cancelSignIn()
      wait.waitFor(function() { return !account.busy }, 3000, function(settled) {
        check(settled && account.state === prior && account.error === previousError
              && account.user === null && !account.verified, "cancelled login restores " + prior + " without stale identity: " + JSON.stringify([settled, account.state, account.error, previousError, account.user, account.verified, account.beforeLoginState]))
        account.helperCommand = function() { return ["echo", JSON.stringify({ok: false, code: "ACCESS_DENIED", error: "denied"})] }
        account.signIn()
        wait.waitFor(function() { return !account.busy }, 3000, function(refused) {
          check(refused && account.state === prior && account.error === "denied", "refused login preserves " + prior)
          if (prior === "expired") {
            var view = panel.popup.bodyItem
            check(find(view, "emptyDetail").text === "denied" && view.settingsPage.accountDetail === "denied",
                  "expired inbox and settings show the login refusal")
          }
          done()
        })
      })
    })
  }

  function checkFreshConnection(done, existing) {
    var account = Plugin.ZendeskAccount
    var calls = []
    account.helperCommand = function(args) {
      calls.push(args[0])
      var status = existing ? {ok: true, state: "signed_in", verified: true, user: {name: "Saved"}} : {ok: true, state: "signed_out"}
      return ["echo", JSON.stringify(args[0] === "auth-status" ? status : {ok: false, code: "PORT_IN_USE", error: "port in use"})]
    }
    account.configure({address: existing ? "existing" : "fresh", clientId: "fresh-client", port: 47300})
    account.signIn()
    wait.waitFor(function() { return !account.busy }, 3000, function(settled) {
      if (existing) {
        check(settled && calls.join(",") === "auth-status" && account.signedIn && account.verified
              && account.user.name === "Saved" && account.error === "", "saved sign-in settles without a second login")
        done()
        return
      }
      check(settled && account.configured && account.state === "signed_out" && account.error === "port in use"
            && calls.join(",") === "auth-status,auth-login", "save and sign in checks the new connection before login: " + JSON.stringify(calls))
      checkFreshConnection(done, true)
    })
  }

  function nextStep() {
    var store = Plugin.TicketStore
    var account = Plugin.ZendeskAccount
    switch (shell.step++) {
    case 0:
      // 1. Leading '-' in clientIdField is rejected in InboxView.qml.
      panel.openSettings()
      var view = panel.popup.bodyItem
      var page = view.settingsPage
      var addr = find(page, "addressField")
      var cid = find(page, "clientIdField")
      var btn = find(page, "accountButton")
      addr.dirty = true
      addr.field.text = "acme"
      cid.dirty = true
      cid.field.text = "--help"
      check(!btn.actionEnabled, "clientIdField rejects --help for Sign in button")
      check(!cid.commitEdit(false) && cid.error !== "", "clientIdField commitEdit rejects --help")
      cid.cancelEdit()
      addr.cancelEdit()
      view.editingSettings = false

      // 6. Single-ticket notification summary folds/caps and never splits surrogates.
      store.loadFixtures(Fixtures.tickets())
      account.address = "acme"
      account.clientId = "foamy"
      account.port = 47823
      account.state = "signed_in"
      var raw = Fixtures.tickets()[0]
      raw.subject = "Line one\n\n" + "s".repeat(120) + "😀end"
      raw.comments[0].body = "b".repeat(272) + "😀tail"
      store.loadFixtures([raw])
      var argv = store.notificationCommand([store.state.tickets[raw.id]])
      var tail = argv.slice(argv.indexOf("--") + 1)
      check(tail[0].indexOf("\n") < 0 && tail[0].length <= 121 && tail[0].slice(-1) === "…",
            "single-ticket notification summary folded and capped (" + JSON.stringify(tail[0]) + ")")
      check(!/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/.test(tail[0]) && !/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/.test(tail[1]),
            "notification summary and body contain no lone high surrogates")

      // 4a. Read Small TicketRow with only own comments skips dead part === 1 stop.
      var ownOnly = Fixtures.tickets()[2]
      ownOnly.comments = [{ id: 10, author: "Alex", mine: true, public: true, created: Fixtures.BASE, body: "My note." }]
      store.loadFixtures([ownOnly])
      view.cursor.index = view.firstTicketStop
      view.moveRequested(0, 1)
      check(view.cursor.index === view.firstTicketStop + 2,
            "Small read row with othersWrote === false skips part 1 going down (got " + view.cursor.index + ")")
      view.moveRequested(0, -1)
      check(view.cursor.index === view.firstTicketStop,
            "Small read row with othersWrote === false skips part 1 going up (got " + view.cursor.index + ")")

      // 4b. Empty-state action buttons are reachable and activatable via FoamyCursor.
      store.loadFixtures(null)
      account.state = "signed_out"
      view.cursor.reset()
      view.moveRequested(0, 1)
      view.moveRequested(0, 1)
      var openSettingsBtn = find(view, "openSettings")
      check(openSettingsBtn.visible && openSettingsBtn.hasCursor, "emptyState openSettings button receives cursor stop")
      view.activateRequested(Qt.NoModifier)
      check(view.editingSettings === true, "Enter on emptyState openSettings opens settings")
      view.editingSettings = false

      account.state = "waiting"
      view.cursor.reset()
      view.moveRequested(0, 1)
      view.moveRequested(0, 1)
      var emptyActionBtn = find(view, "emptyAction")
      check(emptyActionBtn.visible && emptyActionBtn.hasCursor, "emptyState Cancel button receives cursor stop")
      // 3b & 4b: Enter on Cancel resets waiting even when !loginProcess.running.
      view.activateRequested(Qt.NoModifier)
      check(account.state === "signed_out", "cancelSignIn resets waiting when !loginProcess.running (got " + account.state + ")")
      Qt.callLater(nextStep)
      break

    case 1:
      // 5b. apply() preserves signed_in on KEYRING_LOCKED when user === null.
      account.state = "signed_in"
      account.user = null
      account.error = ""
      account.apply(JSON.stringify({ ok: false, code: "KEYRING_LOCKED", error: "The keyring that holds the Zendesk sign-in is locked. Unlock it and try again." }), 1)
      check(account.state === "signed_in" && account.signedIn,
            "KEYRING_LOCKED with user === null keeps signed_in (got " + account.state + ")")
      wait.waitFor(function() { return !account.busy }, 5000, function(settled) {
        check(settled, "initial account check settled")
        checkCancelledLogin("error", function() { checkCancelledLogin("expired", function() { checkFreshConnection(shell.nextStep) }) })
      })
      break

    case 2:
      // 5a. signIn() serializes behind an in-flight statusProcess and is not clobbered by status exit.
      account.state = "signed_out"
      account.user = null
      account.helperCommand = function(args) {
        if (args[0] === "auth-status")
          return shell.gatedHelper("gate.go", { ok: true, state: "signed_out" })
        return ["sh", "-c", "trap 'exit 143' TERM; sleep 10 & wait"]
      }
      account.check()
      wait.waitFor(function() { return account.statusProcess.running }, 5000, function(started) {
        check(started, "statusProcess started for serialization check")
        account.signIn()
        check(account.state === "waiting" && !account.loginProcess.running,
              "signIn waits while statusProcess runs (state=" + account.state + ", loginRunning=" + account.loginProcess.running + ")")
        gateFile.setText("go\n")
        wait.waitFor(function() { return !account.statusProcess.running && account.loginProcess.running }, 5000, function(handedOff) {
          check(handedOff && account.state === "waiting",
                "after statusProcess exits, loginProcess starts and state stays waiting (state=" + account.state + ", loginRunning=" + account.loginProcess.running + ")")
          account.cancelSignIn()
          wait.waitFor(function() { return !account.busy }, 5000, function(done) {
            check(done && account.state === "signed_out" && account.error === "", "explicit login cancellation is quiet")
            shell.nextStep()
          })
        })
      })
      break

    case 3:
      // 5a (logout): signIn() serializes behind an in-flight logoutProcess too.
      account.state = "signed_in"
      account.user = { name: "Alex", email: "alex@acme.com" }
      account.helperCommand = function(args) {
        if (args[0] === "auth-logout")
          return shell.gatedHelper("logout-gate.go", { ok: true, state: "signed_out" })
        return ["sh", "-c", "trap 'exit 143' TERM; sleep 10 & wait"]
      }
      account.signOut()
      wait.waitFor(function() { return account.logoutProcess.running }, 5000, function(started) {
        check(started, "logoutProcess started for serialization check")
        account.signIn()
        check(account.state === "waiting" && !account.loginProcess.running,
              "signIn waits while logoutProcess runs")
        logoutGateFile.setText("go\n")
        wait.waitFor(function() { return !account.logoutProcess.running && account.loginProcess.running }, 5000, function(handedOff) {
          check(handedOff && account.state === "waiting" && account.user === null,
                "after logoutProcess exits, user clears and loginProcess starts in waiting")
          account.cancelSignIn()
          wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
            shell.nextStep()
          })
        })
      })
      break

    case 4:
      account.state = "signed_in"
      account.user = { name: "Prior user" }
      account.verified = true
      account.helperCommand = function() {
        return ["echo", JSON.stringify({ ok: false, code: "KEYRING_LOCKED", error: "locked" })]
      }
      account.configure({address: "nextco", clientId: "foamy", port: 47823})
      check(!account.signedIn && !account.verified && account.user === null, "new account inherits old authentication")
      wait.waitFor(function() { return !account.busy && account.error === "locked" }, 3000, function(done) {
        check(done && account.state === "error" && !account.verified, "locked new account enables inbox")
        shell.nextStep()
      })
      break

    case 5:
      account.state = "signed_in"
      account.user = null
      var logins = 0
      account.helperCommand = function(args) {
        if (args[0] === "auth-login")
          logins++
        return ["echo", JSON.stringify({ ok: false, code: "KEYRING_LOCKED", error: "locked" })]
      }
      account.signOut()
      account.signIn()
      wait.waitFor(function() { return !account.busy }, 3000, function(done) {
        check(done && account.signedIn && account.error === "locked" && logins === 0,
              "failed logout of account without cached user started login or lost sign-in")
        shell.nextStep()
      })
      break

    case 6:
      account.state = "signed_out"
      account.helperCommand = function() { return ["sh", "-c", "exit 124"] }
      account.signIn()
      wait.waitFor(function() { return !account.busy }, 3000, function(done) {
        check(done && account.error === "Zendesk didn't answer in time.", "login timeout appeared as cancellation")
        shell.nextStep()
      })
      break

    case 7:
      // 3a. Failed-start completion handlers on loginProcess, statusProcess, logoutProcess, fetchProcess.
      if (!("timeoutCommand" in account) || !("timeoutCommand" in store)) {
        check(false, "timeoutCommand seam missing for failed-start verification")
        Qt.callLater(nextStep)
        return
      }
      account.timeoutCommand = "/nonexistent/foamy-timeout"
      store.timeoutCommand = "/nonexistent/foamy-timeout"
      account.state = "signed_out"
      account.user = null
      account.signIn()
      wait.waitFor(function() { return !account.busy && account.state !== "waiting" }, 2000, function(settled) {
        check(settled && account.state === "error",
              "loginProcess start failure settles out of waiting to error (state=" + account.state + ", busy=" + account.busy + ")")
        account.state = "signed_out"
        account.check()
        wait.waitFor(function() { return !account.busy && account.state !== "checking" }, 2000, function(statusSettled) {
          check(statusSettled && account.state === "error",
                "statusProcess start failure settles to error (state=" + account.state + ")")
          account.state = "signed_in"
          account.user = { name: "Alex", email: "alex@acme.com" }
          account.error = ""
          account.signOut()
          wait.waitFor(function() { return !account.busy }, 2000, function(logoutSettled) {
            check(logoutSettled && account.state === "signed_in" && account.error !== "",
                  "logoutProcess start failure keeps signed_in and sets error")
            store.fixtures = false
            store.failures = 0
            store.error = ""
            if (!store.loading)
              store.refresh()
            wait.waitFor(function() { return !store.loading && store.failures > 0 }, 2000, function(fetchSettled) {
              check(fetchSettled && store.error !== "",
                    "fetchProcess start failure settles loading and records failure")
              account.timeoutCommand = "timeout"
              store.timeoutCommand = "timeout"
              shell.nextStep()
            })
          })
        })
      })
      break

    case 8:
      // 8. Async readFile save failure from previous account cannot set readSaveFailed after restart().
      store.helperCommand = function(args) {
        var addr = args[args.indexOf("--address") + 1]
        var statePath = addr === "roacct"
          ? Quickshell.env("FOAMY_OUT") + "/ro/read-roacct.json"
          : Quickshell.env("FOAMY_OUT") + "/read-okacct.json"
        return ["sh", "-c", "printf '%s\\n' \"$1\"", "fake", JSON.stringify({
          ok: true,
          state_path: statePath,
          tickets: [{ id: "101", subject: "T", status: "Open", priority: "Normal", assignee: "Alex", mine: true,
                      group: "IT", requester: "Eva", updated_at: "2026-11-06T10:00:00Z",
                      comments: [{ id: 1010, author: "Eva", mine: false, public: true, created: Fixtures.BASE, body: "Hi" }] }]
        })]
      }
      store.fixtures = false
      account.state = "signed_out"
      account.address = "roacct"
      account.state = "signed_in"
      wait.waitFor(function() { return store.loaded && store.readReady }, 5000, function(loadedRo) {
        check(loadedRo, "roacct loaded")
        store.readSaveFailed = false
        shell.sawTransientSaveFailure = false
        // Start 300ms saveTimer on read-only folder, then immediately switch account so restart() flushes it!
        store.markRead("101")
        check(store.saveTimer.running, "saveTimer started before restart")
        account.address = "okacct"
        wait.waitFor(function() { return store.loaded && store.host === "okacct.zendesk.com" }, 5000, function(loadedOk) {
          check(loadedOk, "okacct loaded")
          // Also simulate a late saveFailed callback arriving with no matching current-generation save.
          store.readFile.saveFailed(0)
          check(!shell.sawTransientSaveFailure && !store.readSaveFailed,
                "previous account save failure never sets readSaveFailed on new account (transient=" + shell.sawTransientSaveFailure + ", now=" + store.readSaveFailed + ")")
          // Repeated unchanged saves on this account must not hide the next account's write error.
          store.saveTimer.stop()
          store.writeReadState(store.generation)
          store.writeReadState(store.generation)
          store.writeReadState(store.generation)
          account.address = "roacct"
          wait.waitFor(function() { return store.loaded && store.readReady && store.host === "roacct.zendesk.com" }, 5000, function(ready) {
            check(ready, "read-only account loaded again")
            store.markRead("101")
            wait.waitFor(function() { return store.readSaveFailed }, 3000, function(failed) {
              check(failed && store.saveError !== "", "current account shows its failed marker save after unchanged writes")
              if (shell.failures.length > 0) {
                console.log("FOAMY FAIL " + shell.failures.join(" ;; "))
              } else {
                console.log("FOAMY DONE lifecycle regressions passed")
              }
              Qt.quit()
            })
          })
        })
      })
      break
    }
  }
}
"""


def _zendesk_payload(path):
    if path == "/api/v2/users/me.json":
        return {"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}
    if "groups.json" in path:
        return {"groups": []}
    if path.startswith("/api/v2/search.json"):
        return {
            "results": [
                {
                    "id": 5,
                    "result_type": "ticket",
                    "subject": "VPN",
                    "status": "open",
                    "assignee_id": 7,
                    "requester_id": 9,
                    "updated_at": "2026-11-06T09:40:00Z",
                }
            ],
            "count": 1,
        }
    if path.startswith("/api/v2/tickets/5/comments.json"):
        return {
            "comments": [
                {
                    "id": 51,
                    "author_id": 9,
                    "public": True,
                    "plain_body": "Hi",
                    "created_at": "2026-11-06T09:40:00Z",
                }
            ]
        }
    if path.startswith("/api/v2/users/show_many.json"):
        return {"users": [{"id": 7, "name": "Alex"}, {"id": 9, "name": "Maria"}]}
    return {}


def _serve_zendesk(listener, stop):
    while not stop.is_set():
        try:
            conn, _ = listener.accept()
        except TimeoutError:
            continue
        except OSError:
            break
        with conn:
            conn.settimeout(5.0)
            head = b""
            while b"\r\n\r\n" not in head and len(head) < 8192:
                chunk = conn.recv(1024)
                if not chunk:
                    break
                head += chunk
            parts = head.decode("utf-8", "replace").split(" ")
            path = parts[1] if len(parts) > 1 else ""
            raw = json.dumps(_zendesk_payload(path)).encode()
            header = (
                f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                f"Content-Length: {len(raw)}\r\nConnection: close\r\n\r\n"
            ).encode()
            conn.sendall(header + raw)


def _verify_clean_run(run):
    refused = run.host_commands()
    if refused:
        print("FAIL: the plugin ran host commands:", *refused, sep="\n  ")
        return False
    loops = sorted({line.strip() for line in run.log.splitlines() if "Binding loop detected" in line})
    if loops:
        print("FAIL: QML binding loops:", *loops, sep="\n  ")
        return False
    return True


def check_snooze_before_first_fetch():
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(8)
    listener.settimeout(0.2)
    stop = threading.Event()
    port = listener.getsockname()[1]
    thread = threading.Thread(target=_serve_zendesk, args=(listener, stop), daemon=True)
    thread.start()
    old_umask = os.umask(0o022)
    run = harness.Run(
        "4.5",
        SNOOZE_QML,
        plugin=plugin,
        prefix="foamy-zendesk-snooze-",
        fakebin={"secret-tool": FAKE_SECRET_TOOL},
    )
    fresh_state = run.root / "fresh-state"
    run.env["XDG_STATE_HOME"] = str(fresh_state)
    run.env["FOAMY_ZENDESK_BASE_URL"] = f"http://127.0.0.1:{port}"
    try:
        run.run(timeout=30)
        if not run.ok:
            print(run.log)
            return False
        if not _verify_clean_run(run):
            return False
        mode = (fresh_state / "foamy-zendesk").stat().st_mode & 0o777
        if mode != 0o700:
            print(f"FAIL: fresh state dir mode is {oct(mode)}, expected 0o700")
            return False
        return True
    finally:
        os.umask(old_umask)
        stop.set()
        listener.close()
        thread.join(timeout=2)
        run.cleanup()


def check_qml_regressions():
    run = harness.Run(
        "4.5",
        REGRESSIONS_QML,
        plugin=plugin,
        prefix="foamy-zendesk-lifecycle-",
    )
    ro = run.out / "ro"
    ro.mkdir(mode=0o555)
    try:
        run.run(timeout=45)
        if not run.ok:
            print(run.log)
            return False
        return _verify_clean_run(run)
    finally:
        ro.chmod(0o755)
        run.cleanup()


if __name__ == "__main__":
    ok_snooze = check_snooze_before_first_fetch()
    ok_reg = check_qml_regressions()
    if not (ok_snooze and ok_reg):
        sys.exit(1)
    print("PASS: lifecycle and state-dir regressions")
