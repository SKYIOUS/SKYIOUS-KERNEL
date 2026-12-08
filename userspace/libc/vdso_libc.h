/*
 * vDSO libc wrapper - vDSO as PRIMARY ABI for SKYIOUS KERNEL
 *
 * This is a minimal libc wrapper that uses vDSO as the PRIMARY ABI.
 * Syscalls are ONLY used as fallback when vDSO is unavailable.
 *
 * Compile: gcc -static -nostdlib -nostartfiles -D VDSO_LIBC_TEST -o vdso_libc_test vdso_libc.c vdso_libc_test.c
 * Run in Vahi kernel: ./vdso_libc_test
 *
 * Design principle: vDSO is the PRIMARY ABI, syscalls are fallback only.
 * This is the opposite of Linux where syscalls are primary and vDSO is an optimization.
 */

#ifndef VDSO_LIBC_H
#define VDSO_LIBC_H

#include <stdint.h>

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

/* vDSO data structure (matches kernel's VdsoData) - internal, not exposed */
/* Per-process vDSO base is discovered via AT_SYSINFO_EHDR auxv entry */

struct vdso_data {
    volatile uint64_t seq;
    volatile uint64_t monotonic_sec;
    volatile uint32_t monotonic_nsec;
    uint32_t _pad1;
    volatile uint64_t realtime_sec;
    volatile uint32_t realtime_nsec;
    uint32_t _pad2;
    volatile uint64_t tsc_freq_hz;
    uint32_t tsc_mult;
    uint32_t tsc_shift;
    volatile uint64_t tsc_base;
    volatile uint64_t tsc_base_origin;
    volatile uint64_t pid_cpu_seq;
    volatile uint64_t pid;
    volatile uint32_t cpu_id;
    uint32_t _pad3;
    volatile uint64_t thread_cputime_ns;
    struct {
        uint8_t has_avx2;
        uint8_t has_nvme;
        uint8_t has_xhci;
        uint8_t has_virtio_gpu;
        uint16_t net_stack_version;
        uint16_t fs_features;
        uint32_t _pad;
    } kernel_flags;
    volatile uint64_t process_cgroup_id;
    volatile uint64_t process_namespace_flags;
    volatile uint64_t process_cap_effective;
    volatile uint32_t vdso_abi_version;
    uint32_t _pad4;
};

/* Architecture-specific timer source */
enum vdso_timer_source {
    VDSO_TIMER_TSC,      /* x86_64 TSC */
    VDSO_TIMER_CNTRVCT,  /* aarch64 CNTVCT_EL0 */
    VDSO_TIMER_RISCV,    /* riscv64 `time` CSR / CLINT mtime */
};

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

#endif /* VDSO_LIBC_H */