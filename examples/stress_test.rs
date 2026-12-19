//! cargo run --release --example stress_test -- 8 100000 10000 64 0 42
#[path = "stress/sync.rs"]
mod stress;

fn main() {
    stress::run([8, 100_000, 10_000, 64, 0]);
}
