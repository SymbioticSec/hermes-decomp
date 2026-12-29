// Replace whole function bodies.
//
// A body that keeps its instruction layout and belongs to one function only is
// overwritten in place. Every other one is written to the end of the image and
// the function's header is pointed at it: nothing else in the file moves, and
// functions sharing the old bytes (`hermesc -O` emits identical bodies once) keep
// them. Whatever addresses the body by offset is relocated along with it: the
// exception handler table and the jump tables of switches, which Hermes stores
// right after the instructions.

use crate::error::{Error, Result};
use crate::file::{BytecodeFile, Instruction};
use crate::io::ByteReader;
use crate::opcode::{BytecodeFormat, Operand, OperandType, OperandValue};

use crate::write::encode::{encode_function_body, instruction_length};
use crate::write::footer::footer_len;
use crate::write::header_write::{read_u32_at, write_u32_at, HeaderField, HeaderLocation};
use crate::write::serialize::{align4, commit_image};

use super::PatchOptions;

// Replace the instruction stream of `function_id`.
//
// The new body may have any size. When the function has exception handlers or
// switches and the edit touches an instruction one of them refers to, there is no
// telling which side of the edit it should refer to afterwards, and the patch is
// refused.
pub fn patch_function_body(
    file: &mut BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
    new_body: &[Instruction],
    _options: &PatchOptions,
) -> Result<Vec<u8>> {
    let old = file.decode_function_instructions(format, function_id)?;
    let body = lay_out(format, new_body.to_vec())?;
    let map = OffsetMap::between(&old, &body);
    rewrite_function(
        file,
        format,
        function_id,
        FunctionEdit {
            old: &old,
            body,
            map,
            frame_size: None,
            read_cache: None,
        },
    )
}

// Low-level: replace function body with raw bytes, which have to decode to whole
// instructions of the file's bytecode version.
pub fn patch_function_bytes(
    file: &mut BytecodeFile,
    function_id: u32,
    new_body: &[u8],
) -> Result<Vec<u8>> {
    let format = BytecodeFormat::for_version(file.header.version)?;
    let body = decode_body(&format, new_body)?;
    patch_function_body(file, &format, function_id, &body, &PatchOptions::default())
}

fn decode_body(format: &BytecodeFormat, bytes: &[u8]) -> Result<Vec<Instruction>> {
    let mut reader = ByteReader::new(bytes);
    let mut body = Vec::new();
    while reader.remaining() > 0 {
        let offset = reader.position() as u32;
        let opcode = reader.read_u8()?;
        let def = format
            .definitions
            .get(opcode as usize)
            .ok_or_else(|| Error::Write(format!("unknown opcode {opcode} at {offset}")))?;
        let mut operands = Vec::with_capacity(def.operand_types.len());
        for &ty in &def.operand_types {
            operands.push(Operand {
                ty,
                value: ty.read(&mut reader)?,
            });
        }
        body.push(Instruction {
            offset,
            opcode,
            operands,
            length: instruction_length(def),
        });
    }
    Ok(body)
}

// Give every instruction the offset and length it has in this order.
pub(super) fn lay_out(
    format: &BytecodeFormat,
    mut body: Vec<Instruction>,
) -> Result<Vec<Instruction>> {
    let mut offset = 0u32;
    for insn in &mut body {
        let def = format
            .definitions
            .get(insn.opcode as usize)
            .ok_or_else(|| Error::Write(format!("unknown opcode {}", insn.opcode)))?;
        insn.offset = offset;
        insn.length = instruction_length(def);
        offset = offset
            .checked_add(insn.length)
            .ok_or_else(|| Error::Write("function body too large".into()))?;
    }
    Ok(body)
}

fn body_size(body: &[Instruction]) -> u32 {
    body.last().map_or(0, |insn| insn.offset + insn.length)
}

