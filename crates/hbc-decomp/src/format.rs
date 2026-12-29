// Function-header flag bits (the `flags: u8` field of both Legacy and Modern
// function headers). These mirror the `FunctionHeaderFlag` enum in Hermes'
// `BytecodeFileFormat.h`.
//
// Bit layout (within the flags byte, matching upstream Hermes FunctionHeaderFlag):
//   bits 0..1 (0x03): prohibitInvoke (0 = ProhibitCall, 1 = ProhibitConstruct, 2 = ProhibitNone)
//   bit 2 (0x04): strict mode
//   bit 3 (0x08): hasExceptionHandler, info section carries an exception table
//   bit 4 (0x10): hasDebugInfo
//   bit 5 (0x20): overflowed, the header is a "large"/overflowed header stored
//                 out-of-line; the inline fields encode the offset to it.

pub const FLAG_PROHIBIT_INVOKE_MASK: u8 = 0x03;
// ProhibitConstruct value within bits 0..1 (cannot be used with `new`, e.g. arrows/methods).
pub const FLAG_PROHIBIT_CONSTRUCT: u8 = 0x01;
// Strict-mode flag (bit 2).
pub const FLAG_STRICT: u8 = 0x04;
// hasExceptionHandler flag (bit 3): the function's info section has an
// exception handler table.
pub const FLAG_HAS_EXCEPTION_HANDLER: u8 = 0x08;
// hasDebugInfo flag (bit 4).
pub const FLAG_HAS_DEBUG_INFO: u8 = 0x10;
// Overflowed flag (bit 5): the function header is a large/overflowed header
// stored out-of-line.
pub const FLAG_OVERFLOWED: u8 = 0x20;

// First version whose function headers dropped the `NumCacheNewObject` field:
// the large header is one byte shorter (36 bytes) and the freed bit of the small
// header widens `WriteCacheSize` from 6 to 7 bits.
pub const FIRST_VERSION_WITH_SHORT_LARGE_HEADER: u32 = 99;

// First version in which every serialized literal tagged `6 << 4` is `undefined`.
// HBC 98 exists with both meanings; see `file::buffer`.
pub const FIRST_VERSION_WITH_UNDEFINED_TAG: u32 = 99;

