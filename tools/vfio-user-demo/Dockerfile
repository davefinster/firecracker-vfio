# syntax=docker/dockerfile:1
# Firecracker with vfio-user, the virtio-rng vfio-user server, a CI guest kernel and a busybox
# initramfs, for running tools/vfio-user-demo/run.sh on an x86_64 host with /dev/kvm.
#
#   docker buildx build --platform linux/amd64 -f tools/vfio-user-demo/Dockerfile ...  .

FROM public.ecr.aws/firecracker/fcuvm:v94 AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/cargo-target,id=fc-vfio-user-target \
    CARGO_TARGET_DIR=/cargo-target cargo build --release --target x86_64-unknown-linux-musl \
        -p firecracker -p vfio-user-rng \
    && mkdir /out \
    && cp /cargo-target/x86_64-unknown-linux-musl/release/firecracker \
          /cargo-target/x86_64-unknown-linux-musl/release/vfio-user-rng /out/

FROM debian:trixie-slim AS assets
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl busybox-static cpio gzip \
    && rm -rf /var/lib/apt/lists/*
ARG KERNEL_SERIES=6.1
RUN set -eu; S3=https://s3.amazonaws.com/spec.ccfc.min; \
    prefix=$(curl -fsSL "$S3?list-type=2&prefix=firecracker-ci/&delimiter=/" \
        | grep -oP "(?<=<Prefix>)firecracker-ci/[0-9]{8}-[^/]+/(?=</Prefix>)" | sort | tail -1); \
    key=$(curl -fsSL "$S3?list-type=2&prefix=${prefix}x86_64/vmlinux-${KERNEL_SERIES}." \
        | grep -oP "(?<=<Key>)(${prefix}x86_64/vmlinux-[0-9]+\.[0-9]+\.[0-9]{1,3})(?=</Key>)" \
        | sort -V | tail -1); \
    echo "kernel: $key"; curl -fsSL -o /vmlinux "$S3/$key"
COPY tools/vfio-user-demo/guest-init.sh /initramfs/init
RUN set -eu; cd /initramfs; mkdir -p bin proc sys dev tmp; cp /bin/busybox bin/busybox; \
    find . | cpio -o -H newc 2>/dev/null | gzip -9 > /initramfs.cpio.gz

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl procps \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/ /usr/local/bin/
COPY --from=assets /vmlinux /initramfs.cpio.gz /demo/
COPY tools/vfio-user-demo/run.sh /demo/run.sh
CMD ["/demo/run.sh"]
