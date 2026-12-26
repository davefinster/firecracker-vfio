// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

// bartool pokes at a PCI device's BARs through sysfs.
//
// bartool load FILE BDF : copy FILE to BAR0 offset 0 and read it back
// bartool sweep BDF     : touch one dword every 8 MiB of BAR0 from 16 MiB up, verify, restore
// bartool regs BDF BAR N: print the first N dwords of a BAR
// bartool vfct TABLE OUT: write the first VBIOS image of an ACPI VFCT table to OUT
package main

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"os"
	"strconv"
	"sync/atomic"
	"syscall"
	"unsafe"
)

func m(bdf string, bar int) []byte {
	p := fmt.Sprintf("/sys/bus/pci/devices/%s/resource%d", bdf, bar)
	f, err := os.OpenFile(p, os.O_RDWR|os.O_SYNC, 0)
	if err != nil {
		fmt.Println(err)
		os.Exit(1)
	}
	st, _ := f.Stat()
	b, err := syscall.Mmap(int(f.Fd()), 0, int(st.Size()), syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_SHARED)
	if err != nil {
		fmt.Println("mmap", p, err)
		os.Exit(1)
	}
	fmt.Printf("%s mapped, %d MiB\n", p, st.Size()>>20)
	return b
}
func w(b []byte, o int) *uint32 { return (*uint32)(unsafe.Pointer(&b[o])) }
func main() {
	a := os.Args
	switch a[1] {
	case "load":
		d, err := os.ReadFile(a[2])
		if err != nil {
			fmt.Println(err)
			os.Exit(1)
		}
		for len(d)%4 != 0 {
			d = append(d, 0)
		}
		b := m(a[3], 0)
		r := make([]byte, len(d))
		for i := 0; i < len(d); i += 4 {
			atomic.StoreUint32(w(b, i), binary.LittleEndian.Uint32(d[i:]))
		}
		for i := 0; i < len(d); i += 4 {
			binary.LittleEndian.PutUint32(r[i:], atomic.LoadUint32(w(b, i)))
		}
		fmt.Printf("wrote %d bytes, readback equal=%v head=%x\n", len(d), bytes.Equal(d, r), r[:4])
		if !bytes.Equal(d, r) {
			os.Exit(1)
		}
	case "sweep":
		b := m(a[2], 0)
		var old []uint32
		bad, n := 0, 0
		for o := 16 << 20; o < len(b); o += 8 << 20 {
			old = append(old, atomic.LoadUint32(w(b, o)))
			atomic.StoreUint32(w(b, o), uint32(o)^0xA5A5A5A5)
		}
		i := 0
		for o := 16 << 20; o < len(b); o += 8 << 20 {
			if atomic.LoadUint32(w(b, o)) != uint32(o)^0xA5A5A5A5 {
				bad++
			}
			atomic.StoreUint32(w(b, o), old[i])
			i++
			n++
		}
		fmt.Printf("sweep: %d points, %d wrong\n", n, bad)
		if bad > 0 {
			os.Exit(1)
		}
	case "vfct":
		// 36 byte ACPI header, 16 byte UUID, then the offset of the first image. An image is a
		// 28 byte header, whose last field is its length, and the VBIOS itself.
		t, err := os.ReadFile(a[2])
		if err != nil {
			fmt.Println(err)
			os.Exit(1)
		}
		if len(t) < 56 || string(t[:4]) != "VFCT" {
			fmt.Println("not a VFCT table")
			os.Exit(1)
		}
		o := int(binary.LittleEndian.Uint32(t[52:]))
		if o+28 > len(t) {
			fmt.Println("no image")
			os.Exit(1)
		}
		n := int(binary.LittleEndian.Uint32(t[o+24:]))
		if n < 2 || o+28+n > len(t) {
			fmt.Println("bad image length")
			os.Exit(1)
		}
		b := t[o+28 : o+28+n]
		if b[0] != 0x55 || b[1] != 0xaa {
			fmt.Println("no VBIOS signature")
			os.Exit(1)
		}
		if err := os.WriteFile(a[3], b, 0o644); err != nil {
			fmt.Println(err)
			os.Exit(1)
		}
		fmt.Printf("wrote the VBIOS of %04x:%04x, %d bytes\n", binary.LittleEndian.Uint16(t[o+12:]), binary.LittleEndian.Uint16(t[o+14:]), n)
	case "regs":
		k, _ := strconv.Atoi(a[3])
		n, _ := strconv.Atoi(a[4])
		b := m(a[2], k)
		for i := 0; i < n; i++ {
			fmt.Printf("%08x ", atomic.LoadUint32(w(b, i*4)))
		}
		fmt.Println()
	}
}
