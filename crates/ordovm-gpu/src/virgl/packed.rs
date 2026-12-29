//! Pixels in a snapshot: compressed, and cheap to copy.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, PartialEq, Eq)]
pub struct Packed(Arc<Vec<u8>>);

impl std::fmt::Debug for Packed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Packed({} bytes)", self.0.len())
    }
}

impl Packed {
    pub fn new(data: &[u8]) -> Self {
        Self(Arc::new(lz4_flex::compress_prepend_size(data)))
    }

    /// Nothing if it is not `len` bytes long.
    pub fn unpack(&self, len: usize) -> Option<Vec<u8>> {
        // The length comes from the file: compare it before memory is set aside for it.
        let said = u32::from_le_bytes(*self.0.first_chunk()?);
        (said as usize == len).then(|| lz4_flex::decompress_size_prepended(&self.0).ok())?
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl Serialize for Packed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&*self.0))
    }
}

impl<'de> Deserialize<'de> for Packed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map(|data| Self(Arc::new(data))).map_err(serde::de::Error::custom)
    }
}
