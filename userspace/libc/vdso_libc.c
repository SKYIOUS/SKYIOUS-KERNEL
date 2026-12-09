/*
 * vDSO libc wrapper - vDSO as PRIMARY ABI for SKYIOUS KERNEL
 *
 * This is a minimal libc wrapper that uses vDSO as the PRIMARY ABI.
 * Syscalls are ONLY used as fallback when vDSO is unavailable.
 *
 * Build (freestanding, no libc startup):
 *   cc -std=c11 -ffreestanding -nostdlib -nostartfiles -T vdso_test.ld \
 *      -DVDSO_LIBC_TEST -o vdso_libc_test vdso_libc.c vdso_libc_test.c
 * Run in Vahi kernel: ./vdso_libc_test
 *
 * Design principle: vDSO is the PRIMARY ABI, syscalls are fallback only.
 * This is the opposite of Linux where syscalls are primary and vDSO is an optimization.
 */

#include "vdso_libc.h"

#include <stdint.h>
#include <stddef.h> /* for NULL */

/* Per-process vDSO base, set by vdso_libc_init() from auxv AT_SYSINFO_EHDR. */
static uint64_t vdso_base = 0;

#ifdef VDSO_LIBC_TEST
volatile unsigned vdso_fallback_count;
#define VDSO_NOTE_FALLBACK() (vdso_fallback_count++)
#else
#define VDSO_NOTE_FALLBACK() ((void)0)
#endif

/* ============================================================
 * Internal vDSO access helpers
 * ============================================================ */

/* Locate the per-process vDSO base from the auxv handed over by the entry shim. */
void vdso_libc_init(const Elf64_auxv_t *auxv) {
    vdso_base = 0;
    if (!auxv) return;
    for (; auxv->a_type != AT_NULL; auxv++) {
        if (auxv->a_type == AT_SYSINFO_EHDR) {
            vdso_base = auxv->a_un.a_val;
            return;
        }
    }
}

/* Log-once helper to avoid spam */
static int vdso_logged_fallback = 0;

static inline void vdso_log_once(const char *msg) {
    if (!__atomic_load_n(&vdso_logged_fallback, __ATOMIC_ACQUIRE)) {
        __atomic_store_n(&vdso_logged_fallback, 1, __ATOMIC_RELEASE);
        size_t len = 0;
        while (msg[len]) len++;
        __asm__ volatile("syscall"
            : : "a"((long)SYS_write), "D"((long)1), "S"(msg), "d"(len)
            : "rcx", "r11", "memory");
    }
}

/* getcpu(2): the kernel's view of the current CPU (syscall 309). */
static inline int vdso_cpu_syscall(unsigned *cpu) {
    long ret;
    __asm__ volatile("syscall"
        : "=a"(ret)
        : "a"((long)SYS_getcpu), "D"(cpu), "S"((long)0), "d"((long)0)
        : "rcx", "r11", "memory");
    return (int)ret;
}

#if defined(__x86_64__)
/* CPU index the kernel publishes in IA32_TSC_AUX, read atomically with the TSC
 * by rdtscp. Zero means the kernel has not populated it (see probe below). */
static inline unsigned vdso_read_tsc_aux(void) {
    uint32_t aux;
    __asm__ volatile("rdtscp" : "=c"(aux) : : "rax", "rdx", "memory");
    return aux;
}

enum { VDSO_AUX_UNKNOWN = -1, VDSO_AUX_UNUSABLE = 0, VDSO_AUX_USABLE = 1 };
static volatile int vdso_tsc_aux_state = VDSO_AUX_UNKNOWN;

/*
 * Is IA32_TSC_AUX populated with the current CPU index? Decided once: a zero
 * value is the register's boot default on every CPU of a kernel that never
 * writes it, so an exact match against getcpu(2) on a non-zero CPU is the only
 * positive evidence.
 * shortcut: a process first scheduled on CPU 0 of a kernel that does populate
 * TSC_AUX pays the getcpu call forever; re-probe per thread if that matters.
 */
static int vdso_tsc_aux_usable(void) {
    int state = vdso_tsc_aux_state;
    if (state != VDSO_AUX_UNKNOWN) return state;

    unsigned aux = vdso_read_tsc_aux();
    unsigned cpu = 0;
    state = (aux != 0 && vdso_cpu_syscall(&cpu) == 0 && cpu == aux) ? VDSO_AUX_USABLE
                                                                   : VDSO_AUX_UNUSABLE;
    vdso_tsc_aux_state = state;
    return state;
}
#endif

/* Current CPU: TSC_AUX when the kernel populates it, getcpu(2) otherwise. */
static inline int vdso_cpu_now(unsigned *cpu) {
#if defined(__x86_64__)
    if (vdso_tsc_aux_usable()) {
        *cpu = vdso_read_tsc_aux();
        return 0;
    }
#endif
    return vdso_cpu_syscall(cpu);
}

