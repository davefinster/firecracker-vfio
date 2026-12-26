// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

// Guest-side helper for an Intel I225/I226: registers, software interrupts, loopback, DMA traffic.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#include <time.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/ioctl.h>
#include <net/if.h>
#include <arpa/inet.h>
#include <linux/if_packet.h>
#include <linux/if_ether.h>
static volatile uint32_t *bar;
#define R(o) bar[(o)/4]
enum { CTRL=0, STATUS=8, MDIC=0x20, RCTL=0x100, EICS=0x1520, EIMS=0x1524, GPRC=0x4074, GPTC=0x4080, TPR=0x40D0, TPT=0x40D4, CRCERRS=0x4000 };
static int mdic(int reg, int wr, uint16_t v) {
    R(MDIC) = (wr ? 0x04000000u | v : 0x08000000u) | (reg << 16);
    for (int i = 0; i < 2000; i++) { uint32_t m = R(MDIC); if (m & 0x10000000u) return (m & 0x40000000u) ? -1 : (int)(m & 0xffff); usleep(50); }
    return -2;
}
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
static uint32_t rnd(uint32_t *s) { *s ^= *s << 13; *s ^= *s >> 17; *s ^= *s << 5; return *s; }
int main(int c, char **v) {
    if (c < 3) return 2;
    char p[256]; snprintf(p, sizeof p, "/sys/bus/pci/devices/%s/resource0", v[1]);
    int fd = open(p, O_RDWR | O_SYNC); if (fd < 0) { perror(p); return 1; }
    bar = mmap(0, 1 << 20, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (bar == MAP_FAILED) { perror("mmap BAR0"); return 1; }
    if (!strcmp(v[2], "regs")) {
        printf("CTRL=%08x STATUS=%08x RCTL=%08x EIMS=%08x BMCR=%04x BMSR=%04x PHYID=%04x:%04x\n", R(CTRL), R(STATUS), R(RCTL), R(EIMS), mdic(0,0,0), mdic(1,0,0), mdic(2,0,0), mdic(3,0,0));
    } else if (!strcmp(v[2], "irq")) {          // raise every enabled MSI-X vector N times
        int n = atoi(v[3]); uint32_t m = R(EIMS); printf("EIMS=%08x, raising %d times\n", m, n);
        for (int i = 0; i < n; i++) { R(EICS) = m; usleep(2000); }
    } else if (!strcmp(v[2], "phyloop")) {      // 1000/full forced, PHY near-end loopback
        printf("phy write %d\n", mdic(0, 1, 0x4140));
        uint32_t x = R(CTRL); x &= ~(3u << 8); x |= (1u << 11) | (1u << 12) | (2u << 8) | 1u | (1u << 6); R(CTRL) = x;
    } else if (!strcmp(v[2], "macloop")) {
        uint32_t x = R(CTRL); x &= ~(3u << 8); x |= (1u << 11) | (1u << 12) | (2u << 8) | 1u | (1u << 6); R(CTRL) = x;
        R(RCTL) = (R(RCTL) & ~0xC0u) | 0x40u; printf("RCTL=%08x\n", R(RCTL));
    } else if (!strcmp(v[2], "traffic")) {      // traffic IFACE SECONDS SIZE
        const char *ifn = v[3]; double secs = atof(v[4]); int size = atoi(v[5]);
        int s = socket(AF_PACKET, SOCK_RAW, htons(0x88B5)); struct ifreq ifr = {0}; strncpy(ifr.ifr_name, ifn, IFNAMSIZ - 1);
        ioctl(s, SIOCGIFHWADDR, &ifr); uint8_t mac[6]; memcpy(mac, ifr.ifr_hwaddr.sa_data, 6);
        ioctl(s, SIOCGIFINDEX, &ifr); struct sockaddr_ll a = {.sll_family = AF_PACKET, .sll_protocol = htons(0x88B5), .sll_ifindex = ifr.ifr_ifindex};
        if (bind(s, (void *)&a, sizeof a)) { perror("bind"); return 1; }
        int b = 8 << 20; setsockopt(s, SOL_SOCKET, SO_RCVBUFFORCE, &b, sizeof b);
        uint8_t f[9000], g[9000]; memcpy(f, mac, 6); memcpy(f + 6, "\x02\0\0\0\0\1", 6); f[12] = 0x88; f[13] = 0xB5;
        uint64_t tx = 0, rx = 0, bad = 0, ooo = 0, err = 0; uint32_t exp = 0; double t0 = now(), end = t0 + secs; int inflight = 0; double last = t0;
        while (1) {
            double t = now(); if (t < end && inflight < 64) {
                uint32_t q = tx, sd = q * 2654435761u + 1; memcpy(f + 14, &q, 4);
                for (int i = 18; i + 4 <= size; i += 4) { uint32_t r = rnd(&sd); memcpy(f + i, &r, 4); }
                if (send(s, f, size, 0) == size) { tx++; inflight++; } else { err++; usleep(1000); }
            }
            struct sockaddr_ll from; socklen_t l = sizeof from; ssize_t n;
            while ((n = recvfrom(s, g, sizeof g, MSG_DONTWAIT, (void *)&from, &l)) > 0) {
                if (from.sll_pkttype == PACKET_OUTGOING) continue;
                uint32_t q; memcpy(&q, g + 14, 4); uint32_t sd = q * 2654435761u + 1; int ok = n >= size;
                for (int i = 18; ok && i + 4 <= size; i += 4) { uint32_t r = rnd(&sd); if (memcmp(g + i, &r, 4)) ok = 0; }
                if (!ok) bad++; if (q != exp) ooo++; exp = q + 1; rx++; if (inflight) inflight--; last = now();
            }
            t = now(); if (t >= end && (rx >= tx || t > end + 1)) break;
            if (t - last > 0.5 && inflight >= 64) inflight = 0;   // lost frames must not stall the test
        }
        double el = now() - t0;
        printf("traffic size=%d tx=%lu rx=%lu corrupt=%lu gaps=%lu senderr=%lu in %.2fs = %.0f pps %.0f Mbit/s each way\n", size, tx, rx, bad, ooo, err, el, rx / el, rx * 8.0 * size / el / 1e6);
        return !(tx > 0 && rx == tx && !bad);
    }
    return 0;
}
