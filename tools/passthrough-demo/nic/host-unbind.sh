#!/bin/sh

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# host-unbind.sh SBDF: give the device back to its own driver. Run as root on the host.

set -u
B=${1:?usage: host-unbind.sh SBDF}
D=/sys/bus/pci/devices/$B
echo >$D/driver_override
[ "$(basename $(readlink $D/driver))" = vfio-pci ] && echo $B >$D/driver/unbind
echo $B >/sys/bus/pci/drivers_probe
sleep 3
echo "driver now $(basename $(readlink $D/driver)), override=$(cat $D/driver_override)"
