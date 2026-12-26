#!/bin/busybox sh

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# PID 1 of the NIC test guest.
#
#   nic=cold  the NIC is there at boot
#   nic=hot   it arrives by hot-plug and leaves again, twice
#   rng=1     also read from a vfio-user virtio-rng device
#   loop=0    skip the PHY loopback traffic
#   settle=1  wait a second before rebooting

/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
echo 4 >/proc/sys/kernel/printk
while read m; do insmod /mod/$m || echo "insmod $m failed"; done </mod/order
nic=cold
rng=0
loop=1
for a in $(cat /proc/cmdline); do case "$a" in nic=*) nic=${a#nic=} ;; rng=*) rng=${a#rng=} ;; loop=*) loop=${a#loop=} ;; esac done
say() { echo "=== guest: $*"; }
devs() { for d in /sys/bus/pci/devices/*; do echo "$(basename $d) $(cat $d/vendor):$(cat $d/device) driver=$(basename "$(readlink $d/driver)" 2>/dev/null)"; done; }
nicaddr() { for d in /sys/bus/pci/devices/*; do [ "$(cat $d/device)" = 0x125c ] && basename $d; done; }
irqs() { grep "$IF" /proc/interrupts | awk '{s=0; for(i=2;i<=3;i++) s+=$i; print $NF"="s}' | tr '\n' ' '; }
nictest() {
    A=$(nicaddr)
    D=/sys/bus/pci/devices/$A
    IF=$(ls $D/net)
    say "NIC at $A is $IF, MAC $(cat /sys/class/net/$IF/address), revision $(cat $D/revision)"
    ethtool -i $IF | grep -E '^(driver|firmware|bus)'
    grep -E '^0x' $D/resource | grep -v 0x0000000000000000
    ip link set $IF up
    sleep 1
    say "MSI-X vectors: $(ls $D/msi_irqs | wc -l) ($(irqs))"
    nicpoke $A regs
    say "software-raised interrupts"
    b=$(irqs)
    nicpoke $A irq 200
    sleep 0.2
    echo "before $b"
    echo "after  $(irqs)"
    say "ethtool offline self-test"
    ethtool -t $IF offline
    say "selftest exit $?"
    sleep 1
    ip link set $IF up
    sleep 1
    if [ $loop = 1 ]; then
        say "PHY loopback"
        nicpoke $A phyloop
        i=0
        while [ "$(cat /sys/class/net/$IF/carrier)" != 1 ] && [ $i -lt 80 ]; do
            sleep 0.1
            i=$((i + 1))
        done
        say "carrier=$(cat /sys/class/net/$IF/carrier) after ${i}00 ms"
        nicpoke $A regs
        if [ "$(cat /sys/class/net/$IF/carrier)" = 1 ]; then
            b=$(irqs)
            for z in 64 512 1500; do
                nicpoke $A traffic $IF 1 $z
                say "traffic-$z exit $?"
            done
            echo "irqs before $b"
            echo "irqs after  $(irqs)"
            ethtool -S $IF | grep -E ' (rx_packets|tx_packets|rx_errors|rx_crc_errors|rx_missed_errors|tx_timeout_count|rx_no_buffer_count):'
        fi
    fi
    ip link set $IF down
}
rngtest() {
    [ $rng = 1 ] || return 0
    echo virtio_rng.0 >/sys/class/misc/hw_random/rng_current
    dd if=/dev/hwrng of=/tmp/r bs=4096 count=256 2>&1 | tail -1
    say "rng $(cat /sys/class/misc/hw_random/rng_current) read $(wc -c </tmp/r) bytes, $(hexdump -v -e '1/4 "%08x\n"' /tmp/r | sort -u | wc -l) distinct words"
}
say "booted $(uname -r), nic=$nic rng=$rng"
devs
rngtest
[ $nic = cold ] && nictest
if [ $nic = hot ]; then
    for round in 1 2; do
        say "READY-FOR-PLUG-$round"
        i=0
        while [ -z "$(nicaddr)" ] && [ $i -lt 200 ]; do
            sleep 0.1
            i=$((i + 1))
        done
        [ -z "$(nicaddr)" ] && say PLUG-TIMEOUT && break
        sleep 1
        devs
        nictest
        rngtest
        say "READY-FOR-UNPLUG-$round"
        i=0
        while [ -n "$(nicaddr)" ] && [ $i -lt 200 ]; do
            sleep 0.1
            i=$((i + 1))
        done
        [ -n "$(nicaddr)" ] && say UNPLUG-TIMEOUT && break
        say "UNPLUGGED-$round"
        devs
    done
    rngtest
fi
grep -q settle=1 /proc/cmdline && sleep 1
dmesg | grep -iE 'BUG|WARNING|Oops|igc.*(error|fail|hang|reset|timeout)|AER' | grep -v 'Command line' | head
say done
reboot -f
