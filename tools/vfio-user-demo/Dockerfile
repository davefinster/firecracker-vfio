# syntax=docker/dockerfile:1
# Firecracker with vfio-user, the virtio-rng vfio-user server, a CI guest kernel and a busybox
# initramfs, for running run.sh on a host with /dev/kvm. Builds for x86_64 and aarch64.
#
# An image to run on a cluster node (see pod.yaml):
#   docker buildx build --platform linux/amd64 -f tools/vfio-user-demo/Dockerfile \
#       --output type=image,name=REGISTRY/vfio-user-demo:dev,push=true .
# Just the files, to run locally (DEMO_DIR=out/demo PATH=out/bin:$PATH out/demo/run.sh):
#   docker buildx build --platform linux/arm64 -f tools/vfio-user-demo/Dockerfile \
#       --target artifacts --output type=local,dest=out .

FROM public.ecr.aws/firecracker/fcuvm:v94 AS build
ARG TARGETARCH
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/cargo-target,id=fc-vfio-user-target-${TARGETARCH} \
    set -eu; \
    case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac; \
    CARGO_TARGET_DIR=/cargo-target cargo build --release --target "$arch-unknown-linux-musl" \
        -p firecracker -p vfio-user-rng; \
    mkdir /out; \
    cp "/cargo-target/$arch-unknown-linux-musl/release/firecracker" \
       "/cargo-target/$arch-unknown-linux-musl/release/vfio-user-rng" /out/

FROM debian:trixie-slim AS assets
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl busybox-static cpio gzip \
    && rm -rf /var/lib/apt/lists/*
ARG KERNEL_SERIES=6.1
RUN set -eu; S3=https://s3.amazonaws.com/spec.ccfc.min; \
    case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac; \
    prefix=$(curl -fsSL "$S3?list-type=2&prefix=firecracker-ci/&delimiter=/" \
        | grep -oP "(?<=<Prefix>)firecracker-ci/[0-9]{8}-[^/]+/(?=</Prefix>)" | sort | tail -1); \
    key=$(curl -fsSL "$S3?list-type=2&prefix=${prefix}${arch}/vmlinux-${KERNEL_SERIES}." \
        | grep -oP "(?<=<Key>)(${prefix}${arch}/vmlinux-[0-9]+\.[0-9]+\.[0-9]{1,3})(?=</Key>)" \
        | sort -V | tail -1); \
    echo "kernel: $key"; curl -fsSL -o /vmlinux "$S3/$key"
COPY tools/vfio-user-demo/guest-init.sh /initramfs/init
RUN set -eu; cd /initramfs; mkdir -p bin proc sys dev tmp; cp /bin/busybox bin/busybox; \
    find . | cpio -o -H newc 2>/dev/null | gzip -9 > /initramfs.cpio.gz

FROM scratch AS artifacts
COPY --from=build /out/ /bin/
COPY --from=assets /vmlinux /initramfs.cpio.gz /demo/
COPY tools/vfio-user-demo/run.sh /demo/run.sh

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl procps \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/ /usr/local/bin/
COPY --from=assets /vmlinux /initramfs.cpio.gz /demo/
COPY tools/vfio-user-demo/run.sh /demo/run.sh
CMD ["/demo/run.sh"]
