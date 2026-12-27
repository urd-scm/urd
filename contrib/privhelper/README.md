# Urd's privileged helper

`urd-privhelper` is a small root service that makes, for the user who asks, the few
mounts Urd's daemon can't make itself: a FUSE mount whose files can be passed through to
files on disk (FUSE passthrough needs root to register each backing file), binds of the
user's folders inside it, and mounts of the NFS server the daemon runs. Urd works without
it: when its socket isn't there, the daemon goes on without passthrough, binds or NFS
mounts.

It runs on Linux 5.8 or later (the new mount API, `openat2`, and the mount id `statx`
gives). FUSE passthrough needs Linux 6.9 or later; on an older kernel the helper answers
that it is unsupported, and the daemon serves reads itself.

## What it does, for whom

Only the members of the group `urd` can reach its socket. For each of them it does, on
request, a fixed set of things, with no options from the caller:

- `mount-fuse`: mounts FUSE on a folder the caller owns, outside the system's trees
  (`/etc`, `/usr`, `/var/lib`, `/proc`, ...), on a local filesystem, with the caller's
  user and group ids, `default_permissions`, `nosuid`, `nodev`, and never `allow_other`
  unless the administrator allows it (see "Letting root in", below).
- `backing-open` / `backing-close`: registers a regular file the caller owns (not
  set-user-id or set-group-id, on a local filesystem) as a backing file of a FUSE mount
  the helper made on the same connection.
- `bind`: binds a folder the caller owns onto a folder inside a FUSE or NFS mount the
  helper made for the caller, `nosuid`, `nodev`.
- `mount-nfs`: mounts the NFS server the caller runs on an unprivileged port of
  127.0.0.1, with fixed options (NFSv3 over TCP, `hard`, `nolock`, `nosuid`, `nodev`).
- `unmount`: unmounts a mount the helper made for the caller.

Root callers are refused. Paths are walked without following links, and every check is
made on the opened folder, so that a folder swapped for a link meanwhile is refused. The
crate's documentation (`crates/urd-privhelper/src/lib.rs`) holds the whole threat model.

Making someone a member of `urd` lets them mount on their own folders: grant it as you
would `fusermount3`.

## Installing it with systemd

`install.sh` does the steps below, printing each before it runs it, and `uninstall.sh`
undoes them; both ask for `sudo` where a step needs root. By hand:

```sh
cargo build --release -p urd-privhelper
sudo install -m 0755 target/release/urd-privhelper /usr/local/bin/urd-privhelper
sudo groupadd --system urd
sudo usermod -aG urd "$USER"          # then log in again
sudo install -m 0644 contrib/privhelper/systemd/urd-privhelper.socket \
    contrib/privhelper/systemd/urd-privhelper.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now urd-privhelper.socket
```

The helper starts on the first connection. Its log, one line per request (who, which
verb, the outcome), is in the journal: `journalctl -u urd-privhelper`. The mounts it made
are listed, by user, in `/run/urd-privhelper/mounts`, so that a restarted helper still
knows them.

To remove it: `sudo systemctl disable --now urd-privhelper.socket urd-privhelper.service`,
then remove the two units and the binary. The mounts it made stay until unmounted or
until the machine stops.

## Letting root in

A rootful container runtime (Docker, rootful Podman) bind-mounts a working copy into a
container as root, and root can't enter a FUSE mount made without `allow_other`. For it,
the administrator can let the helper make mounts root may enter, in
`/etc/urd/privhelper.toml`:

```toml
# Lets mount-fuse take its allow-root flag: the mount gets allow_other.
allow_root = true
```

```sh
sudo install -d -m 0755 /etc/urd
printf 'allow_root = true\n' | sudo tee /etc/urd/privhelper.toml
sudo systemctl restart urd-privhelper.service
urd clone --allow-root <url> <folder>
```

The file must belong to root and be writable by root alone (else the helper doesn't
start, and says why in the journal); it is read once, when the helper starts. It is off
by default.

What it grants: a mount made with `allow_other` takes requests from every user's
processes, and the kernel no longer refuses other users before the daemon sees them. Urd's
daemon then refuses every request of a user who is neither the mount's owner nor root
(`EACCES`), and shows no permission to the group or to others; root reads and writes the
working copy as its owner does. Turn it on only where root (and so any container run as
root) may read your working copies, which it can anyway on the disk.

### Why the service has no `ProtectSystem` or `PrivateTmp`

Those options, and every other one that gives a service a mount namespace of its own
(`ProtectHome`, `PrivateDevices`, `PrivateMounts`, `ProtectKernelTunables`,
`ReadOnlyPaths`, ...), would make each mount the helper makes visible to the helper
alone: making mounts in the system's namespace is its whole purpose. The service is
hardened otherwise: two capabilities only (`CAP_SYS_ADMIN` to mount and register backing
files, `CAP_DAC_READ_SEARCH` to walk into users' folders and list them), `/dev/fuse` as
its only device, Unix sockets only, a system call filter, no new privileges.

## NixOS

`nixos/urd-privhelper.nix` is a module with the same units:

```nix
imports = [ ./urd-privhelper.nix ];
services.urd-privhelper = {
  enable = true;
  package = urd;          # a package with bin/urd-privhelper
  users = [ "alice" ];    # made members of the group urd
};
```

## macOS

`launchd/io.github.urd-scm.privhelper.plist` is the shape of the daemon on macOS, but the
helper doesn't run there yet (the program says so and exits): installing it brings
nothing for now. macOS has no FUSE in its kernel, and no way to mount on a folder by
descriptor rather than by path, which the helper's checks rely on. Urd works without the
helper on macOS.
