use std::fs::File;
use std::hint::black_box;
use std::io::Write;

const MIB: usize = 1 << 20;

fn main() {
    let way = std::env::args().nth(1).unwrap_or_default();
    match way.as_str() {
        "recurse" => println!("unexpectedly returned from depth {}", recurse(0)),
        "memory" => memory(),
        "abort" => abort(),
        "file" => file(),
        "descriptors" => descriptors(),
        "path" => path(),
        "output" => output(),
        _ => {
            eprintln!("stress: which way? got {way:?}");
            std::process::exit(2);
        }
    }
}

/// Calls itself until the stack runs out.
#[allow(unconditional_recursion)]
fn recurse(depth: u64) -> u64 {
    let mut frame = [depth; 16];
    black_box(&mut frame);
    recurse(depth + 1) + frame[0]
}

/// Takes memory, and uses it, until told there is no more.
fn memory() {
    let mut held: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut block: Vec<u8> = Vec::new();
        if block.try_reserve_exact(16 * MIB).is_err() {
            break;
        }
        block.resize(16 * MIB, 0xa5);
        held.push(block);
    }
    let total: usize = held.iter().map(Vec::len).sum();
    println!("was refused more memory after {} MiB: true", total / MIB);
    let sum: u64 = held.iter().map(|block| block[block.len() - 1] as u64).sum();
    println!(
        "all of it holds what was written: {}",
        sum == 0xa5 * held.len() as u64
    );
}

/// Takes memory the way most programs do: without a plan for being refused.
fn abort() {
    let mut held = Vec::new();
    loop {
        held.push(vec![0xa5u8; 16 * MIB]);
        black_box(&held);
    }
}

/// Writes a file until it cannot grow.
fn file() {
    let mut file = File::create("/big").expect("creating a file");
    let block = vec![0x5au8; MIB];
    let mut written = 0usize;
    let error = loop {
        match file.write_all(&block) {
            Ok(()) => written += block.len(),
            Err(error) => break error,
        }
    };
    println!(
        "the file stopped growing after {} MiB: {error}",
        written / MIB
    );
    drop(file);
    std::fs::remove_file("/big").expect("removing the file");
    let again = std::fs::write("/small", b"still works");
    println!("files work afterwards: {}", again.is_ok());
}

/// Opens files until it is refused.
fn descriptors() {
    std::fs::write("/one", b"1").expect("creating a file");
    let mut held = Vec::new();
    let error = loop {
        match File::open("/one") {
            Ok(file) => held.push(file),
            Err(error) => break error,
        }
        if held.len() == 1_000_000 {
            println!("a million open files and counting");
            return;
        }
    };
    println!(
        "was refused another open file after {}: {error}",
        held.len()
    );
}

/// Names a file with a megabyte-long path.
fn path() {
    let long = format!("/{}", "x".repeat(MIB));
    println!(
        "a megabyte of path is refused: {}",
        File::open(&long).is_err()
    );
    let deep = "/d".repeat(10_000);
    println!(
        "ten thousand directories deep is refused: {}",
        std::fs::create_dir_all(&deep).is_err()
    );
}

/// Writes 32 MiB to standard error in one call.
fn output() {
    let block = vec![b'.'; 32 * MIB];
    let result = std::io::stderr().lock().write_all(&block);
    println!("wrote 32 MiB to standard error: {}", result.is_ok());
}
