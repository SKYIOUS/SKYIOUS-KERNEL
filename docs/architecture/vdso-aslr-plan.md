# vDSO ASLR Implementation Plan

## Overview
Randomize vDSO base address per process at `execve` time to prevent ROP attacks using fixed vDSO addresses.

Current state: Fixed `VDSO_BASE = 0x0000_7FFF_FFFC_0000` (256 KiB below USER_MMAP_TOP)

Target: Per-process random base within `[VDSO_ASLR_MIN, VDSO_ASLR_MAX]`, page-aligned, per-CPU pages at `base + cpu_id * 4096`

---

## Architecture Changes Required

### 1. Kernel Data Structures

#### `AddressSpace` / `Process` — Add vDSO base
```rust
// kernel/src/task/process.rs or memory/paging.rs
pub struct AddressSpace {
    // ... existing fields ...
    vdso_base: u64,  // Randomized per-process vDSO base (page-aligned)
}
```

#### Constants
```rust
// kernel/src/vdso/page.rs
pub const VDSO_ASLR_MIN: u64 = 0x0000_7FFF_F000_0000;  // 1 GiB below USER_MMAP_TOP
pub const VDSO_ASLR_MAX: u64 = 0x0000_7FFF_FFF0_0000;  // 1 MiB below USER_MMAP_TOP
pub const VDSO_ASLR_RANGE: u64 = VDSO_ASLR_MAX - VDSO_ASLR_MIN;  // ~1 GiB range
pub const VDSO_MAX_CPUS: u64 = MAX_CPUS as u64;
pub const VDSO_TOTAL_SIZE: u64 = VDSO_MAX_CPUS * 4096;  // 32 KiB for 8 CPUs

// ASLR base must be page-aligned and leave room for all CPU pages
// Effective range: [VDSO_ASLR_MIN, VDSO_ASLR_MAX - VDSO_TOTAL_SIZE]
```

#### Remove old constant
- Remove `pub const VDSO_BASE: u64 = 0x0000_7FFF_FFFC_0000;` from `vdso/page.rs`
- Replace all uses with `process.vdso_base` or `address_space.vdso_base`

---

### 2. Randomization at execve

#### Location: `sys_execve` / `Process::setup_initial_stack` / `AddressSpace::new`

```rust
// In AddressSpace::new() or a new helper
fn allocate_vdso_base(addr_space: &AddressSpace) -> Result<u64, ()> {
    let range = VDSO_ASLR_MAX - VDSO_ASLR_MIN - VDSO_TOTAL_SIZE;
    // Reserve the range immediately after selection to prevent ELF/stack collisions
    for _ in 0..100 { // Bounded attempts; fail if address space is exhausted
        let offset = crate::random::get_random_u64() % range;
        let candidate = (VDSO_ASLR_MIN + offset) & !0xFFF;
        // Reserve the range in the address space before loading ELF segments
        if addr_space.reserve_vdso_range(candidate, VDSO_TOTAL_SIZE).is_ok() {
            return Ok(candidate);
        }
    }
    Err(())
}
```

**Entropy**: ~18 bits (1 GiB range / 4 KiB pages = 262,144 possible bases)

---

### 3. Auxiliary Vector (`AT_SYSINFO_EHDR`)

#### Location: `Process::setup_initial_stack` (process.rs ~line 1211)

```rust
// OLD:
push_u64(crate::vdso::VDSO_BASE, &mut rsp)?;

// NEW:
push_u64(self.address_space.vdso_base, &mut rsp)?;
```

Userspace reads this at startup to find vDSO base. The auxv pointer is captured from the initial stack at process startup (in the crt0/entry shim), not by scanning `environ` at runtime — `setenv` can replace the environment array before the first vDSO call, making the scan read outside the allocation.

---

### 4. Page Fault Handler (Lazy vDSO Mapping)

#### Location: `interrupts/page_fault.rs` (~line 127-132)

```rust
// OLD:
const VDSO_RANGE_END: u64 = VDSO_BASE + (MAX_CPUS as u64) * 4096;
if fault_addr.as_u64() >= VDSO_BASE && fault_addr.as_u64() < VDSO_RANGE_END {
    let cpu_id = ((fault_addr.as_u64() - VDSO_BASE) / 4096) as usize;
    // ...

// NEW:
let vdso_base = current_process().address_space.vdso_base;
let vdso_end = vdso_base + (MAX_CPUS as u64) * 4096;
if fault_addr.as_u64() >= vdso_base && fault_addr.as_u64() < vdso_end {
    let cpu_id = ((fault_addr.as_u64() - vdso_base) / 4096) as usize;
    // ...
```

---

### 5. vDSO Mapping at Process Creation

#### Location: `Process::new()` or `AddressSpace::new()`

```rust
// After creating AddressSpace, map vDSO pages
fn map_vdso_into_new_address_space(addr_space: &mut AddressSpace, fa: &mut FrameAllocator) -> Result<(), ()> {
    let base = addr_space.vdso_base;
    for cpu_id in 0..MAX_CPUS {
        let vaddr = base + (cpu_id as u64) * 4096;
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
        // ... map using existing vdso_map_cpu_page_into logic
    }
    Ok(())
}
```

---

### 6. vDSO Internal Functions (Kernel Reads via HHDM)

All kernel-side functions using `vdso_page()` or `vdso_get_cpu()` already work via HHDM and physical frames — **no changes needed** because:
- Pages are allocated at `init_vdso()` time (one frame per CPU)
- Mapping is per-process via page tables
- Kernel accesses via HHDM (`info.hhdm_vaddr()`) which is physical-address-based

