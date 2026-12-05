import QtQuick
import "kit"
import "kit/FoamyPrefs.js" as Prefs
import "Preferences.js" as Schema

// The host replaces a whole entry. Every monitor editing the same entry uses
// this queue, including dropdowns, toggles and the external settings editor.
FoamyPrefsQueue {
  id: queue

  property var hostSettings: ({})
  readonly property var reflected: Prefs.plain(hostSettings)
  property string acceptedEntry: ""
  property var accepted: ({})
  readonly property var outstanding: acceptedEntry === moduleName ? accepted : ({})
  fields: Schema.fields
  settings: Object.assign({}, reflected, outstanding.connection, outstanding.schedule)

  // On reopening after a timeout, show what the host actually reported so
  // the same edit can be submitted again. Cancel still performs no write.
  function editorValue(section, key) {
    const patch = outstanding[section]
    return patch && Object.prototype.hasOwnProperty.call(patch, key) ? reflected[key] : effectiveSettings[key]
  }

  function saveSection(section, changes) {
    // Retry uses the values displayed in this editor, including any field
    // the user kept while correcting a previously unconfirmed connection.
    const expected = {}
    const keys = section === "connection" ? Schema.connectionKeys : Object.keys(outstanding[section] || {})
    for (const key of keys)
      expected[key] = editorValue(section, key)
    Object.assign(expected, changes)
    if (!Schema.saveEditorChanges(queue, expected))
      return false
    const sections = Object.assign({}, outstanding)
    sections[section] = expected
    acceptedEntry = moduleName
    accepted = sections
    reconcile()
    return true
  }

  function reconcile() {
    const sections = Object.assign({}, outstanding)
    let changed = false
    for (const section of Object.keys(sections)) {
      const expected = sections[section]
      if (Object.keys(expected).every(key => reflected[key] === expected[key])) {
        delete sections[section]
        changed = true
      }
    }
    if (changed)
      accepted = sections
  }

  onReflectedChanged: reconcile()
}
