#!/bin/sh

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# host-bind.sh SBDF: hand an idle Intel I226 port to vfio-pci. Run as root on the host.
#
# Refuses a port that has a link, that is not up (its link state cannot be read), that igc
# does not drive, or that shares its IOMMU group.

set -eu
B=${1:?usage: host-bind.sh SBDF}
D=/sys/bus/pci/devices/$B
[ "$(cat $D/vendor):$(cat $D/device)" = 0x8086:0x125c ] && [ "$(basename $(readlink $D/driver))" = igc ] && [ "$(cat $D/net/*/carrier)" = 0 ] || {
    echo "not an idle I226 port, stopping"
    exit 1
}
[ "$(ls $D/iommu_group/devices | wc -l)" = 1 ] || {
    echo "shares its IOMMU group, stopping"
    exit 1
}
modprobe vfio-pci
echo vfio-pci >$D/driver_override
echo $B >$D/driver/unbind
echo $B >/sys/bus/pci/drivers_probe
echo "driver now $(basename $(readlink $D/driver)), group $(basename $(readlink $D/iommu_group))"
ls -l /dev/vfio
