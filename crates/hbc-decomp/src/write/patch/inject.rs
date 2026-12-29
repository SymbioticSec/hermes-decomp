// Inject a stub in front of a function body: a runtime no-op, or a real
// print(<function name>) prologue for entry logging.
//
// The original body follows the stub unchanged, so its branches still hold;
// `rewrite_function` moves the exception table and jump tables along with it.

use crate::error::{Error, Result};
use crate::file::{BytecodeFile, Instruction};
use crate::opcode::{BytecodeFormat, InstructionDef, Operand, OperandType, OperandValue};

use crate::write::encode::instruction_length;
use crate::write::header_write::{HeaderField, HeaderLocation};

use super::functions::{highest_register, lay_out, rewrite_function, FunctionEdit, OffsetMap};
use super::PatchOptions;

// Registers a call needs at the very end of the caller's frame, on top of `this`
// and the arguments (StackFrameLayout::CallerExtraRegistersAtEnd). Modern Hermes
// uses 7 and legacy 6; assuming one too many only leaves a register unused.
const CALL_FRAME_REGISTERS: u32 = 7;
// Registers of the log stub: the print function, undefined, the message.
const STUB_REGISTERS: u32 = 3;
// What `print(message)` passes: `this` and the message.
const STUB_CALL_ARGS: u32 = 2;

// Kinds of bytecode stubs that can be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectStubKind {
    // An instruction without effect: AsyncBreakCheck, or a jump to the next
    // instruction in versions that predate it.
    NopPad,
    // Call the global `print` with the function's name on every entry.
    LogEntry,
}

// Code to put in front of a function, and the header changes it needs.
struct Stub {
    code: Vec<Instruction>,
    frame_size: Option<u32>,
    read_cache: Option<u32>,
}

fn find_opcode<'a>(format: &'a BytecodeFormat, name: &str) -> Option<&'a InstructionDef> {
    format.definitions.iter().find(|d| d.name == name)
}

// Build an instruction from plain unsigned operands.
fn instruction(format: &BytecodeFormat, name: &str, values: &[u32]) -> Result<Instruction> {
    let def = find_opcode(format, name).ok_or_else(|| {
        Error::Write(format!(
            "inject log: HBC {} has no {name} instruction",
            format.version
        ))
    })?;
    if def.operand_types.len() != values.len() {
        return Err(Error::Write(format!(
            "inject log: {name} takes {} operands in HBC {}",
            def.operand_types.len(),
            format.version
        )));
    }
    let mut operands = Vec::with_capacity(values.len());
    for (&ty, &v) in def.operand_types.iter().zip(values) {
        let value = match ty {
            OperandType::Reg8 | OperandType::UInt8 | OperandType::UInt8S => {
                u8::try_from(v).ok().map(OperandValue::U8)
            }
            OperandType::UInt16 | OperandType::UInt16S => {
                u16::try_from(v).ok().map(OperandValue::U16)
            }
            OperandType::Reg32 | OperandType::UInt32 | OperandType::UInt32S => {
                Some(OperandValue::U32(v))
            }
            _ => None,
        }
        .ok_or_else(|| Error::Write(format!("inject log: {name} cannot encode operand {v}")))?;
        operands.push(Operand { ty, value });
    }
    Ok(Instruction {
        offset: 0,
        opcode: def.opcode,
        operands,
        length: instruction_length(def),
    })
}

fn nop_instruction(format: &BytecodeFormat) -> Result<Instruction> {
    if find_opcode(format, "AsyncBreakCheck").is_some() {
        return instruction(format, "AsyncBreakCheck", &[]);
    }
    let jump = find_opcode(format, "Jmp")
        .filter(|def| def.operand_types == [OperandType::Addr8])
        .ok_or_else(|| Error::Write("inject nop: no usable instruction".into()))?;
    let length = instruction_length(jump);
    Ok(Instruction {
        offset: 0,
        opcode: jump.opcode,
        operands: vec![Operand {
            ty: OperandType::Addr8,
            value: OperandValue::I8(length as i8),
        }],
        length,
    })
}

// Number of arguments a call takes from the end of the frame rather than from its
// operands, or None for every other instruction.
fn frame_end_arguments(format: &BytecodeFormat, insn: &Instruction) -> Result<Option<u32>> {
    let Some(def) = format.definitions.get(insn.opcode as usize) else {
        return Ok(None);
    };
    let count = match def.name.as_str() {
        "Call" | "CallLong" | "Construct" | "ConstructLong" | "CallBuiltin" | "CallBuiltinLong"
        | "CallWithNewTarget" => insn.operands.last(),
        "CallDirect" | "CallDirectLongIndex" => insn.operands.get(1),
        "CallWithNewTargetLong" => {
            return Err(Error::Write(
                "inject log: the function makes a call whose argument count is only known \
                 at run time, so its frame cannot be extended"
                    .into(),
            ))
        }
        _ => return Ok(None),
    };
    Ok(count.and_then(|operand| operand.value.as_u32()))
}

