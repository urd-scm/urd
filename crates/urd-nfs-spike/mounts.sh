#!/usr/bin/env bash
# The real mounts of the comparison, on Linux or macOS with passwordless sudo: the workspace
# served over NFSv3 by each layer and mounted by the kernel's client, beside the daemon's FUSE
# mount and a folder of the disk. Prints `RESULT` lines; unmounts and stops what it started on
# exit.
#
# Sections (all by default, or those named): proto model listing restart stale bench writes
#
# Targets: fuse; ours; ours-stable (the overlay made durable before a change of names or
# attributes is answered); nfsserve (handles of the process); nfsserve-stable (handles of the
# workspace); nfsserve-stable-sync (and durable before a change or a write is answered).

set -o pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${BIN:-$ROOT/target/release/urd-nfs-spike}
W=${W:-$ROOT/target/nfs-spike-run}
PORT=${PORT:-20490}
MNT=$W/mnt
CONTROL=${CONTROL:-$W/control}
ROUNDS=${ROUNDS:-3}
SECTIONS=${*:-${NFS_SPIKE_SECTIONS:-proto model listing restart stale bench writes}}
SERVER_PID=

mkdir -p "$W" "$MNT"

OS=$(uname)
if [ "$OS" = Darwin ]; then
    DISK=apfs
    NFS_OPTS="vers=3,tcp,port=$PORT,mountport=$PORT,nolocks,locallocks,soft,rsize=1048576,wsize=1048576"
    DROP="sudo purge"
    is_mounted() { mount | grep -q " on $MNT "; }
    force_unmount() { sudo umount -f "$MNT"; }
else
    DISK=ext4
    NFS_OPTS="vers=3,proto=tcp,port=$PORT,mountport=$PORT,mountproto=tcp,mountvers=3,nolock,soft,timeo=100,retrans=3,rsize=1048576,wsize=1048576"
    DROP="echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null"
    is_mounted() { mountpoint -q "$MNT"; }
    force_unmount() { sudo umount -f -l "$MNT" 2>/dev/null || fusermount3 -u -z "$MNT" 2>/dev/null; }
fi

# The daemon's FUSE mount is Linux's only.
skip() { [ "$1" = fuse ] && [ "$OS" = Darwin ]; }

cleanup() {
    if is_mounted; then
        force_unmount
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

log() { echo "== $*"; }

# A command stopped after N seconds (no `timeout` on macOS).
within() {
    local secs=$1
    shift
    perl -e 'alarm shift; exec @ARGV' "$secs" "$@"
}

# The same, by SIGKILL on Linux: a process waiting on a hard mount wakes only for a fatal
# signal.
within_kill() {
    if [ "$OS" = Darwin ]; then
        within "$@"
    else
        local secs=$1
        shift
        timeout -s KILL "$secs" "$@"
    fi
}

now_ms() { perl -MTime::HiRes=time -e 'printf "%.0f\n", time * 1000'; }

layer_of() {
    case $1 in
    ours*) echo ours ;;
    nfsserve-stable*) echo nfsserve-stable ;;
    nfsserve*) echo nfsserve ;;
    *) echo "$1" ;;
    esac
}

args_of() {
    case $1 in
    ours-stable) echo --stable-meta ;;
    nfsserve-stable-sync) echo --stable-meta --sync-writes ;;
    *) echo "" ;;
    esac
}