// Where the offsets of an old body ended up in its replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OffsetMap {
    // Same instruction boundaries.
    Same,
    // The whole old body follows this many new bytes.
    Prepended(u32),
    // The instructions before `head` kept their offsets, the ones after `tail`
    // moved by `delta`. In between, and at the two borders, code was edited.
    Edited { head: u32, tail: u32, delta: i64 },
}

impl OffsetMap {
    fn between(old: &[Instruction], new: &[Instruction]) -> Self {
        let same_layout = old.len() == new.len()
            && old
                .iter()
                .zip(new)
                .all(|(a, b)| a.offset == b.offset && a.length == b.length);
        if same_layout {
            return OffsetMap::Same;
        }

        let kept_first = old
            .iter()
            .zip(new)
            .take_while(|(a, b)| is_same_code(a, b))
            .count();
        let kept_last = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| is_same_code(a, b))
            .count();
        let old_size = body_size(old);
        let offset_of = |index: usize| old.get(index).map_or(old_size, |insn| insn.offset);
        let first_end = offset_of(kept_first);
        let last_start = offset_of(old.len() - kept_last);
        // Repeated instructions can match from both ends, which leaves open where
        // among them the edit happened. Everything in that overlap is ambiguous.
        OffsetMap::Edited {
            head: first_end.min(last_start),
            tail: first_end.max(last_start),
            delta: i64::from(body_size(new)) - i64::from(old_size),
        }
    }

    // New offset of what was at `old`, or None when the edit leaves it open.
    fn map(self, old: u32) -> Option<u32> {
        match self {
            OffsetMap::Same => Some(old),
            OffsetMap::Prepended(delta) => old.checked_add(delta),
            OffsetMap::Edited { head, .. } if old < head => Some(old),
            OffsetMap::Edited { tail, delta, .. } if old > tail => {
                u32::try_from(i64::from(old) + delta).ok()
            }
            OffsetMap::Edited { .. } => None,
        }
    }
}

fn is_address(ty: OperandType) -> bool {
    matches!(ty, OperandType::Addr8 | OperandType::Addr32)
}

// Same instruction, disregarding how far its branches reach.
fn is_same_code(a: &Instruction, b: &Instruction) -> bool {
    a.opcode == b.opcode && have_same_operands(&a.operands, &b.operands)
}

fn have_same_operands(a: &[Operand], b: &[Operand]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| is_address(x.ty) || x == y)
}

// A replacement body and the header fields that change with it.
pub(super) struct FunctionEdit<'a> {
    pub old: &'a [Instruction],
    // Laid out, with branches relative to that layout.
    pub body: Vec<Instruction>,
    pub map: OffsetMap,
    pub frame_size: Option<u32>,
    pub read_cache: Option<u32>,
}

