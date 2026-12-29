// Binary writers for HBC headers (legacy layout first).

use crate::error::{Error, Result};
use crate::file::BytecodeFile;
use crate::format::{
    FunctionHeaderLayout, FIRST_VERSION_WITH_SHORT_LARGE_HEADER, FLAG_HAS_EXCEPTION_HANDLER,
    FLAG_OVERFLOWED,
};

use super::footer::footer_len;
use super::serialize::section_offset;

pub(crate) const MAGIC: u64 = 0x1F1903C103BC1FC6;

// On-disk size of the packed legacy (v96 and older) large function header:
// 7 x u32, read cache, write cache, flags.
const LEGACY_LARGE_HEADER_LEN: usize = 31;

// On-disk size of the packed modern large function header: 8 x u32, the cache
// sizes, then flags. v99 dropped the "new object" cache byte.
pub(crate) fn modern_large_header_len(version: u32) -> usize {
    if version >= FIRST_VERSION_WITH_SHORT_LARGE_HEADER {
        36
    } else {
        37
    }
}

// `value` as the contents of an unsigned bitfield of `bits` bits, or an error
// when it does not fit. A masked value would describe a different function.
fn checked_field(name: &str, value: u64, bits: u32) -> Result<u128> {
    if value >> bits != 0 {
        return Err(Error::Write(format!(
            "function header field {name} = {value} does not fit in {bits} bits"
        )));
    }
    Ok(u128::from(value))
}

// `value + delta` as a u32 file offset, or an error when it leaves that range.
fn shifted_offset(name: &str, value: u32, delta: i64) -> Result<u32> {
    u32::try_from(i64::from(value) + delta)
        .map_err(|_| Error::Write(format!("{name} {value} shifted by {delta} is out of range")))
}

pub(crate) fn read_u32_at(buf: &[u8], pos: usize) -> Result<u32> {
    let bytes = pos
        .checked_add(4)
        .and_then(|end| buf.get(pos..end))
        .ok_or_else(|| Error::Write(format!("u32 read at {pos} is out of range")))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub(crate) fn write_u32_at(buf: &mut [u8], pos: usize, value: u32) -> Result<()> {
    pos.checked_add(4)
        .and_then(|end| buf.get_mut(pos..end))
        .ok_or_else(|| Error::Write(format!("u32 write at {pos} is out of range")))?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

// A function header field the patchers rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderField {
    Offset,
    BytecodeSize,
    FrameSize,
    // Legacy stores the highest index in use, modern the number of slots.
    ReadCache,
}

impl HeaderField {
    // (bit shift, bit width) in the small header, (byte offset, byte width) in
    // the large one.
    fn placement(self, modern: bool) -> ((u32, u32), (usize, usize)) {
        match (self, modern) {
            (HeaderField::Offset, _) => ((0, 25), (0, 4)),
            (HeaderField::BytecodeSize, false) => ((32, 15), (8, 4)),
            (HeaderField::BytecodeSize, true) => ((32, 14), (12, 4)),
            (HeaderField::FrameSize, false) => ((89, 7), (20, 4)),
            (HeaderField::FrameSize, true) => ((64, 8), (28, 4)),
            (HeaderField::ReadCache, false) => ((104, 8), (28, 1)),
            (HeaderField::ReadCache, true) => ((72, 8), (32, 1)),
        }
    }
}

// Where one function's header fields really live in the raw image.
//
// The overflowed bit exists only in the small header. A parsed `FunctionHeader`
// of an overflowed function carries the flags of its large header, which never
// has the bit, so overflow has to be read from the raw bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeaderLocation {
    slot: usize,
    slot_len: usize,
    modern: bool,
    version: u32,
    large: Option<usize>,
}

