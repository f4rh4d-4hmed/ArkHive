//! Little-endian readers that fail cleanly on truncated input.

use crate::error::{ArkError, Result};

macro_rules! le_reader {
    ($name:ident, $ty:ty) => {
        pub fn $name(buf: &[u8], at: usize) -> Result<$ty> {
            at.checked_add(std::mem::size_of::<$ty>())
                .and_then(|end| buf.get(at..end))
                .and_then(|b| b.try_into().ok())
                .map(<$ty>::from_le_bytes)
                .ok_or_else(|| ArkError::Message("truncated archive header".into()))
        }
    };
}
le_reader!(le_u16, u16);
le_reader!(le_u32, u32);
le_reader!(le_u64, u64);
