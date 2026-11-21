use std::io::Write;
use std::time::Instant;

fn main() {
    // 10,000 clock readings.
    let started = Instant::now();
    let mut last = started;
    for _ in 0..10_000 {
        last = Instant::now();
    }

    // 1,000 writes that add up to 10 lines. Standard error is not buffered
    // inside the program, so each of these is its own call.
    let mut stderr = std::io::stderr();
    for line in 0..10 {
        for word in 0..99 {
            write!(stderr, "{word} ").unwrap();
        }
        writeln!(stderr, "(line {line})").unwrap();
    }

    println!(
        "read the clock 10000 times in {} microseconds",
        (last - started).as_micros()
    );
}
