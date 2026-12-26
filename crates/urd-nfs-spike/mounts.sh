#!/usr/bin/env bash
# The real mounts of the comparison, on a Linux machine with passwordless sudo: the workspace
# served over NFSv3 by each layer and mounted by the kernel's client, beside the daemon's FUSE
# mount and a folder of the disk. Prints `RESULT` lines; unmounts and stops what it started on
# exit.
#
# Sections (all by default, or those named): proto model restart stale bench

set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${BIN:-$ROOT/target/release/urd-nfs-spike}
W=${W:-$ROOT/target/nfs-spike-run}
PORT=${PORT:-20490}
MNT=$W/mnt
ROUNDS=${ROUNDS:-3}
SECTIONS=${*:-proto model restart stale bench}
SERVER_PID=

mkdir -p "$W" "$MNT"

cleanup() {
    if mountpoint -q "$MNT"; then
        sudo umount -f -l "$MNT" 2>/dev/null || fusermount3 -u -z "$MNT" 2>/dev/null
    fi
    if [ -n "$SERVER_PID" ]; then
        kill -TERM "$SERVER_PID" 2>/dev/null
        wait "$SERVER_PID" 2>/dev/null
    fi
    if [ -f "$W/restarted.pid" ]; then
        kill -TERM "$(cat "$W/restarted.pid")" 2>/dev/null
    fi
}
trap cleanup EXIT

NFS_OPTS="vers=3,proto=tcp,port=$PORT,mountport=$PORT,mountproto=tcp,mountvers=3,nolock,soft,timeo=100,retrans=3,rsize=1048576,wsize=1048576"

log() { echo "== $*"; }

# start_server LAYER BASE NEXT STATE [ARGS...]: starts the server, waits for its ready line.
start_server() {
    local layer=$1 base=$2 next=$3 state=$4
    shift 4
    local nextargs=()
    if [ -n "$next" ]; then nextargs=(--next "$next"); fi
    : >"$W/server.out"
    "$BIN" serve --layer "$layer" --base "$base" "${nextargs[@]}" --state "$state" \
        --port "$PORT" --control "$W/control" --repo "$ROOT" --mountpoint "$MNT" "$@" \
        >"$W/server.out" 2>"$W/server.err" &
    SERVER_PID=$!
    for _ in $(seq 1 1800); do
        if grep -q '^ready' "$W/server.out" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "the server died:"
            cat "$W/server.err"
            SERVER_PID=
            return 1
        fi
        sleep 0.1
    done
    echo "the server never got ready"
    return 1
}

stop_server() {
    if [ -n "$SERVER_PID" ]; then
        kill -TERM "$SERVER_PID" 2>/dev/null
        wait "$SERVER_PID" 2>/dev/null
        # A server the restart started is not this shell's child: wait for it to be gone.
        for _ in $(seq 1 100); do
            kill -0 "$SERVER_PID" 2>/dev/null || break
            sleep 0.1
        done
        SERVER_PID=
    fi
}

mount_nfs() {
    local extra=${1:-}
    sudo mount -t nfs -o "$NFS_OPTS${extra:+,$extra}" 127.0.0.1:/ "$MNT"
}

unmount_nfs() {
    sudo umount "$MNT" 2>/dev/null || sudo umount -f -l "$MNT"
}

drop_caches() {
    sync
    echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null
}

fresh_state() {
    rm -rf "$W/state"
    echo "$W/state"
}

# serve_and_mount TARGET BASE [NEXT] [NFS-EXTRA] [SERVER ARGS...]: a fresh workspace, served
# and mounted at $MNT (TARGET: ours, nfsserve, nfsserve-stable, fuse).
serve_and_mount() {
    local target=$1 base=$2 next=${3:-} extra=${4:-}
    shift 4 2>/dev/null || shift $#
    local state
    state=$(fresh_state)
    start_server "$target" "$base" "$next" "$state" "$@" || return 1
    if [ "$target" != fuse ]; then
        mount_nfs "$extra" || return 1
    fi
}

