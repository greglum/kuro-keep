//! Rebuild when a migration is added or changed: `sqlx::migrate!` embeds the directory at
//! compile time, and an incremental build would otherwise miss a new file.

fn main() {
    println!("cargo:rerun-if-changed=../../migrations");
}
