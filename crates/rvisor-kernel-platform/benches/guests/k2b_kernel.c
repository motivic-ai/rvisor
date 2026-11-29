/*
 * Freestanding Ring-0 kernel image for Package K2 Arrangement (b) prototype.
 *
 * Compiled on the fly by `benches/k2_ring0.rs` with:
 *   cc -O2 -ffreestanding -nostdlib -fno-stack-protector -mno-red-zone \
 *      -fno-pic -fno-pie -mcmodel=kernel -Wl,-T,<linker.ld> -Wl,--oformat=binary \
 *      -o k2b_kernel.bin k2b_kernel.c
 *
 * Linked at high-canonical VA 0xffff_ffff_8020_0000 (PML4[511]), completely
 * disjoint from host VA space and guest Ring-3 VA space. Accesses all guest
 * physical memory (Slot 0 shared state, 4-level page tables, and pre-mapped
 * anonymous backing slab) through the 64 MiB high-half direct map at
 * 0xffff_8000_0000_0000 (PML4[256]).
 *
 * Pure syscalls (getpid, clock_gettime via calibrated rdtsc, mmap, munmap) and
 * anonymous demand #PF resolution run 100% in Ring 0 with ZERO VMEXITs.
 * Host-crossing I/O (SYS_write) crosses to the host via a lock-free
 * cache-line-padded shared-memory SPSC Host I/O Ring served by a dedicated
 * host I/O poller thread — ALSO with ZERO VMEXITs.
 * Only SYS_exit_group (or an unhandled fault) performs a final VMEXIT (`out 0x82`).
 */

#include <stdint.h>

#define DIRECT_MAP_BASE 0xffff800000000000ULL
#define SHARED_GPA      0x00010000ULL
#define IO_RING_GPA     0x00011000ULL

#define PAGE_SIZE       4096ULL
#define PTE_PRESENT     (1ULL << 0)
#define PTE_WRITABLE    (1ULL << 1)
#define PTE_USER        (1ULL << 2)
#define PTE_ACCESSED    (1ULL << 5)
#define PTE_DIRTY       (1ULL << 6)
#define PTE_NX          (1ULL << 63)
#define PTE_ADDR_MASK   0x000ffffffffff000ULL
#define CANONICAL_USER_MAX 0x0000800000000000ULL

#define SYS_WRITE         1ULL
#define SYS_MMAP          9ULL
#define SYS_MUNMAP        11ULL
#define SYS_GETPID        39ULL
#define SYS_CLOCK_GETTIME 228ULL
#define SYS_EXIT_GROUP    231ULL

#define PROT_READ         1ULL
#define PROT_WRITE        2ULL
#define PROT_EXEC         4ULL

#define MAX_VMAS          32

struct K2bTrapFrame {
    uint64_t r15;
    uint64_t r14;
    uint64_t r13;
    uint64_t r12;
    uint64_t rbp;
    uint64_t rbx;
    uint64_t r9;
    uint64_t r8;
    uint64_t r10;
    uint64_t rdx;
    uint64_t rsi;
    uint64_t rdi;
    uint64_t rax;
    uint64_t r11;      /* user RFLAGS */
    uint64_t rcx;      /* user RIP */
    uint64_t user_rsp; /* user RSP */
};

struct K2bVma {
    uint64_t start;
    uint64_t len;
    uint64_t prot;
    uint64_t pad;
};

struct K2bShared {
    /* Cache line 0 (+0x00): Per-CPU GS scratch */
    uint64_t ring0_rsp;       /* gs:[0] */
    uint64_t saved_user_rsp;  /* gs:[8] */
    uint64_t state_va;        /* gs:[16] */
    uint64_t pad0[5];

    /* Cache line 1 (+0x40): Memory & clock config */
    uint64_t pml4_gpa;
    uint64_t pt_alloc_gpa;
    uint64_t pt_limit_gpa;
    uint64_t slab_next_gpa;
    uint64_t slab_limit_gpa;
    uint64_t next_mmap_va;
    uint64_t guest_pid;
    uint64_t tsc_mult;        /* (1e9 << 32) / tsc_hz */

