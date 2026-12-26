#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# vm.sh NAME none|attach|driver [hot|""] [unload|reboot|spin]
#
# One 4 GiB microVM with the host GPU at $SBDF, which must be bound to vfio-pci, unless the
# stage is none. VBIOS is the file with the GPU's VBIOS image and GPUID its PCI ID if it is
# not 0x1002:0x15bf. With spin, Firecracker is killed (SIGKILL) while the GPU works. T is the
# timeout in tenths of a second. The log is /tmp/NAME.log.

N=$1
ST=$2
HOT=$3
END=${4:-unload}
W=/tmp/$N
rm -rf $W
mkdir -p $W
API=$W/fc.sock
LOG=/tmp/$N.log
: >$LOG
[ $ST = none ] || [ -n "${SBDF:-}" ] || {
    echo "set SBDF to the host GPU's address"
    exit 2
}
# The kernel unpacks concatenated archives, so the VBIOS goes in one of its own.
IR=/demo/ir.cpio.gz
[ -n "${VBIOS:-}" ] && {
    mkdir $W/ir
    cp "$VBIOS" $W/ir/vbios.bin
    (cd $W/ir && echo vbios.bin | cpio -o -H newc 2>/dev/null | gzip -1) | cat $IR - >$W/ir.cpio.gz
    IR=$W/ir.cpio.gz
}
D=""
[ $ST != none ] && [ -z "$HOT" ] && D="{\"id\":\"gpu0\",\"sbdf\":\"$SBDF\"}"
cat >$W/vm.json <<J
{"boot-source":{"kernel_image_path":"/demo/vmlinux","initrd_path":"$IR","boot_args":"console=ttyS0 reboot=k panic=1 rdinit=/init iomem=relaxed stage=$ST end=$END ${GPUID:+gpuid=$GPUID }$HOT"},
"drives":[{"drive_id":"root","path_on_host":"/demo/root.ext4","is_root_device":false,"is_read_only":true}],"machine-config":{"vcpu_count":4,"mem_size_mib":4096,"pcie_hotplug_ports":$([ -n "$HOT" ] && echo 1 || echo 0)},"device-passthrough":[$D]}
J
firecracker --api-sock $API --enable-pci --config-file $W/vm.json --level Info --show-level >>$LOG 2>&1 &
FC=$!
if [ -n "$HOT" ]; then
    for i in $(seq 100); do
        grep -q READY-FOR-PLUG $LOG && break
        sleep 0.1
    done
    echo "=== host: PUT -> $(curl -sS --unix-socket $API -w ' %{http_code}' -X PUT http://localhost/device-passthrough/gpu0 -d "{\"id\":\"gpu0\",\"sbdf\":\"$SBDF\"}")" >>$LOG
fi
if [ $END = spin ]; then
    for i in $(seq 400); do
        grep -q SPINNING $LOG && break
        sleep 0.1
    done
    sleep 2
    kill -9 $FC
    echo "=== host: SIGKILLed while the GPU was transcoding" >>$LOG
fi
for i in $(seq ${T:-1700}); do
    kill -0 $FC 2>/dev/null || break
    sleep 0.1
done
if kill -0 $FC 2>/dev/null; then
    echo "=== host: TIMEOUT, killing" >>$LOG
    kill $FC
    sleep 2
    kill -9 $FC 2>/dev/null
fi
wait $FC
echo "=== host: firecracker exit $?" >>$LOG
