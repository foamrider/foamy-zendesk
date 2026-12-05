"""Exercise delayed full-entry saves from two panels with a private shell and helper."""

import json
import os
import shutil
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

plugin = Path(__file__).resolve().parents[1]
kit = Path(os.environ.get("FOAMY_KIT", Path.home() / "GitHub/Personal/foamy-kit"))
sys.path.insert(0, str(kit / "preview"))
import harness

EDITOR = """
import json, os, sys
from pathlib import Path
request = json.loads(sys.stdin.readline())
out = Path(os.environ["FOAMY_OUT"])
with (out / "opened").open("a") as log:
    print(json.dumps(request), file=log)
wanted = json.loads((out / "draft").read_text())
print(json.dumps({k: v for k, v in wanted.items() if v != request["values"][k]}))
"""

HELPER = """#!/usr/bin/python3 -I
import json, os, sys
from pathlib import Path
with (Path(os.environ["FOAMY_OUT"]) / "calls").open("a") as log:
    print(json.dumps(sys.argv[1:]), file=log)
print(json.dumps({"ok": True, "state": "signed_out"}))
"""

SHELL = r"""
import QtQuick
import Quickshell
import Quickshell.Io
import "plugin" as Plugin
import "harness"
ShellRoot {
  id: shell
  readonly property var account: Plugin.ZendeskAccount
  readonly property var editor: account.editor
  readonly property var old: ({ zendeskAddress: "old", oauthClientId: "first", oauthPort: "48991", future: 42 })
  readonly property var desired: ({ zendeskAddress: "next", oauthClientId: "second", oauthPort: "48002" })
  readonly property var retried: Object.assign({}, desired, {oauthPort: old.oauthPort})
  property var latest: old
  property int writes: 0
  property bool reflectRetry: false
  function accepted(entry) {
    latest = entry
    writes++
    if (reflectRetry) {
      reflectRetry = false
      a.settings = entry
      b.settings = entry
    }
  }
  MockBar { id: barA; onSavedChanged: if (saved.length) shell.accepted(saved[saved.length - 1].settings) }
  MockBar { id: barB; onSavedChanged: if (saved.length) shell.accepted(saved[saved.length - 1].settings) }
  FloatingWindow {
    implicitWidth: 1600; implicitHeight: 1000
    ScreenSim {}
    Plugin.Panel { id: a; width: 40; height: 26; x: 20; bar: barA; moduleName: "foamy.zendesk" }
    Plugin.Panel { id: b; width: 40; height: 26; x: 100; bar: barB; moduleName: "foamy.zendesk" }
  }
  FoamyWait { id: wait; interval: 10 }
  FileView { id: draft; path: Quickshell.env("FOAMY_OUT") + "/draft"; blockWrites: true; printErrors: false }
  function check(ok, message) { if (!ok) console.log("FOAMY FAIL " + message) }
  function until(condition, next, label) {
    wait.waitFor(condition, 3000, ok => { if (ok) next(); else Qt.quit() }, label)
  }
  function edit(panel, section, values, next) {
    draft.setText(JSON.stringify(values))
    var before = writes
    editor.open(section, panel.prefs)
    until(() => writes > before, next, section + " reached the host")
  }
  function same(entry, part) { return Object.keys(part).every(k => entry[k] === part[k]) }
  function page(panel) { panel.openSettings(); return panel.popup.bodyItem }
  function find(item, name) {
    if (item.objectName === name) return item
    for (const child of item.children) { const hit = find(child, name); if (hit) return hit }
    return null
  }
  Component.onCompleted: {
    account.helperCommand = args => ["reflection-helper"].concat(args)
    a.settings = old; b.settings = old
    until(() => !account.busy && account.state === "signed_out", start, "initial status settled")
  }
  function start() {
    a.prefs.reflectTimeoutMs = 200
    b.prefs.reflectTimeoutMs = 200
    edit(a, "connection", desired, ordinary)
  }
  function ordinary() {
    page(a).saveRequested("hideRead", true)
    check(same(latest, desired) && latest.future === 42, "launching panel overwrote the accepted connection")
    page(b).saveRequested("notify", "mine")
    check(same(latest, desired) && latest.hideRead && latest.notify === "mine", "other panel lost accepted settings")
    until(() => !editor.busy, timedOut, "lost reflection releases the editor")
  }
  function timedOut() {
    check(!!editor.error, "timeout must report the missing reflection")
    check(!page(a).settingsPage.connectionReady && !page(b).settingsPage.connectionReady, "timeout enabled the old sign-in")
    account.signIn()
    until(() => !account.busy, reopen, "timeout sign-in attempt settled")
  }
  function reopen() {
    // Reopen on the other monitor. Keep the displayed port and resubmit the address and client.
    reflectRetry = Quickshell.env("FOAMY_RETRY_TIMING") === "immediate"
    edit(b, "connection", retried, reflectRetry ? confirmedRetry : late)
  }
  function confirmedRetry() {
    until(() => !editor.busy && !account.busy && page(b).settingsPage.connectionReady, signIn, "inline retry confirmation allows sign-in")
  }
  function late() {
    a.settings = Object.assign({}, latest, {oauthClientId: old.oauthClientId, oauthPort: old.oauthPort}); b.settings = a.settings
    check(!page(b).settingsPage.connectionReady, "partial host reflection enabled sign-in")
    account.signIn()
    until(() => !editor.busy, confirm, "the retry timed out before the late confirmation")
  }
  function confirm() {
    check(!page(a).settingsPage.connectionReady, "partly reflected retry enabled sign-in after timeout")
    account.signIn()
    a.settings = latest
    page(b).saveRequested("groupWaiting", false)
    check(same(latest, retried), "retry must use the port shown in the reopened editor on both monitors")
    b.settings = latest; a.settings = latest
    until(() => !editor.busy && !account.busy && !editor.error && page(b).settingsPage.connectionReady, signIn, "confirmed connection allows sign-in")
  }
  function signIn() {
    account.signIn()
    until(() => !account.busy, schedule, "confirmed sign-in settled")
  }
  function schedule() {
    edit(b, "schedule", { scheduleEnabled: true, scheduleMonday: "08:00-16:00" }, () => {
      page(a).saveRequested("panelWidth", "standard")
      check(latest.scheduleEnabled && latest.scheduleMonday === "08:00-16:00", "ordinary save erased the schedule")
      until(() => !editor.busy, () => {
        a.settings = latest; b.settings = latest
        check(!editor.error, "late schedule reflection clears its timeout"); invalidPort()
      }, "schedule timeout")
    })
  }
  function invalidPort() {
    a.settings = Object.assign({}, latest, {oauthPort: "65536"}); b.settings = a.settings
    const view = page(a)
    const section = find(view, "zendeskSection")
    const hint = find(view, "redirectHint")
    check(!view.settingsPage.connectionReady && !section.info.includes(":65536/") && !hint.text.includes(":65536/"),
          "invalid port advertised a callback")
    edit(a, "connection", {oauthPort: ""}, () => {
      a.settings = latest; b.settings = latest
      until(() => !editor.busy && !account.busy && view.settingsPage.connectionReady, () => {
        check(account.port === 47823 && find(view, "redirectHint").text.includes(":47823/"), "clearing restores default callback")
        console.log("FOAMY DONE reflection"); Qt.quit()
      }, "empty port recovers sign-in")
    })
  }
}
"""

