import QtQuick
import "kit"
import "Preferences.js" as Schema
import "kit/FoamyPrefs.js" as Prefs
import "kit/FoamyNative.js" as Native

// ZendeskAccount owns this process for every monitor. The panel's queue
// survives closing the popup and provides the current host entry at Save.
QtObject {
  id: editor

  required property bool connectionEditable
  required property int authRevision
  property string section: ""
  readonly property bool busy: section !== ""
  readonly property bool editingConnection: section === "connection"
  property string error: ""
  property FoamyPrefsQueue queue: null
  property string originalEntry: ""
  property int originalAuth: 0
  property var original: ({})
  property var initial: ({})
  property var awaiting: null

  function valid(key, value) {
    return Prefs.valid(Schema.fields, key, value) && (key !== "oauthPort" || Schema.validPort(value))
  }

  function open(which, source) {
    if (busy || !source || source.busy || (which !== "schedule" && (which !== "connection" || !connectionEditable)))
      return
    const keys = which === "connection" ? ["zendeskAddress", "oauthClientId", "oauthPort"] : ["scheduleEnabled", "scheduleOutsideMode"].concat(Schema.dayKeys)
    const raw = {}
    const values = {}
    for (const key of keys) {
      raw[key] = source.effectiveSettings[key]
      // The queue bounds stored values. Keep an out-of-range numeric port
      // visible so clearing it can save the default and re-enable Sign in.
      values[key] = source.value(key)
    }
    original = raw
    initial = values
    originalEntry = source.moduleName
    originalAuth = authRevision
    queue = source
    error = ""
    section = which
    const language = FoamyI18n.language.toLowerCase().split(/[-_]/)[0]
    if (!windowProcess.open(which, values, ["no", "nb", "nn"].includes(language) ? "no" : "en"))
      processFailed()
  }

  function close() {
    reflectionDeadline.stop()
    awaiting = null
    queue = null
    original = ({})
    initial = ({})
    section = ""
  }

  function refuse(message) {
    error = message
    close()
  }

  function processFailed() {
    refuse(FoamyI18n.t("Couldn't open or read the settings editor."))
  }

  function saveFailed() {
    refuse(FoamyI18n.t("Couldn't save the setting."))
  }

  function stale() {
    refuse(FoamyI18n.t("Settings changed while the editor was open. Open it again."))
  }

  function finish(changes) {
    if (!busy)
      return
    const keys = Object.keys(changes)
    if (keys.some(key => !Object.prototype.hasOwnProperty.call(initial, key) || !valid(key, changes[key]) || changes[key] === initial[key])) {
      processFailed()
      return
    }
    if (keys.length === 0) {
      close()
      return
    }
    if (!queue || queue.moduleName !== originalEntry || (editingConnection && (!connectionEditable || originalAuth !== authRevision)) || keys.some(key => queue.effectiveSettings[key] !== original[key])) {
      stale()
      return
    }
    if (queue.busy || !queue.moduleName || !Prefs.canSaveInline(queue.bar)) {
      saveFailed()
      return
    }

    try {
      if (!Schema.saveEditorChanges(queue, changes)) {
        saveFailed()
        return
      }
    } catch (e) {
      saveFailed()
      return
    }
    awaiting = changes
    reflectionDeadline.start()
    checkReflection()
  }

  function checkReflection() {
    if (awaiting !== null && queue && Object.keys(awaiting).every(key => queue.storedSettings[key] === awaiting[key]))
      close()
  }

  property Connections reflected: Connections {
    target: editor.queue
    function onStoredSettingsChanged() {
      editor.checkReflection()
    }
  }
  // Keep Sign in disabled until the initiating panel sees the complete
  // connection. A host that accepted but never reflected the update failed.
  property Timer reflectionDeadline: Timer {
    interval: editor.queue ? editor.queue.reflectTimeoutMs : 10000
    onTriggered: editor.saveFailed()
  }

  property FoamyExternalEditor windowProcess: FoamyExternalEditor {
    scriptPath: Native.localPath(Qt.resolvedUrl("bin/settings-editor.py"))
    onFinished: changes => editor.finish(changes)
    onFailed: editor.processFailed()
  }
}
