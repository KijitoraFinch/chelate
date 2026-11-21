# Exception entry (AT&T syntax).
#
# One 16-byte stub per vector: the 32 CPU exceptions, then the interrupts.
# Each leaves the stack looking the same (the CPU pushes an error code for
# some exceptions only; the stub pushes a zero for the rest), pushes its
# vector number, and joins the common path.

.section .text
.global __exception_stubs
.balign 16
__exception_stubs:
    .set    vector, 0
    .rept   96
    .balign 16
    # Vectors 8, 10-14, 17, 21, 29 and 30 come with an error code.
    .if     vector >= 32 || ((0x60227d00 >> vector) & 1) == 0
    pushq   $0
    .endif
    pushq   $vector
    jmp     __exception_common
    .set    vector, vector + 1
    .endr

# Saves the general-purpose registers as a `TrapFrame` and calls the handler.
# Vector state is not saved: the kernel is built without SSE and never touches
# it, so it survives the handler untouched.
__exception_common:
    pushq   %rax
    pushq   %rbx
    pushq   %rcx
    pushq   %rdx
    pushq   %rsi
    pushq   %rdi
    pushq   %rbp
    pushq   %r8
    pushq   %r9
    pushq   %r10
    pushq   %r11
    pushq   %r12
    pushq   %r13
    pushq   %r14
    pushq   %r15

    cld
    movq    %rsp, %rdi
    call    {handler}

    popq    %r15
    popq    %r14
    popq    %r13
    popq    %r12
    popq    %r11
    popq    %r10
    popq    %r9
    popq    %r8
    popq    %rbp
    popq    %rdi
    popq    %rsi
    popq    %rdx
    popq    %rcx
    popq    %rbx
    popq    %rax
    addq    $16, %rsp               # vector and error code
    iretq
