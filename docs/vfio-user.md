# vfio-user devices

> [!WARNING]
>
> Experimental, and not part of upstream Firecracker. It is built on device
> passthrough, which upstream marks Developer Preview.

[vfio-user](https://github.com/nutanix/libvfio-user/blob/master/docs/vfio-user.rst)
is the VFIO device API carried over a UNIX socket. It lets a PCI device be
emulated by another process, the *server*, and attached to a microVM the way a
host device bound to `vfio-pci` is. Firecracker is the *client*:

- it reads the device's config space and BARs over the socket, and owns the
  parts of the device a VMM has to own: the BAR registers (so the guest can
  place BARs), the MSI-X table, and the capabilities it masks;
- it sends the server file descriptors for all of guest memory, so the server
  can DMA to and from it at guest physical addresses;
- it sends the server one eventfd per MSI-X vector. Writing one injects that
  interrupt into the guest through a KVM irqfd, without going through
  Firecracker;
- BAR regions the server shares as file descriptors are mapped straight into
  the guest. Accesses anywhere else in a BAR trap, and the vCPU sends them to
  the server and waits for its reply.
- Parts of BARs the server gives eventfds for
  (`VFIO_USER_DEVICE_GET_REGION_IO_FDS`), typically doorbells, are registered
  with KVM as ioeventfds: a guest write to one signals the server without
  leaving the kernel, and the vCPU carries on at once. They follow the BAR when
  the guest moves it.

## Attaching a device

A vfio-user device is a passthrough device with a `socket` instead of an
`sbdf`:

```console
curl --unix-socket /tmp/firecracker.socket -i \
    -X PUT 'http://localhost/device-passthrough/rng0' \
    -H 'Content-Type: application/json' \
    -d '{"id": "rng0", "socket": "/run/rng0.sock"}'
```

or, in a config file:

```json
"device-passthrough": [{ "id": "rng0", "socket": "/run/rng0.sock" }]
```

Exactly one of `sbdf` and `socket` must be set. `"ioeventfds": false` stops
Firecracker from asking the server for ioeventfds (see below). PCI must be enabled
(`--enable-pci`), and the server must be listening when the device is attached:
Firecracker connects at boot for devices configured before boot, and at the
`PUT` for devices hot-plugged after boot.

Before boot, a vfio-user device makes Firecracker back guest memory with a
memfd mapped shared, so that it can be sent to the server. A vhost-user block
device and a [`SharedMemfd` memory backend](snapshotting/shared-memfd.md) do the
same. Hot-plugging a vfio-user device needs a microVM that was booted with one
of the three. Otherwise the `PUT` fails with "A vfio-user device needs guest
memory that it can map shared". Hot-plug and hot-unplug otherwise work as they
do for host devices: a free PCIe root port (`pcie_hotplug_ports`), and
`DELETE /device-passthrough/{id}`.

A microVM restored from a snapshot is refused the same way, even with
`SharedMemfd`. Its memory is shared, but pages are loaded on demand by a page
fault handler, and the server's own mapping of the memfd does not go through it:
the server would read pages that are not loaded yet as zeroes.

## ioeventfds

Without them, a doorbell is a trapped write: the vCPU stops until the server has
processed the queue and replied. For a NIC that caps the packet rate at one
packet per round trip, whatever the guest has queued. With them, the guest
rings and continues, the server drains the queue on its own time, and with
`VIRTIO_RING_F_EVENT_IDX` the guest rings again only when it has to.

Firecracker asks every vfio-user server for them, for each BAR. A server that
does not implement the request should reply with an error, and then has none.
Servers built on the `vfio_user` crate's `Server` (0.1.8) reply with an error
but leave the request's payload unread, which loses track of the stream: those
need `"ioeventfds": false`.

## What a server must provide

- `VFIO_DEVICE_FLAGS_PCI`, a config space region (index 7), and the BAR regions
  (indexes 0-5). A config space of 256 bytes is fine: Firecracker reads the rest
  of the 4K as zeroes, so the device has no extended capabilities.
- An MSI-X capability, and an MSI-X interrupt index (2) with as many interrupts
  as the capability's table has entries. INTx and MSI are not supported, for
  vfio-user devices as for host devices.
- Memory BARs only. I/O BARs and the expansion ROM are not supported.

## The example server

[`src/vfio-user-rng`](../src/vfio-user-rng) is a virtio-rng PCI device
(virtio 1.x, modern only) served over vfio-user. The guest's ordinary
`virtio_pci` and `virtio_rng` drivers bind to it, and `/dev/hwrng` returns bytes
the server writes into guest memory. All of its registers trap, which makes it
a test of every part of the client: config space, BAR accesses, MSI-X and DMA.

```console
vfio-user-rng --socket /run/rng0.sock --verbose
```

[`tools/vfio-user-demo`](../tools/vfio-user-demo) builds Firecracker, the
server, a CI guest kernel and a busybox initramfs whose init reports what the
guest sees, for x86_64 or aarch64, as an image or as plain files. `run.sh` then
runs three scenarios on any host with `/dev/kvm`: a device attached at boot, a
second one hot-plugged and hot-unplugged through the API, and a hot-plug
refused because guest memory is not shareable. All three pass on x86_64 (bare
metal) and on aarch64 (nested, under Apple's hypervisor). With every BAR access
trapping, reading `/dev/hwrng` costs one round trip to the server per 64 byte
buffer: about 20 µs on bare metal and about 110 µs nested.

## Limitations

- **Snapshots** are refused with a passthrough device, vfio-user ones included.
- **Balloon, virtio-mem and virtio-pmem** are refused with a passthrough device:
  the server's view of guest memory is fixed when the device is attached.
- **Performance**: every trapped access is a round trip to the server on the
  vCPU thread. A device that wants fast doorbells has to share the BAR pages
  that do not need to trap, or be notified some other way.
- **One request at a time**: the client serializes all accesses to a device.
- **Server requests** such as `DMA_READ` are refused with `ENOTSUP`: the server
  has file descriptors for all of guest memory and never needs them.

## When the server misbehaves

The client checks every reply against its request: message ID, command, and
size, reading exactly as many bytes as the header announces. So:

- **An error reply** fails only that access. A read returns all ones and a write
  is dropped, as for an access nothing decodes. The device stays usable, and
  the errors are logged (the first few, then every power of two).
- **A server that dies**, sends something that is not a valid reply, or does
  not answer within 5 seconds is treated as gone. Its device reads as all ones
  and ignores writes from then on, as a device that has fallen off the bus
  does. A vCPU waits at most those 5 seconds, once.

## Seccomp

vCPU threads may additionally call `sendto` and `recvfrom`, which are what a
trapped BAR access costs: one message out, one reply in. The VMM thread may
call `setsockopt` with `SOL_SOCKET` and `SO_RCVTIMEO` or `SO_SNDTIMEO` only, to
set the timeouts when it connects to a server.
