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
import json, os, sys, time
from pathlib import Path
request = json.loads(sys.stdin.readline())
out = Path(os.environ["FOAMY_OUT"])
with (out / "opened").open("a") as log:
    print(json.dumps(request), file=log)
wanted = json.loads((out / "draft").read_text())
if (out / "hold-draft").exists():
    deadline = time.monotonic() + 5
    while not (out / "release").exists():
        if time.monotonic() >= deadline:
            sys.exit(1)
        time.sleep(0.01)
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
  readonly property var old: Object.assign({zendeskAddress:"old", oauthClientId:"first", oauthPort:"48991", future:42},
                                           scenario.startsWith("publication-") || scenario.startsWith("coalesced-") ? {notify:"off"} : {})
  readonly property var desired: ({ zendeskAddress: "next", oauthClientId: "second", oauthPort: "48002" })
  readonly property var retried: Object.assign({}, desired, {oauthPort: old.oauthPort})
  readonly property var a: first.item
  readonly property var b: second.item
  readonly property var prior: ({zendeskAddress:"prior", oauthClientId:"third", oauthPort:"49000"})
  // The host publishes one layout for this entry. Each monitor can receive its copy later.
  readonly property string scenario: Quickshell.env("REFLECTION_CASE")
  property var stored: old
  property bool holdLayout: Quickshell.env("REFLECTION_CASE") === "late-layout"
  property var published: holdLayout ? old : stored
  readonly property var oldLayout: ({tray: [Object.assign({id: "foamy.zendesk"}, old)]})
  readonly property var layout: ({left: [{id:"another.widget", future: -1}], tray: [Object.assign({id: "foamy.zendesk"}, published)]})
  property var latest: old
  property int writes: 0
  property bool reflectRetry: false
  function accepted(entry) {
    stored = entry
    latest = entry
    writes++
    if (reflectRetry) {
      reflectRetry = false
      a.settings = entry
      b.settings = entry
    }
  }
  PluginShellApi {
    id: entryApi
    pluginId: "foamy.zendesk"
    barConfig: ({layout: Quickshell.env("REFLECTION_CASE") === "late-layout" ? shell.oldLayout : shell.layout})
    _updateSettings: (id, values) => {
      if (id !== pluginId || Quickshell.env("REFLECTION_CASE") === "reject" && !shell.writes && !shell.allowRetry)
        return false
      shell.accepted(values)
      return true
    }
  }
  property bool allowRetry: false
  MockBar { id: barA; shell: entryApi; layoutConfig: shell.layout }
  MockBar { id: barB; shell: entryApi; layoutConfig: shell.layout }
  FloatingWindow {
    implicitWidth: 1600; implicitHeight: 1000
    ScreenSim {}
    Loader { id: first; x: 20; sourceComponent: Plugin.Panel { width: 40; height: 26; bar: barA; moduleName: "foamy.zendesk"; settings: shell.old } }
    Loader { id: second; active: false; x: 100; sourceComponent: Plugin.Panel { width: 40; height: 26; bar: barB; moduleName: "foamy.zendesk"; settings: shell.old } }
  }
  FoamyWait { id: wait; interval: 10 }
  FileView { id: draft; path: Quickshell.env("FOAMY_OUT") + "/draft"; blockWrites: true; printErrors: false }
  FileView { id: hold; path: Quickshell.env("FOAMY_OUT") + "/hold-draft"; blockWrites: true; printErrors: false }
  FileView { id: release; path: Quickshell.env("FOAMY_OUT") + "/release"; blockWrites: true; printErrors: false }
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
    second.active = true
    until(() => !account.busy && account.state === "signed_out", start, "initial status settled")
  }
  function start() {
    a.prefs.reflectTimeoutMs = 200
    b.prefs.reflectTimeoutMs = 200
    switch (Quickshell.env("REFLECTION_CASE")) {
    case "publication-editor": case "publication-toggle": case "publication-conflict":
    case "publication-survivor": case "publication-coalesced": case "publication-picks": case "publication-timeout": case "publication-toggle-timeout": case "publication-retire":
      publicationRace(); break
    case "coalesced-pick-return": case "coalesced-editor-return":
      holdLayout = true
      reflectRetry = true
      if (scenario === "coalesced-pick-return") {
        page(b).saveRequested("notify", "mine")
        restorePublishedValue()
      } else {
        edit(b, "schedule", {scheduleEnabled: true}, restorePublishedValue)
      }
      break
    case "late-layout":
      b.settings = Object.assign({}, old, desired)
      edit(a, "connection", desired, delayedLayout); break
    case "double-save": case "pending-second": case "writer-newer":
      edit(a, "connection", prior, writerHandoff); break
    case "depart-then-newer": edit(a, "connection", prior, departThenNewer); break
    case "superseded": edit(a, "connection", prior, supersedePending); break
    case "reject": rejectEdit(); break
    case "host-first": newerHost(); break
    case "after-confirm": case "newer-survivor": edit(a, "connection", {zendeskAddress:"prior", oauthClientId:"third", oauthPort:"49000"}, () => {
      a.settings = latest
      if (Quickshell.env("REFLECTION_CASE") === "after-confirm") b.settings = latest
      until(() => !editor.busy && !account.busy, newerHost, "the writer confirmed the prior save")
    }); break
    case "survivor-confirmed-first": edit(a, "connection", {zendeskAddress:"prior", oauthClientId:"third", oauthPort:"49000"}, () => {
      b.settings = latest
      until(() => !editor.busy, newerHost, "the writer timed out after the other monitor confirmed")
    }); break
    case "handoff-edit": edit(a, "connection", desired, () => {
      a.settings = latest
      until(() => !editor.busy && !account.busy, () => {
        first.active = false
        until(() => b.prefs.bar === barB, () => {
          edit(b, "connection", {zendeskAddress:old.zendeskAddress, oauthClientId:old.oauthClientId, oauthPort:old.oauthPort}, () => {
            b.settings = latest
            until(() => !editor.busy && !account.busy, () => {
              page(b).saveRequested("hideRead", true)
              check(same(latest, old) && latest.hideRead, "a superseded handoff overwrote the accepted edit")
              account.signIn()
              until(() => !account.busy, done, "login used the connection selected on the survivor")
            }, "the new writer finished its replacement edit")
          })
        }, "survivor took over before its first reflection")
      }, "first monitor confirmed the initial edit")
    }); break
    case "handoff": edit(a, "connection", desired, handoff); break
    case "replacement": case "replacement-connection": edit(a, "connection", desired, replacePending); break
    case "port": invalidPort("80"); break
    default: edit(a, "connection", desired, ordinary)
    }
  }
  function restorePublishedValue() {
    check(writes === 1 && (a.settings.notify === "mine" || a.settings.scheduleEnabled),
          "the writer did not receive its accepted change")
    stored = old
    a.settings = old
    b.settings = old
    page(b).saveRequested("hideRead", true)
    check(writes === 2 && stored.hideRead && stored.notify === "off" && !stored.scheduleEnabled,
          "an unrelated save reapplied a choice the external writer had undone")
    if (scenario === "coalesced-editor-return")
      check(!editor.busy && !!editor.error, "the editor did not report the superseding host write")
    done()
  }
  // The writer sees the new entry while both public PluginBarApi objects still
  // carry the old layout. Release that publication only after the user action.
  function injectNewer() {
    holdLayout = true
    const changes = {notify: "all", future: 73}
    if (scenario === "publication-conflict") changes.scheduleMonday = "08:00-16:00"
    stored = Object.assign({}, old, changes)
    a.settings = stored
    b.settings = stored
    check(barA.layoutConfig.tray[0].notify === "off" && a.settings.notify === "all",
          "fixture did not hold the public layout during writer delivery")
  }
  function publicationRace() {
    if (scenario === "publication-coalesced") {
      // The next layout coalesces our accepted pick and a newer host change.
      holdLayout = true
      page(b).saveRequested("notify", "mine")
      check(writes === 1 && stored.notify === "mine", "first pick was not accepted synchronously")
    }
    if (["publication-toggle", "publication-toggle-timeout", "publication-picks", "publication-coalesced"].includes(scenario)) {
      injectNewer()
      page(b).saveRequested("hideRead", true)
      submitted()
    } else {
      draft.setText(JSON.stringify({scheduleMonday: "09:00-17:00"}))
      editor.open("schedule", b.prefs)
    }
  }
  Connections {
    target: editor.windowProcess
    // The transport clears busy immediately before it delivers the parsed delta.
    function onBusyChanged() {
      if (!editor.windowProcess.busy && scenario.startsWith("publication-"))
        injectNewer()
    }
    function onFinished() {
      if (scenario.startsWith("publication-")) Qt.callLater(submitted)
    }
  }
  function submitted() {
    const before = scenario === "publication-coalesced" ? 1 : 0
    check(writes === before, "a whole-entry write reached the host before layout publication")
    if (scenario === "publication-retire") {
      first.active = false
      second.active = false
      until(() => !account.settingsLeader, () => {
        holdLayout = false
        first.active = true
        until(() => !editor.busy, () => {
          check(!writes && !!editor.error, "retired editor wrote to its replacement or hid its failure")
          done()
        }, "retired editor finished")
      }, "pending entry retired")
    } else if (scenario.endsWith("-timeout")) {
      until(() => scenario === "publication-toggle-timeout" ? !!page(b).settingsError : !editor.busy && !!editor.error, () => {
        holdLayout = false
        Qt.callLater(() => Qt.callLater(() => {
          check(!writes, "expiry allowed a late whole-entry write")
          if (scenario === "publication-toggle-timeout") {
            page(b).retryRequested()
            check(writes === 1 && stored.notify === "all" && stored.hideRead,
                  "explicit retry did not preserve the new public entry")
          }
          done()
        }))
      }, "missing layout publication reported a save failure")
    } else if (scenario === "publication-survivor") {
      // A lagging handoff can redeliver the old value while a newer host edit
      // supersedes the first. Neither panel copy authorizes a full-entry write.
      b.settings = old
      first.active = false
      b.settings = Object.assign({}, old)
      Qt.callLater(() => Qt.callLater(() => {
        check(!writes, "the lagging survivor released a write against the old layout")
        stored = Object.assign({}, stored, {notify: "mine"})
        publish(before)
      }))
    } else publish(before)
  }
  function publish(before) {
    holdLayout = false
    if (scenario === "publication-picks") {
      // A newer click on the same key may arrive before the deferred one drains.
      page(b).saveRequested("hideRead", false)
    }
    if (scenario === "publication-conflict") {
      until(() => !editor.busy, () => {
        check(!!editor.error && !writes && stored.scheduleMonday === "08:00-16:00",
              "a delayed draft overwrote a concurrent edit to the same day")
        done()
      }, "editor rejected stale fields after publication")
    } else {
      until(() => writes > before, () => {
        check(writes === before + 1 && stored.future === 73 && stored.notify === (scenario === "publication-survivor" ? "mine" : "all") &&
              (["publication-editor", "publication-survivor"].includes(scenario) ? stored.scheduleMonday === "09:00-17:00" :
               stored.hideRead === (scenario !== "publication-picks")),
              "the public entry lost an independent setting or the user's change")
        b.settings = stored
        if (a) a.settings = stored
        until(() => !editor.busy && !editor.error, done, "write reflected")
      }, "published layout released the user change")
    }
  }
  function delayedLayout() {
    // The survivor already showed this tuple before the save was accepted.
    first.active = false
    until(() => b.prefs.bar === barB, () => {
      check(!page(b).settingsPage.connectionReady, "an unconfirmed public entry enabled OAuth")
      account.signIn()
      page(b).saveRequested("hideRead", true)
      check(same(latest, desired) && latest.hideRead, "another write lost an accepted edit before layout publication")
      holdLayout = false
      until(() => !editor.busy && !account.busy && page(b).settingsPage.connectionReady, () => {
        account.signIn()
        until(() => !account.busy, done, "OAuth used the published entry")
      }, "the bar published the accepted connection")
    }, "survivor took over before layout publication")
  }
  function writerHandoff() {
    a.settings = latest
    const mode = Quickshell.env("REFLECTION_CASE")
    until(() => !editor.busy && !account.busy, () => {
      if (mode === "writer-newer") {
        stored = Object.assign({}, stored, desired)
        a.settings = stored
        until(() => account.address === desired.zendeskAddress && !account.busy, takeOver, "writer saw external settings")
      } else {
        edit(a, "connection", desired, () => {
          if (mode === "pending-second") takeOver()
          else {
            a.settings = latest
            until(() => !editor.busy && !account.busy, takeOver, "writer confirmed its second save")
          }
        })
      }
    }, "writer confirmed its first save")
  }
  function takeOver() {
    stored = Object.assign({}, stored, {future: 73})
    b.settings = Quickshell.env("REFLECTION_CASE") === "writer-newer" ? old : Object.assign({}, old, prior)
    first.active = false
    until(() => b.prefs.bar === barB, () => {
      check(!page(b).settingsPage.connectionReady, "an old delivery enabled OAuth on the survivor")
      if (Quickshell.env("REFLECTION_CASE") === "pending-second")
        check(editor.busy || !!editor.error, "an older delivery acknowledged the pending editor save")
      account.signIn()
      page(b).saveRequested("hideRead", true)
      check(same(latest, desired) && latest.future === 73 && latest.hideRead, "survivor wrote an older entry")
      b.settings = stored
      until(() => !editor.busy && !account.busy && page(b).settingsPage.connectionReady, () => {
        account.signIn()
        until(() => !account.busy, done, "survivor used the latest connection")
      }, "survivor received the current entry")
    }, "survivor became the writer")
  }
  function departThenNewer() {
    a.settings = latest
    until(() => !editor.busy && !account.busy, () => {
      first.active = false
      until(() => b.prefs.bar === barB, newerHost, "writer left before the external change")
    }, "writer confirmed before leaving")
  }
  function supersedePending() {
    second.active = false
    stored = Object.assign({}, old, desired, {future: 73})
    a.settings = stored
    until(() => !editor.busy && !account.busy && page(a).settingsPage.connectionReady, () => {
      page(a).saveRequested("hideRead", true)
      check(!!editor.error, "the editor reported success for a superseded edit")
      check(same(latest, desired) && latest.future === 73, "unconfirmed edit overwrote external replacement")
      account.signIn()
      until(() => !account.busy, done, "single writer used the external connection")
    }, "external settings superseded the outstanding connection")
  }
  function rejectEdit() {
    draft.setText(JSON.stringify(prior))
    editor.open("connection", a.prefs)
    until(() => !editor.busy && !!editor.error, () => {
      check(!writes && page(a).settingsPage.connectionReady, "refused save changed the account")
      allowRetry = true
      edit(a, "connection", desired, () => {
        a.settings = latest
        until(() => !editor.busy && !account.busy && page(a).settingsPage.connectionReady, () => {
          account.signIn()
          until(() => !account.busy, done, "accepted retry allowed OAuth")
        }, "writer confirmed the retry")
      })
    }, "host refusal reached the editor")
  }
  function newerHost() {
    stored = Object.assign({}, old, desired, {future: 73})
    b.settings = stored
    first.active = false
    until(() => b.prefs.bar === barB && !account.busy, () => {
      page(b).saveRequested("hideRead", true)
      check(same(latest, desired) && latest.future === 73 && latest.hideRead, "unrelated save overwrote newer host connection")
      account.signIn()
      until(() => !account.busy, done, "sign-in after external host update settled")
    }, "the updated monitor owns the entry")
  }
  function handoff() {
    a.settings = latest
    until(() => !editor.busy && !account.busy && account.address === desired.zendeskAddress, () => {
      stored = Object.assign({}, stored, {future: 73, notify: "all"})
      b.settings = Object.assign({}, old, {future: 73, notify: "all"})
      // Request login behind an in-flight status check before the writer leaves.
      account.check()
      account.signIn()
      first.active = false
      until(() => b.prefs.bar === barB, () => {
        check(account.address === desired.zendeskAddress && account.clientId === desired.oauthClientId && account.port === 48002,
              "leader removal rolled back the confirmed account")
        check(!page(b).settingsPage.connectionReady, "lagging monitor enabled OAuth")
        account.signIn()
        page(b).saveRequested("hideRead", true)
        check(same(latest, desired) && latest.notify === "all" && latest.future === 73 && latest.hideRead,
              "handoff write lost the confirmed tuple or independent settings")
        until(() => !account.busy, () => {
          b.settings = Object.assign({}, latest, desired)
          until(() => !account.busy && page(b).settingsPage.connectionReady, () => {
            account.signIn()
            until(() => !account.busy, done, "reconciled OAuth settled")
          }, "surviving monitor confirmed the tuple")
        }, "queued OAuth settled during handoff")
      }, "second monitor owns the entry")
    }, "first monitor confirmed the tuple")
  }
  function replacePending() {
    until(() => !editor.busy, () => {
      page(a).saveRequested("hideRead", true)
      hold.setText("wait")
      const connection = Quickshell.env("REFLECTION_CASE") === "replacement-connection"
      draft.setText(JSON.stringify(connection ? {oauthClientId: "retired"} : {scheduleEnabled: true}))
      const before = writes
      editor.open(connection ? "connection" : "schedule", a.prefs)
      first.active = false
      second.active = false
      until(() => !account.settingsLeader, () => {
        stored = old
        first.active = true
        check(page(a).settingsPage.connectionReady, "the retired draft still blocked replacement OAuth")
        release.setText("submit")
        until(() => !editor.busy, () => {
          check(writes === before && !!editor.error, "old editor wrote its draft to the replacement entry")
          check(page(a).settingsPage.connectionReady, "stale acceptance blocked the replacement account")
          page(a).saveRequested("panelWidth", "standard")
          check(same(latest, old) && !latest.hideRead && !latest.scheduleEnabled,
                "replacement inherited a removed entry's settings")
          until(() => !account.busy, done, "replacement status settled")
        }, "old draft settled")
      }, "all panels for the original entry disappeared")
    }, "accepted change timed out before removing the entry")
  }
  function done() {
    console.log("FOAMY DONE reflection"); Qt.quit()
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
    reflectRetry = Quickshell.env("REFLECTION_CASE") === "immediate"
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
    const warning = "No working hours are set. Add hours in Edit schedule to avoid pausing Zendesk all week."
    check(find(page(a), "scheduleEnabled").description === warning, "empty weekly schedule explains the all-week pause")
    edit(b, "schedule", { scheduleEnabled: true, scheduleMonday: "08:00-16:00" }, () => {
      page(a).saveRequested("panelWidth", "standard")
      check(latest.scheduleEnabled && latest.scheduleMonday === "08:00-16:00", "ordinary save erased the schedule")
      until(() => !editor.busy, () => {
        const view = page(a)
        const toggle = find(view, "scheduleEnabled")
        const mode = find(view, "scheduleOutsideMode")
        check(toggle.checked && !toggle.enabled && mode.visible && mode.enabled,
              "an unconfirmed GTK switch must not block an independent mode edit")
        a.settings = latest; b.settings = latest
        check(toggle.enabled && toggle.checked, "confirmation releases the inline schedule switch")
        check(toggle.description !== warning, "setting Monday hours removes the all-week warning")
        check(!editor.error, "late schedule reflection clears its timeout"); invalidPort("65536")
      }, "schedule timeout")
    })
  }
  function invalidPort(port) {
    stored = Object.assign({}, latest, {oauthPort: port})
    a.settings = stored; b.settings = stored
    const view = page(a)
    const section = find(view, "zendeskSection")
    const hint = find(view, "redirectHint")
    check(!view.settingsPage.connectionReady && !section.info.includes("/callback") && !hint.text.includes("/callback"),
          "invalid port advertised a callback")
    account.signIn()
    edit(a, "connection", {oauthPort: ""}, () => {
      const implicitDefault = Object.assign({}, latest)
      delete implicitDefault.oauthPort
      a.settings = port === "80" ? implicitDefault : latest
      b.settings = latest
      until(() => !editor.busy && !account.busy && view.settingsPage.connectionReady, () => {
        check(account.port === 47823 && find(view, "redirectHint").text.includes(":47823/"), "clearing restores default callback")
        a.settings = implicitDefault
        first.active = false
        until(() => b.prefs.bar === barB, () => {
          check(page(b).settingsPage.connectionReady, "omitted and empty default port blocked the surviving monitor")
          done()
        }, "remaining monitor uses the default port")
      }, "empty port recovers sign-in")
    })
  }
}
"""

with TemporaryDirectory(prefix="foamy-zendesk-reflection-") as tmp:
    staged = Path(tmp) / "plugin"
    shutil.copytree(plugin, staged, ignore=shutil.ignore_patterns(".git", "target", "__pycache__", ".ruff_cache"))
    (staged / "bin/settings-editor.py").write_text(EDITOR)
    old = ("--address", "old", "--client-id", "first")
    new = ("--address", "next", "--client-id", "second")
    prior = ("--address", "prior", "--client-id", "third")
    failed = False
    for scenario, expected_login, allowed in (
        ("publication-editor", [], {old}),
        ("publication-toggle", [], {old}),
        ("publication-conflict", [], {old}),
        ("publication-timeout", [], {old}),
        ("publication-toggle-timeout", [], {old}),
        ("publication-coalesced", [], {old}),
        ("coalesced-pick-return", [], {old}),
        ("coalesced-editor-return", [], {old}),
        ("publication-picks", [], {old}),
        ("publication-survivor", [], {old}),
        ("publication-retire", [], {old}),
        ("immediate", [list(new) + ["--port", "48991"]], {old, new}),
        ("delayed", [list(new) + ["--port", "48991"]], {old, new}),
        ("late-layout", [list(new) + ["--port", "48002"]], {old, new}),
        ("double-save", [list(new) + ["--port", "48002"]], {old, prior, new}),
        ("pending-second", [list(new) + ["--port", "48002"]], {old, prior, new}),
        ("writer-newer", [list(new) + ["--port", "48002"]], {old, prior, new}),
        ("depart-then-newer", [list(new) + ["--port", "48002"]], {old, prior, new}),
        ("superseded", [list(new) + ["--port", "48002"]], {old, new}),
        ("reject", [list(new) + ["--port", "48002"]], {old, new}),
        ("host-first", [list(new) + ["--port", "48002"]], {old, new}),
        ("after-confirm", [list(new) + ["--port", "48002"]], {old, new, prior}),
        ("newer-survivor", [list(new) + ["--port", "48002"]], {old, new, prior}),
        ("survivor-confirmed-first", [list(new) + ["--port", "48002"]], {old, new}),
        ("handoff-edit", [list(old) + ["--port", "48991"]], {old, new}),
        ("handoff", [list(new) + ["--port", "48002"]], {old, new}),
        ("replacement", [], {old}),
        ("replacement-connection", [], {old}),
        ("port", [], {old}),
    ):
        run = harness.Run(harness.test_host(), SHELL, plugin=staged, fakebin={"reflection-helper": HELPER})
        shutil.copyfile(run.host / "services/PluginShellApi.qml", run.root / "PluginShellApi.qml")
        run.env["REFLECTION_CASE"] = scenario
        try:
            run.run(timeout=20)
            if scenario in ("immediate", "delayed"):
                opened = [json.loads(line) for line in (run.out / "opened").read_text().splitlines()]
                expected_draft = {"zendeskAddress": "old", "oauthClientId": "first", "oauthPort": "48991"}
                if len(opened) < 2 or opened[1]["values"] != expected_draft:
                    sys.exit(f"The reopened editor must receive the values reported by the host ({scenario} retry)")
            calls = [json.loads(line) for line in (run.out / "calls").read_text().splitlines()]
            logins = [args[1:] for args in calls if args[0] == "auth-login"]
            observed = {tuple(args[1:5]) for args in calls}
            # The original account must never be checked again after the first confirmation.
            rolled_back = scenario == "handoff" and any(tuple(args[1:5]) == old for args in calls[1:])
            if scenario in ("double-save", "writer-newer"):
                addresses = [tuple(args[1:5]) for args in calls]
                rolled_back = new in addresses and any(pair != new for pair in addresses[addresses.index(new) :])
            if not run.ok or logins != expected_login or observed != allowed or rolled_back or run.host_commands():
                print(f"{scenario}: {run.log}\nObserved synthetic helper calls: {calls}", file=sys.stderr)
                failed = True
            else:
                print(f"PASS: {scenario} settings reflection and synthetic OAuth helper")
        finally:
            run.cleanup()
    sys.exit(int(failed))
