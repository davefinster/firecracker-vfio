# syntax=docker/dockerfile:1
# The GPU test: this Firecracker, a Debian guest kernel, and a Debian root disk with ffmpeg,
# Mesa and the firmware of AMD's Phoenix GPUs. x86_64 only.
#
#   docker buildx build --platform linux/amd64 --build-arg DEMO=REGISTRY/vfio-user-demo:dev \
#       --output type=image,name=REGISTRY/passthrough-demo:gpu,push=true tools/passthrough-demo/gpu

# The image tools/vfio-user-demo/Dockerfile builds: firecracker comes from it.
ARG DEMO
FROM ${DEMO} AS demo
FROM golang:1.26 AS bartool
COPY bartool.go /src/
RUN CGO_ENABLED=0 go build -o /bartool /src/bartool.go
FROM debian:trixie AS rootfs
RUN sed -i 's/^Components: .*/Components: main non-free-firmware/' /etc/apt/sources.list.d/debian.sources && apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends linux-image-amd64 firmware-amd-graphics kmod pciutils procps \
      ffmpeg vainfo mesa-va-drivers mesa-vulkan-drivers vulkan-tools libdrm-tests busybox-static xxd >/dev/null && \
    rm -rf /var/lib/apt/lists/* /usr/share/doc /usr/share/man /usr/share/locale /boot/initrd* && \
    cd /lib/firmware && find . -type f -o -type l | grep -vE 'amdgpu/(gc_11_0_1|psp_13_0_4|psp_13_0_11_toc|sdma_6_0_1|vcn_4_0_2|dcn_3_1_4)' | xargs rm -f; ls /lib/firmware/amdgpu; test -z "$(find /lib/firmware -xtype l)"; du -sh / --exclude=/proc --exclude=/sys 2>/dev/null
# a clip and its reference checksums, made once on the CPU
RUN mkdir /clip && cd /clip && ffmpeg -v error -f lavfi -i testsrc2=size=1920x1080:rate=30 -t 10 -pix_fmt yuv420p -c:v libx264 -preset fast -g 30 h264.mp4 && \
    ffmpeg -v error -f lavfi -i testsrc2=size=1920x1080:rate=30 -t 10 -pix_fmt yuv420p -c:v libx265 -x265-params log-level=error -preset fast hevc.mp4 && \
    for c in h264 hevc; do ffmpeg -v error -i $c.mp4 -pix_fmt nv12 -f framemd5 $c.ref; done; ls -la
FROM debian:trixie
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates procps kmod file binutils xz-utils zstd bzip2 lz4 lzop e2fsprogs cpio gzip busybox-static >/dev/null && rm -rf /var/lib/apt/lists/*
COPY --from=demo /usr/local/bin/firecracker /usr/local/bin/
ADD https://raw.githubusercontent.com/torvalds/linux/v6.12/scripts/extract-vmlinux /usr/local/bin/extract-vmlinux
RUN --mount=type=bind,from=rootfs,target=/r set -eu; chmod +x /usr/local/bin/extract-vmlinux; mkdir -p /demo; K=$(ls /r/lib/modules); echo "kernel $K"; \
    extract-vmlinux /r/boot/vmlinuz-$K > /demo/vmlinux; file /demo/vmlinux | cut -c1-90; \
    mkdir -p /ir/bin /ir/mod /ir/proc /ir/sys /ir/dev /ir/root; cp /bin/busybox /ir/bin/; \
    : > /ir/mod/order; for m in virtio_pci virtio_blk crc16 mbcache jbd2 crc32c_generic ext4; do modprobe -d /r -S $K --show-depends $m 2>/dev/null | awk '$1=="insmod"{print $2}'; done | awk '!s[$0]++' > /tmp/m || true; \
    while read f; do b=$(basename $f | sed 's/\.ko.*/.ko/'); case $f in *.xz) xz -dc $f > /ir/mod/$b;; *.zst) zstd -dcq $f > /ir/mod/$b;; *) cp $f /ir/mod/$b;; esac; echo $b >> /ir/mod/order; done < /tmp/m; cat /ir/mod/order; \
    truncate -s 3G /demo/root.ext4; mkfs.ext4 -q -d /r /demo/root.ext4; ls -las /demo
COPY --from=bartool /bartool /usr/local/bin/bartool
COPY guest-init.sh /ir/init
COPY guest-test.sh /ir/guest-test.sh
RUN cp /usr/local/bin/bartool /ir/bartool && chmod +x /ir/init && cd /ir && \
    find . | cpio -o -H newc 2>/dev/null | gzip -1 > /demo/ir.cpio.gz
COPY vm.sh seq.sh /demo/
CMD ["sleep","infinity"]
