// Compiler output for the write path tests, see testdata/README.md.

use crate::file::{BytecodeFile, Instruction};
use crate::opcode::BytecodeFormat;

use super::header_write::{read_u32_at, HeaderLocation};

fn decode_hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .chars()
        .filter_map(|c| c.to_digit(16))
        .map(|digit| digit as u8)
        .collect();
    (0..digits.len() / 2)
        .map(|i| (digits[2 * i] << 4) | digits[2 * i + 1])
        .collect()
}

pub(crate) fn patch_v74() -> Vec<u8> {
    decode_hex(include_str!("testdata/patch_v74.hex"))
}

pub(crate) fn patch_v96() -> Vec<u8> {
    decode_hex(include_str!("testdata/patch_v96.hex"))
}

pub(crate) fn patch_v98() -> Vec<u8> {
    decode_hex(include_str!("testdata/patch_v98.hex"))
}

pub(crate) fn patch_v99() -> Vec<u8> {
    decode_hex(include_str!("testdata/patch_v99.hex"))
}

pub(crate) fn large_v96() -> Vec<u8> {
    decode_hex(include_str!("testdata/large_v96.hex"))
}

pub(crate) fn all() -> Vec<Vec<u8>> {
    vec![
        patch_v74(),
        patch_v96(),
        patch_v98(),
        patch_v99(),
        large_v96(),
    ]
}

pub(crate) fn open(bytes: &[u8]) -> (BytecodeFile, BytecodeFormat) {
    let file = BytecodeFile::parse_auto(bytes).expect("fixture parses");
    let format = BytecodeFormat::for_version(file.header.version).expect("opcode table");
    (file, format)
}

pub(crate) fn function_named(file: &BytecodeFile, name: &str) -> u32 {
    file.function_headers
        .iter()
        .position(|h| file.strings[h.function_name() as usize].value == name)
        .unwrap_or_else(|| panic!("no function {name}")) as u32
}

pub(crate) fn code(file: &BytecodeFile, format: &BytecodeFormat, id: u32) -> Vec<Instruction> {
    file.decode_function_instructions(format, id)
        .expect("function decodes")
}

pub(crate) fn opcode_name(format: &BytecodeFormat, insn: &Instruction) -> String {
    format.definitions[insn.opcode as usize].name.clone()
}

// The (start, end, target) offsets of every exception handler, in one list.
pub(crate) fn handler_offsets(file: &BytecodeFile, id: u32) -> Vec<u32> {
    let raw = file.raw_bytes.as_deref().unwrap();
    let header = HeaderLocation::locate(file, raw, id).unwrap();
    let Some((first, count)) = header.handler_table(raw).unwrap() else {
        return Vec::new();
    };
    (0..count * 3)
        .map(|i| read_u32_at(raw, first + i * 4).unwrap())
        .collect()
}

// Offsets every switch case of the function goes to, read the way the VM does.
pub(crate) fn switch_targets(file: &BytecodeFile, format: &BytecodeFormat, id: u32) -> Vec<u32> {
    let raw = file.raw_bytes.as_deref().unwrap();
    let start = file.function_headers[id as usize].offset();
    let mut targets = Vec::new();
    for insn in code(file, format, id) {
        let operand = |i: usize| insn.operands[i].value.as_u32().unwrap();
        let (distance, count, entry_size, target_at) = match opcode_name(format, &insn).as_str() {
            "SwitchImm" | "UIntSwitchImm" => (operand(1), operand(4) - operand(3) + 1, 4, 0),
            "StringSwitchImm" => (operand(2), operand(4), 8, 4),
            _ => continue,
        };
        let table = (start + insn.offset + distance).next_multiple_of(4) as usize;
        for case in 0..count as usize {
            let rel = read_u32_at(raw, table + case * entry_size + target_at).unwrap();
            targets.push(insn.offset.wrapping_add(rel));
        }
    }
    targets
}