unmount_and_stop() {
    local target=$1
    if [ "$target" != fuse ]; then
        unmount_nfs
    fi
    stop_server
}

section() { [[ " $SECTIONS " == *" $1 "* ]]; }

uname -a
mount.nfs -V 2>&1 | head -1 || true
nproc
free -g | head -2

# ---------------------------------------------------------------------------------------
if section proto; then
    log "protocol-level latency, no kernel between (generated tree)"
    for layer in ours nfsserve; do
        # Each kind of call on a fresh server, then one kind sustained, then threads and a
        # large read.
        for op in null getattr lookup access read4k readdirplus; do
            start_server "$layer" gen-small "" "$(fresh_state)" || exit 1
            "$BIN" proto --addr "127.0.0.1:$PORT" --label "$layer" --only "$op" --count 5000 | sed 's/^/RESULT /'
            stop_server
        done
        start_server "$layer" gen-small "" "$(fresh_state)" || exit 1
        "$BIN" proto --addr "127.0.0.1:$PORT" --label "$layer sustained" --only getattr --count 40000 | sed 's/^/RESULT /'
        stop_server
        start_server "$layer" gen "" "$(fresh_state)" || exit 1
        "$BIN" proto --addr "127.0.0.1:$PORT" --label "$layer" --only parallel,big --count 10000 | sed 's/^/RESULT /'
        stop_server
    done
fi

# ---------------------------------------------------------------------------------------
if section model; then
    log "model check through real mounts: random calls, the same on a folder of the disk"
    for seed in 1 2 3; do
        spec="model:$seed:64"
        for target in fuse ours nfsserve; do
            rm -rf "$W/model"
            "$BIN" materialize --base "$spec" --to "$W/model" || exit 1
            state=$(fresh_state)
            start_server "$target" "$spec" "" "$state" || exit 1
            if [ "$target" != fuse ]; then mount_nfs || exit 1; fi
            nfsflag=()
            if [ "$target" != fuse ]; then nfsflag=(--nfs); fi
            "$BIN" model --mount "$MNT" --model "$W/model" --cases 64 --steps 80 --seed "$seed" "${nfsflag[@]}" |
                sed "s/^/RESULT model $target seed=$seed /"
            # The tree once the server has stopped and started again on the same state.
            unmount_and_stop "$target"
            start_server "$target" "$spec" "" "$state" || exit 1
            if [ "$target" != fuse ]; then mount_nfs || exit 1; fi
            "$BIN" compare --a "$MNT" --b "$W/model" 2>&1 | tail -3 | sed "s/^/RESULT model-restart $target seed=$seed /"
            unmount_and_stop "$target"
        done
    done
fi

# ---------------------------------------------------------------------------------------
if section restart; then
    log "a restart of the server under a mount that stays"
    for target in ours nfsserve nfsserve-stable; do
        state=$(fresh_state)
        start_server "$target" gen-small "" "$state" || exit 1
        mount_nfs || exit 1
        cat >"$W/restart.sh" <<EOF
"$BIN" serve --layer $target --base gen-small --state "$state" --port $PORT --control "$W/control" --repo "$ROOT" >"$W/server2.out" 2>"$W/server2.err" &
echo \$! >"$W/restarted.pid"
for _ in \$(seq 1 600); do grep -q '^ready' "$W/server2.out" 2>/dev/null && exit 0; sleep 0.1; done
exit 1
EOF
        old=$SERVER_PID
        "$BIN" restart --mount "$MNT" --pid "$old" --script "$W/restart.sh" | sed "s/^/RESULT restart $target /"
        wait "$old" 2>/dev/null
        SERVER_PID=$(cat "$W/restarted.pid")
        rm -f "$W/restarted.pid"
        unmount_nfs
        stop_server
    done
fi

