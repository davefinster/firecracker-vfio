#!/bin/bash

# Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
# SPDX-License-Identifier: Apache-2.0

# The GPU test, run in the guest. From the kernel command line:
#
#   stage=none|attach|driver  no GPU | GPU without its driver | amdgpu, then real work
#   hot                       wait for the GPU to be hot-plugged
#   end=unload|reboot|spin    unload amdgpu | reboot with it loaded | transcode until killed
#   gpuid=VENDOR:DEVICE       the GPU's PCI ID, 0x1002:0x15bf (Phoenix) by default

export PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/tmp XDG_RUNTIME_DIR=/tmp
exec </dev/console >/dev/console 2>&1
mount -t tmpfs tmpfs /run
mount -t debugfs debugfs /sys/kernel/debug
echo 4 >/proc/sys/kernel/printk
stage=none
for a in $(cat /proc/cmdline); do case $a in stage=*) stage=${a#stage=} ;; esac done
say() { echo "=== guest: $*"; }
fin() {
    say "amdgpu/IOMMU kernel messages"
    dmesg | grep -iE 'amdgpu|\[drm\]|BUG|Oops|WARNING|hung' | tail -${1:-70} | cut -c1-190
    say done
    sync
    /bin/busybox reboot -f
}
ID=0x1002:0x15bf
for a in $(cat /proc/cmdline); do case $a in gpuid=*) ID=${a#gpuid=} ;; esac done
gpu() { for d in /sys/bus/pci/devices/*; do [ "$(cat $d/vendor):$(cat $d/device)" = "$ID" ] && basename $d; done; }
say "booted $(uname -r) stage=$stage mem=$(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo)MiB vbios=$(stat -c %s /tmp/vbios.bin 2>/dev/null || echo none)"
lspci -nn
[ $stage = none ] && {
    ffmpeg -v error -i /clip/h264.mp4 -pix_fmt nv12 -f framemd5 /tmp/cpu && cmp /tmp/cpu /clip/h264.ref && say "CPU decode matches reference"
    ls /lib/firmware/amdgpu | wc -l
    fin
}
if grep -q ' hot' /proc/cmdline; then
    say READY-FOR-PLUG
    for i in $(seq 200); do
        [ -n "$(gpu)" ] && break
        sleep 0.1
    done
    sleep 0.5
fi
end=unload
for a in $(cat /proc/cmdline); do case $a in end=*) end=${a#end=} ;; esac done
G=$(gpu)
[ -z "$G" ] && {
    say "NO GPU"
    fin
}
D=/sys/bus/pci/devices/$G
lspci -vvs $G | grep -E 'Region|MSI|LnkSta:|Expansion'
echo 1 >$D/enable
say "BARs"
/tmp/bartool regs $G 5 4
/tmp/bartool load /tmp/vbios.bin $G
say "vbios-load exit $?"
/tmp/bartool sweep $G
say "sweep exit $?"
[ $stage = attach ] && fin
# No display, no GPU reset when a job hangs, no runtime PM, no GFXOFF.
say "loading amdgpu"
t0=$(date +%s.%N)
modprobe amdgpu dc=0 gpu_recovery=0 runpm=0 ppfeaturemask=0xfff73fff &
M=$!
for i in $(seq 450); do
    kill -0 $M 2>/dev/null || break
    sleep 0.1
done
if kill -0 $M 2>/dev/null; then
    say "MODPROBE-STUCK"
    cat /proc/$M/stack
    fin 120
fi
wait $M
say "modprobe exit $? after $(echo "$(date +%s.%N) $t0" | awk '{printf "%.1f",$1-$2}')s; driver=$(basename $(readlink $D/driver) 2>/dev/null) nodes=$(ls /dev/dri 2>/dev/null | tr '\n' ' ')"
[ -e /dev/dri/renderD128 ] || {
    say "DRIVER-FAILED"
    fin 120
}
say "interrupts"
grep amdgpu /proc/interrupts
X=$(ls -d /sys/kernel/debug/dri/*/amdgpu_test_ib 2>/dev/null | head -1)
say "ring tests"
[ -n "$X" ] && timeout 30 cat $X
V=/dev/dri/renderD128
export LIBVA_DRIVER_NAME=radeonsi
say "vainfo"
timeout 20 vainfo --display drm --device $V 2>/dev/null | grep -E 'Driver version|H264High |HEVCMain |AV1'
say "vulkan"
timeout 20 vulkaninfo --summary 2>/dev/null | grep -E 'deviceName|driverInfo|deviceType' | head -6
for c in h264 hevc; do
    s=$(date +%s%N)
    timeout 40 ffmpeg -v error -hwaccel vaapi -hwaccel_device $V -hwaccel_output_format vaapi -i /clip/$c.mp4 -vf hwdownload,format=nv12 -f framemd5 /tmp/$c.gpu
    r=$?
    e=$((($(date +%s%N) - s) / 1000000))
    if cmp -s /tmp/$c.gpu /clip/$c.ref; then q=IDENTICAL; else q=DIFFERENT; fi
    say "GPU decode $c: exit $r, ${e} ms for $(grep -vc '^#' /tmp/$c.gpu) frames, checksums $q"
done
for c in h264 hevc; do
    s=$(date +%s%N)
    timeout 40 ffmpeg -v error -y -hwaccel vaapi -hwaccel_device $V -hwaccel_output_format vaapi -i /clip/h264.mp4 -c:v ${c}_vaapi -b:v 12M /tmp/enc.$c.mp4
    r=$?
    e=$((($(date +%s%N) - s) / 1000000))
    p=$(ffmpeg -i /tmp/enc.$c.mp4 -i /clip/h264.mp4 -lavfi '[0:v]crop=1920:1080:0:0[a];[a][1:v]psnr' -f null - 2>&1 | grep -oE 'average:[0-9.a-z]+')
    p="$p size $(ffprobe -v error -select_streams v -show_entries stream=width,height -of csv=p=0 /tmp/enc.$c.mp4)"
    say "GPU transcode h264->$c: exit $r, ${e} ms, $(stat -c %s /tmp/enc.$c.mp4) bytes, PSNR $p"
done
say "interrupts after"
grep amdgpu /proc/interrupts
[ $end = reboot ] && {
    say "rebooting with amdgpu loaded"
    fin 6
}
if [ $end = spin ]; then
    say SPINNING
    while :; do ffmpeg -v error -y -hwaccel vaapi -hwaccel_device $V -hwaccel_output_format vaapi -i /clip/h264.mp4 -c:v hevc_vaapi -b:v 12M /tmp/s.mp4; done
fi
say "unloading amdgpu"
timeout 40 modprobe -r amdgpu
say "unload exit $?"
fin 6
