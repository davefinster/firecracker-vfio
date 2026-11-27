#!/bin/sh
# Boot microVMs with virtio-rng devices served over vfio-user by other processes.
#
#   boot     a device configured before boot
#   hotplug  boot with one device, hot-plug a second through the API, then hot-unplug it
#   noshare  hot-plugging a vfio-user device into a microVM booted without one is refused
#
# MODES selects which run (default: all three).
#
# vfio-user-rng is built on the vfio_user crate's server, which cannot answer a request for
# ioeventfds, so its devices are attached with "ioeventfds": false.
set -u
# Where vmlinux and initramfs.cpio.gz are, and where sockets and logs go.
DEMO_DIR=${DEMO_DIR:-/demo}
WORK=${WORK:-/tmp}
MODES=${MODES:-boot hotplug noshare}
API=$WORK/fc.sock
LOG=$WORK/fc.log
failed=0

start_rng() { # name
    rm -f "$WORK/$1.sock"
    vfio-user-rng --socket "$WORK/$1.sock" ${VERBOSE:+--verbose} 2>&1 | sed -u "s/^/[$1] /" &
    for _ in $(seq 50); do [ -S "$WORK/$1.sock" ] && return 0; sleep 0.1; done
    echo "server $1 did not start"; return 1
}

stop_rngs() {
    sleep 0.5
    pkill -x vfio-user-rng 2>/dev/null
    sleep 0.2
}

wait_log() { # pattern timeout_s
    i=0
    while ! grep -q "$1" "$LOG" && [ $i -lt $(($2 * 10)) ]; do sleep 0.1; i=$((i + 1)); done
    grep -q "$1" "$LOG"
}

api() { # method path [body]
    code=$(curl -sS --unix-socket "$API" -o "$WORK/api.out" -w '%{http_code}' -X "$1" \
        "http://localhost$2" -H 'Content-Type: application/json' ${3:+-d "$3"})
    echo "=== host: $1 $2 ${3:-} -> $code $(cat "$WORK/api.out")"
    [ "$code" -lt 300 ]
}

vm_config() { # mode devices_json hotplug_ports
    cat > "$WORK/vm.json" <<JSON
{
  "boot-source": {
    "kernel_image_path": "$DEMO_DIR/vmlinux",
    "initrd_path": "$DEMO_DIR/initramfs.cpio.gz",
    "boot_args": "console=ttyS0 reboot=k panic=1 rdinit=/init demo=$1"
  },
  "drives": [],
  "machine-config": { "vcpu_count": 2, "mem_size_mib": 256, "pcie_hotplug_ports": $3 },
  "device-passthrough": $2
}
JSON
}

start_fc() {
    rm -f "$API" "$LOG"
    : > "$LOG"
    firecracker --api-sock "$API" --enable-pci --config-file "$WORK/vm.json" \
        --level "${FC_LOG_LEVEL:-Info}" --show-level --show-log-origin >> "$LOG" 2>&1 &
    FC=$!
    # Follows the log until firecracker exits, then prints the rest.
    tail -s 0.1 -f --pid="$FC" "$LOG" &
    TAIL=$!
}

finish_fc() {
    i=0
    while kill -0 "$FC" 2>/dev/null && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
    kill "$FC" 2>/dev/null
    wait "$FC"
    status=$?
    wait "$TAIL"
    echo "=== host: firecracker exited with $status ==="
    return $status
}

check() { # name result
    if [ "$2" -eq 0 ]; then echo "##### $1: PASS"; else echo "##### $1: FAIL"; failed=1; fi
}

echo "=== host: $(firecracker --version | head -1) ==="
for mode in $MODES; do
    echo
    echo "##### $mode"
    ok=0
    case "$mode" in
    boot)
        start_rng rng0 || ok=1
        vm_config boot "[ { \"id\": \"rng0\", \"socket\": \"$WORK/rng0.sock\", \"ioeventfds\": false } ]" 0
        start_fc
        wait_log 'guest: done' 30 || ok=1
        grep -q 'reading 64 bytes from virtio_rng.0' "$LOG" || ok=1
        grep -q 'virtio0-input' "$LOG" || ok=1
        finish_fc || ok=1
        ;;
    hotplug)
        start_rng rng0 || ok=1
        start_rng rng1 || ok=1
        vm_config hotplug "[ { \"id\": \"rng0\", \"socket\": \"$WORK/rng0.sock\", \"ioeventfds\": false } ]" 1
        start_fc
        wait_log READY-FOR-HOTPLUG 30 || ok=1
        api PUT /device-passthrough/rng1 "{ \"id\": \"rng1\", \"socket\": \"$WORK/rng1.sock\", \"ioeventfds\": false }" || ok=1
        wait_log 'HOTPLUG-OK\|HOTPLUG-TIMEOUT' 30
        grep -q HOTPLUG-OK "$LOG" || ok=1
        api DELETE /device-passthrough/rng1 || ok=1
        wait_log 'UNPLUG-OK\|UNPLUG-TIMEOUT' 30
        grep -q UNPLUG-OK "$LOG" || ok=1
        finish_fc || ok=1
        ;;
    noshare)
        start_rng rng1 || ok=1
        vm_config noshare '[]' 1
        start_fc
        wait_log READY-FOR-HOTPLUG 30 || ok=1
        if api PUT /device-passthrough/rng1 "{ \"id\": \"rng1\", \"socket\": \"$WORK/rng1.sock\", \"ioeventfds\": false }"; then
            ok=1
        fi
        grep -q 'map shared' "$WORK/api.out" || ok=1
        finish_fc || ok=1
        ;;
    esac
    stop_rngs
    check "$mode" $ok
done
exit $failed