/* Get current CPU's vDSO page, with CPU ID returned via output parameter */
static inline const struct vdso_data *vdso_page_current(unsigned *out_cpu) {
    if (vdso_base == 0) return NULL;

    unsigned cpu = 0;
    if (vdso_cpu_now(&cpu) != 0) return NULL;
    if (cpu >= MAX_CPUS) return NULL;

    const struct vdso_data *vdso =
        (const struct vdso_data *)(vdso_base + (uint64_t)cpu * PAGE_SIZE);
    uint64_t seq = __atomic_load_n(&vdso->seq, __ATOMIC_ACQUIRE);
    uint64_t freq = __atomic_load_n(&vdso->tsc_freq_hz, __ATOMIC_ACQUIRE);
    if (freq == 0 || (seq & 1)) return NULL;

    if (out_cpu) *out_cpu = cpu;
    return vdso;
}

/* Architecture-specific timer read */
static inline uint64_t vdso_read_timer(void) {
#if defined(__x86_64__)
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | lo;
#elif defined(__aarch64__)
    uint64_t val;
    __asm__ __volatile__("mrs %0, cntvct_el0" : "=r"(val));
    return val;
#elif defined(__riscv)
    uint64_t val;
    __asm__ __volatile__("rdtime %0" : "=r"(val));
    return val;
#else
    return 0;
#endif
}

/* Get timer frequency for current architecture */
static inline uint64_t vdso_get_timer_freq(const struct vdso_data *vdso) {
    return __atomic_load_n(&vdso->tsc_freq_hz, __ATOMIC_ACQUIRE);
}

/* Generic seqlock-protected read with CPU identity validation.
 * Validates CPU identity within the retry loop so that a thread which migrated
 * during the read does not return another CPU's page contents. The page's own
 * cpu_id cannot serve here: it names the page, which is always the one the
 * caller selected. Returns -1 on migration so the caller uses the syscall. */
static inline int vdso_read_seqlock_cpu(const struct vdso_data *vdso,
                                         const volatile uint64_t *seq_ptr,
                                         void (*read_fn)(const struct vdso_data *, void *),
                                         void *out,
                                         unsigned expected_cpu) {
    uint64_t seq;
    do {
        seq = __atomic_load_n(seq_ptr, __ATOMIC_ACQUIRE);
        if (seq & 1) continue;
        read_fn(vdso, out);
#if defined(__x86_64__)
        /* Without TSC_AUX there is no cheap way to notice a migration; the
         * getcpu call that selected the page is the only CPU identity we have. */
        if (vdso_tsc_aux_usable() && vdso_read_tsc_aux() != expected_cpu) {
            return -1; /* Migration detected */
        }
#endif
    } while (seq != __atomic_load_n(seq_ptr, __ATOMIC_ACQUIRE) || (seq & 1));
    return 0;
}

/* Read helpers for specific fields */
static inline void vdso_read_monotonic(const struct vdso_data *v, void *out) {
    struct timespec *ts = (struct timespec *)out;
    ts->tv_sec = (long)__atomic_load_n(&v->monotonic_sec, __ATOMIC_RELAXED);
    ts->tv_nsec = (long)__atomic_load_n(&v->monotonic_nsec, __ATOMIC_RELAXED);
}

static inline void vdso_read_realtime(const struct vdso_data *v, void *out) {
    struct timespec *ts = (struct timespec *)out;
    ts->tv_sec = (long)__atomic_load_n(&v->realtime_sec, __ATOMIC_RELAXED);
    ts->tv_nsec = (long)__atomic_load_n(&v->realtime_nsec, __ATOMIC_RELAXED);
}

static inline void vdso_read_pid_cpu(const struct vdso_data *v, void *out) {
    long *out_arr = (long *)out;
    out_arr[0] = (long)__atomic_load_n(&v->pid, __ATOMIC_RELAXED);
    out_arr[1] = (long)__atomic_load_n(&v->cpu_id, __ATOMIC_RELAXED);
}

/* ============================================================
 * vDSO Primary ABI: clock_gettime
 * ============================================================ */

