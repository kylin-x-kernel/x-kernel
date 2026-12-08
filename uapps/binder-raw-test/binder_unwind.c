/* SPDX-License-Identifier: Apache-2.0 */
/* Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/> */
/* See LICENSES for license details. */

/*
 * binder_unwind.c — guest raw-protocol regression: a thread's transaction stack
 * unwinds in order. A call whose target died ends only when the thread is back
 * down to it; a call back up a chain of processes finds the thread at the
 * chain's head. Also exercises priority inheritance (higher only).
 *
 * Ported from zeroemu guest/binder_unwind.c (Apache-2.0, commit
 * 752b8ca9e812dd38c002967b672125c1bdfa77f3).
 */
#include "binder_raw.h"

#define CODE_X 1
#define CODE_Y 2
#define CODE_Z 3
#define CODE_X2 4
#define CODE_X3 5
#define CODE_CALL_X 10
#define CODE_CALLBACK 11
#define CODE_PLAIN 20
#define CODE_RELAY 21
#define CODE_RELAYED 22
#define CODE_CHAIN 23
#define CODE_PRIORITY 24

static void nap(u64 ms)
{
    struct {
        u64 s, ns;
    } ts = {ms / 1000, ms % 1000 * 1000000};
    sys(NR_nanosleep, &ts, 0);
}

static void write_cmds(int fd, void *w, u64 n)
{
    struct bwr b = {n, 0, (u64)w, 0, 0, 0};
    sys(NR_ioctl, fd, BINDER_WRITE_READ, &b);
}

/* The next command worth looking at, 0 after `ms` of silence. */
static u32 in[64];
static u64 in_len, in_pos;
static u32 next_within(int fd, struct txn **t, int ms)
{
    for (int waited = 0; waited < ms;) {
        if (in_pos >= in_len) {
            struct bwr b = {0, 0, 0, sizeof in, 0, (u64)in};
            in_pos = in_len = 0;
            if (sys(NR_ioctl, fd, BINDER_WRITE_READ, &b) == 0 &&
                !(b.rcons == 4 && in[0] == BR_NOOP))
                in_len = b.rcons;
        }
        if (in_pos >= in_len) {
            nap(2);
            waited += 2;
            continue;
        }
        u32 cmd = *(u32 *)((char *)in + in_pos);
        void *arg = (char *)in + in_pos + 4;
        in_pos += 4 + ((cmd >> 16) & 0x3fff);
        if (cmd == BR_NOOP || cmd == BR_SPAWN_LOOPER || cmd == BR_INCREFS ||
            cmd == BR_ACQUIRE || cmd == BR_RELEASE || cmd == BR_DECREFS)
            continue;
        if (t)
            *t = arg;
        return cmd;
    }
    return 0;
}
static u32 next_cmd(int fd, struct txn **t)
{
    return next_within(fd, t, 5000);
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
    write_cmds(fd, &w, sizeof w);
}
static void reply(int fd, const char *data, u64 n)
{
    send_txn(fd, BC_REPLY, 0, 0, (void *)data, n, 0, 0);
}
static void acquire(int fd, u32 handle)
{
    struct {
        u32 cmd, handle;
    } w = {BC_ACQUIRE, handle};
    write_cmds(fd, &w, sizeof w);
}

static int call_for_reply(int fd, u32 handle, u32 code, u64 n)
{
    struct txn *r = 0;
    send_txn(fd, BC_TRANSACTION, handle, code, 0, 0, 0, 0);
    u32 c = next_cmd(fd, 0);
    if (c != BR_TRANSACTION_COMPLETE)
        return 0;
    return next_cmd(fd, &r) == BR_REPLY && r->data_size == n;
}

static int serve_start(u32 code)
{
    int fd = open_binder(BINDER_OPEN_FLAGS_NONBLOCK);
    struct flat obj = {TYPE_BINDER, 0, code * 0x100, code * 0x1000};
    u64 off = 0;
    struct txn *r = 0;
    send_txn(fd, BC_TRANSACTION, 0, code, &obj, sizeof obj, &off, 8);
    while (next_cmd(fd, &r) != BR_REPLY) {
    }
    return fd;
}

