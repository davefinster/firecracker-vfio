# Passthrough tests on real hardware

Scripts that pass a real PCI device through to a microVM and check that it
works: an Intel I226 network port (`nic`) and an AMD Phoenix integrated GPU
(`gpu`). They complement [`vfio-user-demo`](../vfio-user-demo), whose devices
are emulated. Both are for x86_64 hosts with an IOMMU, and need
[what device passthrough needs](../../docs/device-passthrough.md#prerequisites).

> [!WARNING]
>
> Use a host you can afford to lose, with nothing else using the device. The GPU
> test has frozen its host (see below).

## Running them

Build `vfio-user-demo`'s image, then the test's image from it (the command is at
the top of each Dockerfile). On the host, as root, give the device to
`vfio-pci`:

```console
nic/host-bind.sh 0000:01:00.0
gpu/host-bind.sh 0000:02:00.0
```

Start a privileged container from the image on that host ([`pod.yaml`](pod.yaml)
is one for Kubernetes). In it:

```console
# NIC: every scenario, then the lines that matter
SBDF=0000:01:00.0 /demo/suite.sh
/demo/summary.sh

# GPU
bartool vfct /sys/firmware/acpi/tables/VFCT /tmp/vbios.bin
export SBDF=0000:02:00.0 VBIOS=/tmp/vbios.bin
/demo/vm.sh dry none            # no GPU: is the image all right?
/demo/vm.sh attach attach       # GPU attached, no driver
/demo/seq.sh first,unload again,unload hotplug,unload,hot
```

Afterwards, `nic/host-unbind.sh` gives the port back. For the GPU, reboot the
host.

## The GPU's VBIOS

`amdgpu` needs the VBIOS. On an APU it is in the host's ACPI tables (`VFCT`),
which the guest does not have, and Firecracker does not expose an expansion ROM.
`amdgpu` also looks for it at the start of VRAM, so the guest writes it there
through BAR 0 before it loads the driver. The image is the vendor's and is not
in this repository: `bartool vfct` takes it from the host it runs on.

## Results

From 2026-12-26, with Firecracker v1.19.0 plus vfio-user, and a Debian 6.12
guest.

I226 (function-level reset, MSI-X). All of these pass: attached at boot,
hot-plugged and unplugged twice, beside a vfio-user device, and used again after
Firecracker was killed with `SIGKILL` during traffic. PHY loopback traffic has
no loss or corruption, at 2.3 to 2.4 Gbit/s with 1500 byte frames. The official
v1.19.0 passes the hot-plug run too. Without a cable, `ethtool`'s link self-test
fails.

A guest that reboots immediately after the unplug prints a double fault, with
the official binary as well (5 of 5 runs). Firecracker still exits with 0. With
a second's wait there is none (0 of 2).

Radeon 760M (`1002:15bf`, MSI-X, PCI reset turned off, host kernel 7.0):

| Scenario                                               | Result                                        |
| ------------------------------------------------------ | --------------------------------------------- |
| Attached at boot, then again in a second microVM       | pass                                          |
| Hot-plugged                                            | pass                                          |
| Guest reboots with `amdgpu` loaded, then a new microVM | pass                                          |
| Firecracker killed during a transcode, then a new one  | `amdgpu` fails: `PSP create ring failed`      |
| One more after that                                    | `amdgpu` fails, and the host froze soon after |

A pass is: the ring tests pass, H.264 and HEVC decode on the GPU gives the same
checksums as on the CPU, and H.264 and HEVC encode work.

The host logged nothing before it froze, so that the GPU caused it is likely but
not proven. **After Firecracker dies while the GPU is in use, reboot the host
before using the GPU again.** `end=spin` reproduces that state on purpose.

Not tested: PCI reset left on, display output, long runs, and the official
binary with the GPU.

The scripts were tidied up after those runs: the device's address, the VBIOS and
the images became parameters.
