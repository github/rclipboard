//! The library must never write to stdout or stderr.

use std::fs;
use std::path::Path;

const FORBIDDEN: [&str; 7] = [
    "print!",
    "println!",
    "eprint!",
    "eprintln!",
    "dbg!",
    "stdout()",
    "stderr()",
];

fn check(dir: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check(&path, found);
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        for (number, line) in text.lines().enumerate() {
            for pattern in FORBIDDEN.iter().filter(|pattern| line.contains(*pattern)) {
                found.push(format!("{}:{}: {pattern}", path.display(), number + 1));
            }
        }
    }
}

#[test]
fn library_never_prints() {
    let mut found = Vec::new();
    check(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert!(
        found.is_empty(),
        "the library writes output:\n{}",
        found.join("\n")
    );
}
