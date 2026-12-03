#!/usr/bin/env python3
"""Pictures of the MCP Apps player card, and its browser checks.

Puts crates/radiotrope-app/src/mcp/player_widget.html into the stand-in chat
app next to it (widget_test_host.html) and opens the result in headless
Chromium: once with the checks on, then once per picture.

    python3 scripts/mcp-widget-shots.py OUT_DIR [--browser /usr/bin/chromium]

Needs Chromium or Chrome; nothing is fetched from the network.
"""

import argparse
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile

MCP = pathlib.Path(__file__).resolve().parent.parent / "crates/radiotrope-app/src/mcp"

# name, what to show, window size
SHOTS = [
    ("playing-light", "state=playing&theme=light", (480, 190)),
    ("playing-dark", "state=playing&theme=dark", (480, 190)),
    ("playing-host-colors-light", "state=playing&theme=light&colors=host", (480, 190)),
    ("playing-host-colors-dark", "state=playing&theme=dark&colors=host", (480, 190)),
    ("paused-light", "state=paused&theme=light", (480, 190)),
    ("paused-dark", "state=paused&theme=dark", (480, 190)),
    ("no-song-title-light", "state=no-title&theme=light", (480, 190)),
    ("no-song-title-dark", "state=no-title&theme=dark", (480, 190)),
    ("muted-light", "state=muted&theme=light", (480, 190)),
    ("stopped-dark", "state=stopped&theme=dark", (480, 190)),
    ("station-failed-light", "state=failed&theme=light", (480, 220)),
    ("station-failed-dark", "state=failed&theme=dark", (480, 220)),
    ("radiotrope-not-running-light", "state=silent&theme=light", (480, 220)),
    ("radiotrope-not-running-dark", "state=silent&theme=dark", (480, 220)),
    ("no-buttons-host-light", "state=read-only&theme=light", (480, 240)),
    ("narrow-240-light", "state=playing&theme=light&width=240", (272, 240)),
    ("narrow-240-dark", "state=playing&theme=dark&width=240", (272, 240)),
    ("narrow-200-long-names-dark", "state=long&theme=dark&width=200", (232, 240)),
    ("long-names-light", "state=long&theme=light", (480, 190)),
]


def page(out: pathlib.Path) -> pathlib.Path:
    widget = (MCP / "player_widget.html").read_text(encoding="utf-8")
    host = (MCP / "widget_test_host.html").read_text(encoding="utf-8")
    text = json.dumps(widget).replace("</", "<\\/")
    built = out / "host.html"
    built.write_text(host.replace('/*WIDGET_HTML*/""', text), encoding="utf-8")
    return built


def chromium(browser: str, profile: str, *args: str) -> str:
    done = subprocess.run(
        # Virtual time runs in the page's own process only: with the card in
        # another one (as a sandboxed frame is by default) the picture would
        # be taken before the card has drawn
        [browser, "--headless=new", "--disable-gpu", "--hide-scrollbars", "--no-first-run",
         "--disable-features=IsolateSandboxedIframes",
         f"--user-data-dir={profile}", *args],
        capture_output=True, text=True, timeout=180, check=False,
    )
    return done.stdout


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("out")
    parser.add_argument("--browser", default=shutil.which("chromium") or shutil.which("google-chrome"))
    parser.add_argument("--checks-only", action="store_true")
    args = parser.parse_args()
    if not args.browser:
        print("no Chromium or Chrome found; give one with --browser", file=sys.stderr)
        return 2
    out = pathlib.Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out) as work:
        built = page(pathlib.Path(work))
        dom = chromium(args.browser, work + "/profile", "--virtual-time-budget=60000", "--dump-dom",
                       f"{built.as_uri()}#test=1")
        result = dom.split('<pre id="result">')[-1].split("</pre>")[0]
        print("checks:", result or "no result")
        if not result.startswith("PASS"):
            return 1
        if not args.checks_only:
            for name, what, (width, height) in SHOTS:
                chromium(args.browser, work + "/profile", "--virtual-time-budget=3000",
                         f"--window-size={width},{height}", f"--screenshot={out / (name + '.png')}",
                         f"{built.as_uri()}#{what}")
                print(out / (name + ".png"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
