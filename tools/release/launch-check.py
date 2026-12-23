"""Starts the packaged app on a clean machine and checks that it draws.

  python launch-check.py <out dir> <program> [arguments]

Uses the app's own test window: it opens Home and Settings, takes a picture of
each and quits. The exit code alone says little, since a window that couldn't
open can still end with 0, so both pictures have to be there and not be blank.
"""

import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from pathlib import Path

TIMEOUT = 150
SIZE = "1400x900"


def detail(png: Path) -> int:
    """How many bytes the picture's pixels need: a blank one takes about 5,000."""
    data = png.read_bytes()
    pixels, at = b"", 8
    while at < len(data):
        length = int.from_bytes(data[at : at + 4], "big")
        if data[at + 4 : at + 8] == b"IDAT":
            pixels += data[at + 8 : at + 8 + length]
        at += length + 12
    return len(zlib.compress(zlib.decompress(pixels), 9))


def move_into_view(stop: threading.Event) -> None:
    """The test window opens left of the screen, where X11 can't capture it."""
    while not stop.wait(0.5):
        found = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--name", "."], capture_output=True, text=True
        )
        for window in found.stdout.split():
            subprocess.run(["xdotool", "windowmove", window, "0", "0"], capture_output=True)


def main() -> int:
    out = Path(sys.argv[1]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    pictures = [out / "home.png", out / "settings.png"]
    for picture in pictures:
        picture.unlink(missing_ok=True)
    data = Path(tempfile.mkdtemp(prefix="launch-check-"))
    env = os.environ | {
        "HYDRA_USER_DATA": str(data / "user"),
        "HYDRA_ELECTRON_USER_DATA": str(data / "electron"),
        "HYDRANT_HYDRA_USER_DATA": str(data / "hydra"),
        "HYDRA_TEST_MODE": "1",
        "HYDRA_UPDATE_RELEASES_FEED": "off",
        "HYDRA_MAIN_TEST": SIZE,
        "HYDRA_MAIN_SCRIPT": f"wait 15000; shot {pictures[0]}; nav /settings; wait 4000; shot {pictures[1]}; quit",
    }
    stop = threading.Event()
    if sys.platform == "linux":
        threading.Thread(target=move_into_view, args=(stop,), daemon=True).start()

    problems = []
    started = time.monotonic()
    with open(out / "output.txt", "wb") as output:
        app = subprocess.Popen(sys.argv[2:], env=env, stdout=output, stderr=subprocess.STDOUT)
        try:
            code = app.wait(TIMEOUT)
            if code != 0:
                problems.append(f"it ended with code {code}")
        except subprocess.TimeoutExpired:
            problems.append(f"it was still running after {TIMEOUT} seconds")
            if sys.platform == "win32":
                subprocess.run(["taskkill", "/T", "/F", "/PID", str(app.pid)], capture_output=True)
            app.kill()
            app.wait()
    stop.set()
    print(f"The app ran for {time.monotonic() - started:.0f} seconds.")

    for picture in pictures:
        if not picture.is_file():
            problems.append(f"{picture.name} is missing")
            continue
        size = detail(picture)
        print(f"{picture.name}: {size:,} bytes of detail")
        if size < 15_000:
            problems.append(f"{picture.name} is blank")

    logs = data / "user" / "logs"
    if logs.is_dir():
        shutil.copytree(logs, out / "logs", dirs_exist_ok=True)
    if problems:
        print((out / "output.txt").read_text("utf-8", "replace")[-6000:])
        print(f"::error::The app didn't start properly: {', '.join(problems)}.")
        return 1
    print("The app starts and draws its pages.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
