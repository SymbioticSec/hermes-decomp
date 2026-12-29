use super::budget::DecodeBudget;
use crate::error::{Error, Result};
use crate::file::structure::{BytecodeFile, LiteralValue, ShapeTableEntry};
use crate::format::FIRST_VERSION_WITH_UNDEFINED_TAG;
use crate::io::ByteReader;

// Decoded size one literal series may reach. The element count comes from an
// instruction operand and a two-byte tag can stand for 4095 values, so a series
// is not bounded by the bytes it is stored in.
const MAX_SERIES_BYTES: usize = 32 * 1024 * 1024;
// Elements to reserve up front; the vector grows normally past this.
const MAX_SERIES_PREALLOC: usize = 65_536;

// Tag bits (4..=6) of a serialized literal run.
const TAG_BITS_MASK: u8 = 0x70;
const TAG_SHORT_STRING: u8 = 0x50;
// `ByteStringTag` until Hermes replaced it with `UndefinedTag`; see `TagSix`.
const TAG_SIX: u8 = 0x60;

// The one HBC version that shipped with both meanings of tag 6.
const AMBIGUOUS_TAG_SIX_VERSION: u32 = 98;
// How much of the key buffer to look at when deciding what tag 6 means. Real
// files answer on their first shape.
const MAX_PROBED_SHAPES: usize = 256;
const MAX_PROBED_PROPS: u32 = 64;

#[derive(Debug, Clone, Copy)]
enum DataBufferTag {
    Null,
    True,
    False,
    Number,
    LongString,
    ShortString,
    ByteString,
    Integer,
    Undefined,
}

// What tag 6 stands for in a file.
//
// Hermes replaced `ByteStringTag` (one-byte string ids) with `UndefinedTag` (no
// payload) without changing the bytecode version, so both kinds of HBC 98 exist:
// early builds use the former, the npm compilers (250829098.*) the latter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagSix {
    ByteString,
    Undefined,
}

pub fn read_buffer_series(
    file: &BytecodeFile,
    buffer: &[u8],
    offset: u32,
    count: u32,
) -> Result<Vec<LiteralValue>> {
    let mut budget = DecodeBudget::with_limit(MAX_SERIES_BYTES);
    read_series_with_budget(file, buffer, offset, count, &mut budget)
}

fn read_series_with_budget(
    file: &BytecodeFile,
    buffer: &[u8],
    offset: u32,
    count: u32,
    budget: &mut DecodeBudget,
) -> Result<Vec<LiteralValue>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    if offset as usize >= buffer.len() {
        return Err(Error::Parse(format!(
            "buffer offset out of range: {} >= {}",
            offset,
            buffer.len()
        )));
    }

    let mut reader = ByteReader::new(&buffer[offset as usize..]);
    let mut values = Vec::with_capacity(
        reader
            .capacity_hint(count as usize)
            .min(MAX_SERIES_PREALLOC),
    );
    // Decided on the first tag 6 of the series: most literals have none.
    let mut tag_six = None;

    while values.len() < count as usize {
        let (tag_bits, length) = read_tag(&mut reader)?;
        // Hermes never emits length-0 sequences, but a corrupt/misaligned stream
        // can produce them. Skip empty tags rather than aborting the whole series
        // so a single bad tag doesn't wipe the rest of a large literal.
        if length == 0 {
            continue;
        }
        let tag = match tag_bits {
            0x00 => DataBufferTag::Null,
            0x10 => DataBufferTag::True,
            0x20 => DataBufferTag::False,
            0x30 => DataBufferTag::Number,
            0x40 => DataBufferTag::LongString,
            TAG_SHORT_STRING => DataBufferTag::ShortString,
            TAG_SIX => match *tag_six.get_or_insert_with(|| tag_six_meaning(file)) {
                TagSix::ByteString => DataBufferTag::ByteString,
                TagSix::Undefined => DataBufferTag::Undefined,
            },
            _ => DataBufferTag::Integer,
        };
        for _ in 0..length {
            let value = read_buffer_value(file, tag, &mut reader)?;
            let text_len = match &value {
                LiteralValue::String(s) => s.len(),
                _ => 0,
            };
            budget.charge(
                "a literal buffer",
                text_len.saturating_add(std::mem::size_of::<LiteralValue>()),
            )?;
            values.push(value);
            if values.len() == count as usize {
                break;
            }
        }
    }

    Ok(values)
}