int clock_gettime(int clock_id, struct timespec *tp) {
    if (!tp) return -1; /* EFAULT */

    unsigned cpu = 0;
    const struct vdso_data *vdso = vdso_page_current(&cpu);
    if (!vdso) goto fallback;

    uint64_t freq = vdso_get_timer_freq(vdso);
    if (freq == 0) goto fallback;

    switch (clock_id) {
        case CLOCK_MONOTONIC:
            if (vdso_read_seqlock_cpu(vdso, &vdso->seq, vdso_read_monotonic, tp, cpu)) goto fallback;
            return 0;

        case CLOCK_REALTIME:
            if (vdso_read_seqlock_cpu(vdso, &vdso->seq, vdso_read_realtime, tp, cpu)) goto fallback;
            return 0;

        case CLOCK_MONOTONIC_RAW:
        case CLOCK_BOOTTIME:
            /* Fall back to TSC-based time for raw/boottime */
            if (vdso_read_seqlock_cpu(vdso, &vdso->seq, vdso_read_monotonic, tp, cpu)) goto fallback;
            return 0;

        case CLOCK_PROCESS_CPUTIME_ID:
        case CLOCK_THREAD_CPUTIME_ID:
        case CLOCK_SKYIOUS_THREAD_CPUTIME:
        case CLOCK_SKYIOUS_SCHED_DEADLINE:
            goto fallback;

        case CLOCK_SKYIOUS_BOOT_NS:
            /* SKYIOUS-native: raw TSC nanoseconds since boot.
             * Uses tsc_base_origin (preserved across TSC syncs) to maintain
             * boot-relative time across TSC base rewrites. */
            {
                uint64_t freq = __atomic_load_n(&vdso->tsc_freq_hz, __ATOMIC_ACQUIRE);
                if (freq == 0) goto fallback;

#if defined(__x86_64__)
                uint32_t mult = vdso->tsc_mult;
                uint32_t shift = vdso->tsc_shift;
                uint64_t base = __atomic_load_n(&vdso->tsc_base_origin, __ATOMIC_ACQUIRE);
                uint64_t now = vdso_read_timer();
                uint64_t delta = now - base;
                uint64_t ns = ((__uint128_t)delta * mult) >> shift;
                tp->tv_sec = ns / 1000000000;
                tp->tv_nsec = ns % 1000000000;
                return 0;
#else
                uint64_t base = __atomic_load_n(&vdso->tsc_base_origin, __ATOMIC_ACQUIRE);
                uint64_t now = vdso_read_timer();
                uint64_t delta = now - base;
                uint64_t ns = (delta * 1000000000ULL) / freq;
                tp->tv_sec = ns / 1000000000;
                tp->tv_nsec = ns % 1000000000;
                return 0;
#endif
            }

        case CLOCK_SKYIOUS_KERNEL_FLAGS:
            {
                uint64_t sec = vdso->kernel_flags & 0xF; /* low 4 bits: has_avx2, has_nvme, has_xhci, has_virtio_gpu */
                uint32_t nsec = (uint32_t)(vdso->kernel_flags >> 4);
                tp->tv_sec = (long)sec;
                tp->tv_nsec = (long)nsec;
                return 0;
            }

        case CLOCK_SKYIOUS_PROCESS_INFO:
            {
                uint64_t cgroup_id = __atomic_load_n(&vdso->process_cgroup_id, __ATOMIC_ACQUIRE);
                uint64_t ns_flags = __atomic_load_n(&vdso->process_namespace_flags, __ATOMIC_ACQUIRE);
                uint64_t cap_eff = __atomic_load_n(&vdso->process_cap_effective, __ATOMIC_ACQUIRE);
                tp->tv_sec = (long)(cgroup_id & 0xFFFFFFFF);
                tp->tv_nsec = (long)((ns_flags & 0xFFFFFFFF) | ((cap_eff & 0xFFFFFFFF) << 32));
                return 0;
            }

        case CLOCK_SKYIOUS_VDSO_VERSION:
            {
                uint32_t version = (uint32_t)__atomic_load_n(&vdso->vdso_abi_version, __ATOMIC_ACQUIRE);
                tp->tv_sec = (long)version;
                tp->tv_nsec = 0;
                return 0;
            }

        case CLOCK_REALTIME_COARSE:
            if (vdso_read_seqlock_cpu(vdso, &vdso->seq, vdso_read_realtime, tp, cpu)) goto fallback;
            tp->tv_nsec = (tp->tv_nsec / 10000000) * 10000000;
            return 0;

        case CLOCK_MONOTONIC_COARSE:
            if (vdso_read_seqlock_cpu(vdso, &vdso->seq, vdso_read_monotonic, tp, cpu)) goto fallback;
            tp->tv_nsec = (tp->tv_nsec / 10000000) * 10000000;
            return 0;

        default:
            break;
    }

fallback:
    /* Syscall fallback - ONLY when vDSO is unavailable or clock not supported */
    VDSO_NOTE_FALLBACK();
    vdso_log_once("[vdso_libc] clock_gettime: vDSO unavailable, using syscall fallback\n");
    long ret;
    __asm__ volatile("syscall"
        : "=a"(ret)
        : "a"((long)SYS_clock_gettime), "D"((long)clock_id), "S"(tp)
        : "rcx", "r11", "memory");
    return (int)ret;
}

