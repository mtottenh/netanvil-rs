//! PROTOTYPE: memory and size in a report of a histogram for each step.
use hdrhistogram::serialization::{Serializer, V2Serializer};
use hdrhistogram::Histogram;
fn main() {
    for (digits, unit) in [(3u8, 1u64), (2, 1_000)] {
        // From 1 ns or 1 us up to one hour.
        let mut h = Histogram::<u64>::new_with_bounds(1, 3_600_000_000_000 / unit, digits).unwrap();
        let memory = h.distinct_values() * 8;
        let mut x = 88172645463325252u64;
        for n in [100u32, 10_000, 1_000_000] {
            while h.len() < n as u64 {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                // Around 50 ms, some up to seconds.
                let u = (x >> 11) as f64 / (1u64 << 53) as f64;
                let ns = 40e6 + 10e6 * (-(1.0 - u).ln()) + if x % 200 == 0 { 2e9 * u } else { 0.0 };
                h.record(ns as u64 / unit).unwrap();
            }
            let mut out = Vec::new();
            V2Serializer::new().serialize(&h, &mut out).unwrap();
            println!("{digits} digits: {} KiB in memory; with {n} samples {} bytes, {} as base64", memory / 1024, out.len(), out.len().div_ceil(3) * 4);
        }
    }
}