# ---------------------------------------------------------------------------------------
if section stale; then
    log "stale reads after a move of the base"
    # (target, options) pairs: NFS mount options, or the server's touch of the changed paths.
    for trees in "gen-small gen-small-next" "git:HEAD~100 git:HEAD"; do
        set -- $trees
        base=$1
        next=$2
        for variant in fuse ours:default ours:actimeo=1 ours:actimeo=0 ours:touch ours:lookupcache=none,actimeo=0 nfsserve:default nfsserve:touch; do
            target=${variant%%:*}
            opt=${variant#*:}
            extra=""
            args=()
            case "$opt" in
            default | fuse) ;;
            touch) args=(--touch "$MNT") ;;
            *) extra=$opt ;;
            esac
            if ! serve_and_mount "$target" "$base" "$next" "$extra" "${args[@]}"; then
                echo "RESULT stale $variant $base: could not mount"
                stop_server
                continue
            fi
            "$BIN" stale --mount "$MNT" --control "$W/control" --base "$base" --next "$next" \
                --repo "$ROOT" --hold 100 --timeout 75 | sed "s/^/RESULT stale $variant $base /"
            unmount_and_stop "$target"
        done
    done
fi

# ---------------------------------------------------------------------------------------
if section bench; then
    log "measurements: cold (fresh server, mount and page cache) and warm (again at once)"
    rm -rf "$W/ext4-gen" "$W/ext4-urd"
    "$BIN" materialize --base gen --to "$W/ext4-gen" || exit 1
    "$BIN" materialize --base git:HEAD --to "$W/ext4-urd" --repo "$ROOT" || exit 1
    for round in $(seq 1 "$ROUNDS"); do
        for spec in gen git:HEAD; do
            workloads="find ls stat read1000"
            if [ "$spec" = gen ]; then workloads="$workloads big"; fi
            for workload in $workloads; do
                for target in ext4 fuse ours nfsserve ours-ac0; do
                    if [ "$target" = ours-ac0 ] && [ "$round" != 1 ]; then continue; fi
                    label="$target $spec r$round"
                    if [ "$target" = ext4 ]; then
                        dir=$W/ext4-gen
                        if [ "$spec" != gen ]; then dir=$W/ext4-urd; fi
                        drop_caches
                        "$BIN" bench --dir "$dir" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label cold" | sed 's/^/RESULT /'
                        "$BIN" bench --dir "$dir" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label warm" | sed 's/^/RESULT /'
                        continue
                    fi
                    serve_target=$target
                    extra=""
                    if [ "$target" = ours-ac0 ]; then
                        serve_target=ours
                        extra="actimeo=0"
                    fi
                    serve_and_mount "$serve_target" "$spec" "" "$extra" || exit 1
                    drop_caches
                    "$BIN" bench --dir "$MNT" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label cold" | sed 's/^/RESULT /'
                    "$BIN" bench --dir "$MNT" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label warm" | sed 's/^/RESULT /'
                    if [ "$serve_target" = ours ]; then
                        echo "RESULT stats $label $workload $(timeout 5 "$BIN" ask --control "$W/control" --command stats 2>/dev/null || true)"
                    fi
                    unmount_and_stop "$serve_target"
                done
            done
        done
    done
    log "writes: 64 MiB in 1 MiB pieces, then fsync"
    for target in ext4 fuse ours nfsserve nfsserve-sync; do
        for round in 1 2 3; do
            if [ "$target" = ext4 ]; then
                "$BIN" bench --dir "$W/ext4-gen" --workload write --label "$target r$round" | sed 's/^/RESULT /'
                continue
            fi
            serve_target=$target
            args=()
            if [ "$target" = nfsserve-sync ]; then
                serve_target=nfsserve
                args=(--sync-writes)
            fi
            serve_and_mount "$serve_target" gen-small "" "" "${args[@]}" || exit 1
            "$BIN" bench --dir "$MNT" --workload write --label "$target r$round" | sed 's/^/RESULT /'
            unmount_and_stop "$serve_target"
        done
    done
fi

log "done"
