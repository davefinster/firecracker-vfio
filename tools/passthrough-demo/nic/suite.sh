#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# Every NIC scenario, one microVM after another. Logs are /tmp/*.log; summary.sh reads them.

cd /demo
t0=$(date +%s)
./vm.sh fork-hot-rng firecracker nic=hot rng=1
./vm.sh fork-cold-rng firecracker nic=cold rng=1
# kill -9 in the middle of traffic, then use the device again
./vm.sh fork-kill9 firecracker nic=cold rng=0 &
V=$!
for i in $(seq 300); do
    grep -q 'traffic-64 exit' /tmp/fork-kill9.log 2>/dev/null && break
    sleep 0.1
done
sleep 0.4
pkill -9 -x firecracker
echo "=== host: SIGKILLed mid-traffic" >>/tmp/fork-kill9.log
wait $V
./vm.sh fork-after-kill firecracker nic=cold rng=0
./vm.sh upstream-hot firecracker-upstream nic=hot rng=0
# A guest that reboots right after the unplug prints a double fault; one that waits does not.
for r in 1 2; do for b in firecracker firecracker-upstream; do ./vm.sh race-$b-now-$r $b nic=hot rng=0 "loop=0"; done; done
for b in firecracker firecracker-upstream; do ./vm.sh race-$b-settle-1 $b nic=hot rng=0 "loop=0 settle=1"; done
echo "suite took $(($(date +%s) - t0))s"
