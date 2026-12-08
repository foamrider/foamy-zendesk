"""Regression tests for lifecycle, process start failures, cursor stops and state dir permissions."""

import json
import os
import socket
import sys
import threading
from functools import partial
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

plugin = Path(__file__).resolve().parents[1]
kit = Path(
    os.environ.get("FOAMY_KIT")
    or next(
        (p for p in (plugin.parent / "foamy-kit", Path.home() / "GitHub/Personal/foamy-kit") if p.is_dir()),
        plugin.parent / "foamy-kit",
    )
)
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
  readonly property var store: Plugin.TicketStore
  FileView {
    id: markers
    path: Plugin.TicketStore.stateHome + "/foamy-zendesk/read-acme.zendesk.com.json"
    blockAllReads: true
    blockWrites: true
    printErrors: false
  }
  FileView { id: scenario; path: Quickshell.env("FOAMY_OUT") + "/scenario"; blockWrites: true; printErrors: false }
  function refreshWith(mode, done) {
    scenario.setText(mode)
    store.refresh()
    wait.waitFor(function() { return !store.loading }, 10000, function(ok) {
      if (!ok) { shell.fail("refresh timed out: " + mode); return }
      done()
    })
  }
  function checkExternalEdits() {
    var edits = ["{later damage", '{"version":1, "read":{"5":{"revision":51,"at":1}}}']
    function next() {
      if (!edits.length) {
        console.log("FOAMY DONE inbox refresh and marker recovery passed")
        Qt.quit()
        return
      }
      markers.setText('{"version":1,"read":{}}')
      Plugin.ZendeskAccount.check()
      wait.waitFor(function() { return store.loaded && !store.loading }, 10000, function(ok) {
        if (!ok) { shell.fail("account did not reload the marker file"); return }
        store.markRead("5")
        var replacement = edits.shift()
        markers.setText(replacement)
        wait.waitFor(function() { return !store.saveTimer.running && store.saveError !== "" }, 2000, function(warned) {
          markers.reload()
          if (markers.text() !== replacement) { shell.fail("pending save replaced a later edit"); return }
          if (!warned || store.unreadCount !== 0) { shell.fail("later edit lost the warning or in-memory mark"); return }
          // Even restoring the original bytes does not give a failed writer ownership.
          var repaired = '{"version":1,"read":{}}'
          markers.setText(repaired)
          store.markUnread("5")
          refreshWith("healthy", function() {
            Plugin.ZendeskAccount.state = "signed_out"
            markers.reload()
            if (markers.text() !== repaired) { shell.fail("refresh reclaimed the repaired file before reload"); return }
            next()
          })
        })
      })
    }
    next()
  }
  function checkRefreshes() {
    var cases = ["missing results", "missing comments", "bad ticket", "bad comment", "zero comment ID"]
    function next() {
      if (cases.length) {
        var mode = cases.shift()
        refreshWith(mode, function() {
          var ticket = store.state.tickets["5"]
          if (!ticket || ticket.body !== "Hi" || store.unreadCount !== 1 || !store.failures || store.error === "") {
            shell.fail(mode + " did not fail the fetch and preserve the unread conversation"); return
          }
          next()
        })
        return
      }
      store.markRead("5")
      refreshWith("healthy", function() {
        var keptInMemory = store.error === "" && store.unreadCount === 0 && store.saveError !== ""
        // Switching account flushes a pending save before releasing the file.
        Plugin.ZendeskAccount.state = "signed_out"
        markers.reload()
        if (markers.text() !== "{damaged") { shell.fail("refresh overwrote the damaged marker file"); return }
        if (!keptInMemory) { shell.fail("refresh lost the in-memory marker or its save warning"); return }
        markers.setText(JSON.stringify({version: 1, note: "Blå", read: {"5": {revision: 51, at: Date.now()}}}))
        Plugin.ZendeskAccount.check()
        wait.waitFor(function() { return store.loaded && !store.loading }, 10000, function(ok) {
          if (!ok || store.unreadCount !== 0 || store.saveError !== "") { shell.fail("repaired markers were not loaded"); return }
          store.markUnread("5")
          Plugin.ZendeskAccount.state = "signed_out"
          wait.waitFor(function() {
            markers.reload()
            return JSON.parse(markers.text()).read["5"].revision === 50
          }, 5000, function(saved) {
            if (!saved) { shell.fail("repaired marker file did not resume saving"); return }
            shell.checkExternalEdits()
          })
        })
      })
    }
    next()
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
        markers.setText("{damaged")
        Plugin.ZendeskAccount.configure({ address: "acme", clientId: "foamy", port: 47823 })
        wait.waitFor(function() {
          return Plugin.TicketStore.loaded || (Plugin.TicketStore.failures > 0 && !Plugin.TicketStore.loading)
        }, 15000, function(done) {
          if (!done || !Plugin.TicketStore.loaded || Plugin.TicketStore.count !== 1 || Plugin.TicketStore.error !== "") {
            shell.fail("fetch after initial snooze failed: loaded=" + Plugin.TicketStore.loaded + " error=" + Plugin.TicketStore.error)
            return
          }
          shell.checkRefreshes()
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
  // A stand-in helper with a fake keyring: a file per address under
  // $FOAMY_OUT/mock. auth-login stores into it before it is stopped
  // ("after") or never gets that far ("before"), and never answers;
  // auth-status reads it, then waits for its gate file when one is named.
  property string mockLogin: "before"
  property string mockStatusGate: ""
  property string mockReceipt: ""
  property var mockCalls: []
  // Every state the account passes through while recording.
  property var seenStates: null
  Connections {
    target: Plugin.ZendeskAccount
    function onStateChanged() {
      if (shell.seenStates)
        shell.seenStates = shell.seenStates.concat([Plugin.ZendeskAccount.state])
    }
  }
  readonly property string mockScript: "dir=$FOAMY_OUT/mock; mkdir -p \"$dir\"; cmd=$1; shift; addr=; "
    + "while [ $# -gt 0 ]; do [ \"$1\" = --address ] && addr=$2; shift; done; key=$dir/keyring-$addr; "
    + "case $cmd in "
    + "auth-status) stored=no; [ -e \"$key\" ] && stored=yes; "
    + "if [ -n \"$MOCK_GATE\" ]; then i=0; while [ ! -e \"$dir/$MOCK_GATE\" ] && [ $i -lt 500 ]; do sleep 0.02; i=$((i + 1)); done; fi; "
    + "if [ $stored = yes ]; then echo '{\"ok\":true,\"state\":\"signed_in\",\"user\":{\"name\":\"Fresh\"},\"verified\":true}'; "
    + "else echo '{\"ok\":true,\"state\":\"signed_out\"}'; fi ;; "
    + "auth-login) trap 'exit 143' TERM; "
    + "if [ \"$MOCK_LOGIN\" != before ]; then printf stored > \"$key\"; printf saved > \"$dir/saved-$addr\"; fi; "
    + "[ \"$MOCK_LOGIN\" = timeout ] && exit 124; "
    + "if [ -n \"$MOCK_RECEIPT\" ]; then printf '%s\\n' \"$MOCK_RECEIPT\"; exit 0; fi; "
    + "read -r request; exit 1 ;; "
    + "auth-logout) rm -f \"$key\"; echo '{\"ok\":true,\"state\":\"signed_out\"}' ;; "
    + "esac"
  function mockHelper(args) {
    shell.mockCalls = shell.mockCalls.concat([args[0]])
    return ["env", "MOCK_LOGIN=" + shell.mockLogin, "MOCK_GATE=" + shell.mockStatusGate, "MOCK_RECEIPT=" + shell.mockReceipt, "sh", "-c", shell.mockScript, "mock"].concat(args)
  }
  FileView {
    id: mockProbe
    blockAllReads: true
    printErrors: false
  }
  function mockFile(name) {
    mockProbe.path = Quickshell.env("FOAMY_OUT") + "/mock/" + name
    mockProbe.reload()
    return mockProbe.text()
  }
  FileView {
    id: signOutGate
    path: Quickshell.env("FOAMY_OUT") + "/mock/signout.go"
    blockWrites: true
    printErrors: false
  }
  FileView {
    id: movedGate
    path: Quickshell.env("FOAMY_OUT") + "/mock/moved.go"
    blockWrites: true
    printErrors: false
  }

  // Cancel on either side of the keyring write: only the keyring knows
  // whether the stopped helper stored the new sign-in before its reply.
  function checkCancelAroundSave(done) {
    var account = Plugin.ZendeskAccount
    account.helperCommand = shell.mockHelper
    account.configure({address: "beforesave", clientId: "foamy", port: 47410})
    wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function(checked) {
      check(checked, "the cancel-before-save account starts signed out (" + account.state + ")")
      shell.mockLogin = "before"
      shell.mockCalls = []
      account.signIn()
      wait.waitFor(function() { return account.loginProcess.running }, 3000, function(started) {
        check(started && account.signInPhase === "waiting", "the sign-in to cancel before its save is waiting (" + account.signInPhase + ")")
        account.cancelSignIn()
        check(account.signInPhase === "cancelling" && account.state === "waiting", "Cancel waits for the helper's exit (" + account.signInPhase + ", " + account.state + ")")
        wait.waitFor(function() { return !account.busy }, 5000, function(settled) {
          check(settled && account.state === "signed_out" && account.error === "" && account.user === null
                && shell.mockCalls.join(",") === "auth-login,auth-status",
                "Cancel before the save stays signed out after the keyring check: " + JSON.stringify([account.state, account.error, shell.mockCalls]))
          shell.mockLogin = "after"
          shell.mockCalls = []
          account.configure({address: "aftersave", clientId: "foamy", port: 47410})
          wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
            shell.mockCalls = []
            account.signIn()
            wait.waitFor(function() { return shell.mockFile("saved-aftersave") === "saved" }, 5000, function(saved) {
              check(saved && account.loginProcess.running, "the sign-in stored its tokens and has not answered")
              account.cancelSignIn()
              wait.waitFor(function() { return !account.busy }, 5000, function(settled) {
                check(settled && account.state === "signed_in" && account.signedIn && account.user && account.user.name === "Fresh"
                      && account.verified && account.error === "" && shell.mockCalls.join(",") === "auth-login,auth-status",
                      "Cancel after the save shows the stored sign-in: " + JSON.stringify([account.state, account.user, shell.mockCalls]))
                checkStaleReconciliation(done)
              })
            })
          })
        })
      })
    })
  }

  // A reconciliation answers for the sign-in and account it started for:
  // not after a sign-out, and not for another account.
  function checkStaleReconciliation(done) {
    var account = Plugin.ZendeskAccount
    shell.mockLogin = "after"
    shell.mockStatusGate = ""
    account.configure({address: "signout", clientId: "foamy", port: 47410})
    wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
      shell.mockStatusGate = "signout.go"
      shell.mockCalls = []
      account.signIn()
      wait.waitFor(function() { return shell.mockFile("saved-signout") === "saved" }, 5000, function(saved) {
        check(saved, "the sign-in before a sign-out stored its tokens")
        account.cancelSignIn()
        wait.waitFor(function() { return account.signInPhase === "reconciling" && account.statusProcess.running }, 5000, function(reconciling) {
          check(reconciling && account.state === "checking", "the stopped sign-in is reconciled (" + account.signInPhase + ", " + account.state + ")")
          account.signIn()
          check(account.state === "checking" && shell.mockCalls.join(",") === "auth-login,auth-status",
                "Sign in waits until the reconciliation settles: " + JSON.stringify(shell.mockCalls))
          account.signOut()
          wait.waitFor(function() { return !account.logoutInFlight && !account.logoutProcess.running }, 5000, function(loggedOut) {
            check(loggedOut && shell.mockFile("keyring-signout") === "", "the sign-out cleared the fake keyring")
            signOutGate.setText("go\n")
            wait.waitFor(function() { return !account.busy }, 5000, function(settled) {
              check(settled && account.state === "signed_out" && account.user === null && !account.verified,
                    "a reconciliation from before a sign-out does not sign in again: " + JSON.stringify([account.state, account.user]))
              shell.mockStatusGate = ""
              account.configure({address: "moved", clientId: "foamy", port: 47410})
              wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
                shell.mockStatusGate = "moved.go"
                shell.mockCalls = []
                account.signIn()
                wait.waitFor(function() { return shell.mockFile("saved-moved") === "saved" }, 5000, function(saved) {
                  check(saved, "the sign-in before an account change stored its tokens")
                  account.cancelSignIn()
                  wait.waitFor(function() { return account.signInPhase === "reconciling" }, 5000, function(reconciling) {
                    check(reconciling, "the sign-in before an account change is reconciled")
                    shell.mockStatusGate = ""
                    shell.seenStates = []
                    account.configure({address: "elsewhere", clientId: "foamy", port: 47410})
                    movedGate.setText("go\n")
                    wait.waitFor(function() { return !account.busy && account.state !== "not_configured" && account.state !== "checking" }, 5000, function(settled) {
                      check(settled && account.address === "elsewhere" && account.state === "signed_out" && account.user === null
                            && shell.seenStates.indexOf("signed_in") < 0 && shell.mockCalls.join(",") === "auth-login,auth-status,auth-status",
                            "a reconciliation for the previous account is not shown for the next: " + JSON.stringify([account.state, account.user, shell.seenStates, shell.mockCalls]))
                      shell.seenStates = null
                      checkUnsettledLogins([
                        ["timeout", null],
                        ["expired", {ok: true, state: "expired"}],
                        ["offline", {ok: true, state: "signed_in", verified: false, user: null, error: "Offline"}],
                        ["incomplete", {ok: true, state: "signed_in", verified: true, user: {name: "Incomplete"}}],
                        ["contradictory", {ok: true, state: "signed_in", verified: true, user: {name: "", email: ""}, error: "Offline"}]
                      ], done)
                    })
                  })
                })
              })
            })
          })
        })
      })
    })
  }

  // A sign-in that timed out after its save is signed in; a cancelled one
  // whose keyring can't be read says why instead of claiming signed out.
  function checkUnsettledLogins(cases, done) {
    var outcome = cases[0][0]
    shell.mockReceipt = cases[0][1] ? JSON.stringify(cases[0][1]) : ""
    var account = Plugin.ZendeskAccount
    shell.mockLogin = outcome
    account.configure({address: outcome, clientId: "foamy", port: 47410})
    wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
      shell.mockCalls = []
      account.signIn()
      wait.waitFor(function() { return !account.busy && account.state !== "waiting" && account.state !== "checking" }, 5000, function(settled) {
        check(settled && account.signedIn && account.user && account.user.name === "Fresh" && account.error === ""
              && shell.mockCalls.join(",") === "auth-login,auth-status",
              "login with " + outcome + " reply reconciles the stored account: " + JSON.stringify([account.state, account.error, shell.mockCalls]))
        if (cases.length > 1) {
          checkUnsettledLogins(cases.slice(1), done)
          return
        }
        shell.mockReceipt = ""
        account.configure({address: "locked", clientId: "foamy", port: 47410})
        wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function() {
          account.helperCommand = function(args) {
            if (args[0] === "auth-status")
              return ["echo", JSON.stringify({ok: false, code: "KEYRING_LOCKED", error: "locked"})]
            return ["sh", "-c", "read -r request; exit 1"]
          }
          account.signIn()
          wait.waitFor(function() { return account.loginProcess.running }, 3000, function(started) {
            account.cancelSignIn()
            wait.waitFor(function() { return !account.busy }, 5000, function(settled) {
              check(started && settled && account.state === "error" && account.error === "locked",
                    "a cancelled sign-in whose keyring can't be read is not shown signed out: " + JSON.stringify([account.state, account.error]))
              // No Cancel this time: the lost reply's timeout matters only
              // when a fresh check can confirm there is no stored account.
              function timedOut(locked, next) {
                account.helperCommand = function(args) {
                  if (args[0] === "auth-login")
                    return ["sh", "-c", "exit 124"]
                  return ["echo", JSON.stringify(locked ? {ok: false, code: "KEYRING_LOCKED", error: "unlock the keyring"}
                                                         : {ok: true, state: "signed_out"})]
                }
                account.signIn()
                wait.waitFor(function() { return !account.busy }, 5000, function(finished) {
                  var expected = locked ? "unlock the keyring" : "Zendesk didn't answer in time."
                  check(finished && account.state === "error" && account.error === expected,
                        "a lost login reply with " + (locked ? "locked" : "empty") + " keyring shows " + expected + ": " + account.error)
                  next()
                })
              }
              function busyLogout() {
                account.helperCommand = function() {
                  return ["echo", JSON.stringify({ok: false, code: "BUSY", error: "try sign-out again"})]
                }
                account.signOut()
                wait.waitFor(function() { return !account.busy }, 5000, function(finished) {
                  check(finished && account.state === "error" && account.error === "try sign-out again",
                        "an independent writer prevents confirmation of sign-out: " + JSON.stringify([account.state, account.error]))
                  done()
                })
              }
              timedOut(true, function() { timedOut(false, busyLogout) })
            })
          })
        })
      })
    })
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
    layoutConfig: ({right: [Object.assign({id: "foamy.zendesk"}, panel.settings)]})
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
    account.helperCommand = function(args) {
      if (args[0] === "auth-status")
        return ["echo", JSON.stringify({ok: true, state: "signed_out"})]
      return ["sh", "-c", "read -r request; exit 1"]
    }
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
      panel.openSettings()
      var view = panel.popup.bodyItem
      var edit = find(view.settingsPage, "editConnection")
      var signIn = find(view.settingsPage, "accountButton")
      check(edit && edit.visible && edit.active && !signIn.active,
            "a fresh account can edit its connection and must configure it before Sign in")
      view.editingSettings = false

      // 6. Single-ticket notification summary folds/caps and never splits surrogates.
      store.loadFixtures(Fixtures.tickets())
      account.address = "acme"
      account.clientId = "foamy"
      account.port = 47823
      account.state = "signed_in"
      // A helper success must describe a supported state before it can finish logout.
      account.user = { name: "Original" }
      var accepted = account.apply(JSON.stringify({ok: true, state: "unexpected"}), 0, true)
      check(!accepted && account.signedIn && account.user && account.user.name === "Original" && account.error !== "",
            "a malformed logout reply keeps the signed-in account available for retry")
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
        checkCancelledLogin("error", function() { checkCancelledLogin("expired", function() { checkFreshConnection(function() { checkCancelAroundSave(shell.nextStep) }) }) })
      })
      break

    case 2:
      // 5a. signIn() serializes behind an in-flight statusProcess and is not clobbered by status exit.
      account.state = "signed_out"
      account.user = null
      account.helperCommand = function(args) {
        if (args[0] === "auth-status")
          return shell.gatedHelper("gate.go", { ok: true, state: "signed_out" })
        return ["sh", "-c", "read -r request; exit 1"]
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
        if (args[0] === "auth-status")
          return ["echo", JSON.stringify({ ok: true, state: "signed_out" })]
        return ["sh", "-c", "read -r request; exit 1"]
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
          store.markerWriter.saveFailed(0)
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


def _zendesk_payload(path, scenario):
    if path == "/api/v2/users/me.json":
        return {"user": {"id": 7, "name": "Alex", "email": "alex@acme.com"}}
    if "groups.json" in path:
        return {"groups": []}
    if path.startswith("/api/v2/search.json"):
        if scenario == "missing results":
            return {}
        return {
            "results": [
                {
                    "id": 5,
                    "result_type": "ticket",
                    "subject": "VPN",
                    "status": "open",
                    "assignee_id": 7,
                    "requester_id": 9,
                    "updated_at": "2026-11-06T10:40:00Z"
                    if scenario in ("missing comments", "bad comment", "zero comment ID")
                    else "2026-11-06T09:40:00Z",
                }
            ]
            + ([{"subject": "No ID"}] if scenario == "bad ticket" else []),
            "count": 1,
        }
    if path.startswith("/api/v2/tickets/5/comments.json"):
        if scenario == "missing comments":
            return {}
        if scenario == "bad comment":
            return {"comments": [{"id": 53, "created_at": "2026-11-06T10:40:00Z"}, {"id": 54}]}
        return {
            "comments": [
                {
                    "id": 0 if scenario == "zero comment ID" else 51,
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


def _serve_zendesk(listener, stop, scenario):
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
            raw = json.dumps(_zendesk_payload(path, scenario.read_text() if scenario.exists() else "")).encode()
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
    old_umask = os.umask(0o022)
    run = harness.Run(
        harness.test_host(),
        SNOOZE_QML,
        plugin=plugin,
        prefix="foamy-zendesk-snooze-",
        fakebin={"secret-tool": FAKE_SECRET_TOOL},
    )
    thread = threading.Thread(target=_serve_zendesk, args=(listener, stop, run.out / "scenario"), daemon=True)
    thread.start()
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
        harness.test_host(),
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


# A private keyring for the real helper: one item per account address, in
# files beside the script, answering as the kit's fake-secret-tool.sh does.
SIGN_IN_KEYRING = """#!/bin/sh
d=$(dirname "$0")/keyring
mkdir -p "$d"
echo "$*" >>"$d/log"
cmd=$1 host= prev=
for arg in "$@"; do
  [ "$prev" = host ] && host=$arg
  prev=$arg
done
item=$d/item-$host
case $cmd in
  lookup)
    [ -f "$item" ] && exec cat "$item"
    exit 1
    ;;
  clear)
    [ -f "$item" ] && exec rm "$item"
    exit 1
    ;;
  search)
    [ -f "$item" ] || exit 0
    echo "[/1]"
    printf 'secret = '
    cat "$item"
    echo
    exit 0
    ;;
  store)
    cat >"$item.new" && mv "$item.new" "$item"
    exit 0
    ;;
esac
exit 2
"""

SIGN_IN_QML = r"""
import QtQuick
import Quickshell
import Quickshell.Io
import "harness"
import "plugin" as Plugin
import "plugin/kit" as Kit
ShellRoot {
  id: shell
  readonly property var account: Plugin.ZendeskAccount
  readonly property string out: Quickshell.env("FOAMY_OUT")
  readonly property string keyring: Quickshell.env("SIGN_IN_KEYRING") + "/keyring/item-"
  readonly property int port: parseInt(Quickshell.env("SIGN_IN_PORT"))
  property var failures: []
  property var phases: []
  property var states: []
  property var realHelper: null
  property bool hideAccepted: false
  // Hold the old-pair revocation beyond the former ten-second Cancel timer.
  Timer { id: slowRevoke; interval: 11000; onTriggered: shell.touch(releaseRevoke) }
  FileView { id: finishCrossing; path: shell.out + "/finish-crossing"; blockWrites: true; printErrors: false }
  // The short stop deadline used by cancellation fixtures was 300 ms.
  Timer { id: crossedCancel; interval: 600; onTriggered: shell.touch(finishCrossing) }
  property int browsers: 0
  FoamyWait { id: wait }
  Connections {
    target: Plugin.ZendeskAccount
    function onSignInPhaseChanged() { shell.phases = shell.phases.concat([Plugin.ZendeskAccount.signInPhase]) }
    function onStateChanged() { shell.states = shell.states.concat([Plugin.ZendeskAccount.state]) }
  }
  FileView { id: probe; blockAllReads: true; printErrors: false }
  FileView { id: browserFile; path: shell.out + "/browser"; blockWrites: true; printErrors: false }
  FileView { id: finishFile; path: shell.out + "/browser-finish"; blockWrites: true; printErrors: false }
  FileView { id: holdExchange; path: shell.out + "/hold-exchange"; blockWrites: true; printErrors: false }
  FileView { id: releaseExchange; path: shell.out + "/release-exchange"; blockWrites: true; printErrors: false }
  FileView { id: holdRevoke; path: shell.out + "/hold-revoke"; blockWrites: true; printErrors: false }
  FileView { id: releaseRevoke; path: shell.out + "/release-revoke"; blockWrites: true; printErrors: false }
  FileView { id: oldItem; path: shell.keyring + "acme.zendesk.com"; blockWrites: true; printErrors: false }
  FileView { id: statusGate; path: shell.out + "/status.go"; blockWrites: true; printErrors: false }
  // A gate file, with new text each time: FileView skips a write of the
  // text it already holds, and the local Zendesk removes a used gate.
  property int touches: 0
  function touch(file) {
    file.setText(++shell.touches + "\n")
  }
  function read(path) {
    probe.path = path
    probe.reload()
    return probe.text()
  }
  function lines(name) { return read(out + "/" + name).split("\n").filter(function(line) { return line !== "" }) }
  function stored() { return read(keyring + "acme.zendesk.com") }
  // The authorize URLs the helper gave (offscreen Qt opens no browser).
  function authorizes() { return lines("helper-out").filter(function(line) { return line.indexOf('"authorize"') >= 0 }).length }
  function exchanges() { return lines("zendesk.log").filter(function(line) { return line.indexOf("POST /oauth/tokens authorization_code") === 0 }).length }
  function revokes(token) { return lines("zendesk.log").filter(function(line) { return line === "DELETE Bearer " + token }).length }
  function check(ok, label) {
    if (!ok)
      shell.failures = shell.failures.concat([label])
    return ok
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
  // The browser (tests/lifecycle.py) answers the latest authorize URL:
  // "full" sends the callback, "partial" sends all but the head's end and
  // finishes when told. Its outcome: signed, cancelled or refused.
  function browse(mode) {
    shell.browsers++
    browserFile.setText(shell.browsers + " " + mode + "\n")
    return shell.browsers
  }
  function browsed(n) { return read(out + "/browser-" + n + ".done").trim() }
  // Signs in, up to the helper's authorize URL.
  function start(next) {
    var opened = authorizes()
    shell.phases = []
    account.signIn()
    wait.waitFor(function() { return authorizes() === opened + 1 && account.signInPhase === "waiting" }, 5000, function(ok) {
      check(ok, "the real helper asked to open the browser (" + account.signInPhase + ", " + account.error + ")")
      next()
    })
  }
  function settled(next) {
    wait.waitFor(function() { return !account.busy }, 20000, function(ok) {
      check(ok, "the sign-in settled (" + account.signInPhase + ")")
      next()
    })
  }
  function signOut(next) {
    if (!account.signedIn) { next(); return }
    account.signOut()
    wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 10000, function(ok) {
      check(ok && stored() === "", "signed out again (" + account.state + ")")
      next()
    })
  }
  // A stored pair the next sign-in replaces: Zendesk refuses it (expired).
  function seedOld(next) {
    oldItem.setText(JSON.stringify({access_token: "OLD", user: {name: "Old " + ++shell.touches}}))
    account.check()
    wait.waitFor(function() { return !account.busy && account.state === "expired" }, 10000, function(ok) {
      check(ok, "the stored pair is expired (" + account.state + ")")
      next()
    })
  }
  function ui() {
    var view = panel.popup.bodyItem
    return {title: find(view, "emptyTitle"), action: find(view, "emptyAction")}
  }
  FloatingWindow {
    implicitWidth: 1920
    implicitHeight: 1080
    ScreenSim {}
    Plugin.Panel {
      id: panel
      // The confirmed connection the account starts from.
      settings: ({ panelWidth: "standard", zendeskAddress: "acme", oauthClientId: "foamy", oauthPort: String(shell.port) })
      x: 1400
      y: 4
      width: 45
      height: 26
    }
  }
  MockBar {
    id: bar
    layoutConfig: ({right: [Object.assign({id: "foamy.zendesk"}, panel.settings)]})
  }

  // A damaged stored item stays available until an explicit sign-in replaces it.
  function recoverDamaged(next) {
    oldItem.setText("v1:%broken")
    account.check()
    settled(function() {
      var view = panel.popup.bodyItem
      view.editingSettings = true
      var button = find(view.settingsPage, "accountButton")
      check(account.state === "error" && account.error !== "" && stored() === "v1:%broken"
            && button && button.visible && button.active, "damaged credential offers sign-in and preserves the item")
      normalReturn(function() { view.editingSettings = false; next() })
    })
  }

  function normalReturn(next) {
    start(function() {
      var n = browse("full")
      settled(function() {
        check(browsed(n) === "signed" && account.signedIn && account.user && account.user.name === "Alex" && account.verified
              && stored().indexOf("NEW") >= 0 && shell.phases.indexOf("reconciling") < 0,
              "a sign-in nobody cancels is signed in: " + JSON.stringify([browsed(n), account.state, account.user, shell.phases]))
        signOut(next)
      })
    })
  }
  // Cancel while the browser is open: the helper stops at once with its
  // reply, and asks Zendesk nothing; its listener is gone.
  function cancelBefore(next) {
    start(function() {
      var exchanged = exchanges()
      var asked = Date.now()
      account.cancelSignIn()
      check(account.signInPhase === "cancelling" && account.state === "waiting", "Cancel waits for the helper (" + account.signInPhase + ")")
      settled(function() {
        check(account.state === "signed_out" && account.error === "" && account.user === null && Date.now() - asked < 3000
              && exchanges() === exchanged && stored() === "" && shell.phases.indexOf("reconciling") < 0,
              "Cancel before the browser answers stops the sign-in with its reply: "
              + JSON.stringify([account.state, account.error, Date.now() - asked, shell.phases]))
        var n = browse("full")
        wait.waitFor(function() { return browsed(n) !== "" }, 5000, function() {
          check(browsed(n) === "refused", "the cancelled sign-in no longer listens (" + browsed(n) + ")")
          next()
        })
      })
    })
  }
  // Cancel while the browser's answer is on its way: one winner, and the
  // browser, the keyring and the account agree on it.
  function cancelCrossing(next) {
    start(function() {
      var exchanged = exchanges()
      var n = browse("partial")
      wait.waitFor(function() { return read(out + "/browser-" + n + ".sent") !== "" }, 5000, function(sent) {
        check(sent, "the browser's answer is on its way")
        account.cancelSignIn()
        finishFile.setText(n + "\n")
        settled(function() {
          var page = browsed(n)
          var cancelled = page === "cancelled" && account.state === "signed_out" && account.error === "" && stored() === ""
                          && exchanges() === exchanged && shell.phases.indexOf("finishing") < 0
          var accepted = page === "signed" && account.signedIn && stored().indexOf("NEW") >= 0 && shell.phases.indexOf("finishing") >= 0
          check(cancelled || accepted, "a Cancel crossing the browser's answer has one outcome: " + JSON.stringify([page, account.state, account.error, shell.phases]))
          console.log("FOAMY NOTE crossing Cancel: " + (cancelled ? "Cancel won" : "the browser's answer won"))
          signOut(next)
        })
      })
    })
  }
  // Cancel after the helper accepted the browser's answer, also when it
  // crosses the helper's "accepted": the sign-in finishes; Cancel is inert
  // and the panel says the sign-in is finishing; Sign in can't start
  // another one meanwhile.
  function cancelAfter(next) {
    shell.touch(holdExchange)
    start(function() {
      var n = browse("full")
      wait.waitFor(function() { return browsed(n) !== "" }, 5000, function() {
        check(browsed(n) === "signed", "the browser's answer was accepted (" + browsed(n) + ")")
        var phase = account.signInPhase
        account.cancelSignIn()
        console.log("FOAMY NOTE Cancel after acceptance met phase " + phase)
        wait.waitFor(function() { return account.signInPhase === "finishing" && read(out + "/exchange-held") !== "" }, 5000, function(finishing) {
          var view = ui()
          check(finishing && account.state === "waiting" && view.title.text === Kit.FoamyI18n.t("Finishing the sign-in…")
                && view.title.visible && view.action.visible && !view.action.active,
                "the panel says the sign-in is finishing and Cancel is inert: " + JSON.stringify([account.signInPhase, view.title.text, view.action.active]))
          account.cancelSignIn()
          var opened = authorizes()
          account.signIn()
          check(account.signInPhase === "finishing" && authorizes() === opened && account.loginProcess.running,
                "Sign in waits for the finishing sign-in")
          shell.touch(releaseExchange)
          settled(function() {
            check(account.signedIn && account.user && account.user.name === "Alex" && stored().indexOf("NEW") >= 0,
                  "a sign-in cancelled after acceptance is signed in: " + JSON.stringify([account.state, account.error]))
            signOut(next)
          })
        })
      })
    })
  }
  // Both sides of the save, over a stored pair: the new pair is stored and
  // the replaced one revoked whatever Cancel asked.
  function cancelBeforeSave(next) {
    shell.hideAccepted = true
    seedOld(function() {
      shell.touch(holdExchange)
      start(function() {
        browse("full")
        var before = revokes("OLD")
        wait.waitFor(function() { return read(out + "/exchange-held") !== "" }, 5000, function(held) {
          check(held && stored().indexOf("OLD") >= 0, "the exchange waits before the save")
          account.cancelSignIn()
          shell.touch(releaseExchange)
          settled(function() {
            check(account.signedIn && stored().indexOf("NEW") >= 0 && revokes("OLD") === before + 1,
                  "Cancel before the save: stored and the old pair revoked: " + JSON.stringify([account.state, stored(), lines("zendesk.log")]))
            signOut(next)
          })
        })
      })
    })
  }
  function cancelAfterSave(next) {
    seedOld(function() {
      shell.touch(holdRevoke)
      start(function() {
        var before = revokes("OLD")
        browse("full")
        wait.waitFor(function() { return read(out + "/revoke-held") !== "" }, 5000, function(held) {
          check(held && stored().indexOf("NEW") >= 0 && revokes("OLD") === before,
                "the new pair is stored before the old one is revoked: " + JSON.stringify([held, stored(), lines("zendesk.log")]))
          check(account.signInPhase === "waiting", "acceptance has not reached the panel")
          account.cancelSignIn()
          slowRevoke.restart()
          settled(function() {
            check(account.signedIn && stored().indexOf("NEW") >= 0 && revokes("OLD") === before + 1
                  && shell.phases.indexOf("reconciling") < 0,
                  "Cancel after the save: signed in and the old pair revoked: " + JSON.stringify([account.state, lines("zendesk.log")]))
            signOut(next)
          })
        })
      })
    })
  }
  // The helper ends after its save without a reply: the keyring says.
  function lostReply(next) {
    shell.hideAccepted = false
    seedOld(function() {
      shell.touch(holdRevoke)
      start(function() {
        browse("full")
        wait.waitFor(function() { return read(out + "/revoke-held") !== "" }, 5000, function(held) {
          check(held && account.signInPhase === "finishing", "the sign-in is saved and finishing")
          account.loginProcess.running = false
          wait.waitFor(function() { return shell.phases.indexOf("reconciling") >= 0 }, 5000, function(reconciling) {
            check(reconciling, "a sign-in without its reply is reconciled: " + JSON.stringify(shell.phases))
            shell.touch(releaseRevoke)
            settled(function() {
              check(account.signedIn && account.user && account.user.name === "Alex",
                    "the keyring shows the sign-in the stopped helper saved: " + JSON.stringify([account.state, account.error]))
              signOut(next)
            })
          })
        })
      })
    })
  }
  // Deliver acceptance only after the helper reads Cancel. The delayed
  // final reply must finish this login without a status reconciliation.
  function acceptedAfterCancel(next) {
    var reply = JSON.stringify({ok: true, state: "signed_in", verified: true, user: {name: "Crossed", email: ""}})
    account.helperCommand = function(args) {
      if (args[0] !== "auth-login")
        return shell.realHelper(args)
      var script = "IFS= read -r request && [ \"$request\" = cancel ] || exit 1; "
                 + "printf '%s\\n' '{\"event\":\"accepted\"}'; "
                 + "while [ ! -f \"$FOAMY_OUT/finish-crossing\" ]; do sleep 0.02; done; "
                 + "printf '%s' \"$2\" | secret-tool store host acme.zendesk.com || exit 1; printf '%s\\n' \"$1\""
      return ["sh", "-c", script, "crossing", reply, JSON.stringify({access_token: "CROSSED", user: {name: "Crossed"}})]
    }
    shell.phases = []
    account.signIn()
    wait.waitFor(function() { return account.loginProcess.running }, 5000, function(started) {
      account.cancelSignIn()
      check(started && account.signInPhase === "cancelling", "Cancel is pending before acceptance is delivered")
      wait.waitFor(function() { return account.signInPhase === "finishing" }, 3000, function(finishing) {
        check(finishing && !account.cancelOffered && account.loginProcess.running,
              "acceptance delivered after Cancel enters finishing while the helper still owns the save")
        crossedCancel.restart()
        settled(function() {
          check(account.signedIn && account.verified && account.user && account.user.name === "Crossed"
                && shell.phases.indexOf("reconciling") < 0,
                "the accepted helper's final reply settles the crossed Cancel: " + JSON.stringify([account.state, shell.phases]))
          account.helperCommand = shell.realHelper
          signOut(next)
        })
      })
    })
  }
  // A helper that never answers Cancel is stopped when the wait for it
  // ends; the keyring says how its sign-in ended.
  function unanswered(next) {
    account.timeoutCommand = "short-login-deadline"
    account.helperCommand = function(args) {
      return args[0] === "auth-login" ? ["sh", "-c", "trap 'exit 143' TERM; sleep 30 & wait"] : shell.realHelper(args)
    }
    shell.phases = []
    account.signIn()
    wait.waitFor(function() { return account.loginProcess.running }, 5000, function() {
      account.cancelSignIn()
      settled(function() {
        check(account.state === "signed_out" && account.error === "" && shell.phases.indexOf("reconciling") >= 0,
              "an unanswered Cancel ends in time and restores the state: " + JSON.stringify([account.state, account.error, shell.phases]))
        account.timeoutCommand = "timeout"
        account.helperCommand = shell.realHelper
        next()
      })
    })
  }
  // Sign-out while the sign-in finishes: its reply is stale, and sign-out
  // waits for its save and removes it.
  function signOutWhileFinishing(next) {
    shell.hideAccepted = true
    shell.touch(holdExchange)
    start(function() {
      browse("full")
      wait.waitFor(function() { return account.signInPhase === "waiting" && read(out + "/exchange-held") !== "" }, 5000, function(ok) {
        check(ok, "finishing before the sign-out")
        var issued = exchanges()
        account.signOut()
        shell.states = []
        shell.touch(releaseExchange)
        settled(function() {
          check(account.state === "signed_out" && account.user === null && stored() === "" && revokes("NEW" + issued) === 1
                && shell.states.indexOf("signed_in") < 0,
                "a sign-out during the finish removes the new sign-in: " + JSON.stringify([account.state, stored(), shell.states, lines("zendesk.log")]))
          next()
        })
      })
    })
  }
  // Another connection while the sign-in finishes: its reply belongs to the
  // old address; the new one is checked after it, and the finished sign-in
  // is the old address's.
  function configureWhileFinishing(next) {
    shell.touch(holdExchange)
    start(function() {
      browse("full")
      wait.waitFor(function() { return account.signInPhase === "waiting" && read(out + "/exchange-held") !== "" }, 5000, function(ok) {
        check(ok, "finishing before the connection changes")
        account.configure({address: "other", clientId: "foamy", port: shell.port})
        shell.states = []
        shell.touch(releaseExchange)
        wait.waitFor(function() { return !account.busy && account.state !== "not_configured" && account.state !== "checking" }, 20000, function(done) {
          check(done && account.address === "other" && account.state === "signed_out" && shell.states.indexOf("signed_in") < 0
                && read(keyring + "other.zendesk.com") === "" && stored().indexOf("NEW") >= 0,
                "a sign-in for the previous connection is not shown for the next: " + JSON.stringify([account.state, shell.states]))
          account.configure({address: "acme", clientId: "foamy", port: shell.port})
          wait.waitFor(function() { return !account.busy && account.state !== "not_configured" && account.state !== "checking" }, 10000, function() {
            check(account.signedIn, "the finished sign-in belongs to its own address (" + account.state + ")")
            signOut(next)
          })
        })
      })
    })
  }
  // A sign-out requested for the finishing login must still clear that
  // address if settings change before the logout helper can start.
  function moveAfterSignOut(next) {
    shell.touch(holdExchange)
    start(function() {
      browse("full")
      wait.waitFor(function() { return read(out + "/exchange-held") !== "" }, 5000, function(held) {
        check(held, "the original connection is exchanging its code")
        var issued = exchanges()
        account.signOut()
        account.configure({address: "other", clientId: "foamy", port: shell.port})
        shell.touch(releaseExchange)
        wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 15000, function(done) {
          check(done && account.address === "other" && stored() === "" && revokes("NEW" + issued) === 1,
                "the deferred sign-out clears and revokes the original connection")
          account.configure({address: "acme", clientId: "foamy", port: shell.port})
          wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 5000, function(checked) {
            check(checked, "a fresh check confirms the original account was signed out")
            next()
          })
        })
      })
    })
  }
  // A check that started before configure() answers for the old address:
  // its "helper unavailable" exit doesn't mark the new one unavailable.
  function staleUnavailable(next) {
    shell.hideAccepted = false
    account.helperCommand = function(args) {
      if (args[args.indexOf("--address") + 1] === "gone")
        return ["sh", "-c", "i=0; while [ ! -e \"$FOAMY_OUT/status.go\" ] && [ $i -lt 250 ]; do sleep 0.02; i=$((i + 1)); done; exit 127"]
      return shell.realHelper(args)
    }
    account.configure({address: "gone", clientId: "foamy", port: shell.port})
    wait.waitFor(function() { return account.statusProcess.running }, 5000, function(started) {
      check(started, "the old address's check runs")
      account.configure({address: "acme", clientId: "foamy", port: shell.port})
      shell.touch(statusGate)
      wait.waitFor(function() { return !account.busy && account.state !== "not_configured" && account.state !== "checking" }, 10000, function() {
        check(account.state === "signed_out" && account.error === "",
              "a stale unavailable check leaves the new address available: " + JSON.stringify([account.state, account.error]))
        account.helperCommand = shell.realHelper
        next()
      })
    })
  }
  // Lines before the final reply, and after it: only the reply settles,
  // also when the exit follows at once.
  function replyOrder(next) {
    var reply = JSON.stringify({ok: true, state: "signed_in", verified: true, user: {name: "Order", email: ""}})
    // Stand-ins only: the real helper's keyring holds no sign-in to check
    // or fetch for, and a check would answer signed out.
    var fetch = Plugin.TicketStore.helperCommand
    Plugin.TicketStore.helperCommand = function() { return ["echo", JSON.stringify({ok: false, code: "NETWORK", error: "offline"})] }
    account.helperCommand = function(args) {
      if (args[0] !== "auth-login")
        return ["echo", reply]
      return ["sh", "-c", "printf '%s\\n' '{\"event\":\"progress\"}' 'not json' '{\"event\":\"accepted\"}' \"$1\" '{\"event\":\"later\"}' '[1]'", "fake", reply]
    }
    shell.phases = []
    account.signIn()
    settled(function() {
      check(account.signedIn && account.user && account.user.name === "Order" && shell.phases.indexOf("finishing") >= 0,
            "only the final reply settles the sign-in: " + JSON.stringify([account.state, account.user, shell.phases]))
      account.helperCommand = function(args) {
        if (args[0] !== "auth-login")
          return shell.realHelper(args)
        return ["sh", "-c", "printf '%s\\n' '{\"event\":\"accepted\"}' '{\"event\":\"other\"}'"]
      }
      account.state = "signed_out"
      account.user = null
      shell.phases = []
      account.signIn()
      settled(function() {
        check(shell.phases.indexOf("reconciling") >= 0 && account.state === "error" && account.error === Kit.FoamyI18n.t("The Zendesk helper failed."),
              "events without a final reply settle nothing: the keyring is asked: " + JSON.stringify([account.state, account.error, shell.phases]))
        account.helperCommand = shell.realHelper
        Plugin.TicketStore.helperCommand = fetch
        account.check()
        settled(next)
      })
    })
  }

  Component.onCompleted: {
    panel.bar = bar
    panel.moduleName = "foamy.zendesk"
    // The real helper, its output also kept in helper-out for the browser.
    var real = account.helperCommand
    shell.realHelper = function(args) {
      if (args[0] === "auth-login" && shell.hideAccepted)
        return ["bash", "-c", "set -o pipefail; \"$@\" | tee -a \"$FOAMY_OUT/helper-out\" | sed -u '/\"accepted\"/d'", "hide-event"].concat(real(args))
      return ["bash", "-c", "set -o pipefail; \"$@\" | tee -a \"$FOAMY_OUT/helper-out\"", "tee-helper"].concat(real(args))
    }
    account.helperCommand = shell.realHelper
    account.configure({address: "acme", clientId: "foamy", port: shell.port})
    wait.waitFor(function() { return !account.busy && account.state === "signed_out" }, 10000, function(ok) {
      check(ok, "the real helper finds no sign-in (" + account.state + ": " + account.error + ")")
      panel.openSettings()
      panel.popup.bodyItem.editingSettings = false
      var steps = [acceptedAfterCancel, recoverDamaged, cancelBefore, cancelCrossing, cancelAfter, cancelBeforeSave, cancelAfterSave, lostReply,
                   unanswered, signOutWhileFinishing, configureWhileFinishing, moveAfterSignOut, staleUnavailable, replyOrder]
      var at = 0
      function next() {
        if (shell.failures.length || at === steps.length) {
          console.log(shell.failures.length ? "FOAMY FAIL " + shell.failures.join(" ;; ") : "FOAMY DONE sign-in cancellation passed")
          Qt.quit()
          return
        }
        steps[at++](next)
      }
      next()
    })
  }
}
"""


class SignInZendesk:
    """A local Zendesk for the real helper: tokens NEW<n> for each code,
    OLD refused, every request logged to zendesk.log. A gate file
    (hold-exchange, hold-revoke) holds that request until its release file
    appears; `<name>-held` says it is held."""

    def __init__(self, out):
        self.out = out
        self.issued = 0
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(16)
        self.listener.settimeout(0.2)
        self.base = f"http://127.0.0.1:{self.listener.getsockname()[1]}"
        self.threads = [threading.Thread(target=self.serve, daemon=True)]
        self.threads[0].start()

    def log(self, line):
        with self.lock, (self.out / "zendesk.log").open("a") as log:
            log.write(line + "\n")

    def held(self, name):
        hold, release = self.out / f"hold-{name}", self.out / f"release-{name}"
        if not hold.exists():
            return
        (self.out / f"{name}-held").write_text("held\n")
        harness.wait_for(release.exists, timeout=20, stop=self.stop.is_set)
        for path in (hold, release, self.out / f"{name}-held"):
            path.unlink(missing_ok=True)

    def answer(self, method, path, auth, body):
        if method == "POST" and path == "/oauth/tokens":
            if body.get("grant_type") != "authorization_code":
                return 400, {"error": "invalid_grant"}
            self.log(f"POST /oauth/tokens authorization_code {body.get('code')}")
            self.held("exchange")
            with self.lock:
                self.issued += 1
                token = f"NEW{self.issued}"
            return 200, {"access_token": token, "refresh_token": "R" + token, "expires_in": 3600}
        if method == "GET" and path == "/api/v2/users/me.json":
            if auth == "Bearer OLD":
                return 401, {}
            return 200, {"user": {"id": 7, "name": "Alex", "email": "alex@example.invalid"}}
        if method == "DELETE":
            if auth == "Bearer OLD":
                self.held("revoke")
            self.log(f"DELETE {auth}")
            return 204, None
        return 404, {}

    def handle(self, conn):
        with conn:
            conn.settimeout(30)
            data = b""
            while b"\r\n\r\n" not in data and len(data) < 65536:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                data += chunk
            head, _, rest = data.partition(b"\r\n\r\n")
            lines = head.decode("latin-1").split("\r\n")
            method, path = lines[0].split(" ")[:2]
            headers = {k.lower(): v for k, _, v in (line.partition(": ") for line in lines[1:])}
            length = int(headers.get("content-length", "0"))
            while len(rest) < length:
                chunk = conn.recv(4096)
                if not chunk:
                    break
                rest += chunk
            try:
                body = json.loads(rest or b"null") or {}
            except ValueError:
                body = {}
            status, reply = self.answer(method, path, headers.get("authorization", ""), body)
            raw = b"" if reply is None else json.dumps(reply).encode()
            conn.sendall(
                f"HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {len(raw)}\r\nConnection: close\r\n\r\n".encode()
                + raw
            )

    def serve(self):
        while not self.stop.is_set():
            try:
                conn, _ = self.listener.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            worker = threading.Thread(target=self.handle, args=(conn,), daemon=True)
            self.threads.append(worker)
            worker.start()

    def close(self):
        self.stop.set()
        self.listener.close()
        for thread in self.threads:
            thread.join(timeout=5)


def _finished(finish, number):
    """Whether the test told the browser to finish request `number`."""
    return finish.exists() and finish.read_text().strip() == str(number)


def _browser(out, port, stop):
    """Answers the latest authorize URL each time the test writes `browser`."""
    done = 0
    while not stop.is_set():
        if not harness.wait_for(lambda: (out / "browser").exists(), timeout=1, stop=stop.is_set):
            continue
        number, _, mode = (out / "browser").read_text().strip().partition(" ")
        if int(number) <= done:
            stop.wait(0.02)
            continue
        done = int(number)
        url = next(
            json.loads(line)["url"]
            for line in reversed((out / "helper-out").read_text().splitlines())
            if '"authorize"' in line
        )
        state = parse_qs(urlsplit(url).query)["state"][0]
        request = f"GET /callback?code=C{done}&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\n".encode()
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=10) as conn:
                conn.sendall(request)
                if mode == "partial":
                    (out / f"browser-{done}.sent").write_text("sent\n")
                    harness.wait_for(partial(_finished, out / "browser-finish", done), timeout=10, stop=stop.is_set)
                conn.sendall(b"\r\n")
                page = b""
                while chunk := conn.recv(4096):
                    page += chunk
            outcome = (
                "signed"
                if b"Signed in to Zendesk" in page
                else "cancelled"
                if b"Sign-in cancelled" in page
                else "other"
            )
        except OSError:
            outcome = "refused"
        (out / f"browser-{done}.done").write_text(outcome + "\n")


def check_sign_in_cancellation():
    """The real helper, a local Zendesk and a private keyring: Cancel before,
    across and after the browser's answer, the save and the revocation."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    run = harness.Run(
        harness.test_host(),
        SIGN_IN_QML,
        plugin=plugin,
        prefix="foamy-zendesk-sign-in-",
        fakebin={
            "secret-tool": SIGN_IN_KEYRING,
            "short-login-deadline": '#!/bin/sh\nterm=$1; limit=$2; shift 2\n[ "$limit" = 600s ] && limit=1s\nexec timeout "$term" "$limit" "$@"\n',
        },
    )
    zendesk = SignInZendesk(run.out)
    stop = threading.Event()
    browser = threading.Thread(target=_browser, args=(run.out, port, stop), daemon=True)
    run.env["FOAMY_ZENDESK_BASE_URL"] = zendesk.base
    run.env["SIGN_IN_KEYRING"] = str(run.base / "bin")
    run.env["SIGN_IN_PORT"] = str(port)
    browser.start()
    try:
        run.run(timeout=120)
        notes = [line for line in run.log.splitlines() if "FOAMY NOTE" in line]
        print(*notes, sep="\n")
        if not run.ok:
            print(run.log)
            return False
        return _verify_clean_run(run)
    finally:
        stop.set()
        browser.join(timeout=5)
        zendesk.close()
        run.cleanup()


if __name__ == "__main__":
    ok_snooze = check_snooze_before_first_fetch()
    ok_reg = check_qml_regressions()
    ok_sign_in = check_sign_in_cancellation()
    if not (ok_snooze and ok_reg and ok_sign_in):
        sys.exit(1)
    print("PASS: lifecycle and state-dir regressions")
