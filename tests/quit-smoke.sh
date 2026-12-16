#!/bin/bash
# Real GTK close-dialog regression. Requires python3, python-xlib, Pillow,
# dbus-run-session, xauth, and either Xvfb or Mutter + Xwayland. No real desktop.
set -euo pipefail
if [[ $# != 1 || ! -x "$1" || ! -f "$1" ]]; then
    echo "Usage: $0 /path/to/rpaint-or-AppImage" >&2
    exit 2
fi
app=$(realpath -- "$1")
umask 077
profile=$(mktemp -d /tmp/rpaint-quit.XXXXXXXX)
trap 'rm -rf -- "$profile"' EXIT
cd "$profile"
mkdir runtime tmp
# No inherited DISPLAY, DBUS_SESSION_BUS_ADDRESS, GTK or user configuration.
env -i HOME="$PWD" USER="$(id -un)" PATH=/usr/bin:/bin LANG=C.UTF-8 \
    XDG_RUNTIME_DIR="$PWD/runtime" TMPDIR="$PWD/tmp" GSK_RENDERER=cairo \
    GDK_BACKEND=x11 GTK_A11Y=none GTK_CSD=1 GSETTINGS_BACKEND=memory \
    LIBGL_ALWAYS_SOFTWARE=1 APPIMAGE_EXTRACT_AND_RUN=1 \
    timeout 60s dbus-run-session -- bash -eu -s -- "$app" <<'ISOLATED'
trap 'for pid in $(jobs -p); do kill "$pid" 2>/dev/null || true; done; wait || true' EXIT
await_socket() {
    for _ in {1..160}; do
        kill -0 "$1" || { cat server.log >&2; exit 1; }
        if test -S "$2"; then return; fi
        sleep 0.05
    done
    echo "Test server did not start: $2" >&2; exit 1
}
num=$((1200+RANDOM%4000))
test ! -e "/tmp/.X11-unix/X$num"
export DISPLAY=":$num" XAUTHORITY="$HOME/.Xauthority"
touch "$XAUTHORITY"
xauth add "$DISPLAY" . "$(python3 -c 'import secrets; print(secrets.token_hex(16))')"
if command -v Xvfb >/dev/null; then
    Xvfb "$DISPLAY" -nolisten tcp -auth "$XAUTHORITY" -screen 0 1024x768x24 -noreset >server.log 2>&1 &
else
    export WAYLAND_DISPLAY=qa-wayland
    env -u DISPLAY mutter --headless --no-x11 --virtual-monitor 1024x768 \
        --wayland-display "$WAYLAND_DISPLAY" >server.log 2>&1 &
    await_socket "$!" "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
    Xwayland "$DISPLAY" -nolisten tcp -auth "$XAUTHORITY" -geometry 1024x768 -noreset >>server.log 2>&1 &
fi
await_socket "$!" "/tmp/.X11-unix/X$num"
dbus-update-activation-environment DISPLAY XAUTHORITY
python3 - "$1" <<'CHECK'
from pathlib import Path
from subprocess import Popen
from time import sleep, monotonic
import sys
from PIL import Image
from Xlib import X, display
from Xlib.ext import xtest
from Xlib.protocol.event import ClientMessage

x = display.Display()
root = x.screen().root
path = Path.cwd() / "Тест выхода 1.png"
bg = (245, 245, 245)
Image.new("RGB", (420, 300), bg).save(path)
original = path.read_bytes()

def windows(n):
    deadline = monotonic() + 8
    while monotonic() < deadline:
        assert proc.poll() is None, "Premature exit"
        visible = [w for w in root.query_tree().children
                   if w.get_attributes().map_state == X.IsViewable
                   and not w.get_attributes().override_redirect]
        if len(visible) == n:
            sleep(.25)
            return visible[-1]
        sleep(.05)
    raise RuntimeError(f"Expected {n} GTK windows, got {len(visible)}")

def request_close(win):
    # No window manager: deliver the normal WM close protocol, never XKillClient.
    win.send_event(ClientMessage(window=win, client_type=x.intern_atom("WM_PROTOCOLS"),
        data=(32, [x.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0])))
    x.sync()

def pointer(a, b, pressed=None):
    xtest.fake_input(x, X.MotionNotify, root=root, x=a, y=b)
    x.sync()
    sleep(.08)
    if pressed is not None:
        xtest.fake_input(x, X.ButtonPress if pressed else X.ButtonRelease, 1)
        x.sync()
        sleep(.08)

def choose(index):
    dialog = windows(2)
    g = dialog.get_geometry()
    # Russian GTK question has three equal-width buttons, in this order:
    # Cancel, Don't save, Save. Relative coordinates also cover font changes.
    assert 220 < g.width < 750 and 70 < g.height < 270, "Unexpected dialog"
    px, py = g.x + g.width * (2 * index + 1) // 6, g.y + g.height - 17
    pointer(px, py, True)
    pointer(px, py, False)

for button, name in [(1, "discard"), (2, "save")]:
    with Popen([sys.argv[1], str(path)]) as proc:
        try:
            win = windows(1)
            win.configure(x=0, y=0, width=1024, height=768)
            win.set_input_focus(X.RevertToParent, X.CurrentTime)
            x.sync()
            sleep(.45)
            pointer(420, 380, True)
            pointer(490, 415)
            pointer(560, 450, False)
            sleep(.25)
            request_close(win)
            choose(0)
            assert windows(1).id == win.id and path.read_bytes() == original
            request_close(win)
            choose(button)
            assert proc.wait(timeout=5) == 0, f"{name}: nonzero exit"
        finally:
            if proc.poll() is None:
                proc.terminate()
    if name == "discard":
        assert path.read_bytes() == original, "Discard modified the file"
    else:
        with Image.open(path) as result:
            rgb = result.convert("RGB")
            assert rgb.size == (420, 300) and rgb.getpixel((0, 0)) == bg
            assert rgb.getpixel((161, 115)) == (0, 0, 0), "Stroke missing"
    print(f"PASS: draw → cancel → {name} → exit 0; file verified")
CHECK
ISOLATED