    /* Cache line 2 (+0x80): Counters & exit status */
    uint64_t base_tsc;
    uint64_t base_ns;
    uint64_t syscall_ring0_count;
    uint64_t pf_ring0_count;
    uint64_t ring_io_count;
    uint64_t exit_code;
    uint64_t fault_error_va;
    uint64_t fault_error_code;

    /* Cache line 3 (+0xC0): VMA metadata */
    uint64_t vma_count;
    uint64_t pad3[7];

    /* +0x100: VMA table (32 * 32B = 1024B) */
    struct K2bVma vmas[MAX_VMAS];
};

struct K2bIoRing {
    /* Cache line 0 (+0x00): Ring-0 producer cursor */
    uint64_t sq_tail;
    uint64_t pad_sq[7];

    /* Cache line 1 (+0x40): Host consumer completion cursor */
    uint64_t cq_head;
    uint64_t pad_cq[7];

    /* Cache line 2 (+0x80): Request/response descriptor */
    uint64_t op;   /* 1 = write */
    uint64_t fd;
    uint64_t len;
    int64_t  ret;
    uint64_t pad_desc[4];

    /* +0xC0..+0x100: padding */
    uint64_t pad_align[8];

    /* +0x100: 3840-byte bounce buffer inside the 4 KiB page */
    uint8_t  data[3840];
};

static inline uint64_t rdtsc_ordered(void) {
    uint32_t lo, hi;
    __asm__ volatile("lfence\n\trdtsc" : "=a"(lo), "=d"(hi) : : "memory");
    return ((uint64_t)hi << 32) | (uint64_t)lo;
}

static inline void vmexit_port(uint16_t port, uint8_t val) {
    __asm__ volatile("outb %0, %1" : : "a"(val), "Nd"(port) : "memory");
}

static inline void invlpg_va(uint64_t va) {
    __asm__ volatile("invlpg (%0)" : : "r"(va) : "memory");
}

static inline uint64_t *phys_to_ptr(uint64_t gpa) {
    return (uint64_t *)(uintptr_t)(DIRECT_MAP_BASE + gpa);
}

static inline uint8_t *phys_to_bytes(uint64_t gpa) {
    return (uint8_t *)(uintptr_t)(DIRECT_MAP_BASE + gpa);
}

