#!/bin/sh
# Removes what install.sh installed: the socket and service stopped and disabled, their
# units, and the binary. The group `urd` is kept unless --group is given (other users may
# be in it). The mounts the helper made stay until unmounted. Each step is printed before
# it runs; the steps that need root run through sudo.
#
#   contrib/privhelper/uninstall.sh [--group]
set -eu

step() {
    printf '+ %s\n' "$*"
    "$@"
}

step sudo systemctl disable --now urd-privhelper.socket urd-privhelper.service || true
step sudo rm -f /etc/systemd/system/urd-privhelper.socket \
    /etc/systemd/system/urd-privhelper.service
step sudo systemctl daemon-reload
step sudo rm -f /usr/local/bin/urd-privhelper
if [ "${1:-}" = --group ] && getent group urd >/dev/null; then
    step sudo groupdel urd
fi
if [ -e /etc/urd/privhelper.toml ]; then
    echo "kept /etc/urd/privhelper.toml (the administrator's settings): remove it by hand if no longer needed."
fi
echo "uninstalled."