pub(super) fn rewrite_function(
    file: &mut BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
    edit: FunctionEdit<'_>,
) -> Result<Vec<u8>> {
    let raw = file
        .raw_bytes
        .as_deref()
        .ok_or_else(|| Error::Write("no raw_bytes".into()))?;
    let header = HeaderLocation::locate(file, raw, function_id)?;
    let old_offset = header.get(raw, HeaderField::Offset)?;
    let old_size = header.get(raw, HeaderField::BytecodeSize)?;
    let frame_size = match edit.frame_size {
        Some(size) => size,
        None => header.get(raw, HeaderField::FrameSize)?,
    };
    let in_function = |e: Error| match e {
        Error::Write(message) => Error::Write(format!("function {function_id}: {message}")),
        other => other,
    };

    let mut body = edit.body;
    check_branches(format, &body).map_err(in_function)?;
    check_registers(format, &body, frame_size).map_err(in_function)?;
    let tables = relocate_jump_tables(format, edit.old, &body, edit.map, raw, old_offset)
        .map_err(in_function)?;

    let in_place = edit.map == OffsetMap::Same
        && tables.iter().all(|table| table.stays_put)
        && !shares_bytes(file, function_id, old_offset, old_size);
    let (mut image, footer) = if in_place {
        let mut image = raw.to_vec();
        let start = old_offset as usize;
        image
            .get_mut(start..start + old_size as usize)
            .ok_or_else(|| Error::Write("function body out of range".into()))?
            .copy_from_slice(&encode_function_body(format, &body)?);
        (image, 0)
    } else {
        let footer = footer_len(raw);
        let mut image = raw[..raw.len() - footer].to_vec();
        // Starting on a multiple of 4 makes offsets within the body and in the
        // file agree on alignment, which the VM applies to jump table addresses.
        align4(&mut image);
        let offset =
            u32::try_from(image.len()).map_err(|_| Error::Write("image too large".into()))?;
        let size = body_size(&body);

        let mut table_bytes = Vec::new();
        for table in &tables {
            let insn = &mut body[table.instruction];
            let table_offset = size.next_multiple_of(4) + table_bytes.len() as u32;
            insn.operands[table.operand].value = OperandValue::U32(table_offset - insn.offset);
            table_bytes.extend_from_slice(&table.entries);
        }
        image.extend(encode_function_body(format, &body)?);
        if !table_bytes.is_empty() {
            align4(&mut image);
            image.extend(table_bytes);
        }

        header
            .set(&mut image, HeaderField::Offset, offset)
            .and_then(|()| header.set(&mut image, HeaderField::BytecodeSize, size))
            .and_then(|()| relocate_handlers(&mut image, header, edit.map))
            .map_err(in_function)?;
        (image, footer)
    };

    if let Some(size) = edit.frame_size {
        header
            .set(&mut image, HeaderField::FrameSize, size)
            .map_err(in_function)?;
    }
    if let Some(cache) = edit.read_cache {
        header
            .set(&mut image, HeaderField::ReadCache, cache)
            .map_err(in_function)?;
    }
    // Room for the footer, which is recomputed over the final bytes.
    image.resize(image.len() + footer, 0);
    commit_image(file, image)
}

// Whether another function's body covers any of these bytes.
fn shares_bytes(file: &BytecodeFile, function_id: u32, offset: u32, size: u32) -> bool {
    let end = u64::from(offset) + u64::from(size);
    file.function_headers.iter().enumerate().any(|(id, other)| {
        let other_start = u64::from(other.offset());
        let other_end = other_start + u64::from(other.bytecode_size_in_bytes());
        id as u32 != function_id && other_start < end && u64::from(offset) < other_end
    })
}

// Every branch has to land on an instruction of the body. One that does not was
// computed for another layout, and the VM would run into the middle of an operand.
fn check_branches(format: &BytecodeFormat, body: &[Instruction]) -> Result<()> {
    if body.is_empty() {
        return Err(Error::Write("the new body has no instructions".into()));
    }
    for insn in body {
        for operand in insn.operands.iter().filter(|o| is_address(o.ty)) {
            let target = operand
                .value
                .as_i32()
                .map(|distance| i64::from(insn.offset) + i64::from(distance));
            let lands = target.is_some_and(|target| {
                body.binary_search_by_key(&target, |i| i64::from(i.offset))
                    .is_ok()
            });
            if !lands {
                return Err(Error::Write(format!(
                    "{} at {} does not branch to an instruction of the new body",
                    format.definitions[insn.opcode as usize].name, insn.offset
                )));
            }
        }
    }
    Ok(())
}

// Highest register an instruction of the body names.
pub(super) fn highest_register(body: &[Instruction]) -> Option<u32> {
    body.iter()
        .flat_map(|insn| &insn.operands)
        .filter(|o| matches!(o.ty, OperandType::Reg8 | OperandType::Reg32))
        .filter_map(|o| o.value.as_u32())
        .max()
}

// A register past the frame is somebody else's stack slot.
fn check_registers(format: &BytecodeFormat, body: &[Instruction], frame_size: u32) -> Result<()> {
    let Some(highest) = highest_register(body).filter(|&r| r >= frame_size) else {
        return Ok(());
    };
    let user = body
        .iter()
        .find(|insn| highest_register(std::slice::from_ref(*insn)) == Some(highest))
        .map_or("", |insn| {
            format.definitions[insn.opcode as usize].name.as_str()
        });
    Err(Error::Write(format!(
        "{user} uses r{highest} but the frame has only {frame_size} registers"
    )))
}

