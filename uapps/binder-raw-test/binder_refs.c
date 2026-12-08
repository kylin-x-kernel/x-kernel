/* SPDX-License-Identifier: Apache-2.0 */
/* Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/> */
/* See LICENSES for license details. */

/*
 * binder_refs.c — guest raw-protocol regression: reference counting and death.
 * An object's owner hears BR_INCREFS/BR_ACQUIRE when others first hold it, and
 * BR_RELEASE/BR_DECREFS when the last lets go (by release or by dying). A
 * buffer holds what it carries until freed. Also: close wakes a parked read,
 * weak handles cannot become strong, wild offsets and self-calls fail, and
 * obituary/DONE ordering.
 *
 * Ported from zeroemu guest/binder_refs.c (Apache-2.0, commit
 * 752b8ca9e812dd38c002967b672125c1bdfa77f3).
 */
#include "binder_raw.h"

static void command(int fd, u32 cmd, u32 handle)
{
    struct {
        u32 cmd;
        u32 handle;
    } __attribute__((packed)) c = {cmd, handle};
    bw(fd, &c, sizeof c, 0, 0, 0);
}

static void free_buffer(int fd, u64 buffer)
{
    struct {
        u32 cmd;
        u64 ptr;
    } __attribute__((packed)) c = {BC_FREE_BUFFER, buffer};
    bw(fd, &c, sizeof c, 0, 0, 0);
}

/* Everything the driver said, in order, acknowledging what the protocol wants. */
static struct {
    u32 cmd;
    u64 ptr;
    struct txn t;
} said[64];
static int nsaid;
static u32 rbuf[1024];

static void pump(int fd)
{
    u64 got = 0;
    if (bw(fd, 0, 0, rbuf, sizeof rbuf, &got) < 0)
        return;
    char *p = (char *)rbuf, *end = p + got;
    while (p < end) {
        u32 cmd = *(u32 *)p;
        p += 4;
        u32 size = (cmd >> 16) & 0x3fff;
        if (nsaid < 64) {
            said[nsaid].cmd = cmd;
            if (size == 16)
                said[nsaid].ptr = *(u64 *)p;
            if (cmd == BR_TRANSACTION || cmd == BR_REPLY)
                memcpy(&said[nsaid].t, p, sizeof(struct txn));
            nsaid++;
        }
        if (cmd == BR_INCREFS || cmd == BR_ACQUIRE) {
            struct {
                u32 cmd;
                u64 ptr, cookie;
            } __attribute__((packed)) done = {
                cmd == BR_INCREFS ? BC_INCREFS_DONE : BC_ACQUIRE_DONE,
                *(u64 *)p, *(u64 *)(p + 8)};
            bw(fd, &done, sizeof done, 0, 0, 0);
        }
        p += size;
    }
}

static int find(u32 cmd, u64 ptr)
{
    for (int i = 0; i < nsaid; i++)
        if (said[i].cmd == cmd && (!ptr || said[i].ptr == ptr))
            return i;
    return -1;
}

static int await(int fd, u32 cmd, u64 ptr)
{
    for (int tries = 0; tries < 200; tries++) {
        int i = find(cmd, ptr);
        if (i >= 0)
            return i;
        pump(fd);
    }
    return find(cmd, ptr);
}

static void send_txn(int fd, u32 cmd, u32 target, u32 code, void *data,
                     u64 dsize, u64 *offs, u64 osize)
{
    struct {
        u32 cmd;
        struct txn t;
    } __attribute__((packed)) w;
    memset(&w, 0, sizeof w);
    w.cmd = cmd;
    w.t.target = target;
    w.t.code = code;
    w.t.data_size = dsize;
    w.t.offsets_size = osize;
    w.t.buffer = (u64)data;
    w.t.offsets = (u64)offs;
    bw(fd, &w, sizeof w, 0, 0, 0);
}

#define CHILD_OBJECT 0x1234
#define MANAGER_OBJECT 0x3333

static int replied[2];

