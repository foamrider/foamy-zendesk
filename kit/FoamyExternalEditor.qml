// foamy-kit 0.19.0 401ff74f7ac9ac052f3595fbf65df12e61717c8d87a14daea8f74a7ab10ec455 — do not edit; change foamy-kit and run sync
import QtQuick
import Quickshell.Io

// Launch a plugin-owned Python entry that uses foamy_editor.py. The caller
// supplies a fixed installed path and public scalar settings for one form.
// It validates the returned changes against its schema and current state
// before saving. An empty change set covers Cancel and an unchanged Save.
QtObject {
  id: root

  required property string scriptPath
  readonly property bool busy: request !== ""
  signal finished(var changes)
  signal failed

  property string request: ""
  property int generation: 0

  function scalar(value) {
    return typeof value === "string" || typeof value === "boolean" || (typeof value === "number" && Number.isFinite(value))
  }

  function open(section, values, language) {
    if (busy || !scriptPath.startsWith("/") || typeof section !== "string" || !section.length || section.length > 64 || typeof language !== "string" || language.length > 32 || !values || typeof values !== "object" || Array.isArray(values))
      return false
    let remaining = 4096
    for (const key in values) {
      const value = values[key]
      if (!scalar(value))
        return false
      remaining -= key.length + (typeof value === "string" ? value.length : 1) + 4
      if (remaining < 0)
        return false
    }
    // Use ASCII JSON on the pipe so a split UTF-8 sequence can never corrupt
    // a field and the wire budget measures bytes.
    const line = JSON.stringify({
      section: section,
      values: values,
      language: language
    }).replace(/[^\x00-\x7f]/g, c => "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0")) + "\n"
    if (line.length > 4096)
      return false
    ++generation
    request = line
    output.clear()
    child.running = true
    return true
  }

  function complete(ok) {
    if (!busy)
      return
    const text = output.text
    let changes = null
    if (ok && !output.truncated && !/[^\x00-\x7f]/.test(text)) {
      try {
        const reply = text === "" ? ({}) : JSON.parse(text)
        // Duplicate names are ambiguous after parsing. Only one flat map
        // of scalar changes is part of the editor protocol.
        if (reply && typeof reply === "object" && !Array.isArray(reply)) {
          const keys = Object.keys(reply)
          const count = text.replace(/"(?:\\.|[^"\\])*"/g, "").split(":").length - 1
          if (count === keys.length && keys.every(key => scalar(reply[key])))
            changes = reply
        }
      } catch (e) {
        // A failed editor must never publish a partial edit.
      }
    }
    request = ""
    if (changes === null)
      failed()
    else
      finished(changes)
  }

  property Process child: Process {
    id: child
    command: ["/usr/bin/python3", "-IB", root.scriptPath]
    stdinEnabled: true
    onStarted: write(root.request)
    stdout: FoamyBoundedCollector {
      id: output
      limit: 4096
      onTruncatedChanged: if (truncated)
        child.signal(9)
    }
    // GTK warnings can include settings text. Drain them without retaining
    // their contents or interrupting a user who still has a draft open.
    stderr: SplitParser {
      splitMarker: ""
    }
    onExited: function (code, status) {
      if (code !== 0 || status !== 0)
        console.warn("foamy-kit: settings editor exited with code " + code + " and status " + status)
      root.complete(code === 0 && status === 0)
    }
    // A failed launch can stop without emitting exited. Give normal exit
    // its result first, and never settle a later editor from this callback.
    onRunningChanged: if (!running && root.busy) {
      const stopped = root.generation
      Qt.callLater(function () {
        if (stopped === root.generation)
          root.complete(false)
      })
    }
  }
}