/* Walk guest 4-level page table to translate user VA -> GPA (if present and user-accessible). */
static int translate_user_va(struct K2bShared *st, uint64_t va, uint64_t *out_gpa, uint64_t *out_pte) {
    if (va >= CANONICAL_USER_MAX) return 0;
    uint64_t pml4_i = (va >> 39) & 0x1ffULL;
    uint64_t pdpt_i = (va >> 30) & 0x1ffULL;
    uint64_t pd_i   = (va >> 21) & 0x1ffULL;
    uint64_t pt_i   = (va >> 12) & 0x1ffULL;

    uint64_t pml4e = phys_to_ptr(st->pml4_gpa)[pml4_i];
    if ((pml4e & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) return 0;
    uint64_t pdpte = phys_to_ptr(pml4e & PTE_ADDR_MASK)[pdpt_i];
    if ((pdpte & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) return 0;
    uint64_t pde = phys_to_ptr(pdpte & PTE_ADDR_MASK)[pd_i];
    if ((pde & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) return 0;
    if (pde & (1ULL << 7)) return 0; /* Reject 2 MiB supervisor/huge PDEs */
    uint64_t pte = phys_to_ptr(pde & PTE_ADDR_MASK)[pt_i];
    if ((pte & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) return 0;

    *out_gpa = (pte & PTE_ADDR_MASK) | (va & 0xfffULL);
    if (out_pte) *out_pte = pte;
    return 1;
}

static uint64_t alloc_pt_page(struct K2bShared *st) {
    if (st->pt_alloc_gpa + PAGE_SIZE > st->pt_limit_gpa) {
        return 0;
    }
    uint64_t gpa = st->pt_alloc_gpa;
    st->pt_alloc_gpa += PAGE_SIZE;
    /* PT arena is pre-zeroed anonymous host memory, zero defensively anyway */
    uint64_t *p = phys_to_ptr(gpa);
    for (int i = 0; i < 512; i++) {
        p[i] = 0;
    }
    return gpa;
}

/* Map one 4 KiB user page at page-aligned `va` to `gpa` with given leaf flags. */
static int map_user_page(struct K2bShared *st, uint64_t va, uint64_t leaf_gpa, uint64_t leaf_flags) {
    uint64_t pml4_i = (va >> 39) & 0x1ffULL;
    uint64_t pdpt_i = (va >> 30) & 0x1ffULL;
    uint64_t pd_i   = (va >> 21) & 0x1ffULL;
    uint64_t pt_i   = (va >> 12) & 0x1ffULL;

    uint64_t *pml4 = phys_to_ptr(st->pml4_gpa);
    if (!(pml4[pml4_i] & PTE_PRESENT)) {
        uint64_t ng = alloc_pt_page(st);
        if (!ng) return 0;
        pml4[pml4_i] = ng | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
    }
    uint64_t *pdpt = phys_to_ptr(pml4[pml4_i] & PTE_ADDR_MASK);
    if (!(pdpt[pdpt_i] & PTE_PRESENT)) {
        uint64_t ng = alloc_pt_page(st);
        if (!ng) return 0;
        pdpt[pdpt_i] = ng | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
    }
    uint64_t *pd = phys_to_ptr(pdpt[pdpt_i] & PTE_ADDR_MASK);
    if (!(pd[pd_i] & PTE_PRESENT)) {
        uint64_t ng = alloc_pt_page(st);
        if (!ng) return 0;
        pd[pd_i] = ng | PTE_PRESENT | PTE_WRITABLE | PTE_USER;
    }
    uint64_t *pt = phys_to_ptr(pd[pd_i] & PTE_ADDR_MASK);
    pt[pt_i] = (leaf_gpa & PTE_ADDR_MASK) | leaf_flags;
    return 1;
}

static void unmap_user_range(struct K2bShared *st, uint64_t start, uint64_t len) {
    if (start >= CANONICAL_USER_MAX || len == 0 || len > CANONICAL_USER_MAX - start) {
        return;
    }
    uint64_t end = start + len;
    for (uint64_t va = start; va < end; va += PAGE_SIZE) {
        uint64_t pml4_i = (va >> 39) & 0x1ffULL;
        uint64_t pdpt_i = (va >> 30) & 0x1ffULL;
        uint64_t pd_i   = (va >> 21) & 0x1ffULL;
        uint64_t pt_i   = (va >> 12) & 0x1ffULL;
        uint64_t pml4e = phys_to_ptr(st->pml4_gpa)[pml4_i];
        if ((pml4e & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) continue;
        uint64_t pdpte = phys_to_ptr(pml4e & PTE_ADDR_MASK)[pdpt_i];
        if ((pdpte & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) continue;
        uint64_t pde = phys_to_ptr(pdpte & PTE_ADDR_MASK)[pd_i];
        if ((pde & (PTE_PRESENT | PTE_USER)) != (PTE_PRESENT | PTE_USER)) continue;
        if (pde & (1ULL << 7)) continue;
        uint64_t *pt = phys_to_ptr(pde & PTE_ADDR_MASK);
        if ((pt[pt_i] & (PTE_PRESENT | PTE_USER)) == (PTE_PRESENT | PTE_USER)) {
            pt[pt_i] = 0;
            invlpg_va(va);
        }
    }
}

/* Demand page fault handler executed 100% in Ring 0 (0 VMEXITs). */
uint64_t k2b_handle_pagefault(struct K2bShared *st, uint64_t fault_va, uint64_t err_code) {
    /* Only resolve not-present (bit 0 == 0) user faults; protection violations fail closed. */
    if ((err_code & 1ULL) != 0 || fault_va >= CANONICAL_USER_MAX) {
        st->fault_error_va = fault_va;
        st->fault_error_code = err_code;
        return 1;
    }
    uint64_t page_va = fault_va & ~0xfffULL;
    for (uint64_t i = 0; i < st->vma_count; i++) {
        uint64_t vstart = st->vmas[i].start;
        uint64_t vlen = st->vmas[i].len;
        if (vlen > 0 && page_va >= vstart && page_va < vstart + vlen) {
            if (((err_code & 2ULL) != 0 && !(st->vmas[i].prot & PROT_WRITE)) ||
                ((err_code & 16ULL) != 0 && !(st->vmas[i].prot & PROT_EXEC))) {
                st->fault_error_va = fault_va;
                st->fault_error_code = err_code;
                return 1;
            }
            if (st->slab_next_gpa + PAGE_SIZE > st->slab_limit_gpa) {
                st->fault_error_va = fault_va;
                st->fault_error_code = err_code | 0x10000ULL;
                return 1;
            }
            uint64_t gpa = st->slab_next_gpa;
            st->slab_next_gpa += PAGE_SIZE;

            uint64_t flags = PTE_PRESENT | PTE_USER | PTE_ACCESSED;
            if (st->vmas[i].prot & PROT_WRITE) {
                flags |= PTE_WRITABLE | PTE_DIRTY;
            }
            if (!(st->vmas[i].prot & PROT_EXEC)) {
                flags |= PTE_NX;
            }
            if (!map_user_page(st, page_va, gpa, flags)) {
                st->fault_error_va = fault_va;
                st->fault_error_code = err_code | 0x20000ULL;
                return 1;
            }
            st->pf_ring0_count += 1;
            return 0;
        }
    }
    st->fault_error_va = fault_va;
    st->fault_error_code = err_code;
    return 1;
}

/* Syscall handler executed in Ring 0 (0 VMEXITs for pure syscalls AND write I/O). */
void k2b_handle_syscall(struct K2bShared *st, struct K2bTrapFrame *f) {
    uint64_t nr = f->rax;
    st->syscall_ring0_count += 1;

    switch (nr) {
    case SYS_GETPID:
        f->rax = st->guest_pid;
        return;

    case SYS_CLOCK_GETTIME: {
        uint64_t ts_va = f->rsi;
        uint64_t ts_gpa = 0, pte = 0;
        /* Ensure 16-byte timespec fits on one mapped writable page (or copy bytewise). */
        uint64_t now_tsc = rdtsc_ordered();
        uint64_t dt_tsc = (now_tsc >= st->base_tsc) ? (now_tsc - st->base_tsc) : 0;
        unsigned __int128 prod = (unsigned __int128)dt_tsc * (unsigned __int128)st->tsc_mult;
        uint64_t ns = st->base_ns + (uint64_t)(prod >> 32);
        uint64_t tv_sec = ns / 1000000000ULL;
        uint64_t tv_nsec = ns % 1000000000ULL;

        if ((ts_va & 7ULL) == 0 && (ts_va & 0xfffULL) <= (PAGE_SIZE - 16) &&
            translate_user_va(st, ts_va, &ts_gpa, &pte) && (pte & PTE_WRITABLE)) {
            uint64_t *dst = (uint64_t *)(uintptr_t)(DIRECT_MAP_BASE + ts_gpa);
            dst[0] = tv_sec;
            dst[1] = tv_nsec;
            f->rax = 0;
        } else {
            uint8_t tmp[16];
            for (int b = 0; b < 8; b++) {
                tmp[b] = (uint8_t)((tv_sec >> (b * 8)) & 0xff);
                tmp[8 + b] = (uint8_t)((tv_nsec >> (b * 8)) & 0xff);
            }
            for (uint64_t off = 0; off < 16; off++) {
                if (!translate_user_va(st, ts_va + off, &ts_gpa, &pte) || !(pte & PTE_WRITABLE)) {
                    f->rax = (uint64_t)(-14LL); /* -EFAULT */
                    return;
                }
                *phys_to_bytes(ts_gpa) = tmp[off];
            }
            f->rax = 0;
        }
        return;
    }

    case SYS_MMAP: {
        uint64_t len = f->rsi;
        uint64_t prot = f->rdx;
        if (len == 0) {
            f->rax = (uint64_t)(-22LL); /* -EINVAL */
            return;
        }
        uint64_t aligned = (len + PAGE_SIZE - 1ULL) & ~(PAGE_SIZE - 1ULL);
        uint64_t base = st->next_mmap_va;
        st->next_mmap_va = base + aligned;
        if (st->vma_count < MAX_VMAS) {
            uint64_t idx = st->vma_count++;
            st->vmas[idx].start = base;
            st->vmas[idx].len = aligned;
            st->vmas[idx].prot = prot;
            f->rax = base;
        } else {
            f->rax = (uint64_t)(-12LL); /* -ENOMEM */
        }
        return;
    }

    case SYS_MUNMAP: {
        uint64_t addr = f->rdi;
        uint64_t len = f->rsi;
        uint64_t aligned = (len + PAGE_SIZE - 1ULL) & ~(PAGE_SIZE - 1ULL);
        unmap_user_range(st, addr, aligned);
        for (uint64_t i = 0; i < st->vma_count; i++) {
            if (st->vmas[i].start == addr && st->vmas[i].len == aligned) {
                st->vmas[i].len = 0;
                break;
            }
        }
        f->rax = 0;
        return;
    }

    case SYS_WRITE: {
        uint64_t fd = f->rdi;
        uint64_t buf_va = f->rsi;
        uint64_t count = f->rdx;
        if (count == 0) {
            f->rax = 0;
            return;
        }
        struct K2bIoRing *ring = (struct K2bIoRing *)(uintptr_t)(DIRECT_MAP_BASE + IO_RING_GPA);
        uint64_t done = 0;
        while (done < count) {
            uint64_t chunk = count - done;
            if (chunk > sizeof(ring->data)) {
                chunk = sizeof(ring->data);
            }
            /* Copy from guest user VA to shared ring bounce buffer via page table walk. */
            uint64_t copied = 0;
            while (copied < chunk) {
                uint64_t cur_va = buf_va + done + copied;
                uint64_t gpa = 0, pte = 0;
                if (!translate_user_va(st, cur_va, &gpa, &pte)) {
                    f->rax = (uint64_t)(-14LL); /* -EFAULT */
                    return;
                }
                uint64_t page_rem = PAGE_SIZE - (cur_va & 0xfffULL);
                uint64_t step = chunk - copied;
                if (step > page_rem) step = page_rem;
                const uint8_t *src = phys_to_bytes(gpa);
                for (uint64_t k = 0; k < step; k++) {
                    ring->data[copied + k] = src[k];
                }
                copied += step;
            }
            /* Publish into lock-free shared-memory Host I/O Ring (ZERO VMEXITs!). */
            ring->op = 1;
            ring->fd = fd;
            ring->len = chunk;
            uint64_t next_seq = ring->sq_tail + 1ULL;
            __atomic_store_n(&ring->sq_tail, next_seq, __ATOMIC_RELEASE);
            while (__atomic_load_n(&ring->cq_head, __ATOMIC_ACQUIRE) != next_seq) {
                __builtin_ia32_pause();
            }
            st->ring_io_count += 1;
            int64_t r = ring->ret;
            if (r < 0) {
                f->rax = (uint64_t)r;
                return;
            }
            done += (uint64_t)r;
            if ((uint64_t)r < chunk) break;
        }
        f->rax = done;
        return;
    }

    case SYS_EXIT_GROUP:
        st->exit_code = f->rdi;
        vmexit_port(0x82, 0);
        for (;;) {
            vmexit_port(0x82, 0);
        }

    default:
        f->rax = (uint64_t)(-38LL); /* -ENOSYS */
        return;
    }
}

/*
 * Fixed entry-vector table at offset 0 of the flat Ring-0 binary:
 *   +0x00: LSTAR syscall entry
 *   +0x10: IDT #PF (vector 14) entry
 *   +0x20: Default unhandled exception exit
 */
__asm__(
    ".section .text.boot, \"ax\"\n"
    ".globl _k2b_boot\n"
    "_k2b_boot:\n"
    "  jmp k2b_lstar_entry\n"
    ".balign 16\n"
    "  jmp k2b_pf_entry\n"
    ".balign 16\n"
    "  jmp k2b_exc_default\n"
    ".balign 16\n"

    ".text\n"
    ".globl k2b_lstar_entry\n"
    "k2b_lstar_entry:\n"
    "  swapgs\n"
    "  movq %rsp, %gs:8\n"
    "  movq %gs:0, %rsp\n"
    "  pushq %gs:8\n"      /* user_rsp */
    "  pushq %rcx\n"       /* user rip */
    "  pushq %r11\n"       /* user rflags */
    "  pushq %rax\n"
    "  pushq %rdi\n"
    "  pushq %rsi\n"
    "  pushq %rdx\n"
    "  pushq %r10\n"
    "  pushq %r8\n"
    "  pushq %r9\n"
    "  pushq %rbx\n"
    "  pushq %rbp\n"
    "  pushq %r12\n"
    "  pushq %r13\n"
    "  pushq %r14\n"
    "  pushq %r15\n"       /* 16 pushes = 128B -> RSP is 16B-aligned */
    "  movq %gs:16, %rdi\n"
    "  movq %rsp, %rsi\n"
    "  call k2b_handle_syscall\n"
    "  popq %r15\n"
    "  popq %r14\n"
    "  popq %r13\n"
    "  popq %r12\n"
    "  popq %rbp\n"
    "  popq %rbx\n"
    "  popq %r9\n"
    "  popq %r8\n"
    "  popq %r10\n"
    "  popq %rdx\n"
    "  popq %rsi\n"
    "  popq %rdi\n"
    "  popq %rax\n"
    "  popq %r11\n"
    "  popq %rcx\n"
    "  popq %rsp\n"
    "  swapgs\n"
    "  sysretq\n"

    ".globl k2b_pf_entry\n"
    "k2b_pf_entry:\n"
    "  testb $3, 16(%rsp)\n" /* Ensure fault came from Ring 3 before swapgs */
    "  jz 1f\n"
    "  swapgs\n"
    "  cld\n"
    "  pushq %rax\n"
    "  pushq %rcx\n"
    "  pushq %rdx\n"
    "  pushq %rsi\n"
    "  pushq %rdi\n"
    "  pushq %r8\n"
    "  pushq %r9\n"
    "  pushq %r10\n"
    "  pushq %r11\n"
    "  subq $8, %rsp\n"    /* CPU pushed 6 words (48B) + 9 pushes (72B) + 8B = 128B (16B-aligned) */
    "  movq %gs:16, %rdi\n"
    "  movq %cr2, %rsi\n"
    "  movq 80(%rsp), %rdx\n" /* hardware #PF error_code */
    "  call k2b_handle_pagefault\n"
    "  testq %rax, %rax\n"
    "  jnz 1f\n"
    "  addq $8, %rsp\n"
    "  popq %r11\n"
    "  popq %r10\n"
    "  popq %r9\n"
    "  popq %r8\n"
    "  popq %rdi\n"
    "  popq %rsi\n"
    "  popq %rdx\n"
    "  popq %rcx\n"
    "  popq %rax\n"
    "  addq $8, %rsp\n"    /* pop hardware error_code */
    "  swapgs\n"
    "  iretq\n"
    "1:\n"
    "  movb $1, %al\n"
    "  outb %al, $0x83\n"
    "  jmp 1b\n"

    ".globl k2b_exc_default\n"
    "k2b_exc_default:\n"
    "  movb $2, %al\n"
    "  outb %al, $0x83\n"
    "  jmp k2b_exc_default\n"
);