static void child(void)
{
    int fd = open_binder(BINDER_OPEN_FLAGS);
    int bad = 0;
    struct flat obj = {TYPE_BINDER, 0, CHILD_OBJECT, 0x5678};
    u64 offs[1] = {0};
    send_txn(fd, BC_TRANSACTION, 0, 1, &obj, sizeof obj, offs, sizeof offs);
    int r = await(fd, BR_REPLY, 0);
    if (r < 0)
        bad |= 1;
    if (find(BR_INCREFS, CHILD_OBJECT) < 0 ||
        find(BR_ACQUIRE, CHILD_OBJECT) < 0)
        bad |= 2;
    if (find(BR_RELEASE, CHILD_OBJECT) >= 0)
        bad |= 4; /* the manager holds it */
    sys(NR_write, replied[1], "r", 1);

    if (r >= 0) {
        struct flat *h = (struct flat *)said[r].t.buffer;
        if (h->type != TYPE_HANDLE || !h->binder_or_handle)
            bad |= 8;
        command(fd, BC_ACQUIRE, (u32)h->binder_or_handle);
        free_buffer(fd, said[r].t.buffer);
    }
    if (await(fd, BR_RELEASE, CHILD_OBJECT) < 0)
        bad |= 16;
    if (await(fd, BR_DECREFS, CHILD_OBJECT) < 0)
        bad |= 32;
    sys(NR_exit_group, bad);
}

/* A thread asleep in a read, for the close test below. */
#define CLONE_THREAD_FLAGS \
    (0x100 | 0x200 | 0x400 | 0x800 | 0x10000 | 0x40000 | 0x200000)
static i64 spawn(void *stack_top, void (*fn)(void *), void *arg, int *ctid)
{
    register i64 x0 __asm__("x0") = CLONE_THREAD_FLAGS;
    register i64 x1 __asm__("x1") = (i64)stack_top;
    register i64 x2 __asm__("x2") = 0;
    register i64 x3 __asm__("x3") = 0;
    register i64 x4 __asm__("x4") = (i64)ctid;
    register i64 x8 __asm__("x8") = NR_clone;
    register void *x19 __asm__("x19") = (void *)fn;
    register void *x20 __asm__("x20") = arg;
    __asm__ volatile("svc #0\n"
                     "cbnz x0, 1f\n"
                     "mov x0, x20\n"
                     "blr x19\n"
                     "mov x0, #0\n"
                     "mov x8, #93\n"
                     "svc #0\n"
                     "1:\n"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x8), "r"(x19),
                       "r"(x20)
                     : "memory", "x30");
    return x0;
}

static volatile int reader_started;
static void reader(void *arg)
{
    static u32 buf[64];
    u32 enter = BC_ENTER_LOOPER;
    bw((int)(long)arg, &enter, 4, 0, 0, 0);
    reader_started = 1;
    bw((int)(long)arg, 0, 0, buf, sizeof buf, 0);
}

static char data_for_self[32];

