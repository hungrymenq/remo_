use std::process::Command;

fn main() {
    for path in [".git/HEAD", ".git/refs", ".git/packed-refs"] {
        println!("cargo::rerun-if-changed={path}");
    }
    let revision = Command::new("git").args(["rev-parse", "HEAD"]).output();
    let revision = revision
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    println!(
        "cargo::rustc-env=GIT_HASH={}",
        revision.as_deref().map(str::trim).unwrap_or("неизвестна")
    );
}