// Most parameters a function is treated as having.
//
// `param_count` is a free 32-bit field of the large header that the VM never
// checks, so a file that runs normally can claim billions of parameters. Real
// functions stay far below this.
pub const MAX_PARAM_COUNT: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderLayout {
    Legacy,
    Modern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionHeaderLayout {
    Legacy16,
    Modern12,
}

#[derive(Debug, Clone)]
pub struct BytecodeHeader {
    pub magic: u64,
    pub version: u32,
    pub source_hash: [u8; 20],
    pub file_length: u32,
    pub global_code_index: u32,
    pub function_count: u32,
    pub string_kind_count: u32,
    pub identifier_count: u32,
    pub string_count: u32,
    pub overflow_string_count: u32,
    pub string_storage_size: u32,
    pub big_int_count: Option<u32>,
    pub big_int_storage_size: Option<u32>,
    pub reg_exp_count: u32,
    pub reg_exp_storage_size: u32,
    pub literal_value_buffer_size: Option<u32>,
    pub array_buffer_size: Option<u32>,
    pub obj_key_buffer_size: u32,
    pub obj_value_buffer_size: Option<u32>,
    pub obj_shape_table_count: Option<u32>,
    pub num_string_switch_imms: Option<u32>,
    pub segment_id: Option<u32>,
    pub cjs_module_offset: Option<u32>,
    pub cjs_module_count: u32,
    pub function_source_count: Option<u32>,
    pub debug_info_offset: u32,
    pub options: u8,
    pub layout: HeaderLayout,
    pub function_header_layout: FunctionHeaderLayout,
}

#[derive(Debug, Clone)]
pub struct LegacyFunctionHeader {
    pub function_id: u32,
    pub offset: u32,
    pub param_count: u32,
    pub bytecode_size_in_bytes: u32,
    pub function_name: u32,
    pub info_offset: u32,
    pub frame_size: u32,
    pub environment_size: u32,
    pub highest_read_cache_index: u32,
    pub highest_write_cache_index: u32,
    pub flags: u8,
}

#[derive(Debug, Clone)]
pub struct ModernFunctionHeader {
    pub function_id: u32,
    pub offset: u32,
    pub param_count: u32,
    pub loop_depth: u32,
    pub bytecode_size_in_bytes: u32,
    pub function_name: u32,
    pub number_reg_count: u32,
    pub non_ptr_reg_count: u32,
    pub frame_size: u32,
    pub read_cache_size: u8,
    pub write_cache_size: u8,
    pub num_cache_new_object: u8,
    pub private_name_cache_size: u8,
    pub flags: u8,
    // Offset of the function's FunctionInfo (exception handler table + debug
    // info), which immediately follows the large/overflow header. 0 when the
    // function is not overflowed (a small 12-byte header carries no info section,
    // so it can have no exception handlers). See parse_large_header_modern.
    pub info_offset: u32,
}

#[derive(Debug, Clone)]
pub enum FunctionHeader {
    Legacy(LegacyFunctionHeader),
    Modern(ModernFunctionHeader),
}

impl FunctionHeader {
    pub fn function_id(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.function_id,
            FunctionHeader::Modern(header) => header.function_id,
        }
    }

    pub fn offset(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.offset,
            FunctionHeader::Modern(header) => header.offset,
        }
    }

    pub fn bytecode_size_in_bytes(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.bytecode_size_in_bytes,
            FunctionHeader::Modern(header) => header.bytecode_size_in_bytes,
        }
    }

    pub fn function_name(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.function_name,
            FunctionHeader::Modern(header) => header.function_name,
        }
    }

    pub fn frame_size(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.frame_size,
            FunctionHeader::Modern(header) => header.frame_size,
        }
    }

    // Declared parameters, `this` included, limited to `MAX_PARAM_COUNT` so that
    // callers can size buffers and signatures from it.
    pub fn param_count(&self) -> u32 {
        self.raw_param_count().min(MAX_PARAM_COUNT)
    }

    // The field exactly as stored in the file.
    pub fn raw_param_count(&self) -> u32 {
        match self {
            FunctionHeader::Legacy(header) => header.param_count,
            FunctionHeader::Modern(header) => header.param_count,
        }
    }

    pub fn flags(&self) -> u8 {
        match self {
            FunctionHeader::Legacy(header) => header.flags,
            FunctionHeader::Modern(header) => header.flags,
        }
    }

    pub fn is_overflowed(&self) -> bool {
        self.flags() & FLAG_OVERFLOWED != 0
    }

    // Check if the function prohibits construction (cannot be used with `new`).
    // This is a strong indicator of arrow functions and methods.
    pub fn prohibit_construct(&self) -> bool {
        (self.flags() & FLAG_PROHIBIT_INVOKE_MASK) == FLAG_PROHIBIT_CONSTRUCT
    }

    // Check if the function is in strict mode.
    pub fn is_strict(&self) -> bool {
        self.flags() & FLAG_STRICT != 0
    }

    // Heuristic: a function is likely an arrow function if it prohibits construction.
    // Arrow functions in JS cannot be used as constructors.
    pub fn is_likely_arrow(&self) -> bool {
        self.prohibit_construct()
    }

    // Get the environment size (closure slots) - only available in Legacy headers.
    pub fn environment_size(&self) -> Option<u32> {
        match self {
            FunctionHeader::Legacy(header) => Some(header.environment_size),
            FunctionHeader::Modern(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(param_count: u32) -> FunctionHeader {
        FunctionHeader::Modern(ModernFunctionHeader {
            function_id: 0,
            offset: 0,
            param_count,
            loop_depth: 0,
            bytecode_size_in_bytes: 0,
            function_name: 0,
            number_reg_count: 0,
            non_ptr_reg_count: 0,
            frame_size: 0,
            read_cache_size: 0,
            write_cache_size: 0,
            num_cache_new_object: 0,
            private_name_cache_size: 0,
            flags: 0,
            info_offset: 0,
        })
    }

    #[test]
    fn param_count_is_bounded_and_the_stored_value_kept() {
        assert_eq!(header(3).param_count(), 3);
        assert_eq!(header(0x7f00_0001).param_count(), MAX_PARAM_COUNT);
        assert_eq!(header(0x7f00_0001).raw_param_count(), 0x7f00_0001);
    }
}
