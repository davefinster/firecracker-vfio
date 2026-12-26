#!/bin/sh

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# host-bind.sh SBDF: take an AMD GPU from amdgpu and hand it to vfio-pci, with PCI reset
# turned off. Run as root on the host. The host's console goes blank.
#
# There is no script for the way back: rebooting the host is the safe one.

set -eu
B=${1:?usage: host-bind.sh SBDF}
D=/sys/bus/pci/devices/$B
[ "$(basename $(readlink $D/driver))" = amdgpu ] && [ "$(ls $D/iommu_group/devices | wc -l)" = 1 ] || {
    echo "unexpected state, stopping"
    exit 1
}
# Unbinding amdgpu while something has the GPU open can hang.
for p in $(ls /proc | grep -E '^[0-9]+$'); do ls -l /proc/$p/fd 2>/dev/null | grep -qE '/dev/(dri|kfd|fb)' && {
    echo "in use by $p $(cat /proc/$p/comm)"
    exit 1
}; done
for v in /sys/class/vtconsole/vtcon*; do grep -q 'frame buffer' $v/name && echo 0 >$v/bind; done
# The GPU of an APU offers only a bus reset, and shares its bus with other functions. With no
# method left, Firecracker attaches it without a reset. Leaving reset on is not tested.
echo >$D/reset_method || true
echo "reset methods now: '$(cat $D/reset_method)'"
modprobe vfio-pci disable_idle_d3=1
echo vfio-pci >$D/driver_override
nohup sh -c "echo $B > $D/driver/unbind && echo unbound > /run/gpu-unbind" >/dev/null 2>&1 &
i=0
while [ ! -e /run/gpu-unbind ] && [ $i -lt 30 ]; do
    sleep 1
    i=$((i + 1))
done
[ -e /run/gpu-unbind ] || {
    echo "UNBIND STILL RUNNING after 30s"
    exit 2
}
rm -f /run/gpu-unbind
echo "amdgpu let go after ${i}s"
echo $B >/sys/bus/pci/drivers_probe
echo "driver now $(basename $(readlink $D/driver)), group $(basename $(readlink $D/iommu_group))"
ls /dev/vfio