with TemporaryDirectory(prefix="foamy-zendesk-reflection-") as tmp:
    staged = Path(tmp) / "plugin"
    shutil.copytree(plugin, staged, ignore=shutil.ignore_patterns(".git", "target", "__pycache__", ".ruff_cache"))
    (staged / "bin/settings-editor.py").write_text(EDITOR)
    for timing in ("immediate", "delayed"):
        run = harness.Run(harness.test_host(), SHELL, plugin=staged, fakebin={"reflection-helper": HELPER})
        try:
            run.env["FOAMY_RETRY_TIMING"] = timing
            run.run(timeout=20)
            opened = [json.loads(line) for line in (run.out / "opened").read_text().splitlines()]
            expected_draft = {"zendeskAddress": "old", "oauthClientId": "first", "oauthPort": "48991"}
            if len(opened) < 2 or opened[1]["values"] != expected_draft:
                sys.exit(f"The reopened editor must receive the values reported by the host ({timing} retry)")
            calls = [json.loads(line) for line in (run.out / "calls").read_text().splitlines()]
            logins = [args for args in calls if args[0] == "auth-login"]
            expected = [["auth-login", "--address", "next", "--client-id", "second", "--port", "48991"]]
            observed = {tuple(args[1:5]) for args in calls}
            allowed = {("--address", "old", "--client-id", "first"), ("--address", "next", "--client-id", "second")}
            if not run.ok or logins != expected or observed != allowed or run.host_commands():
                sys.exit(f"{run.log}\nObserved synthetic helper calls: {calls}")
            print(f"PASS: {timing} retry uses the host draft and confirmed OAuth helper arguments")
        finally:
            run.cleanup()