impl HeaderLocation {
    pub(crate) fn locate(file: &BytecodeFile, raw: &[u8], function_id: u32) -> Result<Self> {
        if function_id as usize >= file.function_headers.len() {
            return Err(Error::Write(format!("invalid function id {function_id}")));
        }
        // The footer is replaced when the image is written, so nothing may live
        // in it. What is found here stays in bounds once it is cut off.
        let raw = &raw[..raw.len().saturating_sub(footer_len(raw))];
        let modern = matches!(
            file.header.function_header_layout,
            FunctionHeaderLayout::Modern12
        );
        let slot_len = if modern { 12 } else { 16 };
        let table = section_offset(file, "function_headers")
            .ok_or_else(|| Error::Write("function_headers section missing".into()))?;
        let slot = table as usize + function_id as usize * slot_len;
        let small = raw
            .get(slot..slot + slot_len)
            .ok_or_else(|| Error::Write("function header slot out of range".into()))?;

        let large = if small[slot_len - 1] & FLAG_OVERFLOWED == 0 {
            None
        } else {
            let (pointer, len) = if modern {
                (
                    read_modern_large_pointer(small)?,
                    modern_large_header_len(file.header.version),
                )
            } else {
                (read_legacy_large_pointer(small)?, LEGACY_LARGE_HEADER_LEN)
            };
            let pointer = pointer as usize;
            if pointer.saturating_add(len) > raw.len() {
                return Err(Error::Write(format!(
                    "function {function_id}: large header out of range"
                )));
            }
            Some(pointer)
        };
        Ok(Self {
            slot,
            slot_len,
            modern,
            version: file.header.version,
            large,
        })
    }

    pub(crate) fn is_overflowed(&self) -> bool {
        self.large.is_some()
    }

    pub(crate) fn is_modern(&self) -> bool {
        self.modern
    }

    fn large_len(&self) -> usize {
        if self.modern {
            modern_large_header_len(self.version)
        } else {
            LEGACY_LARGE_HEADER_LEN
        }
    }

    fn read_small(&self, raw: &[u8]) -> u128 {
        let mut bytes = [0u8; 16];
        bytes[..self.slot_len].copy_from_slice(&raw[self.slot..self.slot + self.slot_len]);
        u128::from_le_bytes(bytes)
    }

    pub(crate) fn get(&self, raw: &[u8], field: HeaderField) -> Result<u32> {
        let ((shift, bits), (pos, width)) = field.placement(self.modern);
        match self.large {
            Some(large) if width == 1 => Ok(u32::from(raw[large + pos])),
            Some(large) => read_u32_at(raw, large + pos),
            None => Ok(((self.read_small(raw) >> shift) & ((1u128 << bits) - 1)) as u32),
        }
    }

    // Store `value`, refusing one the field is too narrow for.
    pub(crate) fn set(&self, raw: &mut [u8], field: HeaderField, value: u32) -> Result<()> {
        let ((shift, bits), (pos, width)) = field.placement(self.modern);
        let name = format!("{field:?}");
        match self.large {
            Some(large) if width == 1 => {
                raw[large + pos] = checked_field(&name, u64::from(value), 8)? as u8;
                Ok(())
            }
            Some(large) => write_u32_at(raw, large + pos, value),
            None => {
                let value = checked_field(&name, u64::from(value), bits)?;
                let mask = ((1u128 << bits) - 1) << shift;
                let packed = (self.read_small(raw) & !mask) | (value << shift);
                raw[self.slot..self.slot + self.slot_len]
                    .copy_from_slice(&packed.to_le_bytes()[..self.slot_len]);
                Ok(())
            }
        }
    }

    fn flags(&self, raw: &[u8]) -> u8 {
        match self.large {
            Some(large) => raw[large + self.large_len() - 1],
            None => raw[self.slot + self.slot_len - 1],
        }
    }

