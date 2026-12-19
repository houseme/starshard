//! cargo run --release --example stress_test_mixed -- 16 50000 100 16 90 42
#[path = "stress/sync.rs"]
mod stress;

fn main() {
    stress::run([16, 50_000, 100, 16, 90]);
}
