/*
 * vDSO libc wrapper - vDSO as PRIMARY ABI for SKYIOUS KERNEL
 *
 * This is a minimal libc wrapper that uses vDSO as the PRIMARY ABI.
 * Syscalls are ONLY used as fallback when vDSO is unavailable.
 *
 * Build (freestanding, no libc startup):
 *   cc -std=c11 -ffreestanding -nostdlib -nostartfiles -T vdso_test.ld \
 *      -DVDSO_LIBC_TEST -o vdso_libc_test vdso_libc.c vdso_libc_test.c
 *
 * Design principle: vDSO is the PRIMARY ABI, syscalls are fallback only.
 * This is the opposite of Linux where syscalls are primary and vDSO is an optimization.
 */

#ifndef VDSO_LIBC_H
#define VDSO_LIBC_H

#include <stdint.h>
#include <stddef.h> /* offsetof */

/* auxv types (normally from elf.h) */
typedef struct {
    uint64_t a_type;
    union {
        uint64_t a_val;
    } a_un;
} Elf64_auxv_t;

/* Type definitions for standalone compilation */
struct timespec {
    long tv_sec;
    long tv_nsec;
};

/*
 * The one definition of the kernel ABI page (kernel/src/vdso/data.rs).
 * Field order and widths are the published contract: the offset assertions
 * below must stay in step with the kernel's own `offset_of!` assertions.
 */
struct vdso_data {
    volatile uint64_t seq;                  /* 0x000: time seqlock */
    volatile uint64_t monotonic_sec;        /* 0x008 */
    volatile uint32_t monotonic_nsec;       /* 0x010 */
    uint32_t _pad1;
    volatile uint64_t realtime_sec;         /* 0x018 */
    volatile uint32_t realtime_nsec;        /* 0x020 */
    uint32_t _pad2;
    volatile uint64_t tsc_freq_hz;          /* 0x028 */
    uint32_t tsc_mult;                      /* 0x030 */
    uint32_t tsc_shift;                     /* 0x034 */
    volatile uint64_t tsc_base;             /* 0x038 */
    volatile uint64_t tsc_base_origin;      /* 0x040 */
    volatile uint64_t pid_cpu_seq;          /* 0x048: pid/cpu seqlock */
    volatile uint64_t pid;                  /* 0x050 */
    volatile uint32_t cpu_id;               /* 0x058 */
    uint32_t _pad3;
    volatile uint64_t thread_cputime_ns;    /* 0x060 */
    volatile uint64_t kernel_flags;         /* 0x068 */
    volatile uint64_t process_cgroup_id;    /* 0x070 */
    volatile uint64_t process_namespace_flags; /* 0x078 */
    volatile uint64_t process_cap_effective;   /* 0x080 */
    volatile uint32_t tsc_sync_ack_count;   /* 0x088 */
    volatile uint32_t tsc_sync_seq;         /* 0x08C */
    volatile uint32_t vdso_abi_version;     /* 0x090 */
};

_Static_assert(offsetof(struct vdso_data, seq) == 0x000, "seq ABI offset");
_Static_assert(offsetof(struct vdso_data, monotonic_sec) == 0x008, "monotonic_sec ABI offset");
_Static_assert(offsetof(struct vdso_data, realtime_sec) == 0x018, "realtime_sec ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_freq_hz) == 0x028, "tsc_freq_hz ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_mult) == 0x030, "tsc_mult ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_shift) == 0x034, "tsc_shift ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_base) == 0x038, "tsc_base ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_base_origin) == 0x040, "tsc_base_origin ABI offset");
_Static_assert(offsetof(struct vdso_data, pid_cpu_seq) == 0x048, "pid_cpu_seq ABI offset");
_Static_assert(offsetof(struct vdso_data, pid) == 0x050, "pid ABI offset");
_Static_assert(offsetof(struct vdso_data, cpu_id) == 0x058, "cpu_id ABI offset");
_Static_assert(offsetof(struct vdso_data, thread_cputime_ns) == 0x060, "thread_cputime_ns ABI offset");
_Static_assert(offsetof(struct vdso_data, kernel_flags) == 0x068, "kernel_flags ABI offset");
_Static_assert(offsetof(struct vdso_data, process_cgroup_id) == 0x070, "process info ABI offset");
_Static_assert(offsetof(struct vdso_data, process_namespace_flags) == 0x078, "process ns ABI offset");
_Static_assert(offsetof(struct vdso_data, process_cap_effective) == 0x080, "process caps ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_sync_ack_count) == 0x088, "tsc_sync_ack_count ABI offset");
_Static_assert(offsetof(struct vdso_data, tsc_sync_seq) == 0x08C, "tsc_sync_seq ABI offset");
_Static_assert(offsetof(struct vdso_data, vdso_abi_version) == 0x090, "vDSO version ABI offset");

/* Mirrors kernel/src/task/scheduler/mod.rs MAX_CPUS. */
#define MAX_CPUS        8
#define PAGE_SIZE       4096

/* Clock IDs (Linux-compatible + SKYIOUS extensions) */
#define CLOCK_REALTIME              0
#define CLOCK_MONOTONIC             1
#define CLOCK_PROCESS_CPUTIME_ID    2
#define CLOCK_THREAD_CPUTIME_ID     3
#define CLOCK_MONOTONIC_RAW         4
#define CLOCK_REALTIME_COARSE       5
#define CLOCK_MONOTONIC_COARSE      6
#define CLOCK_BOOTTIME              7
#define CLOCK_REALTIME_ALARM        8
#define CLOCK_BOOTTIME_ALARM        9
#define CLOCK_SKYIOUS_THREAD_CPUTIME  100
#define CLOCK_SKYIOUS_SCHED_DEADLINE 101
#define CLOCK_SKYIOUS_BOOT_NS       102
#define CLOCK_SKYIOUS_KERNEL_FLAGS  103
#define CLOCK_SKYIOUS_PROCESS_INFO  104
#define CLOCK_SKYIOUS_VDSO_VERSION  105

/* Auxiliary vector types */
#define AT_SYSINFO_EHDR    33
#define AT_RANDOM          25
#define AT_NULL            0

/* Syscall numbers (x86_64 Linux-compatible) */
#define SYS_clock_gettime   228
#define SYS_getpid          39
#define SYS_getcpu          309
#define SYS_clock_getres    229
#define SYS_write           1

/* ============================================================
 * Function declarations (implementations in vdso_libc.c)
 * ============================================================ */

/*
 * Locate the vDSO from the process entry stack's auxv. Must be called before
 * the first clock/pid call; without it every call takes the syscall path
 * (vdso_libc.c has no way to find the auxv on its own).
 */
void vdso_libc_init(const Elf64_auxv_t *auxv);

/* vDSO Primary ABI: clock_gettime */
int clock_gettime(int clock_id, struct timespec *tp);

/* vDSO Primary ABI: clock_getres */
int clock_getres(int clock_id, struct timespec *tp);

/* vDSO Primary ABI: getpid */
long getpid(void);

/* vDSO Primary ABI: getcpu */
int getcpu(unsigned *cpu, unsigned *node);

/* High-resolution TSC time (SKYIOUS extension) */
uint64_t get_time_ns_tsc(void);

#ifdef VDSO_LIBC_TEST
/* Number of calls that took the syscall fallback (test instrumentation). */
extern volatile unsigned vdso_fallback_count;
#endif

#endif /* VDSO_LIBC_H */
