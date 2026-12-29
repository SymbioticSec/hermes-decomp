// Emit HASM text from bytecode, and assemble HASM back into a patched image.

use crate::error::Result;
use crate::file::BytecodeFile;
use crate::opcode::BytecodeFormat;

use super::parse::parse_hasm_with_context;
use super::HasmModule;

// Emit HASM text for a function via the existing disassembler.
pub fn emit_hasm_function(
    file: &BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
) -> Result<String> {
    crate::disasm::disassemble_function(
        file,
        format,
        function_id,
        &crate::disasm::DisasmOptions {
            show_offsets: true,
            show_labels: true,
            resolve_strings: true,
            enable_color: false,
        },
    )
}

// Assemble: replace function bodies in `base` from a map of id → hasm text.
pub fn assemble_function_hasm(
    base: &mut BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
    hasm_text: &str,
) -> Result<Vec<u8>> {
    let insns = parse_hasm_with_context(hasm_text, format, base)?;
    crate::write::patch::patch_function_body(base, format, function_id, &insns, &Default::default())
}

// Assemble a whole module against a base file (each function body replaced when present).
pub fn assemble_module(
    base: &BytecodeFile,
    format: &BytecodeFormat,
    module: &HasmModule,
) -> Result<BytecodeFile> {
    let mut file = base.clone();
    for func in &module.functions {
        if func.instructions.is_empty() {
            continue;
        }
        let _ = crate::write::patch::patch_function_body(
            &mut file,
            format,
            func.id,
            &func.instructions,
            &Default::default(),
        )?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opcode::BytecodeFormat;
    use crate::write::encode::encode_function_body;
    use crate::write::footer::verify_footer;
    use crate::write::testdata::{self, code, function_named, opcode_name, open, switch_targets};

    // What `asm-check` does, over switches, exception handlers, escaped strings
    // and images without a footer.
    #[test]
    fn every_fixture_function_survives_the_text_form() {
        for bytes in testdata::all() {
            assert!(verify_footer(&bytes));
            let (file, format) = open(&bytes);
            for id in 0..file.header.function_count {
                let text = emit_hasm_function(&file, &format, id).unwrap();
                let parsed = parse_hasm_with_context(&text, &format, &file)
                    .unwrap_or_else(|e| panic!("v{} f{id}: {e}\n{text}", format.version));
                assert_eq!(
                    encode_function_body(&format, &parsed).unwrap(),
                    encode_function_body(&format, &code(&file, &format, id)).unwrap(),
                    "v{} f{id}",
                    format.version
                );
            }
        }
    }

    // A line inserted in one case of a switch moves the default and the cases
    // after it, and nothing before it.
    #[test]
    fn inserting_a_line_relocates_branches_and_switch_cases() {
        for bytes in [
            testdata::patch_v74(),
            testdata::patch_v96(),
            testdata::patch_v98(),
            testdata::patch_v99(),
        ] {
            let (mut file, format) = open(&bytes);
            let id = function_named(&file, "pick");
            let before = code(&file, &format, id);
            let old_targets = switch_targets(&file, &format, id);
            // The first Ret, which nothing branches to.
            let at = before
                .iter()
                .find(|i| opcode_name(&format, i) == "Ret")
                .unwrap()
                .offset;
            assert!(!old_targets.contains(&at));
            let text = emit_hasm_function(&file, &format, id).unwrap();
            let edited = text.replacen(
                &format!("{at:04x}  Ret"),
                &format!("LoadConstNull r0\n{at:04x}  Ret"),
                1,
            );
            assert_ne!(text, edited);

            let out = assemble_function_hasm(&mut file, &format, id, &edited).unwrap();
            assert!(verify_footer(&out));
            let (re, _) = open(&out);
            let after = code(&re, &format, id);
            assert_eq!(after.len(), before.len() + 1);
            let moved = |old: u32| if old > at { old + 2 } else { old };
            let expected: Vec<u32> = old_targets.iter().map(|&t| moved(t)).collect();
            assert_eq!(switch_targets(&re, &format, id), expected);

            let default = |body: &[crate::file::Instruction]| {
                let switch = body
                    .iter()
                    .find(|i| opcode_name(&format, i).contains("Switch"))
                    .unwrap();
                let distance = switch.operands[2].value.as_i32().unwrap();
                switch.offset.wrapping_add_signed(distance)
            };
            assert_eq!(default(&after), moved(default(&before)));
        }
    }

    #[test]
    fn string_ids_are_checked_against_the_table() {
        let (file, format) = open(&testdata::patch_v96());
        let count = file.strings.len();
        let parse = |id: usize| {
            parse_hasm_with_context(&format!("LoadConstString r0, {id}\n"), &format, &file)
        };
        assert!(parse(count - 1).is_ok());
        assert!(parse(count).is_err());
    }

    // emit -> parse -> assemble round-trip reparses and keeps the function count.
    #[test]
    fn hasm_roundtrip_v96() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/react-native/v96/expressions/generator/bytecode.hbc"
        );
        if !crate::write::corpus_fixture_present(path) {
            return;
        }
        let bytes = std::fs::read(path).unwrap();
        let mut file = BytecodeFile::parse_auto(&bytes).unwrap();
        let format = BytecodeFormat::for_version(file.header.version).unwrap();
        let text = emit_hasm_function(&file, &format, 0).unwrap();
        let out = assemble_function_hasm(&mut file, &format, 0, &text).unwrap();
        let re = BytecodeFile::parse_auto(&out).unwrap();
        assert_eq!(re.header.function_count, file.header.function_count);
    }
}
