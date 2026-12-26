//! Histograms as text, for JSON messages between nodes.

use base64::prelude::{Engine, BASE64_STANDARD};
use hdrhistogram::serialization::{Deserializer, Serializer, V2Serializer};
use hdrhistogram::Histogram;

/// Serde adapter: a histogram as base64 text of the HdrHistogram V2 format.
/// The V2 format skips ranges without samples, so the size depends on the
/// spread of the values and not on the range that the histogram can track.
pub(crate) mod base64_v2 {
    use std::ops::Range;
    use std::sync::LazyLock;

    use super::*;
    use crate::histogram::new_latency_histogram;
    use serde::de::Error as _;
    use serde::ser::Error as _;
    use serde::Deserialize;

    /// Everything before the counters, apart from their length: the form, no offset, and
    /// the range and resolution of [`new_latency_histogram`].
    static FORM: LazyLock<Vec<u8>> = LazyLock::new(|| {
        let mut empty = Vec::new();
        let written = V2Serializer::new().serialize(&new_latency_histogram(), &mut empty);
        written.expect("an empty one can be written");
        empty.truncate(HEADER);
        empty
    });

    const HEADER: usize = 40;

    /// Where the header has the length of the counters.
    const LENGTH: Range<usize> = 4..8;

    /// The others make room for whatever the header says, before they look at the rest: for
    /// a few bytes, that can be gigabytes.
    fn check_form(bytes: &[u8]) -> Result<(), &'static str> {
        let (header, counters) = bytes
            .split_at_checked(HEADER)
            .ok_or("histogram: it is too short")?;
        let mut expected = FORM.clone();
        expected[LENGTH].copy_from_slice(&header[LENGTH]);
        if header != expected {
            return Err("histogram: it has another form or range");
        }
        let length = u32::from_be_bytes(header[LENGTH].try_into().expect("four bytes"));
        match length as usize == counters.len() {
            true => Ok(()),
            false => Err("histogram: it has another length than it says"),
        }
    }

    pub fn serialize<S: serde::Serializer>(
        histogram: &Histogram<u64>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut bytes = Vec::new();
        V2Serializer::new()
            .serialize(histogram, &mut bytes)
            .map_err(|e| S::Error::custom(format!("histogram: {e}")))?;
        s.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Histogram<u64>, D::Error> {
        let text = String::deserialize(d)?;
        let bytes = BASE64_STANDARD
            .decode(text)
            .map_err(|e| D::Error::custom(format!("histogram: {e}")))?;
        check_form(&bytes).map_err(D::Error::custom)?;
        Deserializer::new()
            .deserialize(&mut bytes.as_slice())
            .map_err(|e| D::Error::custom(format!("histogram: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use hdrhistogram::serialization::V2DeflateSerializer;
    use serde::de::value::{Error, StrDeserializer};
    use serde::de::IntoDeserializer;

    use super::*;
    use crate::histogram::new_latency_histogram;

    fn read(bytes: &[u8]) -> Result<Histogram<u64>, Error> {
        let text = BASE64_STANDARD.encode(bytes);
        let text: StrDeserializer<Error> = text.as_str().into_deserializer();
        base64_v2::deserialize(text)
    }

    fn written(histogram: &Histogram<u64>) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut serializer = V2Serializer::new();
        serializer.serialize(histogram, &mut bytes).unwrap();
        bytes
    }

    /// Someone else has written it.
    #[test]
    fn only_a_histogram_of_latencies_can_be_read() {
        let mut latencies = new_latency_histogram();
        for ns in [1, 1_000_000, 3_600_000_000_000] {
            latencies.record_n(ns, ns).unwrap();
        }
        let good = written(&latencies);
        assert_eq!(read(&good).unwrap(), latencies);
        let empty = written(&new_latency_histogram());
        assert!(read(&empty).unwrap().is_empty());

        // One with this range has room for 100 MB of counters.
        let mut large = Histogram::<u64>::new_with_bounds(1, u64::MAX, 5).unwrap();
        large.record(1).unwrap();
        assert!(read(&written(&large)).is_err());

        let mut compressed = Vec::new();
        let mut serializer = V2DeflateSerializer::new();
        serializer.serialize(&latencies, &mut compressed).unwrap();
        assert!(read(&compressed).is_err());

        // Any other byte in the header, and any other length.
        for i in 0..40 {
            let mut changed = good.clone();
            changed[i] ^= 1;
            assert!(read(&changed).is_err(), "{i}");
        }
        let longer = [&good[..], &[1]].concat();
        for bytes in [&[], &good[..39], &good[..good.len() - 1], &longer] {
            assert!(read(bytes).is_err(), "{}", bytes.len());
        }
    }
}
