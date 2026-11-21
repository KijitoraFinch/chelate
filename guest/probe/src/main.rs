use std::collections::HashMap;
use std::io::{IsTerminal, Read};
use std::time::{Instant, SystemTime};

/// Preview 2 tells random numbers fit for secrets from the kind a hash map
/// salts itself with, and the standard library asks for the second kind
/// only. This asks for the first.
#[cfg(target_env = "p2")]
fn secret_number() -> u64 {
    #[link(wasm_import_module = "wasi:random/random@0.2.12")]
    unsafe extern "C" {
        #[link_name = "get-random-u64"]
        fn get_random_u64() -> u64;
    }
    // SAFETY: the function takes nothing and returns a number.
    unsafe { get_random_u64() }
}

fn main() {
    println!("arguments: {:?}", std::env::args().collect::<Vec<_>>());
    println!(
        "environment: {:?}",
        std::env::vars()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
    );

    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    println!("standard input ended after {} bytes", input.len());

    println!(
        "standard output is a character device: {}",
        std::io::stdout().is_terminal()
    );

    let before = Instant::now();
    let sum: u64 = (0..std::hint::black_box(1_000_000u64)).sum();
    let elapsed = before.elapsed();
    println!(
        "the monotonic clock moved forward: {}",
        sum > 0 && elapsed.as_nanos() > 0
    );
    // 2026-01-01, in seconds since the Unix epoch.
    let recently = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_767_225_600);
    println!(
        "the wall clock is past 2026: {}",
        SystemTime::now() > recently
    );

    // A hash map seeds itself with random numbers from the system.
    let mut map = HashMap::new();
    map.insert("key", 1);
    println!("random numbers are available: {}", map.len() == 1);
    #[cfg(target_env = "p2")]
    println!(
        "random numbers fit for secrets are available: {}",
        secret_number() != secret_number()
    );

    // Exit with the status the environment asks for, if it does.
    if let Some(status) = std::env::var("EXIT")
        .ok()
        .and_then(|text| text.parse().ok())
    {
        std::process::exit(status);
    }
}