// Make room for the stub in the frame of `body`. Returns the first of
// STUB_REGISTERS registers the body does not use, and the new frame size.
//
// Calls with a variable argument count find `this` and the arguments at a fixed
// distance from the end of the frame, not through operands. Growing the frame
// moves that window, so the registers in it have to be renumbered to move along,
// and the stub takes the place they leave.
fn reserve_stub_registers(
    format: &BytecodeFormat,
    body: &mut [Instruction],
    frame_size: u32,
) -> Result<(u32, u32)> {
    let mut window: Option<u32> = None;
    for insn in body.iter() {
        window = window.max(frame_end_arguments(format, insn)?);
    }
    let Some(arguments) = window else {
        let first = highest_register(body).map_or(0, |r| r.saturating_add(1));
        let needed = first.saturating_add(STUB_REGISTERS + STUB_CALL_ARGS + CALL_FRAME_REGISTERS);
        return Ok((first, frame_size.max(needed)));
    };

    let first = frame_size.saturating_sub(CALL_FRAME_REGISTERS.saturating_add(arguments));
    // The stub's own call must not overwrite the stub's registers either.
    let grow = STUB_REGISTERS.max((STUB_REGISTERS + STUB_CALL_ARGS).saturating_sub(arguments));
    for operand in body.iter_mut().flat_map(|insn| &mut insn.operands) {
        match (operand.ty, &mut operand.value) {
            (OperandType::Reg8, OperandValue::U8(r)) if u32::from(*r) >= first => {
                *r = u8::try_from(u32::from(*r) + grow).map_err(|_| {
                    Error::Write("inject log: the function has no registers left".into())
                })?;
            }
            (OperandType::Reg32, OperandValue::U32(r)) if *r >= first => {
                *r = r.saturating_add(grow);
            }
            _ => {}
        }
    }
    Ok((first, frame_size.saturating_add(grow)))
}

// A read cache slot the body does not use, and the header value that allocates it.
// Slot 0 means "do not cache", which is what is left when all are taken.
fn reserve_read_cache(current: u32, modern: bool) -> (u32, u32) {
    // Legacy headers store the highest index in use, modern ones the slot count.
    let next = if modern { current.max(1) } else { current + 1 };
    if next > u32::from(u8::MAX) - u32::from(modern) {
        (0, current)
    } else {
        (next, if modern { next + 1 } else { next })
    }
}

// Build a `print(<function name>)` prologue for `body`, which is adjusted to the
// larger frame.
fn build_log_entry(
    file: &BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
    body: &mut [Instruction],
) -> Result<Stub> {
    // The VM looks globals up by symbol and only has symbols for identifiers.
    let print_id = file
        .strings
        .iter()
        .position(|s| s.is_identifier && s.value == "print")
        .or_else(|| file.strings.iter().position(|s| s.value == "print"))
        .ok_or_else(|| {
            Error::Write("inject log: no \"print\" string in the table to build a log call".into())
        })? as u32;

    let raw = file
        .raw_bytes
        .as_deref()
        .ok_or_else(|| Error::Write("no raw_bytes".into()))?;
    let header = HeaderLocation::locate(file, raw, function_id)?;
    let name_id = file.function_headers[function_id as usize].function_name();
    let (first, frame_size) =
        reserve_stub_registers(format, body, header.get(raw, HeaderField::FrameSize)?)?;
    let (cache, read_cache) =
        reserve_read_cache(header.get(raw, HeaderField::ReadCache)?, header.is_modern());

    let is_short = |id: u32| id <= u32::from(u16::MAX);
    let get_global = if is_short(print_id) {
        "TryGetById"
    } else {
        "TryGetByIdLong"
    };
    let load_string = if is_short(name_id) {
        "LoadConstString"
    } else {
        "LoadConstStringLongIndex"
    };
    let (print, this, message) = (first, first.saturating_add(1), first.saturating_add(2));
    let code = vec![
        instruction(format, "GetGlobalObject", &[print])?,
        instruction(format, get_global, &[print, print, cache, print_id])?,
        instruction(format, "LoadConstUndefined", &[this])?,
        instruction(format, load_string, &[message, name_id])?,
        instruction(format, "Call2", &[print, print, this, message])?,
    ];
    Ok(Stub {
        code,
        frame_size: Some(frame_size),
        read_cache: Some(read_cache),
    })
}

