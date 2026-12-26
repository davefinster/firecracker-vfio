# syntax=docker/dockerfile:1
# The NIC test: this Firecracker and the official v1.19.0, a Debian guest kernel, and an
# initramfs with igc, ethtool and nicpoke. x86_64 only.
#
#   docker buildx build --platform linux/amd64 --build-arg DEMO=REGISTRY/vfio-user-demo:dev \
#       --output type=image,name=REGISTRY/passthrough-demo:nic,push=true tools/passthrough-demo/nic

# The image tools/vfio-user-demo/Dockerfile builds: firecracker and vfio-user-rng come from it.
ARG DEMO
FROM ${DEMO} AS demo
FROM debian:trixie
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates procps gcc libc6-dev cpio gzip \
      busybox-static ethtool iproute2 xz-utils zstd bzip2 lz4 lzop kmod pciutils binutils linux-image-amd64 file >/dev/null && rm -rf /var/lib/apt/lists/*
COPY --from=demo /usr/local/bin/firecracker /usr/local/bin/vfio-user-rng /usr/local/bin/
ADD https://raw.githubusercontent.com/torvalds/linux/v6.12/scripts/extract-vmlinux /usr/local/bin/extract-vmlinux
RUN set -eu; cd /tmp; U=https://github.com/firecracker-microvm/firecracker/releases/download/v1.19.0; T=firecracker-v1.19.0-x86_64.tgz; \
    curl -fsSLO $U/$T; curl -fsSLO $U/$T.sha256.txt; sha256sum -c $T.sha256.txt; mkdir up; tar -C up --strip-components=1 -xzf $T; \
    install -m755 up/firecracker-v1.19.0-x86_64 /usr/local/bin/firecracker-upstream; rm -rf up $T*; \
    chmod +x /usr/local/bin/extract-vmlinux; K=$(ls /lib/modules); mkdir -p /demo; extract-vmlinux /boot/vmlinuz-$K > /demo/vmlinux; file /demo/vmlinux | cut -c1-120; \
    mkdir -p /ir/bin /ir/mod /ir/proc /ir/sys /ir/dev /ir/tmp /ir/lib64 /ir/usr/lib; cp /bin/busybox /ir/bin/; \
    for m in virtio_pci virtio_rng igc; do modprobe -S $K --show-depends $m; done | awk '$1=="insmod"{print $2}' | awk '!s[$0]++' > /tmp/m; \
    : > /ir/mod/order; while read f; do b=$(basename $f | sed 's/\.ko.*/.ko/'); case $f in *.xz) xz -dc $f > /ir/mod/$b;; *.zst) zstd -dcq $f > /ir/mod/$b;; *) cp $f /ir/mod/$b;; esac; echo $b >> /ir/mod/order; done < /tmp/m; \
    cat /ir/mod/order; E=$(command -v ethtool); cp $E /ir/bin/ethtool; for l in $(ldd $E | grep -oE '/[^ ]+'); do mkdir -p /ir$(dirname $l); cp -L $l /ir$l; done; \
    grep -E 'CONFIG_(IO_STRICT_DEVMEM|HOTPLUG_PCI_PCIE|IGC|PVH|SERIAL_8250_CONSOLE)=' /boot/config-$K
COPY nicpoke.c /src/
RUN gcc -O2 -Wall -static -o /ir/bin/nicpoke /src/nicpoke.c
COPY guest-init.sh /ir/init
RUN chmod +x /ir/init && cd /ir && find . | cpio -o -H newc 2>/dev/null | gzip -1 > /demo/ir.cpio.gz
COPY vm.sh suite.sh summary.sh /demo/
CMD ["sleep","infinity"]
