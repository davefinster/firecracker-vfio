#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# vm.sh NAME BINARY nic=cold|hot rng=0|1 [ARGS]
#
# One microVM with the host NIC at $SBDF, which must be bound to vfio-pci. BINARY is
# firecracker or firecracker-upstream, ARGS goes on the guest's command line (loop=0,
# settle=1). The log is /tmp/NAME.log.

N=$1
BIN=$2
NIC=${3#nic=}
RNG=${4#rng=}
LOOP=${5:-loop=1}
W=/tmp/$N
rm -rf $W
mkdir -p $W
API=$W/fc.sock
LOG=/tmp/$N.log
: >$LOG
[ -n "${SBDF:-}" ] || {
    echo "set SBDF to the host NIC's address"
    exit 2
}
D=()
[ $NIC = cold ] && D+=("{\"id\":\"nic0\",\"sbdf\":\"$SBDF\"}")
if [ $RNG = 1 ]; then
    vfio-user-rng --socket $W/rng.sock >$W/rng.log 2>&1 &
    RP=$!
    for i in $(seq 50); do
        [ -S $W/rng.sock ] && break
        sleep 0.1
    done
    D+=("{\"id\":\"rng0\",\"socket\":\"$W/rng.sock\",\"ioeventfds\":false}")
fi
cat >$W/vm.json <<J
{"boot-source":{"kernel_image_path":"/demo/vmlinux","initrd_path":"/demo/ir.cpio.gz","boot_args":"console=ttyS0 reboot=k panic=1 rdinit=/init iomem=relaxed nic=$NIC rng=$RNG $LOOP"},
"drives":[],"machine-config":{"vcpu_count":2,"mem_size_mib":512,"pcie_hotplug_ports":$([ $NIC = hot ] && echo 1 || echo 0)},"device-passthrough":[$(
    IFS=,
    echo "${D[*]}"
)]}
J
api() {
    code=$(curl -sS --unix-socket $API -o $W/o -w '%{http_code}' -X $1 http://localhost$2 -H 'Content-Type: application/json' ${3:+-d "$3"})
    echo "=== host: $1 $2 -> $code $(cat $W/o)" | tee -a $LOG
}
wl() {
    for i in $(seq $(($2 * 10))); do
        grep -q "$1" $LOG && return 0
        kill -0 $FC 2>/dev/null || return 1
        sleep 0.1
    done
    return 1
}
$BIN --api-sock $API --enable-pci --config-file $W/vm.json --level Info --show-level >>$LOG 2>&1 &
FC=$!
if [ $NIC = hot ]; then for r in 1 2; do
    wl READY-FOR-PLUG-$r 30 && api PUT /device-passthrough/nic0 "{\"id\":\"nic0\",\"sbdf\":\"$SBDF\"}"
    wl READY-FOR-UNPLUG-$r 45 && api DELETE /device-passthrough/nic0
    wl UNPLUGGED-$r 25
done; fi
for i in $(seq 450); do
    kill -0 $FC 2>/dev/null || break
    sleep 0.1
done
if kill -0 $FC 2>/dev/null; then
    echo "=== host: TIMEOUT, killing" >>$LOG
    kill $FC
fi
wait $FC
echo "=== host: firecracker exit $?" >>$LOG
[ -n "$RP" ] && kill $RP 2>/dev/null
true