static int sent[2];
static void __attribute__((noreturn)) dies_in_callback(u32 code)
{
    int fd = serve_start(code);
    for (;;) {
        struct txn *t = 0;
        if (next_cmd(fd, &t) == BR_TRANSACTION) {
            send_txn(fd, BC_TRANSACTION, 0, CODE_CALLBACK, 0, 0, 0, 0);
            sys(NR_write, sent[1], "x", 1);
        }
    }
}

static void __attribute__((noreturn)) third_party(void)
{
    int fd = serve_start(CODE_Y);
    for (;;) {
        struct txn *t = 0;
        if (next_cmd(fd, &t) != BR_TRANSACTION)
            continue;
        if (t->code == CODE_RELAY) {
            u32 h = (u32)((struct flat *)t->buffer)->binder_or_handle;
            acquire(fd, h);
            call_for_reply(fd, h, CODE_RELAYED, 0);
        }
        if (t->code == CODE_PRIORITY) {
            static char anything[64];
            reply(fd, anything, sys(NR_getpriority, 0, 0));
            continue;
        }
        reply(fd, "YYYY", 4);
    }
}

static void __attribute__((noreturn)) chain_end(void)
{
    int fd = serve_start(CODE_Z);
    for (;;) {
        struct txn *t = 0;
        if (next_cmd(fd, &t) != BR_TRANSACTION)
            continue;
        call_for_reply(fd, 0, CODE_CHAIN, 0);
        reply(fd, 0, 0);
    }
}

