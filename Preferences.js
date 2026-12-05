// Inline settings schema for foamy.zendesk (mirrors manifest.json barWidget.schema).
// Validation and saving live in kit/FoamyPrefs.js; the schedule keys are kit/FoamySchedule.js's.
var schedulePattern = "^$|^(?:[01][0-9]|2[0-3]):[0-5][0-9]-(?:(?:[01][0-9]|2[0-3]):[0-5][0-9]|24:00)$"
var dayKeys = ["scheduleMonday", "scheduleTuesday", "scheduleWednesday", "scheduleThursday", "scheduleFriday", "scheduleSaturday", "scheduleSunday"]
// `acme`, `acme.zendesk.com` or `https://acme.zendesk.com/`; the helper normalizes it.
var addressPattern = "^$|^(https://)?[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?([.]zendesk[.]com)?/?$"
var clientIdPattern = "^$|^[A-Za-z0-9_.][A-Za-z0-9_.-]{0,127}$"
function validPort(value) {
  return value === "" || (typeof value === "string" && /^[0-9]{4,5}$/.test(value) && Number(value) >= 1024 && Number(value) <= 65535)
}

var connectionKeys = ["zendeskAddress", "oauthClientId", "oauthPort"]
var defaultPort = 47823
function redirectPort(raw) {
  if (raw === undefined || raw === "") return defaultPort
  return validPort(raw) ? Number(raw) : 0
}

// Keep a short stored port visible for repair. A malformed value that cannot
// safely travel as field text still needs a nonempty draft so Clear is a change.
function editorPort(raw) {
  if (raw === undefined || raw === "") return ""
  return typeof raw === "string" && /^[0-9]{1,5}$/.test(raw) ? raw : "?"
}

var refreshChoices = [60, 120, 300, 600, 900]

var fields = [
  // The popup: "standard" (the list, tickets open in place) or "wide" (the
  // list and a reading pane, 880 wide where the screen has room).
  { key: "panelWidth", type: "enum", options: ["standard", "wide"], defaultValue: "wide" },
  { key: "hideRead", type: "boolean", defaultValue: false },
  { key: "unreadFirst", type: "boolean", defaultValue: false },
  { key: "groupWaiting", type: "boolean", defaultValue: true },
  // Desktop notifications for new replies and tickets: off, "mine" (assigned
  // to you) or "all" (also unassigned in your groups).
  { key: "notify", type: "enum", options: ["off", "mine", "all"], defaultValue: "off" },
  { key: "scheduleEnabled", type: "boolean", defaultValue: false },
  { key: "scheduleOutsideMode", type: "enum", options: ["mute", "hide"], defaultValue: "mute" }
].concat(dayKeys.map(function(key) {
  return { key: key, type: "string", defaultValue: "", maxLength: 11, pattern: schedulePattern }
})).concat([
  // Zendesk connection. Nothing secret: the OAuth tokens live in the keyring.
  { key: "zendeskAddress", type: "string", defaultValue: "", maxLength: 100, pattern: addressPattern },
  { key: "oauthClientId", type: "string", defaultValue: "", maxLength: 128, pattern: clientIdPattern },
  // Empty: the default port. It must match the OAuth client's redirect URL.
  { key: "oauthPort", type: "string", defaultValue: "", maxLength: 5, pattern: "^$|^[0-9]{4,5}$" },
  { key: "refreshSeconds", type: "integer", defaultValue: 60, min: 60, max: 900, step: 60 }
])

// The host replaces the full entry. Keep unknown settings and commit the
// whole section together so OAuth never observes a partially updated tuple.
function saveEditorChanges(queue, changes) {
  var next = Object.assign({}, queue.effectiveSettings, changes)
  delete next.id
  return queue.bar.shell.updateEntryInline(queue.moduleName, next) === true
}

if (typeof module !== "undefined") module.exports = { fields: fields, dayKeys: dayKeys, schedulePattern: schedulePattern, addressPattern: addressPattern, clientIdPattern: clientIdPattern, defaultPort: defaultPort, refreshChoices: refreshChoices }
