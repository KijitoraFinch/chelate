# Entry point (AT&T syntax).
#
# The loader enters at `_start32` per the PVH boot protocol: 32-bit protected
# mode, paging off, interrupts off, flat segments, and the physical address of
# the start info structure in %ebx. There is no usable stack.

# XEN_ELFNOTE_PHYS32_ENTRY: how a PVH loader finds the entry point.
.section .note.pvh, "a", @note
.balign 4
    .long   2f - 1f                 # name size
    .long   4f - 3f                 # descriptor size
    .long   18                      # XEN_ELFNOTE_PHYS32_ENTRY
1:  .asciz  "Xen"
2:  .balign 4
3:  .long   _start32
4:  .balign 4

.section .text.boot, "ax"
.code32
.global _start32
_start32:
    cli
    cld
    movl    %ebx, %esi              # start info, kept until the call below

    # PAE is required for long mode. OSFXSR and OSXMMEXCPT allow SSE, which
    # compiled WebAssembly uses for floating point.
    movl    %cr4, %eax
    orl     $0x620, %eax
    movl    %eax, %cr4

    movl    $boot_pml4, %eax
    movl    %eax, %cr3

    # EFER: long mode, and the no-execute bit in page table entries.
    movl    $0xc0000080, %ecx
    rdmsr
    orl     $0x900, %eax
    wrmsr

    # CR0: paging on, write protection applies to the kernel too, native FPU
    # errors, FPU present and not emulated, caches on.
    movl    %cr0, %eax
    andl    $0x9ffffff3, %eax
    orl     $0x80010023, %eax
    movl    %eax, %cr0

    lgdt    gdt_pointer
    ljmp    $0x08, $start64

.code64
start64:
    movl    $0x10, %eax
    movl    %eax, %ds
    movl    %eax, %es
    movl    %eax, %ss
    movl    %eax, %fs
    movl    %eax, %gs

    movq    $__stack_top, %rsp

    # The loader is not required to zero BSS.
    movq    $__bss_start, %rdi
    movq    $__bss_end, %rcx
    subq    %rdi, %rcx
    xorl    %eax, %eax
    rep stosb

    movl    %esi, %edi              # start info
    xorl    %ebp, %ebp
    call    {entry}
1:  hlt
    jmp     1b

.section .rodata
.balign 16
gdt:
    .quad   0
    .quad   0x00af9b000000ffff      # 0x08: 64-bit code
    .quad   0x00cf93000000ffff      # 0x10: data
gdt_end:
gdt_pointer:
    .word   gdt_end - gdt - 1
    .quad   gdt

# Identity map of the first 4 GiB in 2 MiB pages, which covers every device
# this kernel talks to and the RAM of most VMs. `pvh` adds entries to
# `boot_pdpt` for RAM above that, and `paging` adds entries to `boot_pml4`
# for addresses far above all RAM.
.section .data
.balign 4096
boot_pml4:
    .quad   boot_pdpt + 0x3         # present, writable
    .fill   511, 8, 0
.global boot_pdpt
boot_pdpt:
    .quad   boot_pd + 0x0000 + 0x3
    .quad   boot_pd + 0x1000 + 0x3
    .quad   boot_pd + 0x2000 + 0x3
    .quad   boot_pd + 0x3000 + 0x3
    .fill   508, 8, 0
boot_pd:
    .set    page, 0
    .rept   2048
    .quad   (page << 21) + 0x83     # present, writable, 2 MiB page
    .set    page, page + 1
    .endr
