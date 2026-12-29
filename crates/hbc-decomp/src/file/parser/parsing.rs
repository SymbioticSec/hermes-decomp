use crate::debug::DebugInfo;
use crate::error::{Error, Result};
use crate::file::structure::{ShapeTableEntry, StringKindEntry, TableEntry};
use crate::file::{BytecodeFile, ExceptionHandler, SectionInfo};
use crate::format::{
    BytecodeHeader, FunctionHeader, FunctionHeaderLayout, HeaderLayout, FLAG_HAS_EXCEPTION_HANDLER,
};
use crate::io::ByteReader;
use std::collections::BTreeMap;

use super::budget::DecodeBudget;
use super::function::*;
use super::header::*;
use super::table::*;

// --- Helper types ---

// Shared tables parsed before the layout-specific sections.
struct CommonTables {
    function_headers: Vec<FunctionHeader>,
    string_kinds: Vec<StringKindEntry>,
    identifier_hashes: Vec<u32>,
    small_string_table: Vec<u32>,
    overflow_string_table: Vec<(u32, u32)>,
    string_storage: Vec<u8>,
}

// Layout-specific buffer data.
struct LayoutBuffers {
    big_int_table: Vec<TableEntry>,
    big_int_storage: Vec<u8>,
    array_buffer: Vec<u8>,
    literal_value_buffer: Vec<u8>,
    obj_key_buffer: Vec<u8>,
    obj_value_buffer: Vec<u8>,
    obj_shape_table: Vec<ShapeTableEntry>,
}

// --- Helper function ---

