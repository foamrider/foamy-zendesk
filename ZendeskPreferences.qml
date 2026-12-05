import QtQuick
import qs.Commons as Commons
import "kit"
import "kit/FoamyPrefs.js" as Prefs
import "Preferences.js" as Schema

// The shell replaces the whole entry. All monitors write from its public
// bar configuration, even while the panel that owns the queue is catching up.
FoamyPrefsQueue {
  id: queue

  property var panels: []
  readonly property var writer: panels[0] || null
  property var hostSettings: writer ? writer.settings : ({})
  readonly property var reflected: Prefs.plain(hostSettings)
  readonly property var entry: {
    const layout = writer?.bar?.layoutConfig
    if (layout && moduleName) {
      for (const section of Commons.Util.barSections) {
        const entries = layout[section]
        if (!Array.isArray(entries))
          continue
        for (const item of entries) {
          if (item?.id === moduleName)
            return item
        }
      }
    }
    return null
  }
  // Before host injection or after the facade is withdrawn, the panel can
  // still display its copy. Only a located entry can supply a full inline write.
  bar: entry ? writer.bar : null
  fields: Schema.fields
  // The bar publishes its normalized layout on a coalesced callback. Keep an
  // accepted patch across subsequent writes until the snapshot arrives.
  settings: Object.assign({}, entry ?? reflected, outstanding.connection, outstanding.schedule)

  // At most one accepted edit per section awaits delivery to the writer.
  property var outstanding: ({})
  // Publish the checked snapshot itself. A separate readiness binding can
  // still carry the previous value while a new entry is being delivered.
  readonly property var confirmedConnection: entry && !outstanding.connection && matches("connection", entry, reflected) ? entry : null
  signal superseded(string section)

  function editorValue(section, key) {
    const patch = outstanding[section]
    return patch && Object.prototype.hasOwnProperty.call(patch, key) ? reflected[key] : effectiveSettings[key]
  }

  function saveSection(section, changes) {
    // A retry includes the fields the user kept as shown in the reopened editor.
    const expected = {}
    const keys = section === "connection" ? Schema.connectionKeys : Object.keys(outstanding[section] || {})
    for (const key of keys)
      expected[key] = editorValue(section, key)
    Object.assign(expected, changes)
    if (!entry || !Schema.saveEditorChanges(queue, expected))
      return false
    const sections = Object.assign({}, outstanding)
    sections[section] = expected
    outstanding = sections
    reconcile(false)
    return true
  }

  function matches(section, expected, actual) {
    if (section !== "connection")
      return Object.keys(expected).every(key => actual[key] === expected[key])
    // The host can omit empty connection fields, including the default port.
    return Schema.connectionKeys.every(key => (actual[key] === undefined ? "" : actual[key]) === (expected[key] === undefined ? "" : expected[key]))
  }

  function reconcile(published) {
    if (!entry)
      return
    const sections = Object.assign({}, outstanding)
    for (const section of Object.keys(outstanding)) {
      const expected = sections[section]
      if (!matches(section, expected, entry)) {
        // Only a new public snapshot can supersede an accepted write.
        if (!published)
          continue
        superseded(section)
      } else if (!matches(section, expected, reflected))
        continue
      delete sections[section]
    }
    if (Object.keys(sections).length !== Object.keys(outstanding).length)
      outstanding = sections
  }

  onEntryChanged: reconcile(true)
  onReflectedChanged: reconcile(false)
}
