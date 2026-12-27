#!/bin/sh
# Installs Urd's privileged helper with systemd: the binary, its two units, the group
# `urd` with the invoking user in it, and the socket enabled. Each step is printed before
# it runs; the steps that need root run through sudo. Run it from the repository's top:
#
#   contrib/privhelper/install.sh [path/to/urd-privhelper]
#
# Without an argument it builds the helper (cargo build --release -p urd-privhelper).
# uninstall.sh, beside it, undoes it.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
user=${SUDO_USER:-$(id -un)}

step() {
    printf '+ %s\n' "$*"
    "$@"
}

if [ "$(uname -s)" != Linux ]; then
    echo "the privileged helper runs on Linux only" >&2
    exit 1
fi
if [ "$#" -ge 1 ]; then
    binary=$1
else
    step cargo build --release -p urd-privhelper
    binary=${CARGO_TARGET_DIR:-target}/release/urd-privhelper
fi
if [ ! -x "$binary" ]; then
    echo "no helper at $binary" >&2
    exit 1
fi

step sudo install -m 0755 "$binary" /usr/local/bin/urd-privhelper
if ! getent group urd >/dev/null; then
    step sudo groupadd --system urd
fi
step sudo usermod -aG urd "$user"
step sudo install -m 0644 "$here/systemd/urd-privhelper.socket" \
    "$here/systemd/urd-privhelper.service" /etc/systemd/system/
step sudo systemctl daemon-reload
step sudo systemctl enable --now urd-privhelper.socket

echo
echo "installed: $user is in the group urd once they log in again (or run: newgrp urd)."
echo "the daemon mounts through the helper from its next start: urd node stop, then any urd command."
echo "to let root enter the mounts made with --allow-root, see \"Letting root in\" in $here/README.md."