    // Position of the first (start, end, target) triple of the function's
    // exception table and the number of triples, or None without handlers.
    //
    // The table follows the large header when there is one. A legacy large
    // header's own info_offset points back at the header itself, not the table.
    pub(crate) fn handler_table(&self, raw: &[u8]) -> Result<Option<(usize, usize)>> {
        if self.flags(raw) & FLAG_HAS_EXCEPTION_HANDLER == 0 {
            return Ok(None);
        }
        let info = match self.large {
            Some(large) => large + self.large_len(),
            None if self.modern => {
                return Err(Error::Write(
                    "function has exception handlers but no function info section".into(),
                ))
            }
            None => ((self.read_small(raw) >> 64) & ((1u128 << 25) - 1)) as usize,
        };
        let table = info.next_multiple_of(4);
        let count = read_u32_at(raw, table)? as usize;
        let first = table + 4;
        if count.saturating_mul(12) > raw.len().saturating_sub(first) {
            return Err(Error::Write("exception handler table out of range".into()));
        }
        Ok(Some((first, count)))
    }
}

// Write a Legacy16 small function header (16 bytes). The many fields mirror the
// on-disk header layout one to one, so they stay as positional arguments.
#[allow(clippy::too_many_arguments)]
pub fn write_function_header_legacy_small(
    offset: u32,
    param_count: u32,
    bytecode_size: u32,
    function_name: u32,
    info_offset: u32,
    frame_size: u32,
    environment_size: u32,
    highest_read_cache: u32,
    highest_write_cache: u32,
    flags: u8,
) -> Result<[u8; 16]> {
    let fields = [
        ("offset", offset, 25, 0),
        ("param_count", param_count, 7, 25),
        ("bytecode_size", bytecode_size, 15, 32),
        ("function_name", function_name, 17, 47),
        ("info_offset", info_offset, 25, 64),
        ("frame_size", frame_size, 7, 89),
        ("environment_size", environment_size, 8, 96),
        ("highest_read_cache", highest_read_cache, 8, 104),
        ("highest_write_cache", highest_write_cache, 8, 112),
    ];
    let mut raw = u128::from(flags) << 120;
    for (name, value, bits, shift) in fields {
        raw |= checked_field(name, u64::from(value), bits)? << shift;
    }
    Ok(raw.to_le_bytes())
}

