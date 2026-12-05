# foamy-kit 0.19.0 3ec8e504db0d7b64d58eb954626161bee3a169d5f62f52e77a269ec8702e71a4 — do not edit; change foamy-kit and run sync
"""GTK4 settings editor for Foamy plugins. The caller owns settings and persistence."""

import json
import re
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass

WIRE_LIMIT = 4096
DAYS = {
    "scheduleMonday": "_Monday",
    "scheduleTuesday": "_Tuesday",
    "scheduleWednesday": "_Wednesday",
    "scheduleThursday": "T_hursday",
    "scheduleFriday": "_Friday",
    "scheduleSaturday": "S_aturday",
    "scheduleSunday": "Su_nday",
}
TIME = re.compile(r"(?:[01][0-9]|2[0-3]):[0-5][0-9]")
TIME_ERROR = "Use HH:MM. Only the end time can be 24:00."
INVALID_ENTRY_TEXT = re.compile(r"[\x00-\x1f\x7f\ud800-\udfff]")
Translator = Callable[[str], str]


def valid_time(text, end=False):
    return bool(TIME.fullmatch(text)) or (end and text == "24:00")


@dataclass(frozen=True)
class TextField:
    key: str
    label: str
    limit: int
    pattern: re.Pattern[str]
    error: str
    placeholder: Callable[[Translator], str]
    valid_draft: Callable[[str], bool] | None = None
    hint: Callable[[str, Translator], str] | None = None
    default: str = ""

    def accepts(self, value):
        return (
            isinstance(value, str)
            and len(value) <= self.limit
            and not INVALID_ENTRY_TEXT.search(value)
            and self.pattern.fullmatch(value) is not None
        )


@dataclass(frozen=True)
class ChoiceField:
    key: str
    label: str
    options: Mapping[str, str]
    default: str

    def accepts(self, value):
        return isinstance(value, str) and value in self.options


@dataclass(frozen=True)
class ToggleField:
    key: str
    label: str
    default: bool = False

    def accepts(self, value):
        return type(value) is bool


@dataclass(frozen=True)
class WeekFields:
    """The seven schedule keys shared with FoamySchedule.js."""

    def accepts(self, value):
        if value == "":
            return True
        if not isinstance(value, str) or len(value) != 11:
            return False
        start, _, stop = value.partition("-")
        return valid_time(start) and valid_time(stop, end=True)


@dataclass(frozen=True)
class Section:
    title: str
    fields: tuple[TextField | ChoiceField | ToggleField | WeekFields, ...]


def read_request(stream, sections):
    # A newline completes the envelope even when the parent keeps its pipe open.
    line = stream.readline(WIRE_LIMIT + 1)
    if len(line) > WIRE_LIMIT or not line.endswith(b"\n"):
        raise ValueError
    request = json.loads(line.decode("utf-8"))
    if not isinstance(request, dict) or request.keys() != {"section", "values", "language"}:
        raise ValueError
    name, values, language = request["section"], request["values"], request["language"]
    if (
        not isinstance(name, str)
        or name not in sections
        or language not in ("en", "no")
        or not isinstance(values, dict)
    ):
        raise ValueError
    section = sections[name]
    initial = {}
    for field in section.fields:
        defaults = dict.fromkeys(DAYS, "") if isinstance(field, WeekFields) else {field.key: field.default}
        for key, default in defaults.items():
            value = values.get(key, default)
            if not field.accepts(value):
                raise ValueError
            initial[key] = value
    if values.keys() - initial.keys():
        raise ValueError
    return section, initial, language


def gtk4():
    import gi

    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk

    return Gtk


def reply_line(changes):
    # ASCII JSON makes the newline-terminated wire budget independent of the locale.
    return json.dumps(changes, ensure_ascii=True, separators=(",", ":")) + "\n"


