#!/usr/bin/python3
"""The GTK tests start their own private Unix-socket display. Run Protocol alone for minimal CI."""

import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "bin" / "settings-editor.py"
editor = runpy.run_path(str(SCRIPT))


def request(section, values, language="en"):
    return json.dumps({"section": section, "values": values, "language": language}).encode() + b"\n"


class Protocol(unittest.TestCase):
    def test_invalid_request_exits_without_a_result(self):
        for data in (
            request("connection", {"scheduleEnabled": True}),
            request("schedule", {"scheduleEnabled": 1}),
            request("schedule", {"scheduleOutsideMode": "unknown"}),
            request("schedule", {"scheduleMonday": "24:00-06:00"}),
            request("connection", {}, "unknown"),
            request("schedule", {})[:-1],
            b" " * 4096 + request("schedule", {}),
        ):
            with self.subTest(data=data[-100:]):
                proc = subprocess.run(
                    ["/usr/bin/python3", "-IB", SCRIPT], input=data, capture_output=True, env={}, timeout=5, check=False
                )
                self.assertEqual(proc.returncode, 2)
                self.assertEqual(proc.stdout, b"")

    def test_line_within_byte_limit_keeps_values_and_day_defaults(self):
        data = request("schedule", {"scheduleEnabled": True, "scheduleSunday": "23:00-03:00"})
        _, values, _ = editor["editor"].read_request(io.BytesIO(data.rjust(4096)), editor["SECTIONS"])
        self.assertEqual(values["scheduleMonday"], "")
        self.assertEqual(values["scheduleOutsideMode"], "mute")
        self.assertEqual(values["scheduleSunday"], "23:00-03:00")
        self.assertIs(values["scheduleEnabled"], True)


class Widgets(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        plugin = SCRIPT.parents[1]
        kit = Path(os.environ.get("FOAMY_KIT", plugin.parent / "foamy-kit"))
        if not kit.is_dir():
            kit = Path.home() / "GitHub/Personal/foamy-kit"
        sys.path.insert(0, str(kit / "tests"))
        from gtk_display import descendants, private_display

        cls.descendants = staticmethod(descendants)
        cls.enterClassContext(private_display())
        cls.Gtk = editor["editor"].gtk4()

    def run_window(self, section, initial, interact, language="en"):
        from gi.repository import GLib

        failures = []

        def interact_once():
            window = self.Gtk.Window.get_toplevels().get_item(0)
            try:
                interact(window)
            except Exception as error:
                failures.append(error)
            finally:
                if window is not None:
                    window.close()
            return GLib.SOURCE_REMOVE

        GLib.idle_add(interact_once)
        stdout = io.StringIO()
        with patch.object(sys, "stdin", io.TextIOWrapper(io.BytesIO(request(section, initial, language)))):
            with contextlib.redirect_stdout(stdout):
                self.assertEqual(editor["main"](), 0)
        if failures:
            raise failures[0]
        return stdout.getvalue()

    def button(self, window, label):
        return next(w for w in self.descendants(window) if isinstance(w, self.Gtk.Button) and w.get_label() == label)

    def test_connection_validates_fields_and_saves_only_changes(self):
        def interact(window):
            fields = [w for w in self.descendants(window) if isinstance(w, self.Gtk.Entry)]
            address, client, port = fields
            for field, caption in zip(fields, ["Zendesk address", "OAuth client ID", "Redirect port"], strict=True):
                self.assertEqual(field.list_mnemonic_labels()[0].get_text(), caption)
                self.assertEqual(field.get_accessible_role(), self.Gtk.AccessibleRole.TEXT_BOX)
            self.assertEqual(client.get_text(), "demo_client")
            self.assertEqual(port.get_placeholder_text(), "47823")
            self.assertEqual(port.get_text(), "65536")
            save = self.button(window, "_Save")
            save.emit("clicked")
            self.assertTrue(window.get_visible())
            self.assertTrue(window.get_focus().is_ancestor(port))
            self.assertEqual(save.get_accessible_role(), self.Gtk.AccessibleRole.BUTTON)
            for field, draft, issue, valid in (
                (address, "a b", "Enter your Zendesk address, like acme or acme.zendesk.com.", "example.zendesk.com"),
                (client, "a b", "Enter the OAuth client's unique identifier.", "demo_client"),
                (port, "65536", "Choose a redirect port between 1024 and 65535.", "65535"),
            ):
                field.set_text(draft)
                save.emit("clicked")
                self.assertTrue(window.get_visible())
                self.assertTrue(
                    any(
                        isinstance(w, self.Gtk.Label) and w.get_text() == issue and w.get_visible()
                        for w in self.descendants(window)
                    ),
                    issue,
                )
                self.assertTrue(window.get_focus().is_ancestor(field) or window.get_focus() == field)
                field.set_text(valid)
            self.assertTrue(
                any(
                    isinstance(w, self.Gtk.Label) and "127.0.0.1:65535/callback" in w.get_text()
                    for w in self.descendants(window)
                )
            )
            save.emit("clicked")

        output = self.run_window("connection", {"oauthClientId": "demo_client", "oauthPort": "65536"}, interact)
        self.assertEqual(len(output.splitlines()), 1)
        self.assertEqual(json.loads(output), {"zendeskAddress": "example.zendesk.com", "oauthPort": "65535"})

    def test_norwegian_schedule_uses_product_labels_and_saves_section_keys(self):
        def interact(window):
            checks = [w for w in self.descendants(window) if isinstance(w, self.Gtk.CheckButton)]
            check = {w.get_label().replace("_", ""): w for w in checks}
            self.assertEqual(
                set(check),
                {"Bruk ukentlig tidsplan", "Mandag", "Tirsdag", "Onsdag", "Torsdag", "Fredag", "Lørdag", "Søndag"},
            )
            self.assertTrue(check["Mandag"].get_active())
            check["Bruk ukentlig tidsplan"].set_active(True)
            mode = next(w for w in self.descendants(window) if isinstance(w, self.Gtk.DropDown))
            mode.set_selected(1)
            check["Søndag"].set_active(False)
            save = self.button(window, "_Lagre")
            start = check["Mandag"].get_parent().get_child_at(1, 1)
            start.set_text("24:00")
            save.emit("clicked")
            self.assertTrue(
                any(
                    isinstance(w, self.Gtk.Label) and w.get_visible() and "Bare sluttiden" in w.get_text()
                    for w in self.descendants(window)
                )
            )
            start.set_text("22:00")
            save.emit("clicked")

        output = self.run_window(
            "schedule", {"scheduleMonday": "22:00-02:00", "scheduleSunday": "09:00-09:00"}, interact, "no"
        )
        self.assertEqual(
            json.loads(output),
            {
                "scheduleEnabled": True,
                "scheduleOutsideMode": "hide",
                "scheduleSunday": "",
            },
        )

    def test_cancel_close_and_unchanged_save(self):
        for action, expected in (("_Cancel", ""), (None, ""), ("_Save", "{}\n")):

            def interact(window, action=action):
                field = next(w for w in self.descendants(window) if isinstance(w, self.Gtk.Entry))
                if action != "_Save":
                    field.set_text("draft")
                if action:
                    self.button(window, action).emit("clicked")
                else:
                    window.close()

            with self.subTest(action=action):
                self.assertEqual(self.run_window("connection", {}, interact), expected)


if __name__ == "__main__":
    unittest.main(defaultTest=(Protocol.__name__, Widgets.__name__))