// Write the fixed part of a Modern (v97+) 128 byte file header. Sizes/counts are
// filled from the caller; `file_length` is patched after the footer is appended.
#[allow(clippy::too_many_arguments)]
pub fn write_modern_header(
    buf: &mut [u8],
    version: u32,
    source_hash: [u8; 20],
    function_count: u32,
    string_kind_count: u32,
    identifier_count: u32,
    string_count: u32,
    string_storage_size: u32,
) -> Result<()> {
    if buf.len() < 128 {
        return Err(Error::Write("modern header buffer too small".into()));
    }
    buf[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    buf[8..12].copy_from_slice(&version.to_le_bytes());
    buf[12..32].copy_from_slice(&source_hash);
    // Every u32 field in order after the source hash. file_length (offset 32) is
    // patched after the footer; the zeros are the empty buffer/table sections.
    let fields: [u32; 19] = [
        function_count,      // 40
        string_kind_count,   // 44
        identifier_count,    // 48
        string_count,        // 52
        0,                   // 56 overflow_string_count
        string_storage_size, // 60
        0,                   // 64 big_int_count
        0,                   // 68 big_int_storage_size
        0,                   // 72 reg_exp_count
        0,                   // 76 reg_exp_storage_size
        0,                   // 80 literal_value_buffer_size
        0,                   // 84 obj_key_buffer_size
        0,                   // 88 obj_shape_table_count
        0,                   // 92 num_string_switch_imms
        0,                   // 96 segment_id
        0,                   // 100 cjs_module_count
        0,                   // 104 function_source_count
        0,                   // 108 debug_info_offset
        0,                   // 112 options (only low byte is read)
    ];
    for (i, v) in fields.iter().enumerate() {
        let off = 40 + i * 4;
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    Ok(())
}

// Patch a legacy small function header's offset + size fields in a 16-byte slot.
pub fn patch_legacy_small_header_offset_size(
    slot: &mut [u8],
    offset: u32,
    bytecode_size: u32,
) -> Result<()> {
    if slot.len() < 16 {
        return Err(Error::Write("function header slot too small".into()));
    }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&slot[..16]);
    let mut raw = u128::from_le_bytes(bytes);
    // clear offset (25 bits) and size (15 bits at 32)
    raw &= !((1u128 << 25) - 1);
    raw &= !(((1u128 << 15) - 1) << 32);
    raw |= checked_field("offset", u64::from(offset), 25)?;
    raw |= checked_field("bytecode_size", u64::from(bytecode_size), 15)? << 32;
    let out = raw.to_le_bytes();
    slot[..16].copy_from_slice(&out);
    Ok(())
}

// Shift the body `offset` field (bits 0..24) of a Modern12 function header by
// `delta`, reading and rewriting the field in place so it does not depend on
// any decoded value. Only valid for non-overflowed modern headers, where this
// field is the real body offset.
pub fn shift_modern_small_header_offset(slot: &mut [u8], delta: i64) -> Result<()> {
    if slot.len() < 12 {
        return Err(Error::Write("modern function header slot too small".into()));
    }
    let mut bytes = [0u8; 16];
    bytes[..12].copy_from_slice(&slot[..12]);
    let mut raw = u128::from_le_bytes(bytes);
    let cur = (raw & ((1u128 << 25) - 1)) as u32;
    let new_offset = shifted_offset("function offset", cur, delta)?;
    let new_offset = checked_field("offset", u64::from(new_offset), 25)?;
    raw &= !((1u128 << 25) - 1);
    raw |= new_offset;
    let out = raw.to_le_bytes();
    slot[..12].copy_from_slice(&out[..12]);
    Ok(())
}

// Shift the body offset (bits 0..24) and, when set, the info offset (bits
// 64..88) of a non-overflowed Legacy16 small header by `delta`, in place.
pub fn shift_legacy_small_header_offsets(slot: &mut [u8], delta: i64) -> Result<()> {
    if slot.len() < 16 {
        return Err(Error::Write("function header slot too small".into()));
    }
    let mut raw = u128::from_le_bytes(slot[..16].try_into().unwrap());
    let off = (raw & ((1u128 << 25) - 1)) as u32;
    let info = ((raw >> 64) & ((1u128 << 25) - 1)) as u32;
    let new_off = shifted_offset("function offset", off, delta)?;
    raw &= !((1u128 << 25) - 1);
    raw |= checked_field("offset", u64::from(new_off), 25)?;
    if info != 0 {
        let new_info = shifted_offset("function info offset", info, delta)?;
        let new_info = checked_field("info_offset", u64::from(new_info), 25)?;
        raw &= !(((1u128 << 25) - 1) << 64);
        raw |= new_info << 64;
    }
    slot[..16].copy_from_slice(&raw.to_le_bytes());
    Ok(())
}

// Read the body offset (bits 0..24) of a Legacy16 large header packed pointer:
// large_ptr = (info_offset << 16) | offset, where offset is bits 0..24 and
// info_offset is bits 64..88 of the small header.
pub fn read_legacy_large_pointer(slot: &[u8]) -> Result<u32> {
    if slot.len() < 16 {
        return Err(Error::Write("function header slot too small".into()));
    }
    let raw = u128::from_le_bytes(slot[..16].try_into().unwrap());
    let offset = (raw & 0xffff) as u32;
    let info = ((raw >> 64) & ((1u128 << 25) - 1)) as u32;
    Ok((info << 16) | offset)
}

// Rewrite the packed large-header pointer of an overflowed Legacy16 small header,
// shifting it by `delta` (offset = ptr & 0xffff in bits 0..24, info = ptr >> 16
// in bits 64..88).
pub fn shift_legacy_large_pointer(slot: &mut [u8], delta: i64) -> Result<()> {
    let cur = read_legacy_large_pointer(slot)?;
    let new_ptr = shifted_offset("large header pointer", cur, delta)?;
    let mut raw = u128::from_le_bytes(slot[..16].try_into().unwrap());
    raw &= !((1u128 << 25) - 1); // clear offset field
    raw &= !(((1u128 << 25) - 1) << 64); // clear info field
    raw |= (new_ptr & 0xffff) as u128;
    raw |= ((new_ptr >> 16) as u128) << 64;
    slot[..16].copy_from_slice(&raw.to_le_bytes());
    Ok(())
}

// Read the packed large-header pointer of an overflowed Modern12 small header:
// large_ptr = (function_name << 24) | (offset & 0x00ff_ffff).
pub fn read_modern_large_pointer(slot: &[u8]) -> Result<u32> {
    if slot.len() < 12 {
        return Err(Error::Write("modern function header slot too small".into()));
    }
    let mut bytes = [0u8; 16];
    bytes[..12].copy_from_slice(&slot[..12]);
    let raw = u128::from_le_bytes(bytes);
    let offset = (raw & 0x00ff_ffff) as u32;
    let name = ((raw >> 46) & 0xff) as u32;
    Ok((name << 24) | offset)
}

// Rewrite the packed large-header pointer of an overflowed Modern12 small header,
// shifting it by `delta`. Updates the offset field (low 24 bits) and the
// function_name field (bits 46..53), leaving every other field untouched.
pub fn shift_modern_large_pointer(slot: &mut [u8], delta: i64) -> Result<()> {
    if slot.len() < 12 {
        return Err(Error::Write("modern function header slot too small".into()));
    }
    let cur = read_modern_large_pointer(slot)?;
    let new_ptr = shifted_offset("large header pointer", cur, delta)?;
    let mut bytes = [0u8; 16];
    bytes[..12].copy_from_slice(&slot[..12]);
    let mut raw = u128::from_le_bytes(bytes);
    // clear the low 24 offset bits and the 8-bit function_name field (bits 46..53)
    raw &= !0x00ff_ffffu128;
    raw &= !(0xffu128 << 46);
    raw |= (new_ptr as u128) & 0x00ff_ffff;
    raw |= (((new_ptr >> 24) & 0xff) as u128) << 46;
    let out = raw.to_le_bytes();
    slot[..12].copy_from_slice(&out[..12]);
    Ok(())
}

// Add `delta` to a little-endian u32 stored at `buf[pos..pos+4]`.
pub fn shift_u32_at(buf: &mut [u8], pos: usize, delta: i64) -> Result<()> {
    let shifted = shifted_offset("offset", read_u32_at(buf, pos)?, delta)?;
    write_u32_at(buf, pos, shifted)
}

// Write fields into the first 128 bytes of `buf` (legacy header layout).
#[allow(clippy::too_many_arguments)]
pub fn write_legacy_header(
    buf: &mut [u8],
    version: u32,
    source_hash: [u8; 20],
    file_length: u32,
    global_code_index: u32,
    function_count: u32,
    string_kind_count: u32,
    identifier_count: u32,
    string_count: u32,
    overflow_string_count: u32,
    string_storage_size: u32,
    has_bigint: bool,
    big_int_count: u32,
    big_int_storage_size: u32,
    reg_exp_count: u32,
    reg_exp_storage_size: u32,
    array_buffer_size: u32,
    obj_key_buffer_size: u32,
    obj_value_buffer_size: u32,
    has_segment_id: bool,
    segment_id: u32,
    cjs_module_count: u32,
    has_function_source: bool,
    function_source_count: u32,
    debug_info_offset: u32,
    options: u8,
) -> Result<()> {
    if buf.len() < 128 {
        return Err(Error::Write("buffer too small for header".into()));
    }
    buf[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    buf[8..12].copy_from_slice(&version.to_le_bytes());
    buf[12..32].copy_from_slice(&source_hash);
    buf[32..36].copy_from_slice(&file_length.to_le_bytes());
    buf[36..40].copy_from_slice(&global_code_index.to_le_bytes());
    buf[40..44].copy_from_slice(&function_count.to_le_bytes());
    buf[44..48].copy_from_slice(&string_kind_count.to_le_bytes());
    buf[48..52].copy_from_slice(&identifier_count.to_le_bytes());
    buf[52..56].copy_from_slice(&string_count.to_le_bytes());
    buf[56..60].copy_from_slice(&overflow_string_count.to_le_bytes());
    buf[60..64].copy_from_slice(&string_storage_size.to_le_bytes());
    let mut pos = 64;
    if has_bigint {
        buf[pos..pos + 4].copy_from_slice(&big_int_count.to_le_bytes());
        pos += 4;
        buf[pos..pos + 4].copy_from_slice(&big_int_storage_size.to_le_bytes());
        pos += 4;
    }
    buf[pos..pos + 4].copy_from_slice(&reg_exp_count.to_le_bytes());
    pos += 4;
    buf[pos..pos + 4].copy_from_slice(&reg_exp_storage_size.to_le_bytes());
    pos += 4;
    buf[pos..pos + 4].copy_from_slice(&array_buffer_size.to_le_bytes());
    pos += 4;
    buf[pos..pos + 4].copy_from_slice(&obj_key_buffer_size.to_le_bytes());
    pos += 4;
    buf[pos..pos + 4].copy_from_slice(&obj_value_buffer_size.to_le_bytes());
    pos += 4;
    if has_segment_id {
        buf[pos..pos + 4].copy_from_slice(&segment_id.to_le_bytes());
        pos += 4;
    } else {
        // cjs_module_offset field on older versions
        buf[pos..pos + 4].copy_from_slice(&0u32.to_le_bytes());
        pos += 4;
    }
    buf[pos..pos + 4].copy_from_slice(&cjs_module_count.to_le_bytes());
    pos += 4;
    if has_function_source {
        buf[pos..pos + 4].copy_from_slice(&function_source_count.to_le_bytes());
        pos += 4;
    }
    buf[pos..pos + 4].copy_from_slice(&debug_info_offset.to_le_bytes());
    pos += 4;
    buf[pos] = options;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(offset: u32, size: u32, frame: u32) -> Result<[u8; 16]> {
        write_function_header_legacy_small(offset, 1, size, 3, 0, frame, 0, 0, 0, 2)
    }

    #[test]
    fn legacy_header_rejects_values_wider_than_their_bitfield() {
        assert!(legacy((1 << 25) - 1, (1 << 15) - 1, 127).is_ok());
        for bad in [
            legacy(1 << 25, 4, 2),
            legacy(128, 1 << 15, 2),
            legacy(128, 4, 128),
        ] {
            assert!(matches!(bad, Err(Error::Write(_))), "{bad:?}");
        }
    }

    #[test]
    fn shifting_an_offset_out_of_its_bitfield_is_an_error() {
        let near_limit: u32 = (1 << 25) - 8;
        let mut slot = legacy(near_limit, 4, 2).unwrap();
        let before = slot;
        assert!(shift_legacy_small_header_offsets(&mut slot, 8).is_err());
        assert!(shift_legacy_small_header_offsets(&mut slot, -(1 << 26)).is_err());
        assert_eq!(slot, before, "a refused shift must leave the header alone");
        shift_legacy_small_header_offsets(&mut slot, 4).unwrap();
        assert_eq!(slot, legacy(near_limit + 4, 4, 2).unwrap());

        let mut modern = [0u8; 12];
        modern[..4].copy_from_slice(&near_limit.to_le_bytes());
        assert!(shift_modern_small_header_offset(&mut modern, 8).is_err());
    }

    #[test]
    fn u32_helpers_report_out_of_range_positions() {
        let mut buf = [0u8; 6];
        assert!(read_u32_at(&buf, 3).is_err());
        assert!(write_u32_at(&mut buf, usize::MAX, 1).is_err());
        assert!(shift_u32_at(&mut buf, 0, -1).is_err());
        shift_u32_at(&mut buf, 2, 7).unwrap();
        assert_eq!(read_u32_at(&buf, 2).unwrap(), 7);
    }
}