class Editor:
    def __init__(self, section, initial, tr):
        Gtk = self.Gtk = gtk4()
        self.initial = initial
        self.tr = tr
        self.result = None
        self.readers = {}
        self.window = Gtk.Window(title=tr(section.title))
        weekly = any(isinstance(field, WeekFields) for field in section.fields)
        self.window.set_default_size(455, 520 if weekly else 400)
        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.window.set_child(root)
        scroll = Gtk.ScrolledWindow(vexpand=True, hscrollbar_policy=Gtk.PolicyType.NEVER)
        root.append(scroll)
        self.viewport = Gtk.Viewport(scroll_to_focus=False)
        scroll.set_child(self.viewport)
        self.form = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        for side in ("top", "bottom", "start", "end"):
            self.form.set_property("margin-" + side, 16)
        self.viewport.set_child(self.form)
        for field in section.fields:
            if isinstance(field, TextField):
                self.add_text(field)
            elif isinstance(field, ChoiceField):
                self.add_choice(field)
            elif isinstance(field, ToggleField):
                toggle = self.toggle(field.label, initial[field.key])
                self.form.append(toggle)
                self.readers[field.key] = toggle.get_active
            else:
                self.add_week()

        root.append(Gtk.Separator())
        footer = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL,
            spacing=8,
            margin_top=10,
            margin_bottom=10,
            margin_start=16,
            margin_end=16,
        )
        root.append(footer)
        self.error = Gtk.Label(wrap=True, xalign=0, visible=False)
        self.error.add_css_class("error")
        footer.append(self.error)
        actions = Gtk.Box(spacing=8, halign=Gtk.Align.END)
        footer.append(actions)
        cancel = Gtk.Button.new_with_mnemonic(tr("_Cancel"))
        save = Gtk.Button.new_with_mnemonic(tr("_Save"))
        save.add_css_class("suggested-action")
        actions.append(cancel)
        actions.append(save)
        cancel.connect("clicked", lambda _button: self.window.close())
        save.connect("clicked", self.save)
        self.window.set_default_widget(save)
        shortcuts = Gtk.ShortcutController()
        shortcuts.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        shortcuts.add_shortcut(
            Gtk.Shortcut.new(Gtk.ShortcutTrigger.parse_string("Escape"), Gtk.NamedAction.new("window.close"))
        )
        self.window.add_controller(shortcuts)
        self.reveal_pending = False
        self.window.connect("notify::focus-widget", self.queue_reveal)
        # A wrapped error can shrink the viewport even when focus stays on the same entry.
        scroll.get_vadjustment().connect("changed", self.queue_reveal)

    def queue_reveal(self, *_args):
        # GTK configures its adjustment during allocation. Scroll after the new page size takes effect.
        if not self.reveal_pending:
            self.reveal_pending = True
            self.window.add_tick_callback(self.reveal_focus)

    def reveal_focus(self, _window, _clock):
        self.reveal_pending = False
        field = self.window.get_focus()
        if field is None or not field.is_ancestor(self.form):
            return False
        if isinstance(field.get_parent(), self.Gtk.Entry):
            field = field.get_parent()
        ok, bounds = field.compute_bounds(self.form)
        if ok:
            top = bounds.get_y() + self.form.get_margin_top()
            self.viewport.get_vadjustment().clamp_page(top - 4, top + bounds.get_height() + 4)
        return False

    def toggle(self, label, active):
        button = self.Gtk.CheckButton.new_with_mnemonic(self.tr(label))
        button.set_active(active)

        # GTK can activate a mnemonic without moving keyboard focus to its row.
        def focus_row(widget, _cycling):
            widget.grab_focus()
            return False

        button.connect("mnemonic-activate", focus_row)
        return button

    def labelled(self, field, widget, vertical):
        Gtk = self.Gtk
        box = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL if vertical else Gtk.Orientation.HORIZONTAL,
            spacing=4 if vertical else 8,
        )
        label = Gtk.Label.new_with_mnemonic(self.tr(field.label))
        label.set_xalign(0)
        label.set_wrap(True)
        label.set_mnemonic_widget(widget)
        box.append(label)
        box.append(widget)
        self.form.append(box)

    def add_text(self, field):
        Gtk = self.Gtk
        # Leave one excess character visible so GTK never saves a valid prefix of an overlong paste.
        entry = Gtk.Entry(
            text=self.initial[field.key],
            max_length=field.limit + 1,
            activates_default=True,
            placeholder_text=field.placeholder(self.tr),
        )
        self.labelled(field, entry, vertical=True)

        def value():
            raw = entry.get_text()
            text = raw.strip()
            if len(raw) > field.limit or not field.accepts(text) or (field.valid_draft and not field.valid_draft(text)):
                raise InvalidField(entry, field.error)
            return text

        self.readers[field.key] = value
        if field.hint:
            hint = Gtk.Label(wrap=True, selectable=True, xalign=0)
            self.form.append(hint)

            def update_hint(_entry):
                try:
                    text = field.hint(value(), self.tr)
                except InvalidField:
                    text = ""
                hint.set_text(text)
                hint.set_visible(bool(text))

            entry.connect("changed", update_hint)
            update_hint(entry)

    def add_choice(self, field):
        Gtk = self.Gtk
        keys = tuple(field.options)
        choice = Gtk.DropDown.new_from_strings([self.tr(label) for label in field.options.values()])
        choice.set_selected(keys.index(self.initial[field.key]))
        self.labelled(field, choice, vertical=False)
        self.readers[field.key] = lambda: keys[choice.get_selected()]

    def add_week(self):
        Gtk = self.Gtk
        from gi.repository import GObject

        self.form.append(
            Gtk.Label(
                label=self.tr("Local time. Turn a day off to skip it. Overnight ranges are supported."),
                xalign=0,
                wrap=True,
            )
        )
        grid = Gtk.Grid(column_spacing=8, row_spacing=8)
        self.form.append(grid)
        captions = (self.tr("From"), self.tr("To"))
        for column, caption in enumerate(captions, start=1):
            grid.attach(Gtk.Label(label=caption), column, 0, 1, 1)
        for row, (key, day) in enumerate(DAYS.items(), start=1):
            toggle = self.toggle(day, bool(self.initial[key]))
            grid.attach(toggle, 0, row, 1, 1)
            entries = []
            times = (self.initial[key] or "06:00-18:00").split("-")
            for col, (time, caption) in enumerate(zip(times, captions, strict=True), start=1):
                entry = Gtk.Entry(
                    text=time, max_length=6, width_chars=5, max_width_chars=5, xalign=0.5, activates_default=True
                )
                name = self.tr(day).replace("_", "")
                entry.update_property([Gtk.AccessibleProperty.LABEL], [f"{name} · {caption}"])
                toggle.bind_property("active", entry, "sensitive", GObject.BindingFlags.SYNC_CREATE)
                grid.attach(entry, col, row, 1, 1)
                entries.append(entry)
            self.readers[key] = lambda button=toggle, pair=entries: day_value(button, *pair)

    def save(self, _button):
        try:
            values = {key: read() for key, read in self.readers.items()}
        except InvalidField as issue:
            issue.widget.grab_focus()
            self.queue_reveal()
            self.show_error(issue.message)
            return
        changes = {key: value for key, value in values.items() if value != self.initial[key]}
        if len(reply_line(changes)) > WIRE_LIMIT:
            self.show_error("These changes are too long to save together. Shorten the text and try again.")
            return
        self.result = changes
        self.window.close()

    def show_error(self, key):
        message = self.tr(key)
        self.error.set_text(message)
        self.error.set_visible(True)
        self.error.announce(message, self.Gtk.AccessibleAnnouncementPriority.HIGH)


class InvalidField(ValueError):
    def __init__(self, widget, message):
        super().__init__(message)
        self.widget = widget
        self.message = message


def day_value(toggle, start, stop):
    if not toggle.get_active():
        return ""
    for field, end in ((start, False), (stop, True)):
        if not valid_time(field.get_text(), end):
            raise InvalidField(field, TIME_ERROR)
    return f"{start.get_text()}-{stop.get_text()}"


def run_editor(sections, translator_for):
    try:
        section, initial, language = read_request(sys.stdin.buffer, sections)
    except (ValueError, RecursionError, OSError):
        print("Invalid settings editor input.", file=sys.stderr)
        return 2
    Gtk = gtk4()
    from gi.repository import Gdk, GLib

    if not Gtk.init_check() or Gdk.Display.get_default() is None:
        print("Cannot open the settings editor display.", file=sys.stderr)
        return 1
    editor = Editor(section, initial, translator_for(language))
    loop = GLib.MainLoop()
    editor.window.connect("close-request", lambda _window: loop.quit())
    editor.window.present()
    loop.run()
    if editor.result is not None:
        print(reply_line(editor.result), end="", flush=True)
    return 0
