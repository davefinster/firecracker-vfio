#!/bin/busybox sh
# PID 1 of the demo guest: report what the vfio-user devices look like from inside, then power
# off. Firecracker exits when the guest reboots. `demo=hotplug` on the kernel command line also
# waits for the host to hot-plug a second device, uses it, and waits for it to be unplugged.
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev

mode=boot
for arg in $(cat /proc/cmdline); do
    case "$arg" in demo=*) mode=${arg#demo=} ;; esac
done

pci_devices() {
    for d in /sys/bus/pci/devices/*; do
        drv=$(basename "$(readlink "$d/driver" 2>/dev/null)" 2>/dev/null)
        echo "$(basename "$d") $(cat "$d/vendor"):$(cat "$d/device") class=$(cat "$d/class") driver=${drv:-none}"
    done
}

rng_count() {
    grep -l 0x1044 /sys/bus/pci/devices/*/device 2>/dev/null | wc -l
}

# wait_for_rngs N: wait up to 20s until there are N virtio-rng PCI devices.
wait_for_rngs() {
    i=0
    while [ "$(rng_count)" -ne "$1" ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i + 1)); done
    [ "$(rng_count)" -eq "$1" ]
}

# use_rng NAME: make NAME the hwrng /dev/hwrng reads from. Another source (an aarch64 guest's
# smccc_trng, say) may be preferred by default.
use_rng() {
    echo "$1" > /sys/class/misc/hw_random/rng_current
    echo "reading 64 bytes from $(cat /sys/class/misc/hw_random/rng_current)"
}

hwrng() {
    echo "available: $(cat /sys/class/misc/hw_random/rng_available 2>/dev/null)"
    echo "current:   $(cat /sys/class/misc/hw_random/rng_current 2>/dev/null)"
}

echo "=== guest: mode $mode ==="
echo "=== guest: PCI devices ==="
pci_devices
echo "=== guest: hw_random ==="
hwrng

if [ "$mode" = boot ]; then
    use_rng virtio_rng.0
    echo "=== guest: 64 bytes from /dev/hwrng ==="
    dd if=/dev/hwrng bs=64 count=1 2>/dev/null | hexdump -C
    echo "=== guest: 1 MiB from /dev/hwrng ==="
    start=$(cut -d' ' -f1 /proc/uptime)
    dd if=/dev/hwrng of=/dev/null bs=4096 count=256 2>&1 | tail -1
    end=$(cut -d' ' -f1 /proc/uptime)
    echo "took ${start}s -> ${end}s uptime"
    echo "=== guest: MSI-X interrupts ==="
    grep -i -E 'virtio|PCI-MSI' /proc/interrupts
fi

if [ "$mode" = hotplug ]; then
    echo "=== guest: READY-FOR-HOTPLUG ==="
    if wait_for_rngs 2; then
        sleep 0.5
        echo "=== guest: after hot-plug ==="
        pci_devices
        hwrng
        use_rng virtio_rng.1
        dd if=/dev/hwrng bs=64 count=1 2>/dev/null | hexdump -C
        grep -i -E 'virtio' /proc/interrupts
        echo "=== guest: HOTPLUG-OK ==="
        if wait_for_rngs 1; then
            echo "=== guest: after hot-unplug ==="
            pci_devices
            hwrng
            echo "=== guest: UNPLUG-OK ==="
        else
            echo "=== guest: UNPLUG-TIMEOUT ==="
        fi
    else
        echo "=== guest: HOTPLUG-TIMEOUT ==="
    fi
fi

if [ "$mode" = noshare ]; then
    # The host tries to hot-plug a vfio-user device into a microVM whose memory it cannot
    # share. Give it a moment, then show nothing arrived.
    echo "=== guest: READY-FOR-HOTPLUG ==="
    sleep 3
    pci_devices
fi

echo "=== guest: done ==="
reboot -f