// Inject a stub in front of a function body, then serialize.
pub fn inject_stub(
    file: &mut BytecodeFile,
    format: &BytecodeFormat,
    function_id: u32,
    kind: InjectStubKind,
    _options: &PatchOptions,
) -> Result<Vec<u8>> {
    let old = file.decode_function_instructions(format, function_id)?;
    let mut body = old.clone();
    let stub = match kind {
        InjectStubKind::NopPad => Stub {
            code: vec![nop_instruction(format)?],
            frame_size: None,
            read_cache: None,
        },
        InjectStubKind::LogEntry => build_log_entry(file, format, function_id, &mut body)?,
    };
    let stub_size: u32 = stub.code.iter().map(|insn| insn.length).sum();
    let mut new_body = stub.code;
    new_body.append(&mut body);
    rewrite_function(
        file,
        format,
        function_id,
        FunctionEdit {
            old: &old,
            body: lay_out(format, new_body)?,
            map: OffsetMap::Prepended(stub_size),
            frame_size: stub.frame_size,
            read_cache: stub.read_cache,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::encode::encode_function_body;
    use crate::write::footer::verify_footer;
    use crate::write::testdata::{
        self, code, function_named, handler_offsets, opcode_name, open, switch_targets,
    };

    fn inject(
        file: &mut BytecodeFile,
        format: &BytecodeFormat,
        id: u32,
        kind: InjectStubKind,
    ) -> Result<Vec<u8>> {
        inject_stub(file, format, id, kind, &PatchOptions::default())
    }

    // Every offset that addresses a function's code has to move with it, for every
    // function: with handlers, integer and string switches, a shared body, a large
    // header.
    #[test]
    fn a_stub_moves_handlers_and_jump_tables_and_nothing_else() {
        for bytes in testdata::all() {
            let (original, format) = open(&bytes);
            for id in 0..original.header.function_count {
                for kind in [InjectStubKind::NopPad, InjectStubKind::LogEntry] {
                    let what = format!("v{} f{id} {kind:?}", format.version);
                    let mut file = original.clone();
                    let out = inject(&mut file, &format, id, kind)
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                    assert!(verify_footer(&out), "{what}");
                    let (re, _) = open(&out);

                    let before = code(&original, &format, id);
                    let after = code(&re, &format, id);
                    let stub = after.len() - before.len();
                    let delta = after[stub].offset;
                    assert!(delta > 0, "{what}");
                    for (old, new) in before.iter().zip(&after[stub..]) {
                        assert_eq!(old.opcode, new.opcode, "{what}");
                        assert_eq!(old.offset + delta, new.offset, "{what}");
                    }

                    let moved = |offsets: Vec<u32>| -> Vec<u32> {
                        offsets.into_iter().map(|offset| offset + delta).collect()
                    };
                    assert_eq!(
                        handler_offsets(&re, id),
                        moved(handler_offsets(&original, id)),
                        "{what}"
                    );
                    assert_eq!(
                        switch_targets(&re, &format, id),
                        moved(switch_targets(&original, &format, id)),
                        "{what}"
                    );

                    for other in (0..original.header.function_count).filter(|&o| o != id) {
                        assert_eq!(
                            encode_function_body(&format, &code(&re, &format, other)).unwrap(),
                            encode_function_body(&format, &code(&original, &format, other))
                                .unwrap(),
                            "{what}: function {other}"
                        );
                        assert_eq!(
                            re.function_headers[other as usize].frame_size(),
                            original.function_headers[other as usize].frame_size(),
                            "{what}: function {other}"
                        );
                    }
                }
            }
        }
    }

    // `many` passes arguments through the end of its frame. They have to keep
    // their distance from it when the frame grows.
    #[test]
    fn call_arguments_stay_at_the_end_of_the_frame() {
        for bytes in testdata::all() {
            let (original, format) = open(&bytes);
            let mut file = original.clone();
            let id = function_named(&original, "many");
            let out = inject(&mut file, &format, id, InjectStubKind::LogEntry).unwrap();
            let (re, _) = open(&out);

            let old_frame = original.function_headers[id as usize].frame_size();
            let new_frame = re.function_headers[id as usize].frame_size();
            assert!(new_frame >= old_frame + STUB_REGISTERS);

            let before = code(&original, &format, id);
            let after = code(&re, &format, id);
            let (stub, body) = after.split_at(after.len() - before.len());
            let arguments = before
                .iter()
                .find_map(|i| frame_end_arguments(&format, i).unwrap())
                .expect("a call through the frame");
            let window = old_frame - CALL_FRAME_REGISTERS - arguments;
            let registers = |body: &[Instruction]| -> Vec<u32> {
                body.iter()
                    .flat_map(|i| &i.operands)
                    .filter(|o| o.ty == OperandType::Reg8)
                    .map(|o| o.value.as_u32().unwrap())
                    .collect()
            };
            let new_registers = registers(body);
            assert_eq!(registers(&before).len(), new_registers.len());
            for (old, new) in registers(&before).into_iter().zip(&new_registers) {
                if old >= window {
                    assert_eq!(old_frame - old, new_frame - new);
                } else {
                    assert_eq!(old, *new);
                }
            }

            let stub_registers = registers(stub);
            assert!(stub_registers.iter().all(|r| !new_registers.contains(r)));
            // The stub's own call window must stay clear of its registers too.
            let highest = stub_registers.iter().max().unwrap();
            assert!(highest + STUB_CALL_ARGS + CALL_FRAME_REGISTERS < new_frame);
        }
    }

    // A parsed large header does not carry the overflowed bit, so both the frame
    // and the read cache used to be written to the wrong place.
    #[test]
    fn a_large_legacy_header_gets_the_new_frame_size() {
        let (original, format) = open(&testdata::large_v96());
        let id = function_named(&original, "many");
        assert_eq!(original.function_headers[id as usize].param_count(), 131);
        assert_eq!(original.function_headers[id as usize].frame_size(), 21);

        let mut file = original.clone();
        let out = inject(&mut file, &format, id, InjectStubKind::LogEntry).unwrap();
        let (re, _) = open(&out);
        let header = &re.function_headers[id as usize];
        assert_eq!(header.param_count(), 131);
        assert_eq!(header.frame_size(), 24);
        let raw = HeaderLocation::locate(&re, &out, id).unwrap();
        assert!(raw.is_overflowed());
    }

    #[test]
    fn the_stub_does_not_reuse_a_read_cache_slot() {
        assert_eq!(reserve_read_cache(0, false), (1, 1));
        assert_eq!(reserve_read_cache(5, false), (6, 6));
        assert_eq!(reserve_read_cache(255, false), (0, 255));
        assert_eq!(reserve_read_cache(0, true), (1, 2));
        assert_eq!(reserve_read_cache(5, true), (5, 6));
        assert_eq!(reserve_read_cache(254, true), (254, 255));
        assert_eq!(reserve_read_cache(255, true), (0, 255));
    }

    #[test]
    fn a_function_out_of_registers_is_refused() {
        let format = BytecodeFormat::for_version(96).unwrap();
        let mut body = vec![
            instruction(&format, "LoadConstUndefined", &[253]).unwrap(),
            instruction(&format, "Call", &[0, 1, 2]).unwrap(),
        ];
        assert!(reserve_stub_registers(&format, &mut body, 255).is_err());
    }

    #[test]
    fn versions_without_a_break_check_jump_over_nothing() {
        let format = BytecodeFormat::for_version(60).unwrap();
        let nop = nop_instruction(&format).unwrap();
        assert_eq!(opcode_name(&format, &nop), "Jmp");
        assert_eq!(nop.operands[0].value, OperandValue::I8(2));
        assert_eq!(nop.length, 2);
    }

    #[test]
    fn inject_stub_grows_and_reparses() {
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
        let out = inject_stub(
            &mut file,
            &format,
            0,
            InjectStubKind::NopPad,
            &PatchOptions::default(),
        )
        .unwrap();
        assert!(verify_footer(&out));
        BytecodeFile::parse_auto(&out).expect("reparse after inject");
    }

    // Modern (v97+) headers keep the body region contiguous with a 4 byte aligned
    // FunctionInfo region after it, so a resize has to shift the tail by a 4
    // aligned amount and relocate every overflowed large header. Exercise a nop
    // and a log stub on a real v98 file and confirm both still parse.
    #[test]
    fn inject_stub_modern_v98_grows_and_reparses() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/react-native/v98/expressions/class_basic/bytecode.hbc"
        );
        if !crate::write::corpus_fixture_present(path) {
            return;
        }
        let bytes = std::fs::read(path).unwrap();
        let file0 = BytecodeFile::parse_auto(&bytes).unwrap();
        let format = BytecodeFormat::for_version(file0.header.version).unwrap();
        assert!(matches!(
            file0.header.function_header_layout,
            crate::format::FunctionHeaderLayout::Modern12
        ));

        for kind in [InjectStubKind::NopPad, InjectStubKind::LogEntry] {
            let mut file = file0.clone();
            let out = inject_stub(&mut file, &format, 0, kind, &PatchOptions::default()).unwrap();
            assert!(verify_footer(&out), "footer invalid for {kind:?}");
            let reparsed = BytecodeFile::parse_auto(&out)
                .unwrap_or_else(|e| panic!("reparse after modern inject {kind:?}: {e}"));
            // The body region and the FunctionInfo region that follows must both
            // still be reachable, so every function large header parses.
            assert_eq!(
                reparsed.function_headers.len(),
                file0.function_headers.len(),
                "function count changed for {kind:?}"
            );
        }
    }
}
