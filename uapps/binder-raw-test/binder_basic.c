/* SPDX-License-Identifier: Apache-2.0 */
/* Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/> */
/* See LICENSES for license details. */

/*
 * binder_basic.c — guest raw-protocol regression: context manager, transaction
 * data/sender_pid/sizes, TYPE_HANDLE translation, TYPE_FD passing, one-way
 * calls, BR_REPLY/COMPLETE/ACQUIRE ordering, and death notification.
 *
 * Ported from zeroemu guest/binder.c (Apache-2.0, commit
 * 752b8ca9e812dd38c002967b672125c1bdfa77f3). Speaks the Binder UAPI directly
 * through freestanding arm64 syscalls; exits with the failure count.
 */
#include "binder_raw.h"

/* Reads until a command of interest arrives; returns a pointer to its payload. */
static u32 rbuf[1024];
static u32 *expect(int fd, u32 want, int *seen_acquire)
{
    for (int tries = 0; tries < 50; tries++) {
        u64 got = 0;
        if (bw(fd, 0, 0, rbuf, sizeof rbuf, &got) < 0)
            return 0;
        char *p = (char *)rbuf, *end = p + got;
        u32 *found = 0;
        /* Scan the whole batch: later commands (e.g. BR_ACQUIRE) count too. */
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

int cmain(void)
{
    int mgr = open_binder(BINDER_OPEN_FLAGS);
    int ver = 0;
    check(mgr >= 0 && sys(NR_ioctl, mgr, BINDER_VERSION, &ver) == 0 && ver == 8,
          "open /dev/binder, protocol 8");
    check(sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0) == 0,
          "become context manager");
    u32 enter = BC_ENTER_LOOPER;
    bw(mgr, &enter, 4, 0, 0, 0);

    int pp[2];
    sys(NR_pipe2, pp, 0);
    i64 pid = sys(NR_clone, 17, 0, 0, 0, 0);
    if (pid == 0) {
        int fd = open_binder(BINDER_OPEN_FLAGS);
        struct {
            char msg[8];
            struct flat obj;
            struct flat fdo;
        } __attribute__((packed)) d;
        memcpy(d.msg, "ping\0\0\0\0", 8);
        d.obj = (struct flat){TYPE_BINDER, 0, 0x1234, 0x5678};
        d.fdo = (struct flat){TYPE_FD, 0, (u64)pp[1], 0};
        u64 offs[2] = {8, 32};
        /* As libbinder makes a call: sent, and its answer read, in one ioctl. */
        struct {
            u32 cmd;
            struct txn t;
        } __attribute__((packed)) w;
        memset(&w, 0, sizeof w);
        w.cmd = BC_TRANSACTION;
        w.t.code = 7;
        w.t.flags = TF_ACCEPT_FDS;
        w.t.data_size = sizeof d;
        w.t.offsets_size = sizeof offs;
        w.t.buffer = (u64)&d;
        w.t.offsets = (u64)offs;
        u64 got = 0;
        bw(fd, &w, sizeof w, rbuf, sizeof rbuf, &got);
        /* BR_TRANSACTION_COMPLETE waits for the reply and comes with it. */
        int bad = 0, acquired = 0;
        struct txn *r = 0;
        u32 last = 0;
        for (char *p = (char *)rbuf, *end = p + got; p < end;) {
            u32 cmd = *(u32 *)p;
            if (cmd == BR_ACQUIRE)
                acquired = 1;
            if (cmd == BR_REPLY && last == BR_TRANSACTION_COMPLETE)
                r = (struct txn *)(p + 4);
            last = cmd;
            p += 4 + ((cmd >> 16) & 0x3fff);
        }
        if (!r) {
            bad |= 4;
            r = (struct txn *)expect(fd, BR_REPLY, &acquired);
        }
        if (!(r && r->data_size == 4 && seq((char *)r->buffer, "pong", 4)))
            bad |= 1;
        /* Two one-way calls in one write: only TRANSACTION_COMPLETE comes back. */
        struct {
            u32 c1;
            struct txn t1;
            u32 c2;
            struct txn t2;
        } __attribute__((packed)) two;
        memset(&two, 0, sizeof two);
        two.c1 = two.c2 = BC_TRANSACTION;
        two.t1.code = 9;
        two.t1.flags = TF_ONE_WAY;
        two.t1.data_size = 5;
        two.t1.buffer = (u64) "async";
        two.t2.code = 10;
        two.t2.flags = TF_ONE_WAY;
        two.t2.data_size = 5;
        two.t2.buffer = (u64) "again";
        bw(fd, &two, sizeof two, 0, 0, 0);
        if (!expect(fd, BR_TRANSACTION_COMPLETE, &acquired))
            bad |= 1;
        if (!acquired)
            expect(fd, BR_ACQUIRE, &acquired);
        if (!acquired)
            bad |= 2;
        sys(NR_exit_group, bad);
    }
    sys(NR_close, pp[1]);

    struct txn *t = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
    int ok = t && t->code == 7 && t->sender_pid == (int)pid &&
             t->data_size == 56 && t->offsets_size == 16;
    check(ok, "BR_TRANSACTION with code, sender pid, sizes");
    if (ok) {
        char *data = (char *)t->buffer;
        u64 *offs = (u64 *)t->offsets;
        struct flat *obj = (struct flat *)(data + offs[0]);
        struct flat *fdo = (struct flat *)(data + offs[1]);
        check(seq(data, "ping", 4), "transaction data copied");
        check(obj->type == TYPE_HANDLE && obj->binder_or_handle != 0,
              "child's binder arrives as a handle");
        int passed = (int)fdo->binder_or_handle;
        check(fdo->type == TYPE_FD &&
                  sys(NR_write, passed, "via binder fd", 13) == 13,
              "fd translated into the receiver");
        sys(NR_close, passed);
        u32 handle = (u32)obj->binder_or_handle;

        /* Keep the handle: freeing the buffer drops the reference it holds. */
        struct {
            u32 cmd;
            u32 handle;
        } __attribute__((packed)) acq = {BC_ACQUIRE, handle};
        bw(mgr, &acq, sizeof acq, 0, 0, 0);

        send_txn(mgr, BC_REPLY, 0, 0, 0, "pong", 4, 0, 0);
        struct {
            u32 cmd;
            u64 ptr;
        } __attribute__((packed)) fb = {BC_FREE_BUFFER, t->buffer};
        bw(mgr, &fb, sizeof fb, 0, 0, 0);

        struct txn *a = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
        check(a && a->code == 9 && (a->flags & TF_ONE_WAY) &&
                  seq((char *)a->buffer, "async", 5),
              "one-way transaction delivered");
        if (a) {
            struct {
                u32 cmd;
                u64 ptr;
            } __attribute__((packed)) fb2 = {BC_FREE_BUFFER, a->buffer};
            bw(mgr, &fb2, sizeof fb2, 0, 0, 0);
            a = (struct txn *)expect(mgr, BR_TRANSACTION, 0);
            check(a && a->code == 10 && (a->flags & TF_ONE_WAY) &&
                      seq((char *)a->buffer, "again", 5),
                  "second call of a write delivered");
        }
        if (a) {
            struct {
                u32 cmd;
                u64 ptr;
            } __attribute__((packed)) fb3 = {BC_FREE_BUFFER, a->buffer};
            bw(mgr, &fb3, sizeof fb3, 0, 0, 0);
        }

        struct {
            u32 cmd;
            u32 handle;
            u64 cookie;
        } __attribute__((packed)) dn = {BC_REQUEST_DEATH_NOTIFICATION, handle,
                                        0xdead};
        bw(mgr, &dn, sizeof dn, 0, 0, 0);
    }
    char buf[32];
    check(sys(NR_read, pp[0], buf, 32) == 13 && seq(buf, "via binder fd", 13),
          "child's pipe received the write");
    int st = -1;
    sys(NR_wait4, pid, &st, 0, 0);
    int code = st == -1 || (st & 0x7f) ? 255 : (st >> 8) & 0xff;
    check((code & ~4) == 0,
          "child got BR_REPLY, one-way completion, and BR_ACQUIRE");
    check((code & 4) == 0,
          "a sync call's BR_TRANSACTION_COMPLETE comes with its reply");
    u64 *cookie = (u64 *)expect(mgr, BR_DEAD_BINDER, 0);
    check(cookie && *cookie == 0xdead,
          "death notification when the child exits");

    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}