# start_server TARGET BASE NEXT STATE [ARGS...]: starts the server, waits for its ready line.
start_server() {
    local target=$1 base=$2 next=$3 state=$4
    shift 4
    local nextargs=()
    if [ -n "$next" ]; then nextargs=(--next "$next"); fi
    : >"$W/server.out"
    # shellcheck disable=SC2046
    "$BIN" serve --layer "$(layer_of "$target")" $(args_of "$target") --base "$base" "${nextargs[@]}" \
        --state "$state" --port "$PORT" --control "$CONTROL" --repo "$ROOT" --mountpoint "$MNT" "$@" \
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

# As root, stopped by SIGKILL after N seconds: an unmount can wait on the server for good.
sudo_within() {
    local secs=$1
    shift
    if [ "$OS" = Darwin ]; then
        sudo perl -e 'alarm shift; exec @ARGV' "$secs" "$@"
    else
        sudo timeout -s KILL "$secs" "$@"
    fi
}

unmount_nfs() {
    sudo_within 60 umount "$MNT" 2>/dev/null || force_unmount
}

drop_caches() {
    sync
    eval "$DROP"
}

fresh_state() {
    rm -rf "$W/state"
    echo "$W/state"
}

# serve_and_mount TARGET BASE NEXT NFS-EXTRA [SERVER ARGS...]: a fresh workspace, served and
# mounted at $MNT.
serve_and_mount() {
    local target=$1 base=$2 next=$3 extra=$4
    shift 4
    start_server "$target" "$base" "$next" "$(fresh_state)" "$@" || return 1
    if [ "$target" != fuse ]; then
        mount_nfs "$extra" || return 1
    fi
}

unmount_and_stop() {
    if [ "$1" != fuse ]; then
        unmount_nfs
    fi
    stop_server
}

section() { [[ " $SECTIONS " == *" $1 "* ]]; }

uname -a
if [ "$OS" = Darwin ]; then
    sw_vers
    sysctl -n hw.ncpu hw.memsize
else
    mount.nfs -V 2>&1 | head -1 || true
    nproc
    free -g | head -2
fi

# ---------------------------------------------------------------------------------------
if section proto; then
    log "protocol-level latency, no kernel between"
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
        for target in fuse ours ours-stable nfsserve; do
            if skip "$target"; then continue; fi
            rm -rf "$W/model"
            "$BIN" materialize --base "$spec" --to "$W/model" || exit 1
            state=$(fresh_state)
            start_server "$target" "$spec" "" "$state" || exit 1
            nfsflag=()
            if [ "$target" != fuse ]; then
                mount_nfs || exit 1
                nfsflag=(--nfs)
            fi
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
if section listing; then
    log "a folder of 5,000 names listed through the mount, then removed"
    rm -rf "$W/disk-wide"
    "$BIN" materialize --base wide --to "$W/disk-wide" || exit 1
    for target in ext4 fuse ours nfsserve; do
        if skip "$target"; then continue; fi
        if [ "$target" = ext4 ]; then
            dir=$W/disk-wide
        else
            serve_and_mount "$target" wide "" "" || exit 1
            dir=$MNT
        fi
        label=${target/ext4/$DISK}
        for how in "ls" "ls -l" "find"; do
            # shellcheck disable=SC2086
            within 120 $how "$dir/wide" >"$W/listing.out" 2>"$W/listing.err"
            status=$?
            echo "RESULT listing $label $how lines=$(wc -l <"$W/listing.out" | tr -d ' ') status=$status err=$(head -c 200 "$W/listing.err" | tr '\n' ' ')"
        done
        for tree in wide deep; do
            start=$(now_ms)
            within 120 rm -rf "$dir/$tree" 2>"$W/listing.err"
            status=$?
            end=$(now_ms)
            left=$(find "$dir/$tree" 2>/dev/null | wc -l | tr -d ' ')
            echo "RESULT listing $label rm -rf $tree status=$status ms=$((end - start)) left=$left err=$(head -c 200 "$W/listing.err" | tr '\n' ' ')"
        done
        if [ "$target" = ext4 ]; then
            rm -rf "$W/disk-wide"
        else
            unmount_and_stop "$target"
        fi
    done
fi

# ---------------------------------------------------------------------------------------
if section stale; then
    log "stale reads after a move of the base"
    # Each kind of check alone (a list or an open refreshes what the client caches for the
    # others), then all of them, on the generated tree; then all of them on the repository.
    runs=(
        "stat fuse" "stat ours" "stat ours:age=30" "stat ours:actimeo=1" "stat ours:touch" "stat nfsserve"
        "held fuse" "held ours" "held ours:age=30" "held ours:touch" "held nfsserve"
        "list fuse" "list ours" "list ours:touch" "list nfsserve"
        "read fuse" "read ours" "read nfsserve"
        "all fuse" "all ours" "all ours:actimeo=0" "all ours:touch" "all nfsserve" "all nfsserve:touch"
    )
    for trees in "gen-small gen-small-next" "git:HEAD~100 git:HEAD"; do
        read -r base next <<<"$trees"
        for run in "${runs[@]}"; do
            read -r probe variant <<<"$run"
            if [ "$base" != gen-small ] && [ "$probe" != all ]; then continue; fi
            target=${variant%%:*}
            if skip "$target"; then continue; fi
            opt=""
            if [[ "$variant" == *:* ]]; then opt=${variant#*:}; fi
            extra=""
            args=()
            stale_args=()
            case "$opt" in
            "") ;;
            touch) args=(--touch "$MNT") ;;
            age=*) stale_args=(--age "${opt#age=}") ;;
            *) extra=$opt ;;
            esac
            if ! serve_and_mount "$target" "$base" "$next" "$extra" "${args[@]}"; then
                echo "RESULT stale $variant $base: could not mount"
                stop_server
                continue
            fi
            "$BIN" stale --mount "$MNT" --control "$CONTROL" --base "$base" --next "$next" \
                --repo "$ROOT" --hold 100 --timeout 90 --probe "$probe" "${stale_args[@]}" |
                sed "s/^/RESULT stale $probe $variant $base /"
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
                for target in ext4 fuse ours nfsserve ours-ac0 ours-rdirplus; do
                    if skip "$target"; then continue; fi
                    case "$target" in
                    ours-ac0 | ours-rdirplus) if [ "$round" != 1 ]; then continue; fi ;;
                    esac
                    if [ "$target" = ours-rdirplus ] && [ "$OS" != Darwin ]; then continue; fi
                    label="${target/ext4/$DISK} $spec r$round"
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
                    case "$target" in
                    ours-ac0) serve_target=ours extra="actimeo=0" ;;
                    # The macOS client lists with READDIR and looks each name up unless asked.
                    ours-rdirplus) serve_target=ours extra="rdirplus" ;;
                    esac
                    serve_and_mount "$serve_target" "$spec" "" "$extra" || exit 1
                    drop_caches
                    "$BIN" bench --dir "$MNT" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label cold" | sed 's/^/RESULT /'
                    "$BIN" bench --dir "$MNT" --base "$spec" --repo "$ROOT" --workload "$workload" --label "$label warm" | sed 's/^/RESULT /'
                    if [ "$serve_target" = ours ]; then
                        echo "RESULT stats $label $workload $("$BIN" ask --control "$CONTROL" --command stats 2>/dev/null || true)"
                    fi
                    unmount_and_stop "$serve_target"
                done
            done
        done
    done
