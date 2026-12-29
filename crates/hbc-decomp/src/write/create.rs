// Create a minimal valid `.hbc` from scratch.

use crate::error::{Error, Result};
use crate::file::Instruction;
use crate::opcode::{BytecodeFormat, Operand, OperandType, OperandValue};

use super::encode::encode_function_body;
use super::serialize::{build_minimal_legacy, build_minimal_modern, check_supported_version};

#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub version: u32,
    /// Optional pre-encoded global body. If empty, a trivial
    /// `LoadConstUndefined; Ret` is built for the version.
    pub global_body: Vec<u8>,
    pub strings: Vec<String>,
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            version: 96,
            global_body: Vec::new(),
            strings: vec!["global".into()],
        }
    }
}

// Build a minimal loadable bytecode image.
pub fn create_minimal(options: &CreateOptions) -> Result<Vec<u8>> {
    check_supported_version(options.version)?;
    let body = if options.global_body.is_empty() {
        let format = BytecodeFormat::for_version_or_latest(options.version)?.0;
        let load = format
            .definitions
            .iter()
            .find(|d| d.name == "LoadConstUndefined")
            .map(|d| d.opcode)
            .ok_or_else(|| Error::Write("LoadConstUndefined missing".into()))?;
        let ret = format
            .definitions
            .iter()
            .find(|d| d.name == "Ret")
            .map(|d| d.opcode)
            .ok_or_else(|| Error::Write("Ret missing".into()))?;
        let insns = vec![
            Instruction {
                offset: 0,
                opcode: load,
                operands: vec![Operand {
                    ty: OperandType::Reg8,
                    value: OperandValue::U8(0),
                }],
                length: 2,
            },
            Instruction {
                offset: 2,
                opcode: ret,
                operands: vec![Operand {
                    ty: OperandType::Reg8,
                    value: OperandValue::U8(0),
                }],
                length: 2,
            },
        ];
        encode_function_body(&format, &insns)?
    } else {
        options.global_body.clone()
    };

    let mut strings = options.strings.clone();
    if strings.is_empty() {
        strings.push("global".into());
    }
    if options.version >= 97 {
        build_minimal_modern(options.version, &strings, &body)
    } else {
        build_minimal_legacy(options.version, &strings, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::BytecodeFile;
    use crate::write::footer::verify_footer;

    #[test]
    fn create_minimal_v96_parses() {
        let bytes = create_minimal(&CreateOptions {
            version: 96,
            ..Default::default()
        })
        .expect("create");
        assert!(verify_footer(&bytes));
        let file = BytecodeFile::parse_auto(&bytes).expect("parse created file");
        assert_eq!(file.header.version, 96);
        assert_eq!(file.header.function_count, 1);
        assert!(!file.strings.is_empty());
    }

    #[test]
    fn create_minimal_rejects_unsupported_versions() {
        for version in [0, 39, 100, 500, u32::MAX] {
            let result = create_minimal(&CreateOptions {
                version,
                ..Default::default()
            });
            assert!(matches!(result, Err(Error::Write(_))), "version {version}");
        }
    }

    #[test]
    fn create_minimal_covers_every_supported_version() {
        for version in 40..=99 {
            let bytes = create_minimal(&CreateOptions {
                version,
                ..Default::default()
            })
            .unwrap_or_else(|e| panic!("create v{version}: {e}"));
            assert!(verify_footer(&bytes), "v{version}");
            let file = BytecodeFile::parse_auto(&bytes).unwrap();
            assert_eq!(file.header.version, version);
            assert_eq!(file.header.file_length as usize, bytes.len());
            // Callable: ProhibitInvoke is None, and no debug info is claimed.
            assert_eq!(file.function_headers[0].flags(), 0b10, "v{version}");
        }
    }

    // v99 shortened the large header from 37 to 36 bytes, which moves the flags.
    #[test]
    fn large_header_flags_sit_where_each_version_reads_them() {
        for (version, flags_at) in [(98, 36), (99, 35)] {
            let bytes = create_minimal(&CreateOptions {
                version,
                ..Default::default()
            })
            .unwrap();
            let large = u32::from_le_bytes(bytes[128..132].try_into().unwrap()) as usize;
            assert_eq!(
                &bytes[large + 32..large + flags_at],
                &[0u8; 4][..flags_at - 32]
            );
            assert_eq!(bytes[large + flags_at], 0b10, "v{version}");
        }
    }

    #[test]
    fn non_ascii_strings_are_stored_as_utf16() {
        for version in [96, 99] {
            let strings = vec!["a".to_string(), "h\u{e9}llo".into(), "z".into()];
            let bytes = create_minimal(&CreateOptions {
                version,
                global_body: Vec::new(),
                strings: strings.clone(),
            })
            .unwrap();
            let file = BytecodeFile::parse_auto(&bytes).unwrap();
            let read: Vec<_> = file.strings.iter().map(|s| s.value.clone()).collect();
            assert_eq!(read, strings);
            assert!(file.strings[1].is_utf16);
            assert!(!file.strings[2].is_utf16);
        }
    }

    // Modern create builds an overflowed global with an out-of-line large header.
    // The whole image must parse back with a modern layout and a running v98 VM
    // accepts it (checked separately against the external toolchain).
    #[test]
    fn create_minimal_v98_parses() {
        let bytes = create_minimal(&CreateOptions {
            version: 98,
            global_body: Vec::new(),
            strings: vec!["global".into(), "hello".into()],
        })
        .expect("create v98");
        assert!(verify_footer(&bytes));
        let file = BytecodeFile::parse_auto(&bytes).expect("parse created v98 file");
        assert_eq!(file.header.version, 98);
        assert_eq!(file.header.function_count, 1);
        assert!(matches!(
            file.header.function_header_layout,
            crate::format::FunctionHeaderLayout::Modern12
        ));
        // The global is overflowed, so parsing had to follow the out-of-line large
        // header pointer to recover the body. A non-zero body offset and size prove
        // that indirection resolved.
        assert!(file.function_headers[0].offset() > 0);
        assert_eq!(file.strings.len(), 2);
    }
}
