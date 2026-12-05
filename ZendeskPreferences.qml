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
  // Only protect a connection this queue wrote, and only on panels that
  // still report the old or partially updated values from that write.
  property var deliveries: []
  property var handoffDelivery: null
  readonly property var handoff: handoffDelivery?.expected ?? null
  function removePanel(panel) {
    const remaining = panels.filter(other => other !== panel)
    if (writer === panel)
      handoffDelivery = deliveries.find(d => d.panel === remaining[0]) ?? null
    deliveries = deliveries.filter(d => d.panel !== panel)
    panels = remaining
    reconcile()
  }

  function observe(panel) {
    if (!deliveries.length)
      return
    const values = panel.settings || {}
    const delivery = deliveries.find(d => d.panel === panel)
    if (panel === writer && !delivery && !reflectsConnection(deliveries[0].expected, values)) {
      // The writer has already confirmed our save and now reports another connection.
      deliveries = []
    } else if (delivery && !stillWaiting(delivery, values)) {
      deliveries = deliveries.filter(d => d !== delivery)
    }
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
    const recipients = section === "connection" ? panels.map(panel => ({
          panel: panel,
          previous: connectionValues(panel.settings || {}),
          expected: expected
        })) : []
    if (!Schema.saveEditorChanges(queue, expected))
      return false
    if (section === "connection")
      deliveries = recipients.filter(d => panels.includes(d.panel) && stillWaiting(d, d.panel.settings || {}))
    const sections = Object.assign({}, outstanding)
    sections[section] = expected
    outstanding = sections
    reconcile()
    return true
  }

  function connectionValues(settings) {
    const tuple = {}
    for (const key of Schema.connectionKeys)
      tuple[key] = settings[key]
    return tuple
  }

  function field(value) {
    return value === undefined ? "" : value
  }

  function stillWaiting(delivery, values) {
    if (reflectsConnection(delivery.expected, values))
      return false
    return Schema.connectionKeys.every(key => {
      const value = field(values[key])
      return value === field(delivery.previous[key]) || value === field(delivery.expected[key])
    })
  }

  function reflectsConnection(tuple, values) {
    // The host may omit an empty text field when it sends the entry back.
    return Schema.connectionKeys.every(key => field(values[key]) === field(tuple[key]))
  }

  function reconcile() {
    const sections = Object.assign({}, outstanding)
    let changed = false
    for (const section of Object.keys(sections)) {
      const expected = sections[section]
      if (section === "connection" ? reflectsConnection(expected, reflected) : Object.keys(expected).every(key => reflected[key] === expected[key])) {
        delete sections[section]
        changed = true
      }
    }
    if (changed)
      outstanding = sections
    if (handoffDelivery && handoffDelivery.panel === writer && !stillWaiting(handoffDelivery, reflected))
      handoffDelivery = null
  }

  onReflectedChanged: reconcile()
}
