#!/bin/busybox sh

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# PID 1 of the GPU test guest, in the initramfs: mount the root disk and run guest-test.sh there.

/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
while read x; do insmod /mod/$x 2>/dev/null; done </mod/order
for i in 1 2 3 4 5 6 7 8 9 10; do
    [ -b /dev/vda ] && break
    sleep 0.2
done
mount -o ro /dev/vda /root || {
    echo "=== guest: no root"
    reboot -f
}
mount -t tmpfs tmpfs /root/tmp
cp /guest-test.sh /bartool /vbios.bin /root/tmp/ 2>/dev/null
chmod +x /root/tmp/*
for d in proc sys dev; do mount --move /$d /root/$d; done
exec switch_root /root /bin/bash /tmp/guest-test.sh