// Parse a section: record its start position, call the parser, align to 4 bytes,
// and push a SectionInfo entry. Returns the parser's result.
fn track_section<T>(
    reader: &mut ByteReader<'_>,
    sections: &mut Vec<SectionInfo>,
    name: &'static str,
    entries: Option<u32>,
    parse: impl FnOnce(&mut ByteReader<'_>) -> Result<T>,
) -> Result<T> {
    let sec_start = reader.position() as u32;
    let result = parse(reader)?;
    reader.align(4)?;
    sections.push(SectionInfo {
        name,
        offset: sec_start,
        size: (reader.position() as u32).saturating_sub(sec_start),
        entries,
    });
    Ok(result)
}

// --- Entry points ---

pub fn parse_auto(bytes: &[u8]) -> Result<BytecodeFile> {
    let version = peek_version(bytes)?;
    let legacy = (HeaderLayout::Legacy, FunctionHeaderLayout::Legacy16);
    let modern = (HeaderLayout::Modern, FunctionHeaderLayout::Modern12);
    let (expected, other) = if version >= MODERN_FUNCTION_HEADER_MIN_VERSION {
        (modern, legacy)
    } else {
        (legacy, modern)
    };

    // The other layout is only tried when the one the version calls for fails, so
    // two decoded copies of the file are never held at once.
    parse_with_layout(bytes, expected.0, expected.1).or_else(|err| {
        parse_with_layout(bytes, other.0, other.1).map_err(|_| {
            Error::Parse(format!(
                "failed to parse bytecode file using known layouts: {err}"
            ))
        })
    })
}

pub fn parse_with_layout(
    bytes: &[u8],
    layout: HeaderLayout,
    function_layout: FunctionHeaderLayout,
) -> Result<BytecodeFile> {
    if bytes.len() < HEADER_SIZE {
        return Err(Error::Parse("file too small for header".to_string()));
    }
    let mut reader = ByteReader::new(bytes);
    let header_start = reader.position();
    let mut sections = Vec::new();

    // Validate magic and parse header
    let magic = reader.read_u64()?;
    if magic != MAGIC {
        return Err(Error::Parse(format!(
            "invalid magic header: expected {MAGIC:#x} got {magic:#x}"
        )));
    }
    let version = reader.read_u32()?;
    let source_hash = {
        let hash_bytes = reader.read_bytes(20)?;
        let mut hash = [0u8; 20];
        hash.copy_from_slice(hash_bytes);
        hash
    };

    let mut header = match layout {
        HeaderLayout::Legacy => parse_legacy_header(&mut reader, version, magic, source_hash)?,
        HeaderLayout::Modern => parse_modern_header(&mut reader, version, magic, source_hash)?,
    };
    header.function_header_layout = function_layout;

    sections.push(SectionInfo {
        name: "header",
        offset: header_start as u32,
        size: HEADER_SIZE as u32,
        entries: None,
    });

    reader.seek(header_start + HEADER_SIZE)?;
    reader.align(4)?;

    // Parse common sections (shared by both layouts)
    let tables = parse_common_tables(&mut reader, &header, &mut sections)?;

    // Parse layout-specific buffers
    let buffers = match &header.layout {
        HeaderLayout::Legacy => parse_legacy_buffers(&mut reader, &header, &mut sections)?,
        HeaderLayout::Modern => parse_modern_buffers(&mut reader, &header, &mut sections)?,
    };

    // Parse trailing sections and build final result
    parse_trailing_and_build(bytes, &mut reader, sections, header, tables, buffers)
}

// Parse sections shared by both Legacy and Modern layouts:
// function headers, string kinds, identifier hashes, string tables, and string storage.
fn parse_common_tables(
    reader: &mut ByteReader<'_>,
    header: &BytecodeHeader,
    sections: &mut Vec<SectionInfo>,
) -> Result<CommonTables> {
    let function_headers = track_section(
        reader,
        sections,
        "function_headers",
        Some(header.function_count),
        |r| parse_function_headers(r, header),
    )?;

    let string_kinds = track_section(
        reader,
        sections,
        "string_kinds",
        Some(header.string_kind_count),
        |r| parse_string_kinds(r, header.string_kind_count),
    )?;

    let identifier_hashes = track_section(
        reader,
        sections,
        "identifier_hashes",
        Some(header.identifier_count),
        |r| parse_u32_vec(r, header.identifier_count),
    )?;

    let small_string_table = track_section(
        reader,
        sections,
        "small_string_table",
        Some(header.string_count),
        |r| parse_u32_vec(r, header.string_count),
    )?;

    let overflow_string_table = track_section(
        reader,
        sections,
        "overflow_string_table",
        Some(header.overflow_string_count),
        |r| parse_overflow_string_table(r, header.overflow_string_count),
    )?;

    let string_storage = track_section(reader, sections, "string_storage", None, |r| {
        Ok(r.read_bytes(header.string_storage_size as usize)?.to_vec())
    })?;

    Ok(CommonTables {
        function_headers,
        string_kinds,
        identifier_hashes,
        small_string_table,
        overflow_string_table,
        string_storage,
    })
}

// Parse Legacy-specific buffer sections.
//
// Section order MUST match Hermes `visitBytecodeSegmentsInOrder`
// (BytecodeFileFormat.h): after string storage comes
//   arrayBuffer → objKeyBuffer → objValueBuffer → bigIntTable → bigIntStorage
//   → regExp… (regexp is parsed in parse_trailing_and_build).
// Parsing BigInt *before* the array buffer shifts every subsequent section and
// produces garbage string IDs (`<string:N>` placeholders) for array/object
// literals, the root cause of ~93k unresolved-string-id hits on an HBC96 reference bundle.
fn parse_legacy_buffers(
    reader: &mut ByteReader<'_>,
    header: &BytecodeHeader,
    sections: &mut Vec<SectionInfo>,
) -> Result<LayoutBuffers> {
    let array_buffer = if let Some(size) = header.array_buffer_size {
        track_section(reader, sections, "array_buffer", None, |r| {
            Ok(r.read_bytes(size as usize)?.to_vec())
        })?
    } else {
        Vec::new()
    };

    let obj_key_buffer = track_section(reader, sections, "obj_key_buffer", None, |r| {
        Ok(r.read_bytes(header.obj_key_buffer_size as usize)?.to_vec())
    })?;

    let obj_value_buffer = if let Some(size) = header.obj_value_buffer_size {
        track_section(reader, sections, "obj_value_buffer", None, |r| {
            Ok(r.read_bytes(size as usize)?.to_vec())
        })?
    } else {
        Vec::new()
    };

    // BigInt sections follow object value buffer (Hermes order), not precede it.
    let mut big_int_table = Vec::new();
    let mut big_int_storage = Vec::new();
    if let (Some(count), Some(size)) = (header.big_int_count, header.big_int_storage_size) {
        big_int_table = track_section(reader, sections, "bigint_table", Some(count), |r| {
            parse_table_entries(r, count)
        })?;
        big_int_storage = track_section(reader, sections, "bigint_storage", None, |r| {
            Ok(r.read_bytes(size as usize)?.to_vec())
        })?;
    }

    Ok(LayoutBuffers {
        big_int_table,
        big_int_storage,
        array_buffer,
        literal_value_buffer: Vec::new(),
        obj_key_buffer,
        obj_value_buffer,
        obj_shape_table: Vec::new(),
    })
}

// Parse Modern-specific buffer sections.
fn parse_modern_buffers(
    reader: &mut ByteReader<'_>,
    header: &BytecodeHeader,
    sections: &mut Vec<SectionInfo>,
) -> Result<LayoutBuffers> {
    let literal_value_buffer = if let Some(size) = header.literal_value_buffer_size {
        track_section(reader, sections, "literal_value_buffer", None, |r| {
            Ok(r.read_bytes(size as usize)?.to_vec())
        })?
    } else {
        Vec::new()
    };

    let obj_key_buffer = track_section(reader, sections, "obj_key_buffer", None, |r| {
        Ok(r.read_bytes(header.obj_key_buffer_size as usize)?.to_vec())
    })?;

    let obj_shape_table = if let Some(count) = header.obj_shape_table_count {
        track_section(reader, sections, "obj_shape_table", Some(count), |r| {
            parse_shape_table(r, count)
        })?
    } else {
        Vec::new()
    };

    let mut big_int_table = Vec::new();
    let mut big_int_storage = Vec::new();
    if let (Some(count), Some(size)) = (header.big_int_count, header.big_int_storage_size) {
        big_int_table = track_section(reader, sections, "bigint_table", Some(count), |r| {
            parse_table_entries(r, count)
        })?;
        big_int_storage = track_section(reader, sections, "bigint_storage", None, |r| {
            Ok(r.read_bytes(size as usize)?.to_vec())
        })?;
    }

    Ok(LayoutBuffers {
        big_int_table,
        big_int_storage,
        array_buffer: Vec::new(),
        literal_value_buffer,
        obj_key_buffer,
        obj_value_buffer: Vec::new(),
        obj_shape_table,
    })
}

// Parse trailing sections shared by both layouts (regexp, CJS modules, function source,
// instructions) and construct the final BytecodeFile.
fn parse_trailing_and_build(
    bytes: &[u8],
    reader: &mut ByteReader<'_>,
    mut sections: Vec<SectionInfo>,
    header: BytecodeHeader,
    tables: CommonTables,
    buffers: LayoutBuffers,
) -> Result<BytecodeFile> {
    let reg_exp_table = track_section(
        reader,
        &mut sections,
        "regexp_table",
        Some(header.reg_exp_count),
        |r| parse_table_entries(r, header.reg_exp_count),
    )?;

    let reg_exp_storage = track_section(reader, &mut sections, "regexp_storage", None, |r| {
        Ok(r.read_bytes(header.reg_exp_storage_size as usize)?.to_vec())
    })?;

    let cjs_module_table = track_section(
        reader,
        &mut sections,
        "cjs_module_table",
        Some(header.cjs_module_count),
        |r| parse_pair_table(r, header.cjs_module_count),
    )?;

    let mut function_source_table = Vec::new();
    if let Some(count) = header.function_source_count {
        function_source_table = track_section(
            reader,
            &mut sections,
            "function_source_table",
            Some(count),
            |r| parse_pair_table(r, count),
        )?;
    }

    let instruction_offset = reader.position() as u32;
    let instructions = bytes[instruction_offset as usize..].to_vec();

    sections.push(SectionInfo {
        name: "bytecode",
        offset: instruction_offset,
        size: (bytes.len() as u32).saturating_sub(instruction_offset),
        entries: None,
    });

    // One budget for everything whose decoded size the file length does not bound.
    let mut budget = DecodeBudget::for_input_len(bytes.len());
    charge_parameters(&tables.function_headers, &mut budget)?;
    charge_table_entries(
        &buffers.big_int_table,
        buffers.big_int_storage.len(),
        "the bigint table",
        &mut budget,
    )?;
    charge_table_entries(
        &reg_exp_table,
        reg_exp_storage.len(),
        "the regexp table",
        &mut budget,
    )?;

    let strings = decode_string_table_with_budget(
        header.string_count,
        &tables.string_kinds,
        &tables.small_string_table,
        &tables.overflow_string_table,
        &tables.string_storage,
        &mut budget,
    )?;

    let debug_info =
        DebugInfo::parse_for_version(bytes, header.debug_info_offset, header.version).ok();
    let exception_handlers =
        parse_exception_handlers(bytes, &tables.function_headers, &mut budget)?;

    Ok(BytecodeFile {
        header,
        function_headers: tables.function_headers,
        string_kinds: tables.string_kinds,
        identifier_hashes: tables.identifier_hashes,
        strings,
        big_int_table: buffers.big_int_table,
        big_int_storage: buffers.big_int_storage,
        reg_exp_table,
        reg_exp_storage,
        array_buffer: buffers.array_buffer,
        literal_value_buffer: buffers.literal_value_buffer,
        obj_key_buffer: buffers.obj_key_buffer,
        obj_value_buffer: buffers.obj_value_buffer,
        obj_shape_table: buffers.obj_shape_table,
        cjs_module_table,
        function_source_table,
        instruction_offset,
        instructions,
        debug_info,
        exception_handlers,
        sections,
        raw_bytes: Some(bytes.to_vec()),
    })
}

// What one parameter costs downstream: a name in the signature.
const PARAMETER_COST: usize = 32;

// Charge the parameters of all functions. Each function is limited to
// `MAX_PARAM_COUNT`, but thousands of 12-byte headers can share one large header
// that claims that many.
fn charge_parameters(functions: &[FunctionHeader], budget: &mut DecodeBudget) -> Result<()> {
    for function in functions {
        budget.charge(
            "function parameters",
            function.param_count() as usize * PARAMETER_COST,
        )?;
    }
    Ok(())
}

// Bytes of one stored handler: start, end, target.
const EXCEPTION_HANDLER_SIZE: usize = 12;

// Handlers read for one function. A generated function can hold thousands; this
// only stops a count that no compiler would write.
const MAX_EXCEPTION_HANDLERS: usize = 65_536;

// Parse exception handler tables for all functions from the raw bytecode bytes.
// Uses the header's `info_offset` and `hasExceptionHandler` flag (bit 3).
fn parse_exception_handlers(
    bytes: &[u8],
    function_headers: &[FunctionHeader],
    budget: &mut DecodeBudget,
) -> Result<BTreeMap<u32, Vec<ExceptionHandler>>> {
    let mut result = BTreeMap::new();

    for fh in function_headers {
        let (info_offset, flags, func_id) = match fh {
            FunctionHeader::Legacy(h) => (h.info_offset as usize, h.flags, h.function_id),
            // HBC >=97: the FunctionInfo (exception table) follows the large
            // header; parse_large_header_modern records its 4-byte-aligned offset.
            FunctionHeader::Modern(h) => (h.info_offset as usize, h.flags, h.function_id),
        };

        // hasExceptionHandler = bit 3
        if flags & FLAG_HAS_EXCEPTION_HANDLER == 0 || info_offset == 0 {
            continue;
        }

        // Align to 4 bytes
        let aligned = info_offset.saturating_add(3) & !3;
        let Some(info) = bytes.get(aligned..) else {
            continue;
        };
        let mut reader = ByteReader::new(info);
        let Ok(declared) = reader.read_u32() else {
            continue;
        };

        let count = (declared as usize)
            .min(reader.remaining() / EXCEPTION_HANDLER_SIZE)
            .min(MAX_EXCEPTION_HANDLERS);
        // Functions can point at the same table, so its size in the file does not
        // bound what is decoded from it.
        budget.charge("exception handlers", count * EXCEPTION_HANDLER_SIZE)?;

        let bytecode_size = fh.bytecode_size_in_bytes();
        let mut handlers = Vec::with_capacity(count);
        for _ in 0..count {
            let handler = ExceptionHandler {
                start: reader.read_u32()?,
                end: reader.read_u32()?,
                target: reader.read_u32()?,
            };
            // An empty or inverted range protects nothing, and a target outside
            // the function cannot be jumped to. Drop that entry, not the table.
            if handler.start < handler.end && handler.target < bytecode_size {
                handlers.push(handler);
            }
        }

        if handlers.len() < declared as usize {
            log::debug!(
                "[parser] function {func_id}: kept {} of {declared} exception handlers",
                handlers.len()
            );
        }
        if !handlers.is_empty() {
            result.insert(func_id, handlers);
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::LegacyFunctionHeader;

    const TABLE_OFFSET: u32 = 4;

    fn function(function_id: u32, bytecode_size_in_bytes: u32) -> FunctionHeader {
        FunctionHeader::Legacy(LegacyFunctionHeader {
            function_id,
            offset: 0,
            param_count: 1,
            bytecode_size_in_bytes,
            function_name: 0,
            info_offset: TABLE_OFFSET,
            frame_size: 0,
            environment_size: 0,
            highest_read_cache_index: 0,
            highest_write_cache_index: 0,
            flags: FLAG_HAS_EXCEPTION_HANDLER,
        })
    }

    // A handler table at `TABLE_OFFSET` that announces `declared` entries.
    fn table(declared: u32, entries: &[[u32; 3]]) -> Vec<u8> {
        let mut bytes = vec![0u8; TABLE_OFFSET as usize];
        bytes.extend_from_slice(&declared.to_le_bytes());
        for value in entries.iter().flatten() {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn starts(bytes: &[u8], bytecode_size: u32) -> Vec<u32> {
        let mut budget = DecodeBudget::for_input_len(bytes.len());
        parse_exception_handlers(bytes, &[function(0, bytecode_size)], &mut budget)
            .unwrap()
            .remove(&0)
            .unwrap_or_default()
            .iter()
            .map(|h| h.start)
            .collect()
    }

    #[test]
    fn a_function_can_have_more_than_a_thousand_handlers() {
        let entries: Vec<[u32; 3]> = (0..1001).map(|i| [i, i + 1, i + 1]).collect();
        assert_eq!(starts(&table(1001, &entries), 2000).len(), 1001);
    }

    #[test]
    fn a_malformed_handler_is_dropped_alone() {
        let bytes = table(
            5,
            &[
                [0, 10, 20],  // valid
                [30, 20, 40], // inverted
                [5, 5, 40],   // empty
                [1, 2, 100],  // target past the end
                [50, 60, 70], // valid
            ],
        );
        assert_eq!(starts(&bytes, 100), [0, 50]);
    }

    #[test]
    fn a_count_past_the_end_of_the_file_reads_what_is_there() {
        assert_eq!(starts(&table(u32::MAX, &[[0, 10, 20]]), 100), [0]);
        assert!(starts(&table(3, &[]), 100).is_empty());
    }

    #[test]
    fn functions_sharing_one_table_hit_the_budget() {
        let bytes = table(2, &[[0, 10, 20], [10, 20, 30]]);
        let functions: Vec<_> = (0..10).map(|id| function(id, 100)).collect();
        let parse = |limit| {
            parse_exception_handlers(&bytes, &functions, &mut DecodeBudget::with_limit(limit))
        };
        assert_eq!(parse(10 * 24).unwrap().len(), 10);
        assert!(matches!(parse(5 * 24), Err(Error::Parse(_))));
    }

    #[test]
    fn functions_claiming_many_parameters_hit_the_budget() {
        let mut huge = function(0, 0);
        if let FunctionHeader::Legacy(h) = &mut huge {
            h.param_count = u32::MAX;
        }
        // One such function is merely clamped.
        let one = DecodeBudget::for_input_len(0);
        charge_parameters(std::slice::from_ref(&huge), &mut one.clone()).unwrap();
        assert!(charge_parameters(&vec![huge; 1000], &mut one.clone()).is_err());
    }

    #[test]
    fn a_file_no_layout_accepts_reports_why() {
        let mut bytes = vec![0u8; HEADER_SIZE];
        bytes[..8].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[8..12].copy_from_slice(&96u32.to_le_bytes());
        // function_count, with no function headers behind it.
        bytes[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let message = parse_auto(&bytes).unwrap_err().to_string();
        assert!(message.contains("unexpected end of file"), "{message}");
    }
}
