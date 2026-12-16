#!/bin/sh
# Exercise the packaged UI on a dedicated virtual X server, never the active desktop.
set -eu
if [ "$#" -ne 1 ]; then
    echo "Usage: $0 /path/to/rpaint-or-AppImage" >&2
    exit 2
fi
app=$(realpath -- "$1")
test -x "$app" || { echo "Not executable: $app" >&2; exit 2; }
for cmd in dbus-run-session xvfb-run xdotool xauth cmp timeout; do
    command -v "$cmd" >/dev/null || { echo "Missing command: $cmd" >&2; exit 2; }
done
umask 077
profile=$(mktemp -d /tmp/rpaint-smoke.XXXXXXXX)
trap 'rm -rf -- "$profile"' EXIT
mkdir -p "$profile"/runtime "$profile"/tmp
cd "$profile"
# A canonical all-white PPM can be compared byte-for-byte after undo.
{
    printf 'P6\n720 400\n255\n'
    dd if=/dev/zero bs=864000 count=1 2>/dev/null | LC_ALL=C tr '\000' '\377'
} > reference.ppm
cp reference.ppm "RPaint тест 01.ppm"
env -i HOME="$profile" USER="$(id -un)" PATH=/usr/bin:/bin LANG=C.UTF-8 \
    XDG_RUNTIME_DIR="$profile/runtime" TMPDIR="$profile/tmp" GSK_RENDERER=cairo \
    GDK_BACKEND=x11 GTK_A11Y=none GSETTINGS_BACKEND=memory APPIMAGE_EXTRACT_AND_RUN=1 \
    timeout 40s xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
    dbus-run-session -- sh -eu -s -- "$app" <<'IN_XVFB'
# Reaching this point requires xvfb-run to have started a private display.
test -n "$DISPLAY"
test "$GDK_BACKEND" = x11
name="RPaint тест 01.ppm"
"$1" "$PWD/$name" >app.log 2>&1 & child=$!
trap 'kill "$child" 2>/dev/null || true; cat app.log' EXIT
id=$(timeout 15s xdotool search --sync --onlyvisible --name "RPaint тест 01" | head -n1)
test -n "$id" || { echo "RPaint window not found" >&2; exit 1; }
xdotool windowfocus --sync "$id" sleep 0.6
xdotool mousemove --window "$id" 440 380 mousedown 1 sleep 0.12 \
    mousemove --window "$id" 600 449 sleep 0.1 \
    mousemove --window "$id" 680 396 sleep 0.12 mouseup 1 sleep 0.3
xdotool key ctrl+s sleep 0.7
if cmp -s reference.ppm "$name"; then
    echo "No pixels changed after the stroke" >&2
    exit 1
fi
cp "$name" drawn.ppm
xdotool key ctrl+z sleep 0.25 key ctrl+s sleep 0.7
cmp reference.ppm "$name"
xdotool key ctrl+y sleep 0.25 key ctrl+s sleep 0.7
cmp drawn.ppm "$name"
kill -0 "$child"
if grep -Eiq 'undefined symbol|critical|panicked|Gtk-WARNING' app.log; then exit 1; fi
echo 'PASS: open → draw → save → undo → save → redo → save'
IN_XVFB
