use super::budget::DecodeBudget;
use crate::error::{Error, Result};
use crate::file::structure::{
    ShapeTableEntry, StringKindEntry, StringKindType, StringTableEntry, TableEntry,
};
use crate::io::ByteReader;

// --- String-kind entry bitfields (one u32 per kind run) ---
// The high bit selects the kind (0 = String, 1 = Identifier); the low 31 bits
// hold the run length (number of consecutive strings of that kind).
// High bit of a string-kind entry: set => Identifier, clear => String.
const STRING_KIND_TYPE_BIT: u32 = 1 << 31;
// Mask for the run-length portion (low 31 bits) of a string-kind entry.
const STRING_KIND_COUNT_MASK: u32 = 0x7fff_ffff;

// --- Small string-table entry bitfields (one u32 per string) ---
// Bit layout:
//   bit 0       : isUTF16
//   bits 1..=23 : storage offset (23 bits)
//   bits 24..=31: length (8 bits)
// Sentinels signal that the real offset/length live in the overflow table.
// isUTF16 flag (bit 0) of a small string-table entry.
const STRING_ENTRY_UTF16_BIT: u32 = 0x1;
// Shift to reach the 23-bit storage offset (bits 1..=23).
const STRING_ENTRY_OFFSET_SHIFT: u32 = 1;
// Mask for the 23-bit storage offset after shifting.
const STRING_ENTRY_OFFSET_MASK: u32 = 0x7f_ffff;
// Shift to reach the 8-bit length (bits 24..=31).
const STRING_ENTRY_LENGTH_SHIFT: u32 = 24;
// Mask for the 8-bit length after shifting.
const STRING_ENTRY_LENGTH_MASK: u32 = 0xff;
// Length sentinel (all 8 bits set): real length is in the overflow table.
const STRING_ENTRY_LENGTH_OVERFLOW: u32 = 0xff;
// Offset sentinel (top of the 23-bit range): real offset is in the overflow table.
const STRING_ENTRY_OFFSET_OVERFLOW: u32 = 0x800000;

pub fn parse_string_kinds(reader: &mut ByteReader<'_>, count: u32) -> Result<Vec<StringKindEntry>> {
    let mut entries = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        let raw = reader.read_u32()?;
        let kind = if (raw & STRING_KIND_TYPE_BIT) == 0 {
            StringKindType::String
        } else {
            StringKindType::Identifier
        };
        let count = raw & STRING_KIND_COUNT_MASK;
        entries.push(StringKindEntry { kind, count });
    }
    Ok(entries)
}

pub fn parse_overflow_string_table(
    reader: &mut ByteReader<'_>,
    count: u32,
) -> Result<Vec<(u32, u32)>> {
    let mut entries = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        let offset = reader.read_u32()?;
        let length = reader.read_u32()?;
        entries.push((offset, length));
    }
    Ok(entries)
}

pub fn parse_u32_vec(reader: &mut ByteReader<'_>, count: u32) -> Result<Vec<u32>> {
    let mut values = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        values.push(reader.read_u32()?);
    }
    Ok(values)
}

pub fn parse_table_entries(reader: &mut ByteReader<'_>, count: u32) -> Result<Vec<TableEntry>> {
    let mut entries = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        let offset = reader.read_u32()?;
        let length = reader.read_u32()?;
        entries.push(TableEntry { offset, length });
    }
    Ok(entries)
}

pub fn parse_shape_table(reader: &mut ByteReader<'_>, count: u32) -> Result<Vec<ShapeTableEntry>> {
    let mut entries = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        let key_buffer_offset = reader.read_u32()?;
        let num_props = reader.read_u32()?;
        entries.push(ShapeTableEntry {
            key_buffer_offset,
            num_props,
        });
    }
    Ok(entries)
}

pub fn parse_pair_table(reader: &mut ByteReader<'_>, count: u32) -> Result<Vec<(u32, u32)>> {
    let mut entries = Vec::with_capacity(reader.capacity_hint(count as usize));
    for _ in 0..count {
        let first = reader.read_u32()?;
        let second = reader.read_u32()?;
        entries.push((first, second));
    }
    Ok(entries)
}

// Charge the storage every in-range entry points at. Hermes gives each entry its
// own bytes, so a valid table costs at most its storage; entries that all share
// one large buffer cost a multiple of it.
pub fn charge_table_entries(
    entries: &[TableEntry],
    storage_len: usize,
    what: &str,
    budget: &mut DecodeBudget,
) -> Result<()> {
    for entry in entries {
        let length = entry.length as usize;
        if (entry.offset as usize).saturating_add(length) <= storage_len {
            budget.charge(what, length)?;
        }
    }
    Ok(())
}

pub fn decode_string_table(
    string_count: u32,
    kinds: &[StringKindEntry],
    small_entries: &[u32],
    overflow_entries: &[(u32, u32)],
    storage: &[u8],
) -> Result<Vec<StringTableEntry>> {
    let input_len = storage
        .len()
        .saturating_add(std::mem::size_of_val(small_entries))
        .saturating_add(std::mem::size_of_val(overflow_entries));
    decode_string_table_with_budget(
        string_count,
        kinds,
        small_entries,
        overflow_entries,
        storage,
        &mut DecodeBudget::for_input_len(input_len),
    )
}