// How a switch instruction refers to its jump table.
struct SwitchLayout {
    // Operand holding the table's distance from the instruction.
    operand: usize,
    entry_size: usize,
    // Where the branch distance sits within an entry.
    target_at: usize,
    count: usize,
}

fn switch_layout(format: &BytecodeFormat, insn: &Instruction) -> Option<SwitchLayout> {
    let operand = |index: usize| insn.operands.get(index)?.value.as_u32();
    match format.definitions.get(insn.opcode as usize)?.name.as_str() {
        // value, table, default, min, max
        "SwitchImm" | "UIntSwitchImm" => Some(SwitchLayout {
            operand: 1,
            entry_size: 4,
            target_at: 0,
            count: operand(4)?
                .checked_sub(operand(3)?)
                .map_or(0, |span| span as usize + 1),
        }),
        // value, cache index, table, default, case count; (string id, target) pairs
        "StringSwitchImm" => Some(SwitchLayout {
            operand: 2,
            entry_size: 8,
            target_at: 4,
            count: operand(4)? as usize,
        }),
        _ => None,
    }
}

// The jump table for a switch of the new body.
struct JumpTable {
    // Index of the switch in the new body.
    instruction: usize,
    operand: usize,
    entries: Vec<u8>,
    // The switch is where the original one was, so its table can be too.
    stays_put: bool,
}

// Jump tables for the switches of `body`, with their targets moved along.
//
// Tables are not part of the instruction stream, so a switch can only be kept, not
// written anew: each one has to be a switch of the old body, in the same order.
fn relocate_jump_tables(
    format: &BytecodeFormat,
    old: &[Instruction],
    body: &[Instruction],
    map: OffsetMap,
    raw: &[u8],
    old_offset: u32,
) -> Result<Vec<JumpTable>> {
    let mut old_switches = old
        .iter()
        .filter(|insn| switch_layout(format, insn).is_some());
    let mut tables = Vec::new();
    for (instruction, insn) in body.iter().enumerate() {
        let Some(layout) = switch_layout(format, insn) else {
            continue;
        };
        // The first operand is the register switched on, which may change.
        let source = old_switches
            .find(|old| {
                old.opcode == insn.opcode
                    && have_same_operands(&old.operands[1..], &insn.operands[1..])
            })
            .ok_or_else(|| {
                Error::Write(format!(
                    "the switch at {} has no jump table: it matches none of the original \
                     function (table offset and case range must stay as they were)",
                    insn.offset
                ))
            })?;

        let distance = insn.operands[layout.operand].value.as_u32().unwrap_or(0);
        let start = (old_offset as usize + source.offset as usize)
            .saturating_add(distance as usize)
            .saturating_add(3)
            & !3;
        let mut entries = layout
            .count
            .checked_mul(layout.entry_size)
            .and_then(|len| start.checked_add(len))
            .and_then(|end| raw.get(start..end))
            .ok_or_else(|| {
                Error::Write(format!(
                    "the jump table of the switch at {} is out of range",
                    source.offset
                ))
            })?
            .to_vec();
        for entry in entries.chunks_exact_mut(layout.entry_size) {
            // Entries are signed distances from the switch.
            let old_distance = read_u32_at(entry, layout.target_at)? as i32;
            let target = u32::try_from(i64::from(source.offset) + i64::from(old_distance))
                .map_err(|_| Error::Write("jump table target out of range".into()))?;
            let moved = map
                .map(target)
                .ok_or_else(|| unclear_target("a switch case", target))?;
            let distance = i32::try_from(i64::from(moved) - i64::from(insn.offset))
                .map_err(|_| Error::Write("jump table target out of range".into()))?;
            write_u32_at(entry, layout.target_at, distance as u32)?;
        }
        tables.push(JumpTable {
            instruction,
            operand: layout.operand,
            entries,
            stays_put: source.offset == insn.offset,
        });
    }
    Ok(tables)
}

