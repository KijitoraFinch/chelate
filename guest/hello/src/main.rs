fn main() {
    println!("hello from wasm");

    // Something that has to actually execute: primes below 100.
    let primes: Vec<u32> = (2..100u32)
        .filter(|n| (2..*n).take_while(|d| d * d <= *n).all(|d| n % d != 0))
        .collect();
    println!(
        "{} primes below 100, the largest is {}",
        primes.len(),
        primes.last().unwrap()
    );

    eprintln!("this line went to stderr");
}
