/*
 * vDSO libc test program - demonstrates vDSO as PRIMARY ABI
 *
 * Build (freestanding, no libc startup):
 *   cc -std=c11 -ffreestanding -nostdlib -nostartfiles -T vdso_test.ld \
 *      -DVDSO_LIBC_TEST -o vdso_libc_test vdso_libc.c vdso_libc_test.c
 * Run in Vahi kernel: ./vdso_libc_test
 */

#include <stdint.h>
#include <stddef.h>
#include "vdso_libc.h"

/* Kernel write syscall (SYS_WRITE = 1) - writes to fd 1 (stdout/serial) */
static int vfs_serial_write(const char *str) {
    size_t len = 0;
    while (str[len]) len++;
    size_t total_written = 0;
    while (total_written < len) {
        size_t remaining = len - total_written;
        long ret;
        __asm__ volatile("syscall"
            : "=a"(ret)
            : "a"((long)SYS_write), "D"((long)1), "S"(str + total_written), "d"(remaining)
            : "rcx", "r11", "memory");
        if (ret < 0) {
            return (int)ret; /* Error */
        }
        if (ret == 0) {
            return -1; /* Zero progress - avoid infinite loop */
        }
        total_written += (size_t)ret;
    }
    return 0;
}

static int vfs_serial_putc(char c) {
    char buf[2] = {c, 0};
    return vfs_serial_write(buf);
}

static int puts_custom(const char *s) {
    while (*s) {
        int ret = vfs_serial_putc(*s++);
        if (ret < 0) return ret;
    }
    return vfs_serial_putc('\n');
}

/* Exit syscall - we need this to properly exit the test */
static void sys_exit(int code) __attribute__((noreturn));
static void sys_exit(int code) {
    __asm__ volatile("syscall"
        : : "a"((long)60), "D"((long)code)
        : "rcx", "r11", "memory");
    __builtin_unreachable();
}

/* Main test function */
static int run_tests(void) {
    struct timespec ts;
    struct timespec res;
    uint64_t ns;
    long pid;
    unsigned cpu;
    int ret;

    puts_custom("=== vDSO as PRIMARY ABI Demo ===");

    /* clock_gettime (vDSO primary) */
    ret = clock_gettime(CLOCK_MONOTONIC, &ts);
    if (ret != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000) return -1;
    puts_custom("CLOCK_MONOTONIC: done");

    ret = clock_gettime(CLOCK_REALTIME, &ts);
    if (ret != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000) return -1;
    puts_custom("CLOCK_REALTIME: done");

    ret = clock_gettime(CLOCK_SKYIOUS_BOOT_NS, &ts);
    if (ret != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000) return -1;
    puts_custom("CLOCK_SKYIOUS_BOOT_NS: done");

    ret = clock_gettime(CLOCK_SKYIOUS_KERNEL_FLAGS, &ts);
    if (ret != 0) return -1;
    puts_custom("CLOCK_SKYIOUS_KERNEL_FLAGS: done");

    ret = clock_gettime(CLOCK_SKYIOUS_PROCESS_INFO, &ts);
    if (ret != 0) return -1;
    puts_custom("CLOCK_SKYIOUS_PROCESS_INFO: done");

    /* getpid (vDSO primary) */
    pid = getpid();
    if (pid <= 0) return -1;
    puts_custom("getpid: done");

    /* getcpu (vDSO primary) */
    cpu = 0;
    ret = getcpu(&cpu, NULL);
    if (ret != 0 || cpu >= MAX_CPUS) return -1;
    puts_custom("getcpu: done");

    /* clock_getres (vDSO primary) */
    ret = clock_getres(CLOCK_MONOTONIC, &res);
    if (ret != 0 || res.tv_sec != 0 || res.tv_nsec != 1) return -1;
    puts_custom("clock_getres(CLOCK_MONOTONIC): done");
    ret = clock_getres(CLOCK_SKYIOUS_BOOT_NS, &res);
    if (ret != 0 || res.tv_sec != 0 || res.tv_nsec != 1) return -1;
    puts_custom("clock_getres(SKYIOUS_BOOT_NS): done");

    /* High-res TSC time */
    ns = get_time_ns_tsc();
    if (ns == 0) return -1;
    puts_custom("TSC time (ns since boot): done");

    /* Values above are what the syscall fallback returns too, so the run only
     * proves the vDSO path when no call took the fallback. */
    if (vdso_fallback_count != 0) {
        puts_custom("FAIL: syscall fallback was used");
        return -1;
    }

    puts_custom("All operations used vDSO as PRIMARY ABI!");
    return 0;
}

/*
 * Freestanding entry point. The kernel enters with argc/argv/envp/auxv on the
 * initial stack; %rsp is captured before anything can clobber it, the stack is
 * aligned for the C call, and the shim never returns.
 */
__asm__(
    ".section .text._start,\"ax\",@progbits\n"
    ".globl _start\n"
    ".type _start, @function\n"
    "_start:\n"
    "    movq %rsp, %rdi\n"
    "    andq $-16, %rsp\n"
    "    call c_start\n"
    "    hlt\n"
    ".size _start, .-_start\n"
    ".text\n"
);

char **environ;

static void c_start(unsigned long *stack) __attribute__((noreturn));

static void c_start(unsigned long *stack) {
    long argc = (long)stack[0];
    char **argv = (char **)&stack[1];
    char **envp = argv + argc + 1;

    environ = envp;
    vdso_libc_init((const Elf64_auxv_t *)(envp + 1));

    sys_exit(run_tests());
}
