pragma Singleton
import QtQuick
import Quickshell.Io
import "kit"
import "kit/FoamyNative.js" as FoamyNative
import "kit/FoamyPrefs.js" as Prefs
import "Preferences.js" as Schema

// The Zendesk sign-in, shared by every bar instance. foamy-zendesk-helper
// does the OAuth work (PKCE, public client) and keeps the tokens in the
// keyring; QML only ever sees the outcome: who is signed in, or why not.
QtObject {
  id: account

  readonly property string pluginDir: FoamyNative.localPath(Qt.resolvedUrl("."))
  readonly property string helper: "foamy-zendesk-helper"
  property string timeoutCommand: "timeout"

  // The connection confirmed by the host.
  property string address: ""
  property string clientId: ""
  property int port: 0
  readonly property bool configured: address !== "" && clientId !== "" && port >= 1024 && port <= 65535

  // not_configured, checking, signed_out, waiting (for the browser),
  // signed_in, expired, error, unavailable (no helper for this CPU).
  property string state: "not_configured"
  property var user: null
  // false while Zendesk can't be reached: the user shown is the saved one.
  property bool verified: false
  property string error: ""
  // Each helper run stays in flight from launch until its single settlement
  // (onExited, or onRunningChanged when the process fails to start without
  // exited), including the moment between running -> false and onExited.
  property bool statusInFlight: false
  property int statusSignOuts: 0
  property int statusConfiguration: 0
  // The sign-in, one owner for its progress:
  // - idle;
  // - queued: asked for while statusProcess or logoutProcess still runs;
  // - waiting: loginProcess runs, the browser is open;
  // - cancelling: the helper was asked to stop (Cancel, sign-out, another
  //   connection). It stops only while it still waits for the browser;
  // - finishing: the helper accepted the browser's answer and is saving the
  //   sign-in, which Cancel no longer stops;
  // - reconciling: loginProcess ended without its final reply, and an
  //   auth-status run reads the keyring: a helper stopped after its save
  //   leaves a sign-in nobody reported.
  // Only the helper's final reply, or the keyring after a lost reply,
  // settles a sign-in.
  property string signInPhase: "idle"
  readonly property bool loginInFlight: signInPhase === "waiting" || signInPhase === "cancelling" || signInPhase === "finishing"
  readonly property bool signInPending: signInPhase === "queued"
  readonly property bool signInFinishing: signInPhase === "finishing"
  // Whether Cancel still has something to stop.
  readonly property bool cancelOffered: signInPhase === "waiting" || signInPhase === "queued" || (signInPhase === "idle" && state === "waiting")
  // How the sign-in being reconciled ended: asked to stop, and its exit code.
  property bool reconcileCancelled: false
  property int reconcileCode: 0
  property string beforeLoginState: "signed_out"
  property string beforeLoginError: ""
  property string loginLastLine: ""
  property int loginConfiguration: 0
  property int loginSignOuts: 0
  property bool logoutInFlight: false
  property bool logoutWasSignedIn: false
  property int logoutConfiguration: 0
  readonly property bool busy: statusProcess.running || statusInFlight || loginProcess.running || loginInFlight || logoutProcess.running || logoutInFlight || signInPending
  readonly property bool signedIn: state === "signed_in"
  property bool checkAgain: false
  // Bumped by sign-out: a check that started before it answers for a sign-in
  // that is gone.
  property int signOuts: 0
  // Bumped by configure(): a helper started before it (a check, a sign-in
  // being stopped, a sign-out) answers for another address or client.
  property int configurations: 0
  // The helper's argv (after the timeout); tests replace it.
  property var helperCommand: function (args) {
    return FoamyNative.command(account.pluginDir, account.helper, args)
  }

  // Recheck the connection editor even if authentication changed and changed back.
  property int stateChanges: 0
  onStateChanged: stateChanges++
  readonly property var settingsLeader: FoamyShared.leader("zendesk")
  // An entry owns its write queue until its last panel leaves. A later entry
  // with the same name receives a new queue, including a new editor identity.
  property var entryQueues: []
  property Component queueComponent: Component {
    ZendeskPreferences {}
  }
  function joinEntry(panel) {
    let queue = entryQueues.find(item => item.moduleName === panel.moduleName)
    if (!queue) {
      queue = queueComponent.createObject(account, {
        moduleName: panel.moduleName
      })
      entryQueues = entryQueues.concat([queue])
    }
    queue.panels = queue.panels.concat([panel])
    return queue
  }
  function leaveEntry(queue, panel) {
    queue.panels = queue.panels.filter(other => other !== panel)
    if (!queue.panels.length) {
      queue.finishPublication(false)
      if (editor.queue === queue) {
        if (editor.awaiting)
          editor.stale()
        editor.queue = null
      }
      entryQueues = entryQueues.filter(item => item !== queue)
      queue.moduleName = ""
      queue.destroy()
    }
  }

  readonly property ZendeskPreferences preferences: settingsLeader ? settingsLeader.entryPreferences : null
  readonly property var connection: {
    const raw = preferences ? preferences.confirmedConnection : ({})
    if (!raw)
      return null
    return {
      address: Prefs.value(Schema.fields, raw, "zendeskAddress"),
      clientId: Prefs.value(Schema.fields, raw, "oauthClientId"),
      port: Schema.redirectPort(raw.oauthPort)
    }
  }
  onConnectionChanged: if (connection)
    configure(connection)
  readonly property bool signInBlocked: (editor.editingConnection && editor.queue !== null) || !!(preferences && !preferences.confirmedConnection)
  readonly property SettingsEditor editor: SettingsEditor {
    connectionEditable: !account.signedIn && account.state !== "waiting" && !account.busy
    authRevision: account.stateChanges + account.configurations + account.signOuts
  }

  function configure(next) {
    if (next.address === address && next.clientId === clientId && next.port === port)
      return
    configurations++
    if (signInPending)
      signInPhase = "idle"
    stopLogin()
    state = "not_configured"
    verified = false
    user = null
    address = next.address
    clientId = next.clientId
    port = next.port
    error = ""
    Qt.callLater(check)
  }

  function args(command, extra) {
    return [command, "--address", address, "--client-id", clientId].concat(extra || [])
  }
  function commandLine(command, extra, limit) {
    return [timeoutCommand, "--kill-after=2s", limit].concat(helperCommand(args(command, extra)))
  }

  function check() {
    if (!configured) {
      if (signInPending)
        signInPhase = "idle"
      state = "not_configured"
      user = null
      error = ""
      return
    }
    if (state === "unavailable" || loginInFlight || loginProcess.running || signInPending || logoutInFlight || logoutProcess.running)
      return
    if (statusInFlight || statusProcess.running) {
      checkAgain = true
      return
    }
    if (!signedIn)
      state = "checking"
    startStatus(false)
  }
  function startStatus(reconciles) {
    statusSignOuts = signOuts
    statusConfiguration = configurations
    if (reconciles)
      signInPhase = "reconciling"
    statusInFlight = true
    // Up to a minute for a keyring unlock prompt, then the Zendesk requests.
    statusProcess.command = commandLine("auth-status", [], "120s")
    statusProcess.running = true
  }
  function startLogin() {
    loginLastLine = ""
    loginConfiguration = configurations
    loginSignOuts = signOuts
    signInPhase = "waiting"
    // The helper waits up to five minutes for the browser, then for the
    // token lock (15 s), the keyring (up to three calls of 60 s) and Zendesk
    // (up to three requests of 20 s): about 560 s in all. Stopped after the
    // code exchange, it would leave a new sign-in valid at Zendesk that
    // nobody holds, so the limit is above that.
    loginProcess.command = commandLine("auth-login", ["--port", String(port)], "600s")
    loginProcess.running = true
  }
  function signIn() {
    // Not while an earlier sign-in is stopping, finishing or reconciled:
    // its outcome is not known yet.
    if (signInBlocked || !configured || (signedIn && !logoutInFlight && !logoutProcess.running) || signInPhase !== "idle" || loginProcess.running || state === "unavailable")
      return
    // The host can reflect the new connection before its deferred status check.
    if (state === "not_configured")
      check()
    beforeLoginState = state
    beforeLoginError = error
    error = ""
    state = "waiting"
    checkAgain = false
    if (statusInFlight || statusProcess.running || logoutInFlight || logoutProcess.running) {
      signInPhase = "queued"
      return
    }
    startLogin()
  }
  function cancelSignIn() {
    if (signInPhase === "waiting") {
      // The helper decides whether it still can stop: the state stays
      // waiting until its reply says how the sign-in ended.
      stopLogin()
      return
    }
    // Stopping, finishing or reconciled already: that settles it.
    if (signInPhase !== "idle" && signInPhase !== "queued")
      return
    signInPhase = "idle"
    if (state === "waiting") {
      state = beforeLoginState
      error = beforeLoginError
    }
  }
  // Asks a sign-in that waits for the browser to stop. Before the helper
  // accepted the browser's answer it stops and answers CANCELLED; after, it
  // finishes saving the sign-in and answers that (a sign-in stopped then
  // would stay valid at Zendesk with nobody holding it). The normal process
  // deadline still applies when the helper or its output stops responding.
  function stopLogin() {
    if (signInPhase !== "waiting")
      return
    signInPhase = "cancelling"
    loginProcess.write("cancel\n")
  }
  // The helper accepted the browser's answer: Cancel no longer stops it.
  function loginAccepted() {
    if (signInPhase !== "waiting" && signInPhase !== "cancelling")
      return
    signInPhase = "finishing"
  }
  function signOut() {
    if (!configured || logoutInFlight || logoutProcess.running)
      return
    if (signInPending)
      signInPhase = "idle"
    // Capture the requested connection even if configure() runs while this
    // panel waits for its login to finish or acknowledge cancellation.
    stopLogin()
    signOuts++
    logoutWasSignedIn = signedIn
    logoutConfiguration = configurations
    logoutInFlight = true
    // Up to 30 seconds for a token refresh in flight to finish first.
    logoutProcess.command = commandLine("auth-logout", [], "120s")
    if (!loginInFlight)
      logoutProcess.running = true
  }

  // A helper `error`, translated: a catalog key, then the values for its
  // %1, %2… after U+001F separators.
  function helperText(message) {
    let parts = String(message || "").split("\u001f")
    return FoamyI18n.t(parts[0], parts.slice(1))
  }

  // A helper's final reply (its last line), or null.
  function lastReply(text) {
    try {
      return JSON.parse(String(text || "").trim().split("\n").pop())
    } catch (e) {
      return null
    }
  }

  // Apply one helper reply. A queued sign-in needs a successful sign-out.
  function apply(text, code, keepSignedIn) {
    if (FoamyNative.unavailable(code)) {
      user = null
      verified = false
      state = "unavailable"
      error = FoamyI18n.t(FoamyNative.UNAVAILABLE_TEXT)
      return false
    }
    let reply = lastReply(text)
    // A logout receipt can confirm only that the credential is gone.
    let states = keepSignedIn === undefined ? ["signed_out", "expired", "signed_in"] : ["signed_out"]
    if (!reply || (reply.ok === true && !states.includes(reply.state))) {
      state = signedIn || keepSignedIn ? "signed_in" : "error"
      if (!signedIn) {
        user = null
        verified = false
      }
      error = code === 124 ? FoamyI18n.t("Zendesk didn't answer in time.") : FoamyI18n.t("The Zendesk helper failed.")
      return false
    }
    if (reply.ok === true) {
      state = reply.state
      user = reply.user || null
      verified = reply.verified === true
      error = reply.error ? helperText(reply.error) : ""
      return true
    }
    error = reply.error ? helperText(reply.error) : FoamyI18n.t("The Zendesk helper failed.")
    // A failed logout keeps a known sign-in available for retry. When
    // ownership was unknown, only a successful logout can confirm sign-out.
    if (keepSignedIn === true)
      state = "signed_in"
    else if (keepSignedIn === false)
      state = "error"
    else if (reply.code === "ACCESS_DENIED" || reply.code === "TIMEOUT" || reply.code === "PORT_IN_USE" || reply.code === "BUSY" || reply.code === "LOCK_UNAVAILABLE")
      state = state === "waiting" ? beforeLoginState : (signedIn ? "signed_in" : "signed_out")
    else if (reply.code === "KEYRING_LOCKED" && (signedIn || user))
      state = "signed_in"
    else
      state = "error"
    if (!signedIn) {
      user = null
      verified = false
    }
    return false
  }

  function advanceAccount() {
    if (statusInFlight || loginInFlight || logoutInFlight)
      return
    if (signInPending) {
      signInPhase = "idle"
      if (signInBlocked) {
        state = beforeLoginState
        error = beforeLoginError
      } else if (configured && state !== "unavailable") {
        if (beforeLoginState === "not_configured") {
          // The previous account's process settled before this account could be checked.
          state = "not_configured"
          signIn()
          return
        }
        startLogin()
        return
      }
    }
    if (checkAgain) {
      checkAgain = false
      Qt.callLater(check)
    }
  }

  function finishStatus(code, text) {
    if (!statusInFlight)
      return
    statusInFlight = false
    let reconciles = signInPhase === "reconciling"
    if (reconciles)
      signInPhase = "idle"
    // From before configure(): the check it asked for follows.
    if (statusConfiguration !== configurations) {
      if (!signInPending)
        checkAgain = true
    } else if (FoamyNative.unavailable(code)) {
      if (signInPending)
        signInPhase = "idle"
      apply("", code)
    } else if (statusSignOuts === signOuts && reconciles) {
      settleReconciled(code, text)
    } else if (statusSignOuts === signOuts) {
      if (signInPending)
        state = beforeLoginState
      if (apply(text, code) && signedIn && signInPending)
        signInPhase = "idle"
      if (signInPending) {
        // Cancellation restores the result of the check that login waited for.
        beforeLoginState = state
        beforeLoginError = error
        state = "waiting"
        error = ""
      }
    }
    advanceAccount()
  }

  // A confirmed empty keyring preserves the login error or prior state.
  // Otherwise show what the check found, including an unreadable keyring.
  function settleReconciled(code, text) {
    let reply = lastReply(text)
    if (!reply || reply.ok !== true || reply.state !== "signed_out")
      apply(text, code)
    else if (reconcileCancelled) {
      state = beforeLoginState
      error = beforeLoginError
    } else
      apply("", reconcileCode)
  }

  // Native login reports a verified profile only after the keyring write succeeds.
  function loginReceipt(text) {
    let reply = lastReply(text)
    if (!reply || reply.ok === false)
      return reply
    if (reply.ok !== true || reply.state !== "signed_in" || reply.verified !== true || reply.error !== undefined)
      return null
    let profile = reply.user
    if (!profile || typeof profile.name !== "string" || typeof profile.email !== "string")
      return null
    return reply
  }

  function finishLogin(code) {
    if (!loginInFlight)
      return
    let last = loginLastLine
    let reply = loginReceipt(last)
    // Asked to stop, and it never reported the browser's answer.
    let cancelled = signInPhase === "cancelling"
    signInPhase = "idle"
    // Asked to stop by configure(): whatever it brings is for the old address
    // or client, and the check configure() asked for waited for this exit.
    if (loginConfiguration !== configurations) {
      if (!signInPending)
        checkAgain = true
    } else if (loginSignOuts === signOuts) {
      // The final reply owns the result, also when it crossed Cancel.
      // Without one (stopped, timed out, crashed) the helper may have stored
      // the new sign-in before it could answer: the keyring says.
      if (reply && reply.ok === false && reply.code === "CANCELLED") {
        state = beforeLoginState
        error = beforeLoginError
        user = null
        verified = false
      } else if (reply || FoamyNative.unavailable(code))
        apply(last, code)
      else {
        reconcileCancelled = cancelled
        reconcileCode = code
        user = null
        verified = false
        state = "checking"
        error = ""
        startStatus(true)
      }
    }
    if (logoutInFlight && !logoutProcess.running) {
      if (loginConfiguration === logoutConfiguration && reply && reply.ok && reply.state === "signed_in")
        logoutWasSignedIn = true
      logoutProcess.running = true
    }
    advanceAccount()
  }

  function finishLogout(code, text) {
    if (!logoutInFlight)
      return
    logoutInFlight = false
    // As for a sign-in: the new address or client gets its own check.
    if (logoutConfiguration !== configurations) {
      if (!signInPending)
        checkAgain = true
    } else {
      // A queued login can start only after the old credential is gone.
      if (!apply(text, code, logoutWasSignedIn) && signInPending)
        signInPhase = "idle"
      else if (signInPending) {
        beforeLoginState = state
        beforeLoginError = error
        state = "waiting"
      }
    }
    advanceAccount()
  }

  property Process statusProcess: Process {
    stdout: StdioCollector {
      id: statusOutput
      waitForEnd: true
    }
    onExited: function (code) {
      account.finishStatus(code, statusOutput.text)
    }
    onRunningChanged: if (!running && account.statusInFlight)
      account.finishStatus(-1, "")
  }

  property Process loginProcess: Process {
    // Carries the cancel request (stopLogin()).
    stdinEnabled: true
    stdout: SplitParser {
      onRead: function (line) {
        let message = null
        try {
          message = JSON.parse(line)
        } catch (e) {
          return
        }
        if (!message || typeof message !== "object")
          return
        // Only a final reply settles the sign-in; other lines are ignored.
        if (typeof message.ok === "boolean")
          account.loginLastLine = line
        else if (message.event === "accepted")
          account.loginAccepted()
        else if (message.event === "authorize" && typeof message.url === "string" && /^https?:\/\//.test(message.url)) {
          // The helper is listening: hand the authorize URL to the browser
          // (not one for an address or client configure() replaced, nor
          // one for a sign-in already asked to stop).
          if (account.loginConfiguration === account.configurations && account.signInPhase === "waiting")
            Qt.openUrlExternally(message.url)
        }
      }
    }
    onExited: function (code) {
      account.finishLogin(code)
    }
    onRunningChanged: if (!running && account.loginInFlight)
      account.finishLogin(-1)
  }
  property Process logoutProcess: Process {
    stdout: StdioCollector {
      id: logoutOutput
      waitForEnd: true
    }
    onExited: function (code) {
      account.finishLogout(code, logoutOutput.text)
    }
    onRunningChanged: if (!running && account.logoutInFlight)
      account.finishLogout(-1, "")
  }
}
