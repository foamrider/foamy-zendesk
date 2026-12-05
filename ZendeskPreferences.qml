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
  readonly property var entry: layoutEntry(writer?.bar?.layoutConfig)
  function layoutEntry(layout) {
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
  // A draining kit queue may still use its per-key CLI fallback. Only a
  // published entry can supply its full-entry inline write.
  bar: entry && !publicationPending ? writer.bar : null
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

  // Only a settings delivery to the current writer can open this window.
  // Electing a lagging panel is not a delivery. Its copy never becomes the
  // base of a write, even if it disagrees with a newly published layout.
  property var beforePublication: null
  readonly property bool publicationPending: beforePublication !== null
  property Connections delivery: Connections {
    target: queue.writer
    function onSettingsChanged() {
      const delivered = Prefs.plain(queue.writer.settings)
      if (queue.entry && !queue.sameEntry(delivered)) {
        if (!queue.beforePublication)
          queue.beforePublication = {
            writer: queue.writer,
            entry: queue.entry
          }
      } else if (queue.entry && queue.beforePublication?.writer === queue.writer) {
        // An external write can restore the already published entry before
        // the coalesced layout update. The writer has now confirmed that entry.
        queue.finishDelivery()
        queue.reconcile(true)
      }
    }
  }
  property Connections publication: Connections {
    target: queue.writer?.bar ?? null
    function onLayoutConfigChanged() {
      if (!queue.publicationPending)
        return
      const next = queue.layoutEntry(queue.writer.bar.layoutConfig)
      if (!next || Prefs.equal(next, queue.beforePublication.entry))
        return
      queue.finishDelivery()
    }
  }

  function finishDelivery() {
    // Only an unfinished CLI write can still land after this delivery.
    pending = current ? {
      [current.key]: current.value
    } : ({})
    beforePublication = null
  }

  function sameEntry(delivered) {
    if (!matches("connection", entry, delivered))
      return false
    // Connection defaults may be empty or omitted on either side.
    const comparable = Object.assign({
      id: moduleName
    }, delivered)
    for (const key of Schema.connectionKeys)
      comparable[key] = entry[key]
    return Prefs.equal(entry, comparable)
  }

  // Coalesce ordinary picks by schema key, plus the one open editor. Keep
  // deltas until the public layout and its dependent bindings have settled.
  property var deferred: ({})
  function afterPublication(key, action) {
    if (!publicationPending && !publicationDeadline.running)
      return action(true)
    deferred = Object.assign({}, deferred, {
      [key]: action
    })
    if (!publicationDeadline.running)
      publicationDeadline.start()
    return true
  }

  function finishPublication(ok) {
    if (ok && publicationPending)
      return
    const actions = deferred
    deferred = ({})
    publicationDeadline.stop()
    for (const key of Object.keys(actions)) {
      if (ok && entry)
        afterPublication(key, actions[key])
      else
        actions[key](false)
    }
  }

  onPublicationPendingChanged: if (!publicationPending && publicationDeadline.running)
    Qt.callLater(finishPublication, true)
  property Timer publicationDeadline: Timer {
    interval: queue.reflectTimeoutMs
    onTriggered: queue.finishPublication(false)
  }

  function saveSetting(key, value) {
    if (!publicationPending && !publicationDeadline.running || !Prefs.valid(fields, key, value))
      return save(key, value)
    return afterPublication(key, ok => {
      if (ok)
        return save(key, value)
      error = "Couldn't save the setting."
      lastFailed = {
        key: key,
        value: value
      }
      failed(key, value, error)
      return false
    })
  }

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
        // The host must publish the replacement or confirm its return to the published value.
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