int cmain(void)
{
    int mgr = open_binder(BINDER_OPEN_FLAGS);
    check(sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0) == 0,
          "become context manager");
    u32 enter = BC_ENTER_LOOPER;
    bw(mgr, &enter, 4, 0, 0, 0);

    sys(NR_pipe2, replied, 0);
    i64 pid = sys(NR_clone, 17, 0, 0, 0, 0);
    if (pid == 0)
        child();

    int t = await(mgr, BR_TRANSACTION, 0);
    check(t >= 0, "the child's call arrives");
    u32 handle = 0;
    if (t >= 0) {
        struct flat *o = (struct flat *)said[t].t.buffer;
        handle = (u32)o->binder_or_handle;
        check(o->type == TYPE_HANDLE && handle, "its object is a handle here");
        u64 buffer = said[t].t.buffer;
        command(mgr, BC_ACQUIRE, handle);
        free_buffer(mgr, buffer);

        struct flat mine = {TYPE_BINDER, 0, MANAGER_OBJECT, 0x4444};
        u64 offs[1] = {0};
        send_txn(mgr, BC_REPLY, 0, 0, &mine, sizeof mine, offs, sizeof offs);
    }
    check(await(mgr, BR_ACQUIRE, MANAGER_OBJECT) >= 0 &&
              find(BR_INCREFS, MANAGER_OBJECT) >= 0,
          "the owner hears BR_INCREFS and BR_ACQUIRE");
    check(find(BR_RELEASE, MANAGER_OBJECT) < 0,
          "and no BR_RELEASE while the buffer holds it");

    char c;
    sys(NR_read, replied[0], &c, 1);
    command(mgr, BC_RELEASE, handle);
    int st = -1;
    sys(NR_wait4, pid, &st, 0, 0);
    int code = (st >> 8) & 0xff;
    check(code == 0,
          "the child's checks: told on acquire, told on release, nothing early");

    check(await(mgr, BR_RELEASE, MANAGER_OBJECT) >= 0,
          "a process that dies releases what it held");
    check(await(mgr, BR_DECREFS, MANAGER_OBJECT) >= 0,
          "and BR_DECREFS follows");

    nsaid = 0;
    send_txn(mgr, BC_TRANSACTION, handle, 2, "x", 1, 0, 0);
    check(await(mgr, BR_DEAD_REPLY, 0) >= 0, "a released handle is gone");

    /* Closing a binder fd wakes a thread reading it. */
    {
        int other = open_binder(BINDER_OPEN_FLAGS);
        static char stack[65536] __attribute__((aligned(16)));
        static int tid = 1;
        spawn(stack + sizeof stack, reader, (void *)(long)other, &tid);
        while (!reader_started) {
        }
        struct timespec_k0 {
            i64 s, ns;
        } nap0 = {0, 100000000};
        sys(NR_nanosleep, &nap0, 0);
        sys(NR_close, other);
        i64 until[2] = {5, 0};
        for (int i = 0; i < 5 && tid; i++)
            if (tid)
                sys(NR_futex, &tid, 0, tid, until);
        check(tid == 0, "close wakes a thread in a binder read");
    }

    /* A handle held only weakly cannot become strong. */
    {
        nsaid = 0;
        i64 pid3 = sys(NR_clone, 17, 0, 0, 0, 0);
        if (pid3 == 0) {
            int fd = open_binder(BINDER_OPEN_FLAGS);
            nsaid = 0;
            struct flat obj = {TYPE_BINDER, 0, 0x9999, 0xaaaa};
            u64 offs[1] = {0};
            send_txn(fd, BC_TRANSACTION, 0, 5, &obj, sizeof obj, offs,
                     sizeof offs);
            int bad = await(fd, BR_REPLY, 0) < 0;
            bad |= find(BR_ACQUIRE, 0x9999) < 0;
            nsaid = 0;
            send_txn(fd, BC_TRANSACTION, 0, 6, "x", 1, 0, 0);
            bad |= await(fd, BR_REPLY, 0) < 0;
            bad |= await(fd, BR_RELEASE, 0x9999) < 0;
            bad |= find(BR_ACQUIRE, 0x9999) >= 0;
            sys(NR_exit_group, bad);
        }
        int tt = await(mgr, BR_TRANSACTION, 0);
        check(tt >= 0, "a second child's call arrives");
        if (tt >= 0) {
            u32 h3 = (u32)((struct flat *)said[tt].t.buffer)->binder_or_handle;
            u64 buffer = said[tt].t.buffer;
            command(mgr, BC_INCREFS, h3); /* keep the handle, weakly */
            send_txn(mgr, BC_REPLY, 0, 0, "", 0, 0, 0);
            nsaid = 0;
            int t2 = await(mgr, BR_TRANSACTION, 0);
            u64 buffer2 = t2 >= 0 ? said[t2].t.buffer : 0;
            free_buffer(mgr, buffer);
            command(mgr, BC_ACQUIRE, h3);
            nsaid = 0;
            send_txn(mgr, BC_TRANSACTION, h3, 7, "y", 1, 0, 0);
            check(await(mgr, BR_DEAD_REPLY, 0) >= 0,
                  "a weak handle cannot be called");
            if (t2 >= 0) {
                send_txn(mgr, BC_REPLY, 0, 0, "", 0, 0, 0);
                free_buffer(mgr, buffer2);
            }
        }
        int st3 = -1;
        sys(NR_wait4, pid3, &st3, 0, 0);
        check(st3 == 0,
              "a weak handle's owner hears no BR_ACQUIRE after BR_RELEASE");
    }

    /* A wild object offset must fail, not take down binder; self-call fails. */
    nsaid = 0;
    {
        i64 wild = sys(NR_clone, 17, 0, 0, 0, 0);
        if (wild == 0) {
            int fd = open_binder(BINDER_OPEN_FLAGS);
            char data[32] = {0};
            u64 bad[1] = {0xfffffffffffffff8ul};
            send_txn(fd, BC_TRANSACTION, 0, 3, data, sizeof data, bad,
                     sizeof bad);
            sys(NR_exit_group, await(fd, BR_FAILED_REPLY, 0) >= 0 ? 0 : 1);
        }
        int stw = -1;
        sys(NR_wait4, wild, &stw, 0, 0);
        check(stw == 0, "a wild object offset fails the call");
        nsaid = 0;
        send_txn(mgr, BC_TRANSACTION, 0, 3, data_for_self,
                 sizeof data_for_self, 0, 0);
        check(await(mgr, BR_FAILED_REPLY, 0) >= 0,
              "a process can't call itself");
    }

    /* Obituary before the DONE of a clear sent while it was on its way. */
    nsaid = 0;
    i64 pid2 = sys(NR_clone, 17, 0, 0, 0, 0);
    if (pid2 == 0) {
        int fd = open_binder(BINDER_OPEN_FLAGS);
        struct flat obj = {TYPE_BINDER, 0, 0x7777, 0x8888};
        u64 offs[1] = {0};
        send_txn(fd, BC_TRANSACTION, 0, 4, &obj, sizeof obj, offs, sizeof offs);
        sys(NR_exit_group, 0);
    }
    t = await(mgr, BR_TRANSACTION, 0);
    if (t >= 0) {
        u32 h2 = (u32)((struct flat *)said[t].t.buffer)->binder_or_handle;
        struct {
            u32 cmd;
            u32 handle;
            u64 cookie;
        } __attribute__((packed)) req = {BC_REQUEST_DEATH_NOTIFICATION, h2,
                                         0xd1};
        command(mgr, BC_ACQUIRE, h2);
        bw(mgr, &req, sizeof req, 0, 0, 0);
        u64 buffer = said[t].t.buffer;
        send_txn(mgr, BC_REPLY, 0, 0, "", 0, 0, 0);
        free_buffer(mgr, buffer);
        sys(NR_wait4, pid2, &st, 0, 0);
        struct timespec_k {
            i64 s, ns;
        } nap = {0, 200000000};
        sys(NR_nanosleep, &nap, 0);
        req.cmd = BC_CLEAR_DEATH_NOTIFICATION;
        bw(mgr, &req, sizeof req, 0, 0, 0);
        nsaid = 0;
        int dead = await(mgr, BR_DEAD_BINDER, 0);
        check(dead >= 0, "the obituary still comes");
        check(find(BR_CLEAR_DEATH_NOTIFICATION_DONE, 0) < 0,
              "and the clear's DONE waits for it");
        struct {
            u32 cmd;
            u64 cookie;
        } __attribute__((packed)) done = {BC_DEAD_BINDER_DONE, 0xd1};
        bw(mgr, &done, sizeof done, 0, 0, 0);
        check(await(mgr, BR_CLEAR_DEATH_NOTIFICATION_DONE, 0) >= 0,
              "BC_DEAD_BINDER_DONE releases it");
    }

    /* An obituary comes alone, whatever call is queued behind it. */
    nsaid = 0;
    i64 doomed = sys(NR_clone, 17, 0, 0, 0, 0);
    if (doomed == 0) {
        int fd = open_binder(BINDER_OPEN_FLAGS);
        struct flat obj = {TYPE_BINDER, 0, 0x9999, 0xaaaa};
        u64 offs[1] = {0};
        send_txn(fd, BC_TRANSACTION, 0, 6, &obj, sizeof obj, offs, sizeof offs);
        sys(NR_exit_group, 0);
    }
    t = await(mgr, BR_TRANSACTION, 0);
    if (t >= 0) {
        u32 h3 = (u32)((struct flat *)said[t].t.buffer)->binder_or_handle;
        struct {
            u32 cmd;
            u32 handle;
            u64 cookie;
        } __attribute__((packed)) req = {BC_REQUEST_DEATH_NOTIFICATION, h3,
                                         0xd2};
        command(mgr, BC_ACQUIRE, h3);
        bw(mgr, &req, sizeof req, 0, 0, 0);
        u64 buffer = said[t].t.buffer;
        send_txn(mgr, BC_REPLY, 0, 0, "", 0, 0, 0);
        free_buffer(mgr, buffer);
        sys(NR_wait4, doomed, &st, 0, 0);
        struct timespec_k {
            i64 s, ns;
        } settle = {0, 200000000};
        sys(NR_nanosleep, &settle, 0);
        i64 caller = sys(NR_clone, 17, 0, 0, 0, 0);
        if (caller == 0) {
            int fd = open_binder(BINDER_OPEN_FLAGS);
            struct {
                u32 cmd;
                struct txn t;
            } __attribute__((packed)) w;
            memset(&w, 0, sizeof w);
            w.cmd = BC_TRANSACTION;
            w.t.code = 7;
            w.t.flags = TF_ONE_WAY;
            bw(fd, &w, sizeof w, 0, 0, 0);
            sys(NR_exit_group, 0);
        }
        sys(NR_wait4, caller, &st, 0, 0);
        sys(NR_nanosleep, &settle, 0);
        nsaid = 0;
        check(await(mgr, BR_DEAD_BINDER, 0) >= 0,
              "an obituary, with a call queued behind it");
        check(find(BR_TRANSACTION, 0) < 0, "comes alone in its read");
        struct {
            u32 cmd;
            u64 cookie;
        } __attribute__((packed)) done3 = {BC_DEAD_BINDER_DONE, 0xd2};
        bw(mgr, &done3, sizeof done3, 0, 0, 0);
        check(await(mgr, BR_TRANSACTION, 0) >= 0, "and the call comes next");
    }

    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}