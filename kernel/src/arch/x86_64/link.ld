/*
 * Linked at a fixed address: on x86-64 every VMM puts RAM at 0 and loads the
 * ELF file where its program headers say. The boot contract is PVH, which
 * QEMU and Firecracker share: the loader finds the entry point in an ELF note.
 */
ENTRY(_start32)

PHDRS {
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    note PT_NOTE FLAGS(4);
}

SECTIONS {
    . = 0x100000;
    _head = .;

    .text : {
        *(.text.boot)
        *(.text .text.*)
    } :text

    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.*) } :rodata

    /* Tells the loader where to enter; see boot.s. */
    .note.pvh : { KEEP(*(.note.pvh)) } :rodata :note

    . = ALIGN(4096);
    .data : {
        *(.data .data.*)
        *(.got .got.*)
    } :data

    . = ALIGN(4096);
    .bss (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    } :data

    . = ALIGN(4096);
    .stack (NOLOAD) : {
        . += 0x800000;
        __stack_top = .;
    } :data

    . = ALIGN(4096);
    _end = .;

    /DISCARD/ : {
        *(.comment)
        *(.eh_frame .eh_frame_hdr)
        *(.note.GNU-stack .note.gnu.*)
    }
}
