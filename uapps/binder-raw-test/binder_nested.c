/* SPDX-License-Identifier: Apache-2.0 */
/* Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/> */
/* See LICENSES for license details. */

/*
 * binder_nested.c — guest raw-protocol regression: a thread in the middle of an
 * incoming sync call must not be handed another one when it reads after its own
 * one-way call. Nesting would pop the two replies in the wrong order, swapping
 * them between the two callers.
 *
 * Ported from zeroemu guest/binder_nested.c (Apache-2.0, commit
 * 752b8ca9e812dd38c002967b672125c1bdfa77f3).
 */
#include "binder_raw.h"

static u32 rbuf[1024];
static u32 *expect(int fd, u32 want, int *seen_acquire)
{
    for (int tries = 0; tries < 50; tries++) {
        u64 got = 0;
        if (bw(fd, 0, 0, rbuf, sizeof rbuf, &got) < 0)
            return 0;
        char *p = (char *)rbuf, *end = p + got;
        u32 *found = 0;
        while (p < end) {
            u32 cmd = *(u32 *)p;
            p += 4;
            if (cmd == want && !found)
                found = (u32 *)p;
            if ((cmd == BR_ACQUIRE || cmd == BR_INCREFS) && seen_acquire)
                *seen_acquire = 1;
            p += (cmd >> 16) & 0x3fff;
        }
        if (found)
            return found;
    }
    return 0;
}

static void send_txn(int fd, u32 cmd, u32 target, u32 code, u32 flags,
                     void *data, u64 dsize, u64 *offs, u64 osize)
{
    struct {
        u32 cmd;
        struct txn t;
    } __attribute__((packed)) w;
    memset(&w, 0, sizeof w);
    w.cmd = cmd;
    w.t.target = target;
    w.t.code = code;
    w.t.flags = flags;
    w.t.data_size = dsize;
    w.t.offsets_size = osize;
    w.t.buffer = (u64)data;
    w.t.offsets = (u64)offs;
    bw(fd, &w, sizeof w, 0, 0, 0);
}

static void putn(u64 v)
{
    char b[24];
    int i = 23;
    b[i] = 0;
    do {
        b[--i] = '0' + v % 10;
        v /= 10;
    } while (v);
    puts_(b + i);
}
static const char *name(u32 c)
{
    switch (c) {
    case BR_NOOP:
        return "BR_NOOP";
    case BR_TRANSACTION_COMPLETE:
        return "BR_TRANSACTION_COMPLETE";
    case BR_TRANSACTION:
        return "BR_TRANSACTION";
    case BR_REPLY:
        return "BR_REPLY";
    case BR_INCREFS:
        return "BR_INCREFS";
    case BR_ACQUIRE:
        return "BR_ACQUIRE";
    default:
        return "other";
    }
}

int cmain(void)
{
    int mgr = open_binder(BINDER_OPEN_FLAGS);
    check(sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0) == 0,
          "become context manager");
    u32 enter = BC_ENTER_LOOPER;
    bw(mgr, &enter, 4, 0, 0, 0);
    int sent[2];
    sys(NR_pipe2, sent, 0);

    i64 a = sys(NR_clone, 17, 0, 0, 0, 0);
    if (a == 0) {
        int fd = open_binder(BINDER_OPEN_FLAGS);
        struct flat obj = {TYPE_BINDER, 0, 0x1111, 0x2222};
        u64 off = 0;
        send_txn(fd, BC_TRANSACTION, 0, 1, 0, &obj, sizeof obj, &off, 8);
        struct txn *r = (struct txn *)expect(fd, BR_REPLY, 0);
        sys(NR_exit_group, r ? (int)r->data_size : 99);
    }
    struct txn *t1 = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
    check(t1 && t1->code == 1, "manager is handling A's call (code 1)");
    u32 h = t1 ? (u32)((struct flat *)t1->buffer)->binder_or_handle : 0;

    i64 b = sys(NR_clone, 17, 0, 0, 0, 0);
    if (b == 0) {
        int fd = open_binder(BINDER_OPEN_FLAGS);
        send_txn(fd, BC_TRANSACTION, 0, 2, 0, "b", 1, 0, 0);
        sys(NR_write, sent[1], "x", 1);
        struct txn *r = (struct txn *)expect(fd, BR_REPLY, 0);
        sys(NR_exit_group, r ? (int)r->data_size : 99);
    }
    char c;
    sys(NR_read, sent[0], &c, 1);

    /* One-way call back to A while still inside A's call, written and read in
     * one BINDER_WRITE_READ with a 256-byte read buffer, like libbinder. */
    struct {
        u32 cmd;
        struct txn t;
    } __attribute__((packed)) w;
    memset(&w, 0, sizeof w);
    w.cmd = BC_TRANSACTION;
    w.t.target = h;
    w.t.code = 3;
    w.t.flags = TF_ONE_WAY;
    w.t.data_size = 1;
    w.t.buffer = (u64) "o";
    u32 in[64];
    u64 got = 0;
    bw(mgr, &w, sizeof w, in, 256, &got);
    puts_("manager's read after its one-way call:");
    int nested = 0;
    for (char *p = (char *)in, *end = p + got; p < end;) {
        u32 cmd = *(u32 *)p;
        puts_(" ");
        puts_(name(cmd));
        if (cmd == BR_TRANSACTION && ((struct txn *)(p + 4))->code == 2)
            nested = 1;
        p += 4 + ((cmd >> 16) & 0x3fff);
    }
    puts_("\n");
    check(!nested,
          "no BR_TRANSACTION handed to a thread that is mid-transaction");

    /* Reply to A now; B is still queued. Each caller gets its own reply. */
    struct {
        u32 c1;
        struct txn r1;
        u32 c2;
        struct txn r2;
    } __attribute__((packed)) rr;
    memset(&rr, 0, sizeof rr);
    rr.c1 = BC_REPLY;
    rr.r1.data_size = 4;
    rr.r1.buffer = (u64) "AAAA";
    rr.c2 = BC_REPLY;
    rr.r2.data_size = 8;
    rr.r2.buffer = (u64) "BBBBBBBB";
    if (!nested) {
        bw(mgr, &rr.c1, 4 + sizeof rr.r1, 0, 0, 0);
        struct txn *t2 = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
        if (t2)
            bw(mgr, &rr.c2, 4 + sizeof rr.r2, 0, 0, 0);
    } else {
        bw(mgr, &rr, sizeof rr, 0, 0, 0);
    }
    int sa = -1, sb = -1;
    sys(NR_wait4, a, &sa, 0, 0);
    sys(NR_wait4, b, &sb, 0, 0);
    puts_("A (expects 4 bytes) got ");
    putn((u64)((sa >> 8) & 0xff));
    puts_("; B (expects 8 bytes) got ");
    putn((u64)((sb >> 8) & 0xff));
    puts_("\n");
    check(((sa >> 8) & 0xff) == 4 && ((sb >> 8) & 0xff) == 8,
          "each caller gets its own reply");
    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}