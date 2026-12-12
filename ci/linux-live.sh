#!/bin/sh
# Runs the unit tests, tests/live.rs and tests/x11_disconnect.rs on Linux in
# Docker: X11 under Xvfb, Wayland under headless sway with wlr-data-control
# (Debian trixie) and with ext-data-control (Debian sid), and the fallback from
# Wayland to X11.
set -eu
cd "$(dirname "$0")/.."

run() {
    docker build --quiet --platform linux/arm64 --build-arg "SWAY_SUITE=$1" \
        -t "rclipboard-linux-$1" -f ci/linux.Dockerfile ci >/dev/null
    docker run --rm --platform linux/arm64 \
        -v "$PWD:/src" -w /src \
        -v rclipboard-cargo:/usr/local/cargo/registry \
        -v "$PWD/target/linux-live-$1:/src/target" \
        "rclipboard-linux-$1" sh -eu -c "$2"
}

# Starts headless sway, then checks with WAYLAND_DEBUG which manager the backend binds.
sway='
export XDG_RUNTIME_DIR=/tmp/runtime
mkdir -m 700 -p "$XDG_RUNTIME_DIR"
cargo build --locked --quiet --example clip
printf "output HEADLESS-1 resolution 800x600\n" >/tmp/sway.conf
env -u DISPLAY WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    sway --unsupported-gpu -c /tmp/sway.conf >/tmp/sway.log 2>&1 &
for _ in $(seq 50); do [ -e "$XDG_RUNTIME_DIR/wayland-1" ] && break; sleep 0.1; done
env -u DISPLAY WAYLAND_DISPLAY=wayland-1 WAYLAND_DEBUG=1 target/debug/examples/clip formats \
    2>/tmp/debug.log >/dev/null
grep -q "bind(.*\"$manager\"" /tmp/debug.log
'

run trixie '
cargo test --locked
cargo test --locked --no-run --test live

Xvfb :99 -nolisten tcp &
for _ in $(seq 50); do [ -e /tmp/.X11-unix/X99 ] && break; sleep 0.1; done

echo "live: x11"
env -u WAYLAND_DISPLAY DISPLAY=:99 RCLIPBOARD_LIVE=1 RCLIPBOARD_LIVE_BACKEND=x11 \
    cargo test --locked --test live --test x11_disconnect

echo "live: wayland (wlr-data-control)"
manager=zwlr_data_control_manager_v1'"$sway"'
env -u DISPLAY WAYLAND_DISPLAY=wayland-1 RCLIPBOARD_LIVE=1 RCLIPBOARD_LIVE_BACKEND=wayland \
    cargo test --locked --test live

echo "live: fallback"
WAYLAND_DISPLAY=wayland-missing DISPLAY=:99 RCLIPBOARD_LIVE=1 RCLIPBOARD_LIVE_BACKEND=x11 \
    cargo test --locked --test live
'

run sid '
echo "live: wayland (ext-data-control)"
manager=ext_data_control_manager_v1'"$sway"'
env -u DISPLAY WAYLAND_DISPLAY=wayland-1 RCLIPBOARD_LIVE=1 RCLIPBOARD_LIVE_BACKEND=wayland \
    cargo test --locked --test live
'
