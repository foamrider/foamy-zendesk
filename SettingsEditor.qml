import QtQuick
import "kit"
import "Preferences.js" as Schema
import "kit/FoamyPrefs.js" as Prefs
import "kit/FoamyNative.js" as Native

// ZendeskAccount owns this process and the shared settings queue across monitors.
QtObject {
  id: editor

  required property bool connectionEditable
  required property int authRevision
  property string section: ""
  readonly property bool busy: section !== ""
  readonly property bool editingConnection: section === "connection"
  property string failure: ""
  // A timeout releases the window. Keep its error visible through Cancel
  // or an unrelated edit until the host confirms what was accepted.
  readonly property string error: failure || (!busy && queue && (queue.outstanding.connection || queue.outstanding.schedule) ? FoamyI18n.t("Couldn't save the setting.") : "")
  property ZendeskPreferences queue: null
  property string originalEntry: ""
  property int originalAuth: 0
  property var original: ({})
  property var initial: ({})
  property bool awaiting: false

  function valid(key, value) {
    return Prefs.valid(Schema.fields, key, value) && (key !== "oauthPort" || Schema.validPort(value))
  }

  function open(which, source) {
    if (busy || !source || source.busy || (which !== "schedule" && (which !== "connection" || !connectionEditable)))
      return false
    const keys = which === "connection" ? Schema.connectionKeys : ["scheduleEnabled", "scheduleOutsideMode"].concat(Schema.dayKeys)
    const raw = {}
    const values = {}
    for (const key of keys) {
      raw[key] = source.editorValue(which, key)
      values[key] = key === "oauthPort" ? Schema.editorPort(raw[key]) : Prefs.value(Schema.fields, raw, key)
    }
    original = raw
    initial = values
    originalEntry = source.moduleName
    originalAuth = authRevision
    queue = source
    failure = ""
    section = which
    const language = FoamyI18n.language.toLowerCase().split(/[-_]/)[0]
    if (!windowProcess.open(which, values, ["no", "nb", "nn"].includes(language) ? "no" : "en")) {
      processFailed()
      return false
    }
    return true
  }

  function close() {
    reflectionDeadline.stop()
    awaiting = false
    original = ({})
    initial = ({})
    section = ""
  }

  function refuse(message) {
    failure = message
    close()
  }

  function processFailed() {
    refuse(FoamyI18n.t("Couldn't open or read the settings editor."))
  }

  function saveFailed() {
    refuse(queue && queue.outstanding[section] ? "" : FoamyI18n.t("Couldn't save the setting."))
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
    if (!queue) {
      stale()
      return
    }
    queue.afterPublication("editor", ok => {
      if (ok)
        submit(changes)
      else
        refuse(FoamyI18n.t("Couldn't save the setting."))
    })
  }

  function submit(changes) {
    const replaced = Object.keys(changes).concat(Object.keys(queue ? queue.outstanding[section] || {} : {}))
    if (!queue || queue.moduleName !== originalEntry || (editingConnection && (!connectionEditable || originalAuth !== authRevision)) || replaced.some(key => queue.editorValue(section, key) !== original[key])) {
      stale()
      return
    }
    if (queue.busy || !queue.moduleName || !Prefs.canSaveInline(queue.bar)) {
      saveFailed()
      return
    }

    try {
      if (!queue.saveSection(section, changes)) {
        saveFailed()
        return
      }
    } catch (e) {
      saveFailed()
      return
    }
    awaiting = true
    reflectionDeadline.start()
    checkReflection()
  }

  function checkReflection() {
    if (awaiting && queue && !queue.outstanding[section])
      close()
  }

  property Connections reflected: Connections {
    target: editor.queue
    function onSuperseded(section: string) {
      if (editor.awaiting && section === editor.section)
        editor.stale()
    }
    function onOutstandingChanged() {
      editor.checkReflection()
    }
  }
  // Release the window on timeout. The queue keeps accepted changes until
  // the host reflects them, including the tuple required for sign-in.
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
