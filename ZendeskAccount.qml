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
  property bool loginInFlight: false
  property bool loginCancelled: false
  property string beforeLoginState: "signed_out"
  property string beforeLoginError: ""
  property string loginLastLine: ""
  property int loginConfiguration: 0
  property int loginSignOuts: 0
  property bool logoutInFlight: false
  property bool logoutWasSignedIn: false
  property int logoutConfiguration: 0
  // Sign-in asked for while statusProcess or logoutProcess is still running.
  property bool signInPending: false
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
    queue.removePanel(panel)
    if (!queue.panels.length) {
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
    if (preferences && (preferences.outstanding.connection || preferences.handoff))
      return null
    const raw = preferences ? preferences.reflected : ({})
    return {
      address: Prefs.value(Schema.fields, raw, "zendeskAddress"),
      clientId: Prefs.value(Schema.fields, raw, "oauthClientId"),
      port: Schema.redirectPort(raw.oauthPort)
    }
  }
  onConnectionChanged: if (connection)
    configure(connection)
  readonly property bool signInBlocked: (editor.editingConnection && editor.queue !== null) || !!(preferences && (preferences.outstanding.connection || preferences.handoff))
  readonly property SettingsEditor editor: SettingsEditor {
    connectionEditable: !account.signedIn && account.state !== "waiting" && !account.busy
    authRevision: account.stateChanges + account.configurations + account.signOuts
  }

  function configure(next) {
    if (next.address === address && next.clientId === clientId && next.port === port)
      return
    configurations++
    signInPending = false
    if (loginProcess.running)
      loginProcess.running = false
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
  function start(process, command, extra, limit) {
    process.command = [timeoutCommand, "--kill-after=2s", limit].concat(helperCommand(args(command, extra)))
    process.running = true
  }

  function check() {
    if (!configured) {
      signInPending = false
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
    statusSignOuts = signOuts
    statusConfiguration = configurations
    statusInFlight = true
    // Up to a minute for a keyring unlock prompt, then the Zendesk requests.
    start(statusProcess, "auth-status", [], "120s")
  }
  function startLogin() {
    loginCancelled = false
    loginLastLine = ""
    loginConfiguration = configurations
    loginSignOuts = signOuts
    loginInFlight = true
    // The helper waits up to five minutes for the browser, then for the
    // token lock (15 s), the keyring (up to three calls of 60 s) and Zendesk
    // (up to three requests of 20 s): about 560 s in all. Stopped after the
    // code exchange, it would leave a new sign-in valid at Zendesk that
    // nobody holds, so the limit is above that.
    start(loginProcess, "auth-login", ["--port", String(port)], "600s")
  }
  function signIn() {
    if (signInBlocked || !configured || (signedIn && !logoutInFlight && !logoutProcess.running) || loginInFlight || loginProcess.running || signInPending || state === "unavailable")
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
      signInPending = true
      return
    }
    startLogin()
  }
  function cancelSignIn() {
    signInPending = false
    if (loginInFlight) {
      loginCancelled = true
      loginProcess.running = false
      return
    }
    if (state === "waiting") {
      state = beforeLoginState
      error = beforeLoginError
    }
  }
  function signOut() {
    if (!configured || logoutInFlight || logoutProcess.running)
      return
    signInPending = false
    if (loginProcess.running)
      loginProcess.running = false
    signOuts++
    logoutWasSignedIn = signedIn
    logoutConfiguration = configurations
    logoutInFlight = true
    // Up to 30 seconds for a token refresh in flight to finish first.
    start(logoutProcess, "auth-logout", [], "120s")
  }

  // A helper `error`, translated: a catalog key, then the values for its
  // %1, %2… after U+001F separators.
  function helperText(message) {
    let parts = String(message || "").split("\u001f")
    return FoamyI18n.t(parts[0], parts.slice(1))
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
    let reply = null
    try {
      reply = JSON.parse(text.trim().split("\n").pop())
    } catch (e) {}
    if (!reply) {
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
    // A failed sign-in, or a sign-out that didn't finish (BUSY, LOCK_UNAVAILABLE:
    // the keyring is cleared but it can't promise nothing is stored again), leaves
    // the previous state, so Sign out stays there to try again. A locked keyring
    // (KEYRING_LOCKED) still holds the sign-in, so it is never shown as signed
    // out: signed in stays signed in (also before the user's name was fetched),
    // and a first check is an error that says why. Anything else is an error state.
    if (keepSignedIn)
      state = "signed_in"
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
      signInPending = false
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
    // From before configure(): the check it asked for follows.
    if (statusConfiguration !== configurations) {
      if (!signInPending)
        checkAgain = true
    } else if (FoamyNative.unavailable(code)) {
      signInPending = false
      apply("", code)
    } else if (statusSignOuts === signOuts) {
      if (signInPending)
        state = beforeLoginState
      if (apply(text, code) && signedIn)
        signInPending = false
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

  function finishLogin(code) {
    if (!loginInFlight)
      return
    let last = loginLastLine
    loginInFlight = false
    // Stopped by configure(): whatever it brings is for the old address or
    // client, and the check configure() asked for waited for this exit.
    if (loginConfiguration !== configurations) {
      if (!signInPending)
        checkAgain = true
    } else if (loginSignOuts === signOuts) {
      // A final reply still owns the result if it raced with cancellation.
      if (last === "" && loginCancelled) {
        state = beforeLoginState
        error = beforeLoginError
      } else
        apply(last, code)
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
      if (!apply(text, code, logoutWasSignedIn))
        signInPending = false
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
    stdout: SplitParser {
      onRead: function (line) {
        let message = null
        try {
          message = JSON.parse(line)
        } catch (e) {}
        // The helper is listening: hand the authorize URL to the browser
        // (not one for an address or client configure() replaced).
        if (message && message.event === "authorize" && /^https?:\/\//.test(message.url)) {
          if (account.loginConfiguration === account.configurations)
            Qt.openUrlExternally(message.url)
        } else
          account.loginLastLine = line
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
