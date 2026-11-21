//! Computes for a few seconds without asking the system for anything but
//! the time, and says how long each part took by its own clock.

use std::hint::black_box;
use std::time::Instant;

/// A small generator of numbers that look random.
struct Shuffle(u64);

impl Shuffle {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn timed(name: &str, body: impl FnOnce() -> u64) {
    let started = Instant::now();
    let result = body();
    println!(
        "{name}: {} ms (result {result})",
        started.elapsed().as_millis()
    );
}

fn main() {
    timed("arithmetic in registers", || {
        let mut shuffle = Shuffle(black_box(0x9e37_79b9_7f4a_7c15));
        let mut sum = 0u64;
        for _ in 0..400_000_000u64 {
            sum = sum.wrapping_add(shuffle.next());
        }
        sum
    });

    // Memory is timed apart from what is then done in it: the first touch
    // of a page is the system's work, not the program's.
    let limit = black_box(32_000_000usize);
    let mut composite = Vec::new();
    timed("touching 32 MB for the first time", || {
        composite = vec![1u8; limit];
        composite.len() as u64
    });
    timed("a sieve over those 32 MB", || {
        composite.fill(0);
        let mut primes = 0u64;
        for number in 2..limit {
            if composite[number] == 0 {
                primes += 1;
                let mut multiple = number * 2;
                while multiple < limit {
                    composite[multiple] = 1;
                    multiple += number;
                }
            }
        }
        primes
    });
    drop(composite);

    let mut table: Vec<u64> = Vec::new();
    timed("touching 256 MB for the first time", || {
        table = (0..black_box(32_000_000u64)).collect();
        table.len() as u64
    });
    timed("scattered reads over those 256 MB", || {
        let mut shuffle = Shuffle(42);
        let mut sum = 0u64;
        for _ in 0..40_000_000 {
            sum = sum.wrapping_add(table[(shuffle.next() % table.len() as u64) as usize]);
        }
        sum
    });
    drop(table);

    timed("sorting 8 million numbers", || {
        let mut shuffle = Shuffle(7);
        let mut numbers: Vec<u64> = (0..black_box(8_000_000)).map(|_| shuffle.next()).collect();
        numbers.sort_unstable();
        numbers[numbers.len() / 2]
    });

    timed("multiplying 400x400 matrices", || {
        let size = black_box(400usize);
        let a: Vec<f64> = (0..size * size).map(|index| (index % 17) as f64).collect();
        let b: Vec<f64> = (0..size * size).map(|index| (index % 13) as f64).collect();
        let mut c = vec![0.0; size * size];
        for row in 0..size {
            for inner in 0..size {
                let factor = a[row * size + inner];
                for column in 0..size {
                    c[row * size + column] += factor * b[inner * size + column];
                }
            }
        }
        c.iter().sum::<f64>() as u64
    });
}
