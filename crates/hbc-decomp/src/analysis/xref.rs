use crate::file::{BytecodeFile, Instruction, LiteralValue};
use crate::opcode::{BytecodeFormat, OperandType};
use std::collections::HashSet;

#[derive(Debug)]
pub struct XrefResult {
    pub function_id: u32,
    pub offset: u32,
    pub opcode: String,
}

pub fn find_string_xrefs(
    file: &BytecodeFile,
    format: &BytecodeFormat,
    query: &str,
) -> Vec<XrefResult> {
    let mut results = Vec::new();

    let query_lower = query.to_lowercase();
    let matching_ids: HashSet<u32> = (0..file.header.string_count)
        .filter(|&id| {
            if let Some(s) = file.string_at(id) {
                s.value.to_lowercase().contains(&query_lower)
            } else {
                false
            }
        })
        .collect();

    if matching_ids.is_empty() {
        return results;
    }

    for (i, _header) in file.function_headers.iter().enumerate() {
        let function_id = i as u32;
        if let Ok(instructions) = file.decode_function_instructions(format, function_id) {
            for insn in instructions {
                let opcode_name = format
                    .definitions
                    .get(insn.opcode as usize)
                    .map(|d| d.name.as_str())
                    .unwrap_or("");
                if has_string_operand(&insn, &matching_ids)
                    || has_buffer_string_match(file, &insn, opcode_name, &query_lower)
                {
                    let name = if opcode_name.is_empty() {
                        format!("op{}", insn.opcode)
                    } else {
                        opcode_name.to_string()
                    };
                    results.push(XrefResult {
                        function_id,
                        offset: insn.offset,
                        opcode: name,
                    });
                }
            }
        }
    }

    results
}

pub fn find_function_refs(
    file: &BytecodeFile,
    format: &BytecodeFormat,
    target_func_id: u32,
) -> Vec<XrefResult> {
    let mut results = Vec::new();

    for (i, _header) in file.function_headers.iter().enumerate() {
        let function_id = i as u32;
        if let Ok(instructions) = file.decode_function_instructions(format, function_id) {
            for insn in instructions {
                let opcode_name = format
                    .definitions
                    .get(insn.opcode as usize)
                    .map(|d| d.name.as_str())
                    .unwrap_or("");
                if has_function_operand(&insn, opcode_name, target_func_id) {
                    let name = if opcode_name.is_empty() {
                        format!("op{}", insn.opcode)
                    } else {
                        opcode_name.to_string()
                    };
                    results.push(XrefResult {
                        function_id,
                        offset: insn.offset,
                        opcode: name,
                    });
                }
            }
        }
    }

    results
}

fn has_string_operand(insn: &Instruction, ids: &HashSet<u32>) -> bool {
    for operand in &insn.operands {
        match operand.ty {
            OperandType::UInt8S | OperandType::UInt16S | OperandType::UInt32S => {
                if let Some(val) = operand.value.as_u32() {
                    if ids.contains(&val) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn literals_contain_query(lits: &[LiteralValue], query_lower: &str) -> bool {
    lits.iter().any(|lit| match lit {
        LiteralValue::String(s) => s.to_lowercase().contains(query_lower),
        _ => false,
    })
}

fn has_buffer_string_match(
    file: &BytecodeFile,
    insn: &Instruction,
    opcode_name: &str,
    query_lower: &str,
) -> bool {
    match opcode_name {
        "NewArrayWithBuffer" | "NewArrayWithBufferLong" => {
            // operands: dst, size_hint, num_literals, idx
            if insn.operands.len() >= 4 {
                if let (Some(count), Some(offset)) = (
                    insn.operands[2].value.as_u32(),
                    insn.operands[3].value.as_u32(),
                ) {
                    if let Ok(lits) = file.read_array_buffer_series(offset, count) {
                        return literals_contain_query(&lits, query_lower);
                    }
                }
            }
        }
        "NewObjectWithBuffer" | "NewObjectWithBufferLong" => {
            // Legacy (5 operands): dst, size_hint, num_literals, key_idx, val_idx
            // Modern (4 operands): dst, shape_idx, val_idx (or similar)
            if insn.operands.len() >= 5 {
                if let (Some(count), Some(key_off), Some(val_off)) = (
                    insn.operands[2].value.as_u32(),
                    insn.operands[3].value.as_u32(),
                    insn.operands[4].value.as_u32(),
                ) {
                    if let Ok(keys) = file.read_key_buffer_series(key_off, count) {
                        if literals_contain_query(&keys, query_lower) {
                            return true;
                        }
                    }
                    if let Ok(vals) = file.read_value_buffer_series(val_off, count) {
                        if literals_contain_query(&vals, query_lower) {
                            return true;
                        }
                    }
                }
            } else if insn.operands.len() == 3 {
                // HBC v97+: NewObjectWithBuffer dst, shape_idx, val_idx
                if let (Some(shape_idx), Some(val_off)) = (
                    insn.operands[1].value.as_u32(),
                    insn.operands[2].value.as_u32(),
                ) {
                    if let Some(shape) = file.obj_shape_table.get(shape_idx as usize) {
                        if let Ok(keys) =
                            file.read_key_buffer_series(shape.key_buffer_offset, shape.num_props)
                        {
                            if literals_contain_query(&keys, query_lower) {
                                return true;
                            }
                        }
                        if let Ok(vals) = file.read_value_buffer_series(val_off, shape.num_props) {
                            if literals_contain_query(&vals, query_lower) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    false
}

fn has_function_operand(insn: &Instruction, opcode_name: &str, func_id: u32) -> bool {
    let is_func_ref_op = matches!(
        opcode_name,
        "CreateClosure"
            | "CreateClosureLongIndex"
            | "CreateAsyncClosure"
            | "CreateAsyncClosureLongIndex"
            | "CreateGeneratorClosure"
            | "CreateGeneratorClosureLongIndex"
            | "CreateGenerator"
            | "CreateGeneratorLongIndex"
            | "CreateInnerGenerator"
            | "CreateInnerGeneratorLongIndex"
            | "CreateBaseClass"
            | "CreateDerivedClass"
    );
    if !is_func_ref_op {
        return false;
    }
    for operand in &insn.operands {
        match operand.ty {
            OperandType::UInt16 | OperandType::UInt32 => {
                if let Some(val) = operand.value.as_u32() {
                    if val == func_id {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}
