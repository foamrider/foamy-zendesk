#!/usr/bin/python3
"""Connection and schedule settings for the Zendesk widget."""

import importlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# The host runs this entry with python3 -I. Import only from the plugin's fixed kit directory.
sys.path.insert(0, str(ROOT / "kit"))
editor = importlib.import_module("foamy_editor")


def redirect_hint(port, tr):
    url = f"http://127.0.0.1:{int(port) if port else 47823}/callback"
    return tr("Redirect URL for the OAuth client: %1").replace("%1", url)


SECTIONS = {
    "connection": editor.Section(
        "Zendesk connection",
        (
            editor.TextField(
                "zendeskAddress",
                "Zendesk _address",
                100,
                re.compile(r"(?:(?:https://)?[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?(?:\.zendesk\.com)?/?)?"),
                "Enter your Zendesk address, like acme or acme.zendesk.com.",
                lambda tr: "acme.zendesk.com",
            ),
            editor.TextField(
                "oauthClientId",
                "OAuth client _ID",
                128,
                re.compile(r"(?:[A-Za-z0-9_.][A-Za-z0-9_.-]{0,127})?"),
                "Enter the OAuth client's unique identifier.",
                lambda tr: tr("Unique identifier"),
            ),
            editor.TextField(
                "oauthPort",
                "Redirect _port",
                5,
                re.compile(r"[0-9]{0,5}|[?]"),
                "Choose a redirect port between 1024 and 65535.",
                lambda tr: "47823",
                # The persisted schema accepts out-of-range ports. Show one for correction before Save.
                valid_draft=lambda port: not port or (port.isdecimal() and 1024 <= int(port) <= 65535),
                hint=redirect_hint,
            ),
        ),
    ),
    "schedule": editor.Section(
        "Zendesk schedule",
        (
            editor.ToggleField("scheduleEnabled", "_Use a weekly schedule"),
            editor.ChoiceField("scheduleOutsideMode", "_Outside the schedule", {"mute": "Dim", "hide": "Hide"}, "mute"),
            editor.WeekFields(),
        ),
    ),
}


def translator_for(language):
    catalog = json.loads((ROOT / "i18n" / (language + ".json")).read_text(encoding="utf-8"))
    return catalog.__getitem__


def main():
    return editor.run_editor(SECTIONS, translator_for)


if __name__ == "__main__":
    raise SystemExit(main())