// The tag bits and element count that open a run.
fn read_tag(reader: &mut ByteReader<'_>) -> Result<(u8, u32)> {
    let key_tag = reader.read_u8()?;
    let length = if (key_tag & 0x80) != 0 {
        let next = reader.read_u8()? as u32;
        ((key_tag & 0x0f) as u32) << 8 | next
    } else {
        (key_tag & 0x0f) as u32
    };
    Ok((key_tag & TAG_BITS_MASK, length))
}

fn tag_six_meaning(file: &BytecodeFile) -> TagSix {
    let version = file.header.version;
    if version >= FIRST_VERSION_WITH_UNDEFINED_TAG {
        return TagSix::Undefined;
    }
    if version < AMBIGUOUS_TAG_SIX_VERSION {
        return TagSix::ByteString;
    }
    // A value run alone cannot settle it, but object keys can: they start at
    // offsets the shape table gives, and a key is never `undefined`. With no
    // evidence either way, assume the released compilers.
    file.obj_shape_table
        .iter()
        .take(MAX_PROBED_SHAPES)
        .find_map(|shape| tag_six_from_keys(&file.obj_key_buffer, shape))
        .unwrap_or(TagSix::Undefined)
}

// What the keys of one shape say about tag 6, if anything:
//   * a key run tagged 6 can only be byte strings;
//   * a string id below 256 in a *short* run means there is no byte-string tag,
//     because the serializer always picks the narrowest one it has.
fn tag_six_from_keys(keys: &[u8], shape: &ShapeTableEntry) -> Option<TagSix> {
    let mut reader = ByteReader::new(keys.get(shape.key_buffer_offset as usize..)?);
    let wanted = shape.num_props.min(MAX_PROBED_PROPS);
    let mut seen = 0u32;
    while seen < wanted {
        let (tag_bits, length) = read_tag(&mut reader).ok()?;
        match tag_bits {
            TAG_SIX if length > 0 => return Some(TagSix::ByteString),
            TAG_SHORT_STRING => {
                for _ in 0..length.min(wanted - seen) {
                    if reader.read_u16().ok()? <= u8::MAX as u16 {
                        return Some(TagSix::Undefined);
                    }
                }
            }
            0x30 => {
                reader.read_bytes(length as usize * 8).ok()?;
            }
            0x40 | 0x70 => {
                reader.read_bytes(length as usize * 4).ok()?;
            }
            _ => {}
        }
        seen = seen.saturating_add(length);
    }
    None
}

fn string_literal(file: &BytecodeFile, id: u32) -> LiteralValue {
    LiteralValue::String(
        file.string_at(id)
            .map(|entry| entry.value.clone())
            .unwrap_or_else(|| format!("<string:{id}>")),
    )
}

