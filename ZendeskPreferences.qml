import QtQuick
import "kit"
import "kit/FoamyPrefs.js" as Prefs
import "Preferences.js" as Schema

// The host replaces a whole entry. Every monitor editing the same entry uses
// this queue, including dropdowns, toggles and the external settings editor.
FoamyPrefsQueue {
  id: queue

  property var panels: []
  readonly property var writer: panels[0] || null
  bar: writer ? writer.bar : null
  property var hostSettings: writer ? writer.settings : ({})
  // Keep the confirmed connection while a surviving monitor still reports
  // an older tuple. Unrelated changes come from the new writer immediately.
  property var handoff: null
  function removePanel(panel) {
    const remaining = panels.filter(other => other !== panel)
    if (writer === panel && remaining.length && !outstanding.connection && !handoff) {
      const tuple = {}
      for (const key of Schema.connectionKeys)
        tuple[key] = reflected[key]
      handoff = tuple
    }
    panels = remaining
    reconcile()
  }
  readonly property var reflected: Prefs.plain(hostSettings)
  property var outstanding: ({})
  fields: Schema.fields
  settings: Object.assign({}, reflected, handoff, outstanding.connection, outstanding.schedule)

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
    outstanding = sections
    reconcile()
    return true
  }

  function reflectsConnection(tuple) {
    // The host may omit an empty text field when it sends the entry back.
    const textValue = value => value === undefined ? "" : value
    return Schema.connectionKeys.every(key => textValue(reflected[key]) === textValue(tuple[key]))
  }

  function reconcile() {
    const sections = Object.assign({}, outstanding)
    let changed = false
    for (const section of Object.keys(sections)) {
      const expected = sections[section]
      if (section === "connection" ? reflectsConnection(expected) : Object.keys(expected).every(key => reflected[key] === expected[key])) {
        if (section === "connection")
          handoff = null
        delete sections[section]
        changed = true
      }
    }
    if (changed)
      outstanding = sections
    if (handoff && reflectsConnection(handoff))
      handoff = null
  }

  onReflectedChanged: reconcile()
}