int cmain(void)
{
    int mgr = open_binder(BINDER_OPEN_FLAGS_NONBLOCK);
    check(sys(NR_ioctl, mgr, BINDER_SET_CONTEXT_MGR, 0) == 0,
          "become context manager");
    u32 enter = BC_ENTER_LOOPER;
    write_cmds(mgr, &enter, 4);

    sys(NR_pipe2, sent, 0);
    i64 x = sys(NR_clone, 17, 0, 0, 0, 0);
    if (x == 0)
        dies_in_callback(CODE_X);
    i64 x2 = sys(NR_clone, 17, 0, 0, 0, 0);
    if (x2 == 0)
        dies_in_callback(CODE_X2);
    i64 x3 = sys(NR_clone, 17, 0, 0, 0, 0);
    if (x3 == 0)
        dies_in_callback(CODE_X3);
    i64 y = sys(NR_clone, 17, 0, 0, 0, 0);
    if (y == 0)
        third_party();
    i64 z = sys(NR_clone, 17, 0, 0, 0, 0);
    if (z == 0)
        chain_end();

    u32 handles[6] = {0};
    for (int i = 0; i < 5; i++) {
        struct txn *t = 0;
        if (next_cmd(mgr, &t) != BR_TRANSACTION)
            break;
        u32 h = (u32)((struct flat *)t->buffer)->binder_or_handle;
        u32 code = t->code;
        handles[code] = h;
        acquire(mgr, h);
        reply(mgr, 0, 0);
        check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE, "server registered");
    }
    u32 hx = handles[CODE_X], hy = handles[CODE_Y], hz = handles[CODE_Z],
        hx2 = handles[CODE_X2], hx3 = handles[CODE_X3];
    check(hx && hy && hz && hx2 && hx3, "have all the servers");
    char said;

    send_txn(mgr, BC_TRANSACTION, hx, CODE_CALL_X, 0, 0, 0, 0);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE, "call to X accepted");
    struct txn *t = 0;
    check(next_cmd(mgr, &t) == BR_TRANSACTION && t->code == CODE_CALLBACK,
          "X's callback comes to the thread calling X");
    sys(NR_read, sent[0], &said, 1);

    sys(NR_kill, x, 9);
    sys(NR_wait4, x, 0, 0, 0);
    nap(200);

    check(call_for_reply(mgr, hy, CODE_PLAIN, 4),
          "X died: a call made inside its callback gets its own reply");
    reply(mgr, 0, 0);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE,
          "the callback's reply completes");
    check(next_cmd(mgr, 0) == BR_DEAD_REPLY,
          "only now does the call to X end, in BR_DEAD_REPLY");
    check(call_for_reply(mgr, hy, CODE_PLAIN, 4),
          "the thread's stack is clean afterwards");

    send_txn(mgr, BC_TRANSACTION, hx2, CODE_CALL_X, 0, 0, 0, 0);
    sys(NR_read, sent[0], &said, 1);
    sys(NR_kill, x2, 9);
    sys(NR_wait4, x2, 0, 0, 0);
    nap(200);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE,
          "call to a process that died accepted before it did");
    t = 0;
    check(next_cmd(mgr, &t) == BR_TRANSACTION && t->code == CODE_CALLBACK,
          "its callback still arrives");
    reply(mgr, 0, 0);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE,
          "the reply to it completes");
    check(next_cmd(mgr, 0) == BR_DEAD_REPLY,
          "then the call ends in BR_DEAD_REPLY");
    check(call_for_reply(mgr, hy, CODE_PLAIN, 4),
          "the thread's stack is clean again");

    /* test -> Y -> X3 -> test, with X3 killed during the callback. */
    struct flat to_x3 = {TYPE_HANDLE, 0, hx3, 0};
    u64 at0 = 0;
    send_txn(mgr, BC_TRANSACTION, hy, CODE_RELAY, &to_x3, sizeof to_x3, &at0, 8);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE, "call to Y accepted");
    t = 0;
    check(next_cmd(mgr, &t) == BR_TRANSACTION && t->code == CODE_CALLBACK,
          "a chain's callback reaches its head");
    sys(NR_read, sent[0], &said, 1);
    sys(NR_kill, x3, 9);
    sys(NR_wait4, x3, 0, 0, 0);
    nap(200);
    check(next_within(mgr, 0, 300) == 0,
          "X3 died: nothing arrives while its callback is being handled");
    reply(mgr, 0, 0);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE,
          "the callback's reply finds no one and completes");
    struct txn *y_said = 0;
    check(next_cmd(mgr, &y_said) == BR_REPLY && y_said->data_size == 4,
          "Y hears of the death, and answers");

    /* A call runs at its caller's priority if higher, else nice 0. */
    sys(NR_setpriority, 0, 0, -5);
    check(call_for_reply(mgr, hy, CODE_PRIORITY, 25),
          "a handler takes on a higher priority from its caller");
    sys(NR_setpriority, 0, 0, 5);
    check(call_for_reply(mgr, hy, CODE_PRIORITY, 20), "but not a lower one");
    sys(NR_setpriority, 0, 0, 0);

    /* test -> Y -> Z -> test: the last call belongs on the chain's head. */
    struct flat obj = {TYPE_HANDLE, 0, hz, 0};
    u64 off = 0;
    send_txn(mgr, BC_TRANSACTION, hy, CODE_RELAY, &obj, sizeof obj, &off, 8);
    check(next_cmd(mgr, 0) == BR_TRANSACTION_COMPLETE,
          "call down the chain accepted");
    t = 0;
    check(next_cmd(mgr, &t) == BR_TRANSACTION && t->code == CODE_CHAIN,
          "a call back up a chain comes to the thread at its head");
    reply(mgr, 0, 0);
    struct txn *r = 0;
    u32 c = next_cmd(mgr, 0);
    if (c == BR_TRANSACTION_COMPLETE)
        c = next_cmd(mgr, &r);
    check(c == BR_REPLY && r && r->data_size == 4,
          "and the chain unwinds to its reply");

    sys(NR_kill, y, 9);
    sys(NR_kill, z, 9);
    sys(NR_wait4, y, 0, 0, 0);
    sys(NR_wait4, z, 0, 0, 0);
    puts_(failures ? "SOME CHECKS FAILED\n" : "all checks passed\n");
    return failures;
}