// Entry point.
//
// The image begins with the Linux arm64 Image header. The loader jumps to its
// first instruction with the MMU off, interrupts masked, and the physical
// address of the devicetree in x0.

.section .text.head, "ax"
.global _head
_head:
    b       _start                  // code0
    .long   0                       // code1
    .quad   0                       // text_offset
    .quad   __image_size            // image_size
    .quad   0xa                     // flags: little-endian, 4K pages, load anywhere
    .quad   0
    .quad   0
    .quad   0
    .ascii  "ARM\x64"               // magic
    .long   0

.section .text.boot, "ax"
.global _start
_start:
    mov     x19, x0                 // devicetree

    msr     daifset, #0xf

    // Allow floating point and SIMD: compiled code uses them freely.
    mov     x1, #(3 << 20)
    msr     cpacr_el1, x1
    isb

    adrp    x1, __stack_top
    add     x1, x1, :lo12:__stack_top
    mov     sp, x1

    adrp    x1, __bss_start
    add     x1, x1, :lo12:__bss_start
    adrp    x2, __bss_end
    add     x2, x2, :lo12:__bss_end
1:  cmp     x1, x2
    b.hs    2f
    str     xzr, [x1], #8
    b       1b
2:

    // Relocate: the image is linked at 0, so the address of `_head` is the
    // load offset. Each R_AARCH64_RELATIVE entry names a slot that must hold
    // `load offset + addend`.
    adrp    x20, _head
    add     x20, x20, :lo12:_head
    adrp    x1, __rela_start
    add     x1, x1, :lo12:__rela_start
    adrp    x2, __rela_end
    add     x2, x2, :lo12:__rela_end
3:  cmp     x1, x2
    b.hs    4f
    ldp     x3, x4, [x1], #16       // r_offset, r_info
    ldr     x5, [x1], #8            // r_addend
    cmp     w4, #1027               // R_AARCH64_RELATIVE
    b.ne    3b
    add     x5, x5, x20
    str     x5, [x3, x20]
    b       3b
4:

    mov     x29, #0
    mov     x30, #0
    mov     x0, x19
    bl      {entry}
5:  wfi
    b       5b