fn relocate_handlers(image: &mut [u8], header: HeaderLocation, map: OffsetMap) -> Result<()> {
    let Some((first, count)) = header.handler_table(image)? else {
        return Ok(());
    };
    // Each handler is (start, end, target), all of them offsets into the body.
    for index in 0..count * 3 {
        let pos = first + index * 4;
        let old = read_u32_at(image, pos)?;
        let moved = map
            .map(old)
            .ok_or_else(|| unclear_target("an exception handler", old))?;
        write_u32_at(image, pos, moved)?;
    }
    Ok(())
}

fn unclear_target(what: &str, offset: u32) -> Error {
    Error::Write(format!(
        "cannot relocate {what}: it refers to offset {offset}, which the edit changes. \
         Leave the instruction there and the one before it as they are, or keep the size \
         of every instruction"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::footer::verify_footer;
    use crate::write::hasm::{emit_hasm_function, parse_hasm_with_context};
    use crate::write::testdata::{
        self, code, function_named, handler_offsets, opcode_name, open, switch_targets,
    };

    fn patch(
        file: &mut BytecodeFile,
        format: &BytecodeFormat,
        id: u32,
        body: &[Instruction],
    ) -> Result<Vec<u8>> {
        patch_function_body(file, format, id, body, &PatchOptions::default())
    }

    // Patch `id` through its text form, with `line` inserted before the
    // instruction at `offset`.
    fn insert_line(
        file: &mut BytecodeFile,
        format: &BytecodeFormat,
        id: u32,
        offset: u32,
        line: &str,
    ) -> Result<Vec<u8>> {
        let text = emit_hasm_function(file, format, id)?;
        let place = format!("{offset:04x}  ");
        assert!(text.contains(&place), "no instruction at {offset}");
        let edited = text.replacen(&place, &format!("{line}\n{place}"), 1);
        let body = parse_hasm_with_context(&edited, format, file)?;
        patch(file, format, id, &body)
    }

    fn encoded(file: &BytecodeFile, format: &BytecodeFormat, id: u32) -> Vec<u8> {
        encode_function_body(format, &code(file, format, id)).unwrap()
    }

    fn fixtures() -> [Vec<u8>; 4] {
        [
            testdata::patch_v74(),
            testdata::patch_v96(),
            testdata::patch_v98(),
            testdata::patch_v99(),
        ]
    }

    #[test]
    fn patch_function_same_size_roundtrip() {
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
        let body = file.decode_function_instructions(&format, 0).unwrap();
        let out =
            patch_function_body(&mut file, &format, 0, &body, &PatchOptions::default()).unwrap();
        assert!(verify_footer(&out));
        let re = BytecodeFile::parse_auto(&out).unwrap();
        let body2 = re.decode_function_instructions(&format, 0).unwrap();
        assert_eq!(body.len(), body2.len());
    }

    #[test]
    fn an_unchanged_body_leaves_the_image_unchanged() {
        for bytes in fixtures() {
            let (mut file, format) = open(&bytes);
            for name in ["sink", "many", "pick", "word", "guard"] {
                let id = function_named(&file, name);
                let body = code(&file, &format, id);
                assert_eq!(
                    patch(&mut file, &format, id, &body).unwrap(),
                    bytes,
                    "{name}"
                );
            }
        }
    }

    // `hermesc -O` stores the identical bodies of dupA and dupB once.
    #[test]
    fn patching_a_shared_body_leaves_its_sibling_alone() {
        for bytes in fixtures() {
            let (original, format) = open(&bytes);
            let a = function_named(&original, "dupA");
            let b = function_named(&original, "dupB");
            let offset = |file: &BytecodeFile, id: u32| file.function_headers[id as usize].offset();
            assert_eq!(offset(&original, a), offset(&original, b));
            let sibling = encoded(&original, &format, b);

            // Same size: only an operand changes.
            let mut file = original.clone();
            let mut body = code(&original, &format, a);
            let one = body
                .iter_mut()
                .find(|i| opcode_name(&format, i) == "LoadConstUInt8")
                .unwrap();
            one.operands[1].value = OperandValue::U8(99);
            let out = patch(&mut file, &format, a, &body).unwrap();
            assert!(verify_footer(&out));
            let (re, _) = open(&out);
            assert_eq!(code(&re, &format, a).len(), body.len());
            assert_ne!(encoded(&re, &format, a), sibling);
            assert_eq!(encoded(&re, &format, b), sibling);
            assert_eq!(offset(&re, b), offset(&original, b));
            assert_eq!(offset(&re, a) % 4, 0);

            // Different size.
            let mut file = original.clone();
            let out = insert_line(&mut file, &format, a, 0, "LoadConstNull r0").unwrap();
            let (re, _) = open(&out);
            assert_eq!(code(&re, &format, a).len(), body.len() + 1);
            assert_eq!(encoded(&re, &format, b), sibling);
        }
    }

    #[test]
    fn a_resize_moves_no_other_function() {
        for bytes in testdata::all() {
            let (original, format) = open(&bytes);
            let mut file = original.clone();
            let id = function_named(&original, "many");
            let out = insert_line(&mut file, &format, id, 0, "LoadConstNull r0").unwrap();
            assert!(verify_footer(&out));
            let (re, _) = open(&out);
            assert_eq!(re.header.file_length as usize, out.len());
            for other in (0..original.header.function_count).filter(|&other| other != id) {
                assert_eq!(
                    encoded(&re, &format, other),
                    encoded(&original, &format, other)
                );
                assert_eq!(
                    switch_targets(&re, &format, other),
                    switch_targets(&original, &format, other)
                );
                assert_eq!(
                    handler_offsets(&re, other),
                    handler_offsets(&original, other)
                );
            }
        }
    }

    #[test]
    fn handlers_follow_an_edit_inside_the_try_range() {
        for bytes in fixtures() {
            let (mut file, format) = open(&bytes);
            let id = function_named(&file, "guard");
            let old = handler_offsets(&file, id);
            assert!(!old.is_empty());
            // The return inside the try block.
            let at = code(&file, &format, id)
                .iter()
                .find(|i| opcode_name(&format, i) == "Ret")
                .unwrap()
                .offset;
            assert!(!old.contains(&at), "pick an offset no handler refers to");
            let out = insert_line(&mut file, &format, id, at, "LoadConstNull r0").unwrap();

            let (re, _) = open(&out);
            let expected: Vec<u32> = old
                .iter()
                .map(|&offset| if offset > at { offset + 2 } else { offset })
                .collect();
            assert_eq!(handler_offsets(&re, id), expected);
            let body = code(&re, &format, id);
            let landing = body.iter().find(|i| i.offset == expected[2]).unwrap();
            assert_eq!(opcode_name(&format, landing), "Catch");
        }
    }

    #[test]
    fn an_edit_right_at_a_handler_is_refused_and_changes_nothing() {
        for bytes in fixtures() {
            let (mut file, format) = open(&bytes);
            let id = function_named(&file, "guard");
            let target = handler_offsets(&file, id)[2];
            let error = insert_line(&mut file, &format, id, target, "LoadConstNull r0")
                .expect_err("ambiguous handler target");
            assert!(matches!(&error, Error::Write(_)), "{error}");
            assert!(error.to_string().contains("exception handler"), "{error}");
            assert_eq!(file.raw_bytes.as_deref(), Some(bytes.as_slice()));
        }
    }

    #[test]
    fn a_switch_without_a_jump_table_is_refused() {
        for bytes in fixtures() {
            let (mut file, format) = open(&bytes);
            let id = function_named(&file, "pick");
            let mut body = code(&file, &format, id);
            let switch = body
                .iter_mut()
                .find(|i| switch_layout(&format, i).is_some())
                .unwrap();
            // One case more than the table has.
            switch.operands[4].value = OperandValue::U32(11);
            let error = patch(&mut file, &format, id, &body).expect_err("no such table");
            assert!(error.to_string().contains("jump table"), "{error}");
        }
    }

    #[test]
    fn a_body_that_would_derail_the_vm_is_refused() {
        let (mut file, format) = open(&testdata::patch_v96());
        let id = function_named(&file, "guard");
        let original = code(&file, &format, id);

        assert!(patch(&mut file, &format, id, &[]).is_err(), "empty body");

        // Inserted without adjusting the branch over it.
        let mut body = original.clone();
        let ret = body
            .iter()
            .position(|i| opcode_name(&format, i) == "Ret")
            .unwrap();
        let nop = format
            .definitions
            .iter()
            .find(|d| d.name == "AsyncBreakCheck")
            .unwrap();
        body.insert(
            ret,
            Instruction {
                offset: 0,
                opcode: nop.opcode,
                operands: Vec::new(),
                length: 1,
            },
        );
        assert!(
            patch(&mut file, &format, id, &body).is_err(),
            "stale branch"
        );

        let mut body = original;
        body[0].operands[0].value = OperandValue::U8(200);
        let error = patch(&mut file, &format, id, &body).expect_err("register past the frame");
        assert!(error.to_string().contains("r200"), "{error}");
    }

    #[test]
    fn raw_bytes_have_to_be_whole_instructions() {
        let (mut file, format) = open(&testdata::patch_v96());
        let id = function_named(&file, "dupA");
        let bytes = encoded(&file, &format, id);
        assert!(patch_function_bytes(&mut file, id, &bytes[..bytes.len() - 1]).is_err());
        patch_function_bytes(&mut file, id, &bytes).unwrap();
        assert_eq!(encoded(&file, &format, id), bytes);
    }

    // The model must describe the new image, or a second patch starts from stale
    // offsets.
    #[test]
    fn patches_can_be_chained_on_one_file() {
        for bytes in fixtures() {
            let (mut file, format) = open(&bytes);
            for (count, name) in ["pick", "dupA", "pick", "dupB"].into_iter().enumerate() {
                let id = function_named(&file, name);
                let before = code(&file, &format, id).len();
                let ret = code(&file, &format, id)
                    .iter()
                    .find(|i| opcode_name(&format, i) == "Ret")
                    .unwrap()
                    .offset;
                let out = insert_line(&mut file, &format, id, ret, "LoadConstNull r0")
                    .unwrap_or_else(|e| panic!("patch {count}: {e}"));
                assert_eq!(file.raw_bytes.as_deref(), Some(out.as_slice()));
                assert_eq!(code(&file, &format, id).len(), before + 1);
            }
        }
    }

    #[test]
    fn a_body_too_large_for_its_header_is_refused() {
        // 14 bits of size in a small modern header.
        let (mut file, format) = open(&testdata::patch_v98());
        let id = function_named(&file, "pick");
        let mut body = code(&file, &format, id);
        let last = body.last().unwrap().clone();
        body.resize(body.len() + (1 << 13), last);
        let error = patch(&mut file, &format, id, &body).expect_err("size field overflow");
        assert!(error.to_string().contains("BytecodeSize"), "{error}");
    }

    #[test]
    fn offsets_in_a_run_of_equal_instructions_are_ambiguous() {
        let (_, format) = open(&testdata::patch_v96());
        let parse = |text: &str| {
            crate::write::hasm::parse_hasm_function(text, &format, &Default::default()).unwrap()
        };
        let old = parse("LoadConstZero r0\nLoadConstNull r1\nRet r0\n");
        let new = parse("LoadConstZero r0\nLoadConstNull r1\nLoadConstNull r1\nRet r0\n");
        let map = OffsetMap::between(&old, &new);
        assert_eq!(map.map(0), Some(0));
        assert_eq!(map.map(2), None);
        assert_eq!(map.map(4), None);
        assert_eq!(map.map(6), Some(8), "end of the body");
        assert_eq!(OffsetMap::between(&old, &old), OffsetMap::Same);
    }
}
