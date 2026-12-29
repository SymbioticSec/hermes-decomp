// Memory budget for data *decoded* from a bytecode file.
//
// Sections copied out of the file are bounded by its length. Decoded data is
// not: table entries hold an (offset, length) into shared storage, so thousands
// of 8-byte entries can all expand the same large buffer (a 540 KB file asked
// for 6 GB of strings). Everything of that shape is charged here first.
use crate::error::{Error, Result};

const MIB: usize = 1024 * 1024;
// Floor: small files with unusual but honest ratios must always parse.
const MIN_DECODED_BYTES: usize = 64 * MIB;
// Ceiling, whatever the size of the file.
const MAX_DECODED_BYTES: usize = 256 * MIB;
// Decoded bytes allowed per input byte. Real bundles stay below 4.
const DECODED_BYTES_PER_INPUT_BYTE: usize = 16;

#[derive(Debug, Clone)]
pub struct DecodeBudget {
    limit: usize,
    used: usize,
}

impl DecodeBudget {
    // `max(64 MiB, file_len * 16)`, capped at 256 MiB.
    pub fn for_input_len(file_len: usize) -> Self {
        Self::with_limit(
            file_len
                .saturating_mul(DECODED_BYTES_PER_INPUT_BYTE)
                .clamp(MIN_DECODED_BYTES, MAX_DECODED_BYTES),
        )
    }

    pub fn with_limit(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    // Account for `bytes` about to be decoded for `what`.
    pub fn charge(&mut self, what: &str, bytes: usize) -> Result<()> {
        let used = self.used.saturating_add(bytes);
        if used > self.limit {
            return Err(Error::Parse(format!(
                "decoded data exceeds the {} byte memory budget while reading {what}",
                self.limit
            )));
        }
        self.used = used;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_scales_with_the_input_between_floor_and_ceiling() {
        assert_eq!(DecodeBudget::for_input_len(0).limit(), 64 * MIB);
        assert_eq!(DecodeBudget::for_input_len(540 * 1024).limit(), 64 * MIB);
        assert_eq!(DecodeBudget::for_input_len(8 * MIB).limit(), 128 * MIB);
        assert_eq!(DecodeBudget::for_input_len(usize::MAX).limit(), 256 * MIB);
    }

    #[test]
    fn charges_accumulate_and_never_wrap() {
        let mut budget = DecodeBudget::with_limit(10);
        budget.charge("a", 6).unwrap();
        budget.charge("b", 4).unwrap();
        assert!(matches!(budget.charge("c", 1), Err(Error::Parse(_))));
        assert!(matches!(
            budget.charge("d", usize::MAX),
            Err(Error::Parse(_))
        ));
        // A refused charge is not counted.
        budget.charge("e", 0).unwrap();
    }
}