fn read_buffer_value(
    file: &BytecodeFile,
    tag: DataBufferTag,
    reader: &mut ByteReader<'_>,
) -> Result<LiteralValue> {
    Ok(match tag {
        DataBufferTag::Null => LiteralValue::Null,
        DataBufferTag::True => LiteralValue::Bool(true),
        DataBufferTag::False => LiteralValue::Bool(false),
        DataBufferTag::Number => LiteralValue::Number(reader.read_f64()?),
        DataBufferTag::Integer => LiteralValue::Integer(reader.read_i32()?),
        DataBufferTag::ShortString => string_literal(file, reader.read_u16()? as u32),
        DataBufferTag::LongString => string_literal(file, reader.read_u32()?),
        DataBufferTag::ByteString => string_literal(file, reader.read_u8()? as u32),
        DataBufferTag::Undefined => LiteralValue::Undefined,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::StringTableEntry;

    // `{a: 1, b: undefined, c: "x", d: 7}` compiled by hermesc 250829098.0.19.
    const UNDEFINED_LITERAL_V98: &[u8] = include_bytes!("testdata/undefined_literal_v98.bin");

    fn npm_v98() -> BytecodeFile {
        BytecodeFile::parse_auto(UNDEFINED_LITERAL_V98).expect("fixture parses")
    }

    fn show(values: &[LiteralValue]) -> Vec<String> {
        values
            .iter()
            .map(|v| match v {
                LiteralValue::Null => "null".to_string(),
                LiteralValue::Bool(b) => b.to_string(),
                LiteralValue::Number(n) => n.to_string(),
                LiteralValue::Integer(i) => i.to_string(),
                LiteralValue::String(s) => format!("{s:?}"),
                LiteralValue::Undefined => "undefined".to_string(),
            })
            .collect()
    }

    // The same file as an early v98 compiler would have written it: every string
    // id fits a byte, so keys and values use the byte-string tag.
    fn early_v98() -> BytecodeFile {
        let mut file = npm_v98();
        file.strings = ["a", "b", "x"]
            .iter()
            .map(|s| StringTableEntry {
                value: s.to_string(),
                is_utf16: false,
                is_identifier: true,
            })
            .collect();
        file.obj_key_buffer = vec![0x62, 0, 1];
        file.obj_shape_table = vec![ShapeTableEntry {
            key_buffer_offset: 0,
            num_props: 2,
        }];
        file.literal_value_buffer = vec![0x71, 7, 0, 0, 0, 0x61, 2];
        file
    }

    #[test]
    fn npm_v98_tag_six_is_undefined() {
        let file = npm_v98();
        assert_eq!(file.header.version, 98);
        let shape = file.shape_at(0).expect("one shape");
        let keys = file
            .read_key_buffer_series(shape.key_buffer_offset, shape.num_props)
            .unwrap();
        assert_eq!(show(&keys), ["\"a\"", "\"b\"", "\"c\"", "\"d\""]);
        let values = file.read_value_buffer_series(0, shape.num_props).unwrap();
        assert_eq!(show(&values), ["1", "undefined", "\"x\"", "7"]);
    }

    #[test]
    fn early_v98_tag_six_is_a_byte_string() {
        let file = early_v98();
        assert_eq!(
            show(&file.read_key_buffer_series(0, 2).unwrap()),
            ["\"a\"", "\"b\""]
        );
        assert_eq!(
            show(&file.read_value_buffer_series(0, 2).unwrap()),
            ["7", "\"x\""]
        );
    }

    #[test]
    fn tag_six_follows_the_version_outside_v98() {
        let mut file = early_v98();
        file.header.version = 96;
        assert_eq!(tag_six_meaning(&file), TagSix::ByteString);
        file.header.version = 99;
        assert_eq!(tag_six_meaning(&file), TagSix::Undefined);
        // No object literal to learn from: the released compilers' meaning.
        file.header.version = 98;
        file.obj_shape_table.clear();
        assert_eq!(tag_six_meaning(&file), TagSix::Undefined);
    }

    #[test]
    fn a_misplaced_shape_is_not_evidence() {
        let shape = ShapeTableEntry {
            key_buffer_offset: 100,
            num_props: u32::MAX,
        };
        assert_eq!(tag_six_from_keys(&[0x62, 0, 1], &shape), None);
    }

    #[test]
    fn a_series_that_expands_past_its_budget_is_refused() {
        let file = npm_v98();
        // Two bytes per run of 4095 nulls.
        let buffer = [0x8fu8, 0xff].repeat(64);
        let mut budget = DecodeBudget::with_limit(64 * 1024);
        let result = read_series_with_budget(&file, &buffer, 0, u32::MAX, &mut budget);
        assert!(matches!(result, Err(Error::Parse(_))));
        // The public entry point applies its own limit and still reads this one.
        assert_eq!(
            read_buffer_series(&file, &buffer, 0, 64 * 4095)
                .unwrap()
                .len(),
            64 * 4095
        );
    }
}
