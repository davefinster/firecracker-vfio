#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# seq.sh NAME,END[,hot]...: microVMs one after another on the same GPU, stopping at the
# first in which the driver does not start or a decode is wrong. The run in README.md was
#
#   seq.sh first,unload again,unload hotplug,unload,hot dirty-reboot,reboot after-dirty,unload

show() { tr -d '\r' </tmp/$1.log | grep -E '^=== (host|guest: (modprobe|GPU|unload exit|MODPROBE|DRIVER|NO GPU|rebooting|SPINNING))|ring tests (passed|failed)|\*ERROR\*|timeout|Oops|BUG:' | cut -c1-170; }
ok() { grep -q 'driver=amdgpu' /tmp/$1.log && [ $(grep -c 'checksums IDENTICAL' /tmp/$1.log) = 2 ]; }
run() {
    echo "######## $1"
    T=700 /demo/vm.sh "$1" driver "$3" "$2"
    show $1
    ok $1 || {
        echo "STOP: $1 failed"
        exit 1
    }
}
for x in "$@"; do run ${x%%,*} $(echo $x | cut -d, -f2) $(echo $x | cut -d, -f3); done
