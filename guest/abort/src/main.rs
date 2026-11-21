fn main() {
    println!("about to abort");
    // Compiles to wasm's `unreachable`.
    std::process::abort();
}