**Key insight**: The physical frames are shared; only the *virtual address* in each process changes.

---

### 7. Userspace libc (`vdso_libc.c`)

#### Remove hardcoded constant
```c
// REMOVE:
#define VDSO_BASE       0x00007FFFFFFC0000ULL

// ADD at startup (in entry shim before any libc call):
// The auxv pointer is captured from the initial stack (argc/argv/envp/auxv)
// and passed to the library initialiser. No runtime environ scan.
static uint64_t vdso_base = 0;

static void vdso_init_base(uint64_t auxv_ptr) {
    if (vdso_base == 0 && auxv_ptr != 0) {
        Elf64_auxv_t *auxv = (Elf64_auxv_t *)auxv_ptr;
        while (auxv->a_type != AT_NULL) {
            if (auxv->a_type == AT_SYSINFO_EHDR) {
                vdso_base = auxv->a_un.a_val;
                break;
            }
            auxv++;
        }
    }
    // vdso_base is initialised before threads start; no lazy race.
}
```

#### Update `vdso_page_current()`:
```c
static inline const struct vdso_data *vdso_page_current(void) {
    vdso_init_base(captured_auxv_ptr);
    if (vdso_base == 0) return NULL;
    // CPU selection: on x86_64 use rdtscp/IA32_TSC_AUX if the kernel
    // populates it; otherwise fall back to getcpu(2) syscall.
    // Validate migration by reading TSC_AUX before and after the page read;
    // mismatch triggers retry or syscall fallback.
    // ... use vdso_base instead of VDSO_BASE
}
```

#### Migration Detection Protocol (A→B→A Safe)

The vDSO read protocol must detect migrations that occur *during* the page read, including A→B→A transitions where the thread migrates to CPU B and back to A while another process runs on A. The protocol:

1. Read current CPU ID via `rdtscp`/`IA32_TSC_AUX` (call this `cpu_before`).
2. Compute target page address: `vdso_base + cpu_before * 4096`.
3. Read `pid_cpu_seq` (Acquire), then read `pid` and `cpu_id` (Relaxed), then read `pid_cpu_seq` again (Acquire).
4. Read CPU ID again via `rdtscp`/`IA32_TSC_AUX` (call this `cpu_after`).
5. If `cpu_before != cpu_after`, migration occurred during the read — retry from step 1 (or fall back to syscall).
6. If `pid_cpu_seq` is even and unchanged, and `cpu_id == cpu_before == cpu_after`, the data is consistent.

This protocol detects both A→B and A→B→A migrations because the CPU identity is sampled *before and after* the complete page read, not just compared against the page's stored `cpu_id` field.

---

### 8. Tests to Update

| Test | File | Changes |
|------|------|---------|
| `test_vdso_address_arithmetic` | `vdso_unit_tests.rs` | Remove `VDSO_BASE` constant check; verify formula works with random base |
| `test_vdso_page_mapped` | `vdso_tests.rs` | Use process's vDSO base instead of constant |
| `test_vdso_page_fault_lazy_map` | `vdso_tests.rs` | Use process's vDSO base |
| `test_vdso_page_permissions` | `vdso_tests.rs` | Use process's vDSO base |
| `test_vdso_fork_preserves_pages` | `vdso_tests.rs` | Verify child gets same randomized base |
| `test_vdso_exec_remaps_pages` | `vdso_tests.rs` | Verify new address space gets *new* randomized base |

---

### 9. Fork Behavior

- **Fork**: Child inherits parent's `vdso_base` (COW page tables)
- **Execve**: New randomized `vdso_base` for new address space

---

### 10. Migration Path / Compatibility

| Scenario | Behavior |
|----------|----------|
| Old userspace (hardcoded base) | **Breaks** — must recompile against new libc |
| New userspace on old kernel | Works if kernel returns fixed base (fallback) |
| New kernel with ASLR + new libc | Full ASLR protection |

**Recommendation**: Bump vDSO ABI version to 2 when ASLR lands, so userspace can detect and adapt.

---

## Implementation Order

1. **Add `vdso_base` to `AddressSpace`** (memory/paging.rs + task/process.rs)
2. **Randomize at `AddressSpace::new()`** (memory/paging.rs)
3. **Update auxv at execve** (task/process.rs)
4. **Update page fault handler** (interrupts/page_fault.rs)
5. **Update vDSO mapping at process creation** (task/process.rs)
6. **Remove `VDSO_BASE` constant** (vdso/page.rs + all references)
7. **Update userspace libc** (userspace/libc/vdso_libc.c + .h)
8. **Update all tests** (vdso_unit_tests.rs, vdso_tests.rs)
9. **Bump ABI version to 2** (vdso/time.rs + userspace)
10. **Integration test**: boot, fork, exec, verify different bases

---

## Risk Assessment

| Risk | Mitigation |
|------|------------|
| Breaks existing userspace | Document as ABI break; bump version to 2 |
| Entropy too low (18 bits) | Acceptable for now; can expand range later |
| Race condition in lazy mapping | Existing seqlock protects vDSO page content; mapping is per-process |
| Fork inherits base (correct) | Execve randomizes (correct) |

---

## Testing Checklist

- [ ] Fresh boot → init gets randomized base
- [ ] `fork()` → child has same base as parent
- [ ] `execve()` → new process gets new randomized base
- [ ] Multiple execves → different bases (verify entropy)
- [ ] Page fault on vDSO page → lazy maps correct CPU page
- [ ] `getpid`/`getcpu`/`clock_gettime` work after ASLR
- [ ] Userspace libc reads `AT_SYSINFO_EHDR` correctly
- [ ] All 42 VDSO tests pass
- [ ] SMP-2 boot works