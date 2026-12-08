/* SPDX-License-Identifier: Apache-2.0 */
/* Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/> */
/* See LICENSES for license details. */

/*
 * binder_raw.h — shared freestanding arm64 syscall layer and Binder UAPI for
 * the X-Kernel guest raw-protocol regression suites.
 *
 * Ported from zeroemu guest/binder*.c (Apache-2.0, commit
 * 752b8ca9e812dd38c002967b672125c1bdfa77f3). The protocol constants and wire
 * structures mirror aosp/kbinder/src/uapi.rs byte for byte; the syscall layer
 * speaks the arm64 generic Linux ABI directly through `svc #0`, with no libc.
 *
 * Each suite is one freestanding translation unit: it includes this header,
 * defines `int cmain(void)`, and links alone. `_start` calls `cstart`, which
 * exits with the failure count printed by `check`.
 */
#ifndef BINDER_RAW_H
#define BINDER_RAW_H

typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;

/* arm64 generic syscall numbers (include/uapi/asm-generic/unistd.h). */
#define NR_ioctl 29
#define NR_futex 98
#define NR_nanosleep 101
#define NR_exit 93
#define NR_exit_group 94
#define NR_kill 129
#define NR_setpriority 140
#define NR_getpriority 141
#define NR_openat 56
#define NR_close 57
#define NR_pipe2 59
#define NR_read 63
#define NR_write 64
#define NR_clone 220
#define NR_mmap 222
#define NR_wait4 260

static i64 sys6(i64 n, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f)
{
    register i64 x8 __asm__("x8") = n;
    register i64 x0 __asm__("x0") = a;
    register i64 x1 __asm__("x1") = b;
    register i64 x2 __asm__("x2") = c;
    register i64 x3 __asm__("x3") = d;
    register i64 x4 __asm__("x4") = e;
    register i64 x5 __asm__("x5") = f;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}
#define sys(n, ...) sys6_(n, __VA_ARGS__, 0, 0, 0, 0, 0, 0)
#define sys6_(n, a, b, c, d, e, f, ...) \
    sys6(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

/* The compiler may emit calls to these for struct initialization. */
void *memset(void *d, int c, u64 n)
{
    char *p = d;
    while (n--)
        *p++ = (char)c;
    return d;
}
void *memcpy(void *d, const void *s, u64 n)
{
    char *a = d;
    const char *b = s;
    while (n--)
        *a++ = *b++;
    return d;
}

static inline u64 slen(const char *s)
{
    u64 n = 0;
    while (s[n])
        n++;
    return n;
}
static inline int seq(const char *a, const char *b, u64 n)
{
    while (n--)
        if (*a++ != *b++)
            return 0;
    return 1;
}
static inline void puts_(const char *s)
{
    sys(NR_write, 1, s, slen(s));
}

static int failures;
static inline void check(int cond, const char *name)
{
    puts_(cond ? "ok   " : "FAIL ");
    puts_(name);
    puts_("\n");
    if (!cond)
        failures++;
}

/* Binder UAPI — must match aosp/kbinder/src/uapi.rs. */
#define BINDER_WRITE_READ 0xc0306201
#define BINDER_SET_CONTEXT_MGR 0x40046207
#define BINDER_SET_CONTEXT_MGR_EXT 0x4018620d
#define BINDER_VERSION 0xc0046209
#define BINDER_SET_MAX_THREADS 0x40046205
#define BINDER_THREAD_EXIT 0x40046208

#define BC_TRANSACTION 0x40406300
#define BC_REPLY 0x40406301
#define BC_FREE_BUFFER 0x40086303
#define BC_INCREFS 0x40046304
#define BC_ACQUIRE 0x40046305
#define BC_RELEASE 0x40046306
#define BC_DECREFS 0x40046307
#define BC_INCREFS_DONE 0x40106308
#define BC_ACQUIRE_DONE 0x40106309
#define BC_ENTER_LOOPER 0x630c
#define BC_REGISTER_LOOPER 0x630b
#define BC_EXIT_LOOPER 0x630d
#define BC_REQUEST_DEATH_NOTIFICATION 0x400c630e
#define BC_CLEAR_DEATH_NOTIFICATION 0x400c630f
#define BC_DEAD_BINDER_DONE 0x40086310
#define BC_TRANSACTION_SG 0x40486311
#define BC_REPLY_SG 0x40486312

#define BR_TRANSACTION_SEC_CTX 0x80487202
#define BR_TRANSACTION 0x80407202
#define BR_REPLY 0x80407203
#define BR_DEAD_REPLY 0x7205
#define BR_TRANSACTION_COMPLETE 0x7206
#define BR_INCREFS 0x80107207
#define BR_ACQUIRE 0x80107208
#define BR_RELEASE 0x80107209
#define BR_DECREFS 0x8010720a
#define BR_NOOP 0x720c
#define BR_SPAWN_LOOPER 0x720d
#define BR_DEAD_BINDER 0x8008720f
#define BR_CLEAR_DEATH_NOTIFICATION_DONE 0x80087210
#define BR_FAILED_REPLY 0x7211

#define TYPE_BINDER 0x73622a85
#define TYPE_WEAK_BINDER 0x77622a85
#define TYPE_HANDLE 0x73682a85
#define TYPE_WEAK_HANDLE 0x77682a85
#define TYPE_FD 0x66642a85
#define TYPE_FDA 0x66646185
#define TYPE_PTR 0x70742a85

#define TF_ONE_WAY 0x01
#define TF_ACCEPT_FDS 0x10

struct bwr {
    u64 wsize, wcons, wbuf, rsize, rcons, rbuf;
};
struct txn {
    u64 target, cookie;
    u32 code, flags;
    int sender_pid;
    u32 sender_euid;
    u64 data_size, offsets_size, buffer, offsets;
};
struct flat {
    u32 type, flags;
    u64 binder_or_handle, cookie;
};

/* O_RDWR|O_CLOEXEC; the unwind suite adds O_NONBLOCK (02004002). */
#define BINDER_OPEN_FLAGS 02000002
#define BINDER_OPEN_FLAGS_NONBLOCK 02004002
#define BINDER_ARENA_SIZE (128 * 1024)

static inline int open_binder(unsigned flags)
{
    int fd = (int)sys(NR_openat, -100, "/dev/binder", flags, 0);
    if (fd >= 0)
        sys(NR_mmap, 0, BINDER_ARENA_SIZE, 1 /* PROT_READ */,
            2 /* MAP_PRIVATE */, fd, 0);
    return fd;
}

static inline i64 bw(int fd, void *w, u64 wn, void *r, u64 rn, u64 *got)
{
    struct bwr b = {wn, 0, (u64)w, rn, 0, (u64)r};
    i64 ret = sys(NR_ioctl, fd, BINDER_WRITE_READ, &b);
    if (got)
        *got = b.rcons;
    return ret;
}

int cmain(void);

void __attribute__((noreturn)) cstart(void)
{
    sys(NR_exit_group, cmain());
    __builtin_unreachable();
}

__asm__(".global _start\n_start:\n bl cstart\n");

#endif /* BINDER_RAW_H */