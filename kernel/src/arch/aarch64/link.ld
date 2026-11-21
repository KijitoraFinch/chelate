/*
 * Linked at address 0 and position-independent: the boot code relocates the
 * image to wherever it was loaded. The file starts with the Linux arm64 Image
 * header, which is the boot contract shared by QEMU and Firecracker.
 */
ENTRY(_head)

SECTIONS {
    . = 0;

    .text : {
        KEEP(*(.text.head))
        *(.text.boot)
        *(.text .text.*)
    }

    . = ALIGN(4096);
    .rodata : { *(.rodata .rodata.*) }

    /* Relocations the boot code applies. */
    .rela.dyn : {
        __rela_start = .;
        *(.rela .rela.*)
        __rela_end = .;
    }

    /* Emitted by the linker for a position-independent image; unused. */
    .dynsym : { *(.dynsym) }
    .dynstr : { *(.dynstr) }
    .hash : { *(.hash) }
    .gnu.hash : { *(.gnu.hash) }
    .dynamic : { *(.dynamic) }

    . = ALIGN(4096);
    .data : {
        *(.data .data.*)
        *(.got .got.*)
    }

    . = ALIGN(4096);
    .bss (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    . = ALIGN(4096);
    .stack (NOLOAD) : {
        . += 0x800000;
        __stack_top = .;
    }

    . = ALIGN(4096);
    _end = .;

    /* Covers BSS and the stack so the loader keeps that memory free. */
    __image_size = _end - _head;

    /DISCARD/ : {
        *(.comment)
        *(.eh_frame .eh_frame_hdr)
        *(.note .note.*)
    }
}