/* ============================================================
 * vDSO Primary ABI: clock_getres
 * ============================================================ */

int clock_getres(int clock_id, struct timespec *tp) {
    if (!tp) return -1;

    /* All SKYIOUS clocks have 1ns resolution (TSC-based) */
    switch (clock_id) {
        case CLOCK_REALTIME:
        case CLOCK_MONOTONIC:
        case CLOCK_MONOTONIC_RAW:
        case CLOCK_BOOTTIME:
        case CLOCK_PROCESS_CPUTIME_ID:
        case CLOCK_THREAD_CPUTIME_ID:
        case CLOCK_SKYIOUS_THREAD_CPUTIME:
        case CLOCK_SKYIOUS_SCHED_DEADLINE:
        case CLOCK_SKYIOUS_BOOT_NS:
        case CLOCK_SKYIOUS_KERNEL_FLAGS:
        case CLOCK_SKYIOUS_PROCESS_INFO:
        case CLOCK_SKYIOUS_VDSO_VERSION:
            tp->tv_sec = 0;
            tp->tv_nsec = 1;
            return 0;

        case CLOCK_REALTIME_COARSE:
        case CLOCK_MONOTONIC_COARSE:
            tp->tv_sec = 0;
            tp->tv_nsec = 10000000;
            return 0;

        case CLOCK_REALTIME_ALARM:
        case CLOCK_BOOTTIME_ALARM:
            return -1; /* EINVAL */

        default: {
            /* Syscall fallback for unknown clocks */
            long ret;
            __asm__ volatile("syscall"
                : "=a"(ret)
                : "a"((long)SYS_clock_getres), "D"((long)clock_id), "S"(tp)
                : "rcx", "r11", "memory");
            return (int)ret;
        }
    }
}

/* ============================================================
 * vDSO Primary ABI: getpid
 * ============================================================ */

long getpid(void) {
    unsigned cpu = 0;
    const struct vdso_data *vdso = vdso_page_current(&cpu);
    if (!vdso) goto fallback;

    long out[2];
    if (vdso_read_seqlock_cpu(vdso, &vdso->pid_cpu_seq, vdso_read_pid_cpu, out, cpu)) goto fallback;
    return out[0];

fallback:
    VDSO_NOTE_FALLBACK();
    vdso_log_once("[vdso_libc] getpid: vDSO unavailable, using syscall fallback\n");
    long ret;
    __asm__ volatile("syscall"
        : "=a"(ret)
        : "a"((long)SYS_getpid)
        : "rcx", "r11", "memory");
    return (long)ret;
}

/* ============================================================
 * vDSO Primary ABI: getcpu
 * ============================================================ */

int getcpu(unsigned *cpu, unsigned *node) {
    unsigned cur = 0;
    const struct vdso_data *vdso = vdso_page_current(&cur);
    if (!vdso) goto fallback;

    long out[2];
    if (vdso_read_seqlock_cpu(vdso, &vdso->pid_cpu_seq, vdso_read_pid_cpu, out, cur)) goto fallback;

    if (cpu) *cpu = cur;
    if (node) *node = 0; /* NUMA not supported yet */
    return 0;

fallback:
    VDSO_NOTE_FALLBACK();
    vdso_log_once("[vdso_libc] getcpu: vDSO unavailable, using syscall fallback\n");
    return vdso_cpu_syscall(cpu) == 0 ? 0 : -1;
}

/* ============================================================
 * High-resolution TSC time (SKYIOUS extension)
 * ============================================================ */

uint64_t get_time_ns_tsc(void) {
    unsigned cpu = 0;
    const struct vdso_data *vdso = vdso_page_current(&cpu);
    if (!vdso) {
        vdso_log_once("[vdso_libc] get_time_ns_tsc: vDSO unavailable, returning 0\n");
        return 0;
    }

    uint64_t freq = __atomic_load_n(&vdso->tsc_freq_hz, __ATOMIC_ACQUIRE);
    if (freq == 0) return 0;

#if defined(__x86_64__)
    uint32_t mult = vdso->tsc_mult;
    uint32_t shift = vdso->tsc_shift;
    uint64_t base = __atomic_load_n(&vdso->tsc_base_origin, __ATOMIC_ACQUIRE);
    uint64_t now = vdso_read_timer();
    uint64_t delta = now - base;
    return ((__uint128_t)delta * mult) >> shift;
#else
    uint64_t base = __atomic_load_n(&vdso->tsc_base_origin, __ATOMIC_ACQUIRE);
    uint64_t now = vdso_read_timer();
    uint64_t delta = now - base;
    return (delta * 1000000000ULL) / freq;
#endif
}
