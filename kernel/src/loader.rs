//! Finding the guest program on the block device.
//!
//! The device holds a WebAssembly binary exactly as the toolchain produced
//! it, followed by zeros up to a whole number of sectors. There is no
//! container format; the end of the module is found from its own structure.

/// Returns the WebAssembly binary at the start of `disk`, without padding.
pub fn module(disk: &[u8]) -> Option<&[u8]> {
    if disk.get(..4)? != b"\0asm" {
        return None;
    }
    // After the 8-byte preamble, a binary is a sequence of sections, each an
    // id byte, a LEB128 size, and that many bytes.
    let mut pos = 8;
    while pos < disk.len() {
        // Padding would read as a custom section (id 0) of size 0. No real
        // section looks like that: a custom section holds at least the
        // length of its name.
        if disk[pos] == 0 && disk.get(pos + 1).is_none_or(|size| *size == 0) {
            break;
        }
        let (size, size_len) = leb128_u32(&disk[pos + 1..])?;
        pos = pos.checked_add(1 + size_len)?.checked_add(size as usize)?;
    }
    disk.get(..pos)
}

/// Decodes an unsigned LEB128 `u32`, returning it and its encoded length.
fn leb128_u32(bytes: &[u8]) -> Option<(u32, usize)> {
    let mut value = 0u32;
    for (i, byte) in bytes.iter().take(5).enumerate() {
        value |= ((byte & 0x7f) as u32).checked_shl(7 * i as u32)?;
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}
