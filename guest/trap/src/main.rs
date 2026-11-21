fn main() {
    println!("about to read far outside linear memory");
    // Nowhere near the memory this module has, but inside the 4 GiB a 32-bit
    // address can reach: the runtime relies on the guard region, not a bounds
    // check, to catch this.
    let address = std::hint::black_box(0xfff0_0000usize) as *const u8;
    let value = unsafe { address.read_volatile() };
    println!("unexpectedly read {value}");
}
