# Summarizes the exits a KVM guest made, from the kernel's trace of the
# kvm_exit, kvm_mmio and kvm_userspace_exit events (arm64).
#
#   awk -f kvm-exits.awk /sys/kernel/tracing/trace
#
# Every kvm_exit is one exit from the guest. What follows it, up to the next
# one, says what it was for. Written for busybox awk: no gawk extensions.

function hex(text,    i, digit, value) {
    value = 0
    text = tolower(text)
    sub(/^0x/, "", text)
    for (i = 1; i <= length(text); i++) {
        digit = index("0123456789abcdef", substr(text, i, 1)) - 1
        value = value * 16 + digit
    }
    return value
}

# Files the exit that just ended under what it turned out to be.
function close_exit(    base, register) {
    if (!open) return
    open = 0
    if (address != "") {
        base = address - address % 4096
        register = address % 4096
        seen[base] = 1
        if (register == 80 && write) notify[base]++            # QueueNotify
        else if (register == 96 || register == 100) irq[base]++ # InterruptStatus, InterruptACK
        else setup[base]++
        devices++
        if (!virtio[base]) plain++
    } else if (kind == "WFx") {
        sleeps++
    } else if (kind == "IRQ") {
        interrupts++
    } else if (kind ~ /ABT_LOW/) {
        faults++
    } else {
        other[kind]++
    }
}

/ kvm_exit: / {
    close_exit()
    open = 1
    total++
    address = ""
    if ($0 ~ / kvm_exit: IRQ/) {
        kind = "IRQ"
    } else {
        match($0, /\([A-Za-z0-9_]+\)/)
        kind = substr($0, RSTART + 1, RLENGTH - 2)
    }
    next
}

/ kvm_mmio: / {
    for (i = 1; i <= NF; i++) if ($i == "gpa") break
    where = hex($(i + 1))
    value = hex($(i + 3))
    if ($(i - 3) == "read") {
        # The value a read returned. A virtio-mmio transport identifies
        # itself: magic at 0x000, device type at 0x008.
        if (where % 4096 == 0 && value == 1953655158) virtio[where] = 1
        if (where % 4096 == 8) type[where - 8] = value
    } else {
        address = where
        write = ($(i - 3) == "write")
    }
    next
}

/ kvm_userspace_exit: / {
    sub(/.*reason /, "")
    sub(/ \(.*/, "")
    userspace[$0]++
    to_vmm++
}

# Firecracker puts the interrupt controller just below the address where its
# devices start, and its wall clock and its serial port among the devices,
# the clock always at 0x40001000.
function name(base) {
    if (!virtio[base] && base < 1073741824) return sprintf("interrupt controller at %#x", base)
    if (!virtio[base] && base == 1073745920) return sprintf("wall clock at %#x", base)
    if (!virtio[base]) return sprintf("serial port at %#x (kernel diagnostics)", base)
    if (type[base] == 1) return sprintf("virtio-net at %#x", base)
    if (type[base] == 2) return sprintf("virtio-blk at %#x", base)
    if (type[base] == 3) return sprintf("virtio-console at %#x", base)
    if (type[base] == 4) return sprintf("virtio-rng at %#x", base)
    if (type[base] == 19) return sprintf("virtio-vsock at %#x", base)
    return sprintf("virtio device %d at %#x", type[base], base)
}

END {
    close_exit()
    printf "VM exits: %d\n", total
    printf "  %5d  memory: first touch of a page\n", faults
    printf "  %5d  interrupt on the host\n", interrupts
    printf "  %5d  sleep: the guest had nothing to do\n", sleeps
    for (kind in other) printf "  %5d  %s\n", other[kind], kind
    printf "  %5d  device access\n", devices
    for (base in seen) {
        if (virtio[base])
            printf "           %s: %d setup, %d notify, %d interrupt answered\n", \
                name(base), setup[base], notify[base], irq[base]
        else
            printf "           %s: %d\n", name(base), setup[base]
        notifications += notify[base]
    }
    printf "virtio notifications, the exits that I/O costs: %d\n", notifications
    printf "of which reached the VMM process: %d\n", to_vmm
    for (reason in userspace) printf "  %5d  %s\n", userspace[reason], reason
}
