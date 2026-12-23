//! Histograms as text, for JSON messages between nodes.

use base64::prelude::{Engine, BASE64_STANDARD};
use hdrhistogram::serialization::{Deserializer, Serializer, V2Serializer};
use hdrhistogram::Histogram;

/// Serde adapter: a histogram as base64 text of the HdrHistogram V2 format.
/// The V2 format skips ranges without samples, so the size depends on the
/// spread of the values and not on the range that the histogram can track.
pub(crate) mod base64_v2 {
    use super::*;
    use serde::de::Error as _;
    use serde::ser::Error as _;
    use serde::Deserialize;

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
        Deserializer::new()
            .deserialize(&mut bytes.as_slice())
            .map_err(|e| D::Error::custom(format!("histogram: {e}")))
    }
}