fi

# ---------------------------------------------------------------------------------------
if section writes; then
    log "writes: 64 MiB in 1 MiB pieces then fsync; changes of names and attributes (meta)"
    mkdir -p "$W/ext4-w"
    for round in 1 2 3; do
        for workload in write meta; do
            for target in ext4 fuse ours ours-stable nfsserve nfsserve-stable-sync; do
                if skip "$target"; then continue; fi
                if [ "$target" = ext4 ]; then
                    "$BIN" bench --dir "$W/ext4-w" --workload "$workload" --label "$DISK r$round" | sed 's/^/RESULT /'
                    continue
                fi
                serve_and_mount "$target" gen-small "" "" || exit 1
                "$BIN" bench --dir "$MNT" --workload "$workload" --label "$target r$round" | sed 's/^/RESULT /'
                unmount_and_stop "$target"
            done
        done
    done
fi

# ---------------------------------------------------------------------------------------
if section restart; then
    log "a restart of the server under a mount that stays: a stop (TERM) and a crash (KILL)"
    for case in ours:TERM ours:KILL ours-stable:KILL nfsserve:TERM nfsserve-stable:TERM nfsserve-stable:KILL nfsserve-stable-sync:KILL; do
        target=${case%%:*}
        signal=${case#*:}
        state=$(fresh_state)
        start_server "$target" gen-small "" "$state" || exit 1
        # macOS: hard, the client waits for the server to come back. Linux: soft with long
        # timeouts, since a check left waiting there on written pages could not be stopped.
        if [ "$OS" = Darwin ]; then
            mount_nfs hard || exit 1
        else
            mount_nfs timeo=300,retrans=2 || exit 1
        fi
        # The new server on the same state. The check then times its first call, drops what
        # the client keeps of what is not open (written pages stay), and asks the new server.
        cat >"$W/restart.sh" <<EOF
"$BIN" serve --layer $(layer_of "$target") $(args_of "$target") --base gen-small --state "$state" --port $PORT --control "$CONTROL" --repo "$ROOT" >"$W/server2.out" 2>"$W/server2.err" &
echo \$! >"$W/restarted.pid"
started=\$(perl -MTime::HiRes=time -e 'printf "%.0f", time * 1000')
for _ in \$(seq 1 1800); do
    if grep -q '^ready' "$W/server2.out" 2>/dev/null; then
        ready=\$(perl -MTime::HiRes=time -e 'printf "%.0f", time * 1000')
        echo "ready_after_ms=\$((ready - started))" >"$W/restart-timing"
        exit 0
    fi
    sleep 0.1
done
exit 1
EOF
        old=$SERVER_PID
        rm -f "$W/restart-timing"
        "$BIN" restart --mount "$MNT" --pid "$old" --script "$W/restart.sh" --signal "$signal" --drop "$DROP" >"$W/restart.out" &
        check=$!
        # A watchdog: what the check, the servers and the sockets are doing if it lasts.
        (
            sleep 300
            if kill -0 "$check" 2>/dev/null; then
                echo "RESULT restart $target $signal still running after 300 s:"
                ps -eo pid,stat,wchan:32,args 2>/dev/null | grep -E 'urd-nfs-spike|PID' | grep -v grep
                ss -tanp 2>/dev/null | grep ":$PORT" | head -10
                sudo cat "/proc/$check/stack" 2>/dev/null | head -20
                kill -KILL "$check" 2>/dev/null
            fi
        ) &
        watchdog=$!
        wait "$check"
        status=$?
        kill "$watchdog" 2>/dev/null
        wait "$watchdog" 2>/dev/null
        sed "s/^/RESULT restart $target $signal /" "$W/restart.out"
        if [ "$status" != 0 ]; then
            echo "RESULT restart $target $signal ended with status $status"
        fi
        echo "RESULT restart $target $signal timing $(cat "$W/restart-timing" 2>/dev/null) | $(head -1 "$W/server2.out") | $(tail -2 "$W/server2.err" | tr '\n' ' ')"
        echo "-- the old server's end"
        for _ in $(seq 1 100); do
            kill -0 "$old" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$old" 2>/dev/null; then
            echo "RESULT restart $target $signal the old server still runs 10 s later"
            kill -KILL "$old" 2>/dev/null
        fi
        wait "$old" 2>/dev/null
        SERVER_PID=$(cat "$W/restarted.pid")
        rm -f "$W/restarted.pid"
        echo "-- unmount"
        start=$(now_ms)
        unmount_nfs
        echo "RESULT restart $target $signal unmounted in $(($(now_ms) - start)) ms"
        echo "-- the new server's end"
        stop_server
    done
fi

log "done"
