use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};

fn main() {
    // What the host supplied.
    let greeting = fs::read_to_string("/greeting.txt").unwrap();
    println!("greeting.txt says: {}", greeting.trim_end());
    let mut names: Vec<String> = fs::read_dir("/")
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let mark = if entry.file_type().unwrap().is_dir() {
                "/"
            } else {
                ""
            };
            format!("{}{mark}", entry.file_name().to_string_lossy())
        })
        .collect();
    names.sort();
    println!("the root holds: {names:?}");
    println!(
        "notes/list.txt is {} bytes",
        fs::metadata("/notes/list.txt").unwrap().len()
    );
    println!(
        "a missing file is not found: {}",
        fs::read("/nowhere").unwrap_err().kind() == ErrorKind::NotFound
    );

    // Files of its own.
    fs::create_dir("/out").unwrap();
    let mut file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .open("/out/result.txt")
        .unwrap();
    file.write_all(b"0123456789").unwrap();
    file.seek(SeekFrom::Start(3)).unwrap();
    file.write_all(b"abc").unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    println!("written, patched and read back: {text}");
    drop(file);

    let mut file = fs::File::options()
        .append(true)
        .open("/out/result.txt")
        .unwrap();
    file.write_all(b"!").unwrap();
    drop(file);
    fs::rename("/out/result.txt", "/moved.txt").unwrap();
    println!(
        "appended and moved: {}",
        fs::read_to_string("/moved.txt").unwrap()
    );

    // Changing a file from the image changes the guest's view only.
    fs::write("/greeting.txt", "rewritten by the guest").unwrap();
    println!(
        "greeting.txt now says: {}",
        fs::read_to_string("/greeting.txt").unwrap()
    );

    fs::remove_file("/moved.txt").unwrap();
    fs::remove_dir("/out").unwrap();
    println!(
        "removed again: {}",
        !fs::exists("/moved.txt").unwrap() && !fs::exists("/out").unwrap()
    );
}
