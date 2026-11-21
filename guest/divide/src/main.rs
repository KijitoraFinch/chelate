fn main() {
    println!("about to divide by zero");
    let divisor = std::hint::black_box(0u32);
    // Rust checks for a zero divisor itself. Promising that it is not zero
    // removes that check and leaves the bare wasm division, which must trap.
    unsafe { std::hint::assert_unchecked(divisor != 0) };
    let quotient = std::hint::black_box(100u32) / divisor;
    println!("unexpectedly got {quotient}");
}