// `decode_string_table`, charging every decoded string to `budget`.
pub fn decode_string_table_with_budget(
    string_count: u32,
    kinds: &[StringKindEntry],
    small_entries: &[u32],
    overflow_entries: &[(u32, u32)],
    storage: &[u8],
    budget: &mut DecodeBudget,
) -> Result<Vec<StringTableEntry>> {
    // A corrupt or mis-read header can carry a string_count far larger than the
    // actual small-entry table; clamp so both the allocations and the loops
    // below stay bounded (for valid files the two are equal anyway).
    let count = (string_count as usize).min(small_entries.len());
    let mut expanded_kinds = Vec::with_capacity(count);
    let mut kind_index = 0usize;
    let mut remaining = kinds.first().map(|k| k.count).unwrap_or(0);

    for _ in 0..count {
        if remaining == 0 {
            kind_index += 1;
            remaining = kinds.get(kind_index).map(|k| k.count).unwrap_or(0);
        }
        let kind = kinds
            .get(kind_index)
            .map(|k| k.kind)
            .unwrap_or(StringKindType::String);
        expanded_kinds.push(kind);
        remaining = remaining.saturating_sub(1);
    }

    let mut strings = Vec::with_capacity(count);
    let mut overflow_index = 0usize;

    for i in 0..count {
        let raw = small_entries
            .get(i)
            .copied()
            .ok_or_else(|| Error::Parse("string table entry missing".to_string()))?;

        let is_utf16 = (raw & STRING_ENTRY_UTF16_BIT) != 0;
        let offset = (raw >> STRING_ENTRY_OFFSET_SHIFT) & STRING_ENTRY_OFFSET_MASK;
        let length = (raw >> STRING_ENTRY_LENGTH_SHIFT) & STRING_ENTRY_LENGTH_MASK;

        let (offset, length) =
            if length == STRING_ENTRY_LENGTH_OVERFLOW || offset == STRING_ENTRY_OFFSET_OVERFLOW {
                let (ov_offset, ov_length) = overflow_entries
                    .get(overflow_index)
                    .copied()
                    .ok_or_else(|| Error::Parse("overflow string entry missing".to_string()))?;
                overflow_index += 1;
                (ov_offset, ov_length)
            } else {
                (offset, length)
            };

        let value = if is_utf16 {
            // saturating math: an overflowing offset/length just fails the
            // bounds check below and yields "<invalid>" instead of panicking.
            let byte_len = (length as usize).saturating_mul(2);
            let start = offset as usize;
            let end = start.saturating_add(byte_len);

            if start >= storage.len() || end > storage.len() {
                "<invalid utf16>".to_string()
            } else {
                let slice = &storage[start..end];
                let mut units = Vec::with_capacity(length as usize);
                for chunk in slice.as_chunks::<2>().0 {
                    units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                String::from_utf16_lossy(&units)
            }
        } else {
            let start = offset as usize;
            let end = start.saturating_add(length as usize);
            if start >= storage.len() || end > storage.len() {
                "<invalid utf8>".to_string()
            } else {
                String::from_utf8_lossy(&storage[start..end]).to_string()
            }
        };

        budget.charge(
            "the string table",
            value
                .len()
                .saturating_add(std::mem::size_of::<StringTableEntry>()),
        )?;

        let is_identifier = expanded_kinds
            .get(i)
            .copied()
            .unwrap_or(StringKindType::String)
            == StringKindType::Identifier;

        strings.push(StringTableEntry {
            value,
            is_utf16,
            is_identifier,
        });
    }

    Ok(strings)
}

#[cfg(test)]
mod tests {
    use super::*;

    // `count` small entries that all defer to the overflow table, each overflow
    // entry covering the whole of `storage`.
    fn decode_shared(count: usize, storage: &[u8], limit: usize) -> Result<Vec<StringTableEntry>> {
        decode_string_table_with_budget(
            count as u32,
            &[],
            &vec![STRING_ENTRY_LENGTH_OVERFLOW << STRING_ENTRY_LENGTH_SHIFT; count],
            &vec![(0, storage.len() as u32); count],
            storage,
            &mut DecodeBudget::with_limit(limit),
        )
    }

    #[test]
    fn overflow_entries_sharing_one_buffer_hit_the_budget() {
        let storage = vec![b'a'; 1024];
        let strings = decode_shared(4, &storage, 64 * 1024).unwrap();
        assert!(strings.iter().all(|s| s.value.len() == 1024));
        assert!(matches!(
            decode_shared(1000, &storage, 64 * 1024),
            Err(Error::Parse(_))
        ));
    }

    #[test]
    fn table_entries_are_charged_only_when_in_range() {
        let entry = |offset, length| TableEntry { offset, length };
        let charge = |entries: &[TableEntry], limit| {
            charge_table_entries(entries, 100, "t", &mut DecodeBudget::with_limit(limit))
        };
        charge(&[entry(0, 60), entry(60, 40)], 100).unwrap();
        // Out of range: nothing will be decoded for it.
        charge(&[entry(u32::MAX, u32::MAX)], 0).unwrap();
        assert!(charge(&[entry(0, 60), entry(0, 60)], 100).is_err());
    }
}
