// Parse HASM text (our disasm dialect) back into instructions.

use std::collections::HashMap;
use std::str::Chars;

use crate::error::{Error, Result};
use crate::file::{BytecodeFile, Instruction};
use crate::opcode::{BytecodeFormat, InstructionDef, Operand, OperandType, OperandValue};
use crate::util::escape_js_string;
use crate::write::encode::instruction_length;

use super::{HasmFunction, HasmModule};

// Parse a single function body in our disasm dialect into instructions.
//
// Accepts lines like:
//   0000  LoadConstUndefined r0
//   LoadConstString r1, "hello"
//   JmpTrue done, r0
//   done:
//   Ret r0
//
// Branch operands name a label. `L27` is a label like any other, not byte offset
// 27: it is resolved to the instruction the label stands in front of, wherever
// inserted or deleted lines have moved that instruction.
//
// `string_lookup` maps literal content → string id (from the host BytecodeFile).
pub fn parse_hasm_function(
    text: &str,
    format: &BytecodeFormat,
    string_lookup: &HashMap<String, u32>,
) -> Result<Vec<Instruction>> {
    assemble_text(text, format, string_lookup, None)
}

// One instruction line: opcode byte plus operand tokens.
struct Statement {
    opcode: u8,
    operands: Vec<String>,
}

// What branch operands can refer to, as statement indices.
#[derive(Default)]
struct Labels {
    declared: HashMap<String, usize>,
    // Offset column of a line → its statement, None when several lines share it.
    //
    // The disassembler does not print a label line for every branch target (the
    // default case of a switch may lack one), but the offset column still says
    // which line `L<offset>` meant.
    printed: HashMap<u32, Option<usize>>,
}

impl Labels {
    fn declare(&mut self, name: &str, statement: usize) -> Result<()> {
        if self.declared.insert(name.to_string(), statement).is_some() {
            return Err(Error::Write(format!("duplicate label {name}")));
        }
        Ok(())
    }

    fn resolve(&self, token: &str) -> Result<usize> {
        if let Some(&statement) = self.declared.get(token) {
            return Ok(statement);
        }
        let printed = token
            .strip_prefix('L')
            .and_then(|digits| digits.parse::<u32>().ok())
            .and_then(|offset| self.printed.get(&offset).copied());
        match printed {
            Some(Some(statement)) => Ok(statement),
            Some(None) => Err(Error::Write(format!(
                "label {token} is not declared and several lines carry that offset"
            ))),
            None => Err(Error::Write(format!("unknown label {token}"))),
        }
    }
}

// Two-pass assembly: collect statements and labels, then lay the statements out
// and compute every branch relative to its final position.
fn assemble_text(
    text: &str,
    format: &BytecodeFormat,
    string_lookup: &HashMap<String, u32>,
    string_count: Option<usize>,
) -> Result<Vec<Instruction>> {
    // Opcode name → opcode byte (first definition wins; names are unique per version).
    let mut name_to_op: HashMap<String, u8> = HashMap::new();
    for def in &format.definitions {
        if def.name != "<invalid>" {
            name_to_op.entry(def.name.clone()).or_insert(def.opcode);
        }
    }

    let (mut statements, labels) = parse_statements(text, format, &name_to_op)?;
    let offsets = lay_out_statements(&mut statements, &labels, format)?;

    let mut out = Vec::with_capacity(statements.len());
    for (index, statement) in statements.iter().enumerate() {
        let def = &format.definitions[statement.opcode as usize];
        let mut operands = Vec::with_capacity(def.operand_types.len());
        for (token, &ty) in statement.operands.iter().zip(&def.operand_types) {
            let value = match ty {
                OperandType::Addr8 | OperandType::Addr32 => {
                    let distance = branch_distance(&offsets, index, token, &labels)?;
                    if ty == OperandType::Addr8 {
                        OperandValue::I8(i8::try_from(distance).map_err(|_| {
                            Error::Write(format!("branch to {token} is out of Addr8 range"))
                        })?)
                    } else {
                        OperandValue::I32(distance)
                    }
                }
                _ => parse_operand_token(token, ty, string_lookup, string_count)?,
            };
            operands.push(Operand { ty, value });
        }
        out.push(Instruction {
            offset: offsets[index],
            opcode: statement.opcode,
            operands,
            length: instruction_length(def),
        });
    }
    Ok(out)
}

fn parse_statements(
    text: &str,
    format: &BytecodeFormat,
    name_to_op: &HashMap<String, u8>,
) -> Result<(Vec<Statement>, Labels)> {
    let mut statements = Vec::new();
    let mut labels = Labels::default();

    for line in text.lines() {
        let mut rest = strip_comment(line).trim();
        if is_banner(rest) {
            continue;
        }
        while let Some((name, after)) = split_label(rest) {
            labels.declare(name, statements.len())?;
            rest = after.trim_start();
        }
        // Optional hex offset prefix "0000  " or "0x0000 "
        if let Some((offset, after)) = split_offset_prefix(rest, name_to_op) {
            labels
                .printed
                .entry(offset)
                .and_modify(|statement| *statement = None)
                .or_insert(Some(statements.len()));
            rest = after;
        }
        if rest.is_empty() {
            continue;
        }

        let mut operands = split_mnemonic_operands(rest);
        let mnemonic = operands.remove(0);
        let opcode = *name_to_op
            .get(&mnemonic)
            .ok_or_else(|| Error::Write(format!("unknown mnemonic: {mnemonic}")))?;
        let expected = format.definitions[opcode as usize].operand_types.len();
        if operands.len() != expected {
            return Err(Error::Write(format!(
                "{mnemonic}: expected {expected} operands, got {} ({operands:?})",
                operands.len(),
            )));
        }
        statements.push(Statement { opcode, operands });
    }
    Ok((statements, labels))
}

// Offset of every statement plus the end of the body. A short branch whose target
// has moved out of reach is replaced by its `Long` form, which moves everything
// after it, so repeat until nothing changes.
fn lay_out_statements(
    statements: &mut [Statement],
    labels: &Labels,
    format: &BytecodeFormat,
) -> Result<Vec<u32>> {
    loop {
        let mut offsets = Vec::with_capacity(statements.len() + 1);
        let mut offset = 0u32;
        offsets.push(offset);
        for statement in statements.iter() {
            let length = instruction_length(&format.definitions[statement.opcode as usize]);
            offset = offset
                .checked_add(length)
                .ok_or_else(|| Error::Write("function body too large".into()))?;
            offsets.push(offset);
        }

        let mut widened = false;
        for (index, statement) in statements.iter_mut().enumerate() {
            let def = &format.definitions[statement.opcode as usize];
            let Some(address) = def
                .operand_types
                .iter()
                .position(|ty| *ty == OperandType::Addr8)
            else {
                continue;
            };
            let token = &statement.operands[address];
            let distance = branch_distance(&offsets, index, token, labels)?;
            if i8::try_from(distance).is_err() {
                statement.opcode = long_form(format, def).ok_or_else(|| {
                    Error::Write(format!(
                        "{}: {token} is {distance} bytes away and there is no long form",
                        def.name
                    ))
                })?;
                widened = true;
            }
        }
        if !widened {
            return Ok(offsets);
        }
    }
}

// Distance from the start of statement `index` to the label `token`.
fn branch_distance(offsets: &[u32], index: usize, token: &str, labels: &Labels) -> Result<i32> {
    let target = labels.resolve(token)?;
    // The last offset is the end of the body, where there is nothing to run.
    if target + 1 >= offsets.len() {
        return Err(Error::Write(format!(
            "label {token} is not followed by an instruction"
        )));
    }
    let distance = i64::from(offsets[target]) - i64::from(offsets[index]);
    i32::try_from(distance)
        .map_err(|_| Error::Write(format!("branch to {token} is out of Addr32 range")))
}

// The `Long` twin of a branch: same operands with a 32 bit address.
fn long_form(format: &BytecodeFormat, def: &InstructionDef) -> Option<u8> {
    let name = format!("{}Long", def.name);
    format
        .definitions
        .iter()
        .find(|long| {
            long.name == name
                && long.operand_types.len() == def.operand_types.len()
                && long
                    .operand_types
                    .iter()
                    .zip(&def.operand_types)
                    .all(|(l, s)| l == s || (*l == OperandType::Addr32 && *s == OperandType::Addr8))
        })
        .map(|long| long.opcode)
}

// Function headings and `;` comment lines, which carry no instruction.
fn is_banner(line: &str) -> bool {
    line.starts_with("function ")
        || line.starts_with(';')
        || (line.starts_with("Function") && split_label(line).is_none())
}

// Split `name: rest` into the label name and what follows the colon.
fn split_label(line: &str) -> Option<(&str, &str)> {
    let (name, rest) = line.split_once(':')?;
    let mut chars = name.chars();
    let head = chars.next()?;
    let is_symbol = |c: char| matches!(c, '_' | '.' | '$');
    let valid = (head.is_ascii_alphabetic() || is_symbol(head))
        && chars.all(|c| c.is_ascii_alphanumeric() || is_symbol(c));
    valid.then_some((name, rest))
}

// Parse multi-function disasm text (best-effort). Functions start with
// `function N:` or `; fn#N`.
pub fn parse_hasm(text: &str) -> Result<HasmModule> {
    // Without format/string table we only split function text; full parse needs
    // parse_hasm_with_context.
    let mut functions = Vec::new();
    let mut current_id = 0u32;
    let mut current_name = None;
    let mut buf = String::new();

    let flush = |id: u32, name: &Option<String>, buf: &str, functions: &mut Vec<HasmFunction>| {
        if buf.trim().is_empty() {
            return;
        }
        functions.push(HasmFunction {
            id,
            name: name.clone(),
            instructions: Vec::new(), // filled by parse_hasm_with_context
            exception_handlers: Vec::new(),
        });
        // store raw text in name field temporarily? keep empty body
        let _ = buf;
    };

    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("function ") {
            if !buf.is_empty() {
                functions.push(HasmFunction {
                    id: current_id,
                    name: current_name.take(),
                    instructions: Vec::new(),
                    exception_handlers: Vec::new(),
                });
                buf.clear();
            }
            // function 3: or function foo (bar):
            if let Some(id_str) = rest.split(':').next() {
                if let Ok(id) = id_str.trim().parse::<u32>() {
                    current_id = id;
                }
            }
            continue;
        }
        if t.starts_with("; fn#") {
            if !buf.is_empty() {
                functions.push(HasmFunction {
                    id: current_id,
                    name: current_name.take(),
                    instructions: Vec::new(),
                    exception_handlers: Vec::new(),
                });
                buf.clear();
            }
            // ; fn#2 "gen" ...
            if let Some(num) = t.strip_prefix("; fn#") {
                let id_part = num.split_whitespace().next().unwrap_or("0");
                current_id = id_part.parse().unwrap_or(0);
                if let Some(q) = t.find('"') {
                    let rest = &t[q + 1..];
                    if let Some(end) = rest.find('"') {
                        current_name = Some(rest[..end].to_string());
                    }
                }
            }
            continue;
        }
        buf.push_str(line);
        buf.push('\n');
    }
    if !buf.is_empty() {
        functions.push(HasmFunction {
            id: current_id,
            name: current_name,
            instructions: Vec::new(),
            exception_handlers: Vec::new(),
        });
    }
    let _ = flush;
    Ok(HasmModule {
        version: None,
        functions,
    })
}

// Parse function body text with full context (format + host file for strings).
pub fn parse_hasm_with_context(
    text: &str,
    format: &BytecodeFormat,
    file: &BytecodeFile,
) -> Result<Vec<Instruction>> {
    let mut lookup = HashMap::new();
    for (i, s) in file.strings.iter().enumerate() {
        lookup.entry(s.value.clone()).or_insert(i as u32);
    }
    assemble_text(text, format, &lookup, Some(file.strings.len()))
}

// Cut a trailing `//` comment, ignoring slashes inside string literals.
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if in_str {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_str = false,
                _ => {}
            }
        } else if c == '"' {
            in_str = true;
        } else if line[i..].starts_with("//") {
            return &line[..i];
        }
    }
    line
}

// Split a leading offset column off a line: its value and the instruction text.
fn split_offset_prefix<'a>(line: &'a str, known: &HashMap<String, u8>) -> Option<(u32, &'a str)> {
    let t = line.trim_start();
    // An offset prefix is a token of its own: `0000  Mnemonic` or `0x0000 Mnemonic`.
    let (run, rest) = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(body) => {
            let end = body
                .find(|c: char| !c.is_ascii_hexdigit())
                .unwrap_or(body.len());
            (&body[..end], &body[end..])
        }
        None => {
            let end = t.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(t.len());
            (&t[..end], &t[end..])
        }
    };
    if run.is_empty() {
        return None;
    }
    // The run has to end the token. `A` through `F` are hex digits just as much as
    // `0` through `9`, so without this check a mnemonic that starts with one lost
    // its opening letters: `CreateEnvironment` was read as `reateEnvironment` and
    // `Call1` as `ll1`, which hit 83 of the 290 mnemonics.
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    // `Add`, `Add32` and `Dec` are spelled entirely with hex digits, so a line
    // opening with one of them is an instruction rather than an offset.
    if known.contains_key(run) {
        return None;
    }
    let offset = u32::from_str_radix(run, 16).ok()?;
    let rest = rest.trim_start();
    rest.starts_with(|c: char| c.is_ascii_alphabetic())
        .then_some((offset, rest))
}

fn split_mnemonic_operands(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut escaped = false;
    let mut chars = line.chars().peekable();
    // First token: mnemonic
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            break;
        }
        cur.push(c);
        chars.next();
    }
    if !cur.is_empty() {
        parts.push(cur);
        cur = String::new();
    }
    // Skip whitespace
    while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
        chars.next();
    }
    // Remaining: comma-separated operands
    for c in chars {
        if in_str {
            // An escaped quote does not close the literal, so a comma after it
            // still belongs to the string.
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_str = false,
                _ => {}
            }
        } else if c == '"' {
            in_str = true;
        } else if c == ',' {
            parts.push(cur.trim().to_string());
            cur.clear();
            continue;
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

// Parse any operand but a branch target, which needs the final layout.
//
// A value the operand cannot hold is an error: truncating it would silently
// assemble a different instruction.
fn parse_operand_token(
    tok: &str,
    ty: OperandType,
    strings: &HashMap<String, u32>,
    string_count: Option<usize>,
) -> Result<OperandValue> {
    let tok = tok.trim();
    match ty {
        OperandType::Reg8 | OperandType::Reg32 => {
            let v: u32 = tok
                .strip_prefix(['r', 'R'])
                .ok_or_else(|| Error::Write(format!("expected register, got {tok}")))?
                .parse()
                .map_err(|_| Error::Write(format!("bad register {tok}")))?;
            sized_uint(v, ty, tok)
        }
        OperandType::Addr8 | OperandType::Addr32 => Err(Error::Write(format!(
            "address operand {tok} outside of a branch"
        ))),
        OperandType::UInt8S | OperandType::UInt16S | OperandType::UInt32S => {
            // String literal or numeric id
            let id = if tok.starts_with('"') {
                let unquoted = unquote(tok)?;
                strings.get(&unquoted).copied().ok_or_else(|| {
                    Error::Write(format!(
                        "string not in table: {}",
                        escape_js_string(&unquoted)
                    ))
                })?
            } else {
                parse_u32(tok)?
            };
            if let Some(count) = string_count.filter(|&count| id as usize >= count) {
                return Err(Error::Write(format!(
                    "string id {id} out of range: the file has {count} strings"
                )));
            }
            sized_uint(id, ty, tok)
        }
        OperandType::UInt8 | OperandType::UInt16 | OperandType::UInt32 => {
            sized_uint(parse_u32(tok)?, ty, tok)
        }
        OperandType::Imm32 => {
            let v: i32 = tok
                .parse()
                .map_err(|_| Error::Write(format!("bad imm {tok}")))?;
            Ok(OperandValue::I32(v))
        }
        OperandType::Double => {
            let v: f64 = tok
                .parse()
                .map_err(|_| Error::Write(format!("bad double {tok}")))?;
            Ok(OperandValue::F64(v))
        }
    }
}

fn parse_u32(tok: &str) -> Result<u32> {
    let parsed = match tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => tok.parse(),
    };
    parsed.map_err(|e| Error::Write(format!("bad uint {tok}: {e}")))
}

// `v` in the width of operand type `ty`, or an error when it does not fit.
fn sized_uint(v: u32, ty: OperandType, tok: &str) -> Result<OperandValue> {
    let too_large = || Error::Write(format!("operand {tok} (value {v}) does not fit in {ty:?}"));
    match ty {
        OperandType::Reg8 | OperandType::UInt8 | OperandType::UInt8S => u8::try_from(v)
            .map(OperandValue::U8)
            .map_err(|_| too_large()),
        OperandType::UInt16 | OperandType::UInt16S => u16::try_from(v)
            .map(OperandValue::U16)
            .map_err(|_| too_large()),
        _ => Ok(OperandValue::U32(v)),
    }
}

// Decode a quoted literal, the inverse of `escape_js_string` plus the other
// JavaScript escapes someone may write by hand.
fn unquote(tok: &str) -> Result<String> {
    let bad = |why: &str| Error::Write(format!("{why} in string literal {tok}"));
    let mut chars = tok
        .trim()
        .strip_prefix('"')
        .ok_or_else(|| Error::Write(format!("expected quoted string, got {tok}")))?
        .chars();
    let mut out = String::new();
    loop {
        match chars.next().ok_or_else(|| bad("missing closing quote"))? {
            '"' => break,
            '\\' => {
                let escape = chars.next().ok_or_else(|| bad("unfinished escape"))?;
                out.push(match escape {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'v' => '\u{b}',
                    '0' => '\0',
                    '\\' | '"' | '\'' | '/' => escape,
                    'x' => take_hex(&mut chars, 2)
                        .and_then(char::from_u32)
                        .ok_or_else(|| bad("bad \\x escape"))?,
                    'u' => take_unicode_escape(&mut chars).ok_or_else(|| bad("bad \\u escape"))?,
                    _ => return Err(bad("unknown escape")),
                });
            }
            c => out.push(c),
        }
    }
    if !chars.as_str().is_empty() {
        return Err(bad("text after the closing quote"));
    }
    Ok(out)
}

// Read exactly `digits` hex digits.
fn take_hex(chars: &mut Chars<'_>, digits: usize) -> Option<u32> {
    (0..digits).try_fold(0, |value, _| Some(value * 16 + chars.next()?.to_digit(16)?))
}

// What follows `\u`: four hex digits, a surrogate pair of two such escapes, or a
// braced code point of up to six digits.
fn take_unicode_escape(chars: &mut Chars<'_>) -> Option<char> {
    if let Some(rest) = chars.as_str().strip_prefix('{') {
        let (digits, after) = rest.split_once('}')?;
        if digits.is_empty() || digits.len() > 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *chars = after.chars();
        return char::from_u32(u32::from_str_radix(digits, 16).ok()?);
    }
    let unit = take_hex(chars, 4)?;
    if !(0xd800..0xdc00).contains(&unit) {
        return char::from_u32(unit);
    }
    *chars = chars.as_str().strip_prefix("\\u")?.chars();
    let low = take_hex(chars, 4)?;
    if !(0xdc00..0xe000).contains(&low) {
        return None;
    }
    char::from_u32(0x1_0000 + ((unit - 0xd800) << 10) + (low - 0xdc00))
}

#[cfg(test)]
mod offset_prefix_tests {
    use super::split_offset_prefix;
    use std::collections::HashMap;

    fn strip_offset_prefix<'a>(line: &'a str, known: &HashMap<String, u8>) -> Option<&'a str> {
        split_offset_prefix(line, known).map(|(_, rest)| rest)
    }

    fn known() -> HashMap<String, u8> {
        ["Add", "Add32", "Dec", "Call1", "CreateEnvironment", "Ret"]
            .iter()
            .enumerate()
            .map(|(i, n)| ((*n).to_string(), i as u8))
            .collect()
    }

    #[test]
    fn a_mnemonic_starting_with_hex_letters_is_left_whole() {
        // `A` through `F` are hex digits just as much as `0` through `9`, so the
        // opening letters of these were consumed as if they were an offset.
        for line in [
            "CreateEnvironment    Reg8:1",
            "Call1 r1, r2",
            "BitAnd r0, r1, r2",
            "Catch r0",
            "DeclareGlobalVar \"x\"",
            "AddEmptyString r0, r1",
        ] {
            assert_eq!(
                strip_offset_prefix(line, &known()),
                None,
                "no offset should be stripped from {line:?}"
            );
        }
    }

    #[test]
    fn a_real_offset_prefix_is_still_stripped() {
        // The disassembler writes offsets as four zero padded hex digits, so a
        // large one legitimately starts with a letter.
        assert_eq!(
            strip_offset_prefix("0000  Ret r0", &known()),
            Some("Ret r0")
        );
        assert_eq!(
            strip_offset_prefix("01a4  Ret r0", &known()),
            Some("Ret r0")
        );
        assert_eq!(
            strip_offset_prefix("abcd  Ret r0", &known()),
            Some("Ret r0")
        );
        assert_eq!(strip_offset_prefix("0x1f Ret r0", &known()), Some("Ret r0"));
    }

    #[test]
    fn the_offset_column_is_read_as_hex() {
        assert_eq!(
            split_offset_prefix("01a4  Ret r0", &known()),
            Some((0x1a4, "Ret r0"))
        );
    }

    #[test]
    fn a_mnemonic_spelled_entirely_in_hex_digits_is_not_an_offset() {
        // These three are the only mnemonics made up solely of hex digits, so the
        // whitespace rule alone would read them as an offset.
        assert_eq!(strip_offset_prefix("Add r0, r1, r2", &known()), None);
        assert_eq!(strip_offset_prefix("Add32 r0, r1, r2", &known()), None);
        assert_eq!(strip_offset_prefix("Dec r0, r1", &known()), None);
    }

    #[test]
    fn lines_without_an_offset_or_a_mnemonic_are_untouched() {
        assert_eq!(strip_offset_prefix("0000", &known()), None);
        assert_eq!(strip_offset_prefix("", &known()), None);
        assert_eq!(strip_offset_prefix("0000  ", &known()), None);
    }
}

#[cfg(test)]
mod hand_written_hasm_tests {
    use super::parse_hasm_function;
    use crate::opcode::BytecodeFormat;
    use std::collections::HashMap;

    fn parse(text: &str) -> Vec<String> {
        let format = BytecodeFormat::for_version(98).expect("v98 table");
        let lookup = HashMap::new();
        let insns = parse_hasm_function(text, &format, &lookup).expect("parses");
        insns
            .iter()
            .map(|i| {
                format
                    .definitions
                    .get(i.opcode as usize)
                    .map(|d| d.name.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn a_file_without_offsets_keeps_whole_mnemonics() {
        // What the reporter wrote by hand. Before the fix the leading hex digit
        // letters were eaten as an offset, so `Call2` reached the opcode lookup as
        // `ll2` and the whole file was rejected.
        let text = "\
LoadParam r2, 1
Call2 r1, r1, r3, r2
Dec r0, r1
Ret r2
";
        assert_eq!(parse(text), vec!["LoadParam", "Call2", "Dec", "Ret"]);
    }

    #[test]
    fn the_same_file_with_offsets_parses_identically() {
        let text = "\
0000  LoadParam r2, 1
0003  Call2 r1, r1, r3, r2
0008  Dec r0, r1
000b  Ret r2
";
        assert_eq!(parse(text), vec!["LoadParam", "Call2", "Dec", "Ret"]);
    }

    #[test]
    fn mnemonics_spelled_entirely_in_hex_digits_survive() {
        // `Add` and `Dec` are made only of hex digits, so a rule based on the
        // trailing whitespace alone would read them as an offset.
        let text = "\
Add r0, r1, r2
Dec r0, r1
Ret r0
";
        assert_eq!(parse(text), vec!["Add", "Dec", "Ret"]);
    }
}

#[cfg(test)]
mod label_tests {
    use super::parse_hasm_function;
    use crate::error::Result;
    use crate::file::Instruction;
    use crate::opcode::BytecodeFormat;
    use std::collections::HashMap;

    fn format() -> BytecodeFormat {
        BytecodeFormat::for_version(96).expect("v96 table")
    }

    fn assemble(text: &str) -> Result<Vec<Instruction>> {
        parse_hasm_function(text, &format(), &HashMap::new())
    }

    // Absolute target of the branch at `index`.
    fn target(body: &[Instruction], index: usize) -> i64 {
        let insn = &body[index];
        let rel = insn
            .operands
            .iter()
            .find_map(|o| o.value.as_i32())
            .expect("branch operand");
        i64::from(insn.offset) + i64::from(rel)
    }

    fn name(insn: &Instruction) -> String {
        format().definitions[insn.opcode as usize].name.clone()
    }

    #[test]
    fn numeric_and_named_labels_resolve_alike() {
        for label in ["L5", "loop_start", ".done", "$x"] {
            let body = assemble(&format!(
                "LoadParam r0, 1\nJmpTrue {label}, r0\nLoadConstUndefined r0\n{label}:\nRet r0\n"
            ))
            .unwrap();
            assert_eq!(target(&body, 1), i64::from(body[3].offset), "{label}");
        }
    }

    #[test]
    fn a_numeric_label_follows_its_line_when_code_is_inserted() {
        let original = "\
0000  LoadParam r0, 1
0003  JmpTrue L8, r0
0006  LoadConstUndefined r0
L8:
0008  Ret r0
";
        assert_eq!(target(&assemble(original).unwrap(), 1), 8);

        let grown = original.replace("0006  ", "LoadConstNull r0\nLoadConstTrue r0\n0006  ");
        let body = assemble(&grown).unwrap();
        assert_eq!(body[5].offset, 12);
        assert_eq!(target(&body, 1), 12);

        let shrunk = original.replace("0006  LoadConstUndefined r0\n", "");
        assert_eq!(target(&assemble(&shrunk).unwrap(), 1), 6);
    }

    #[test]
    fn backward_branches_are_relocated() {
        let body = assemble(
            "LoadConstZero r0\nagain:\nAsyncBreakCheck\nInc r0, r0\nJmpTrue again, r0\nRet r0\n",
        )
        .unwrap();
        assert_eq!(target(&body, 3), i64::from(body[1].offset));
    }

    // The disassembler prints no label line for a switch default.
    #[test]
    fn an_undeclared_numeric_label_falls_back_to_the_offset_column() {
        let text = "\
LoadConstNull r1
0000  Jmp L4
0002  LoadConstUndefined r0
0004  Ret r0
";
        let body = assemble(text).unwrap();
        assert_eq!(target(&body, 1), i64::from(body[3].offset));

        let ambiguous = text.replace("0002", "0004");
        assert!(assemble(&ambiguous).is_err());
    }

    #[test]
    fn labels_may_share_a_line_with_code_and_with_each_other() {
        let body = assemble("Jmp b\na:\nb: LoadConstNull r0\nJmp a\nRet r0\n").unwrap();
        assert_eq!(target(&body, 0), 2);
        assert_eq!(target(&body, 2), 2);
    }

    #[test]
    fn unusable_labels_are_errors() {
        for text in [
            "Jmp L27\nRet r0\n",
            "Jmp nowhere\nRet r0\n",
            "a:\nRet r0\na:\nRet r0\n",
            "Jmp end\nRet r0\nend:\n",
        ] {
            assert!(assemble(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_branch_pushed_out_of_range_becomes_its_long_form() {
        let near = format!("Jmp out\n{}out:\nRet r0\n", "LoadConstNull r0\n".repeat(62));
        let body = assemble(&near).unwrap();
        assert_eq!(name(&body[0]), "Jmp");
        assert_eq!(target(&body, 0), 126);

        let far = near.replace("out:\n", "LoadConstNull r0\nout:\n");
        let body = assemble(&far).unwrap();
        assert_eq!(name(&body[0]), "JmpLong");
        assert_eq!(body[1].offset, 5);
        assert_eq!(target(&body, 0), i64::from(body[64].offset));
    }
}

#[cfg(test)]
mod operand_tests {
    use super::{parse_hasm_function, split_mnemonic_operands, strip_comment, unquote};
    use crate::error::Result;
    use crate::file::Instruction;
    use crate::opcode::{BytecodeFormat, OperandValue};
    use crate::util::escape_js_string;
    use std::collections::HashMap;

    fn assemble(text: &str) -> Result<Vec<Instruction>> {
        let format = BytecodeFormat::for_version(96).expect("v96 table");
        let strings = HashMap::from([("near".to_string(), 7), ("far".to_string(), 70_000)]);
        parse_hasm_function(text, &format, &strings)
    }

    #[test]
    fn values_wider_than_their_operand_are_rejected() {
        for text in [
            "LoadConstUInt8 r300, 7",
            "LoadConstUInt8 r1, 519",
            "LoadConstUInt8 r1, 0x100",
            "LoadConstUInt8 r1, -1",
            "GetByIdShort r0, r1, 1, 256",
            "LoadConstString r1, 65536",
            "LoadConstString r1, \"far\"",
            "LoadConstStringLongIndex r1, 4294967296",
            "LoadConstInt r1, 2147483648",
        ] {
            assert!(assemble(text).is_err(), "{text}");
        }
        let body = assemble("LoadConstUInt8 r255, 255\nLoadConstString r0, \"near\"\n").unwrap();
        assert_eq!(body[0].operands[0].value, OperandValue::U8(255));
        assert_eq!(body[0].operands[1].value, OperandValue::U8(255));
        assert_eq!(body[1].operands[1].value, OperandValue::U16(7));
    }

    #[test]
    fn unquote_decodes_every_escape_the_disassembler_writes() {
        for value in [
            "plain",
            "caf\u{e9}",
            "\u{20ac}\u{1f600}",
            "nul\0then1",
            "tab\tnl\ncr\r",
            "quote\" back\\slash",
            "\u{1}\u{7f}",
        ] {
            assert_eq!(unquote(&escape_js_string(value)).unwrap(), value);
        }
        assert_eq!(unquote(r#""\u00E9\xe9\01""#).unwrap(), "\u{e9}\u{e9}\u{0}1");
        assert_eq!(unquote(r#""\uD83D\uDE00""#).unwrap(), "\u{1f600}");
    }

    #[test]
    fn malformed_literals_are_errors() {
        for literal in [
            r#""\u12""#,
            r#""\uZZZZ""#,
            r#""\uD83D""#,
            r#""\uD83Dx""#,
            r#""\u{110000}""#,
            r#""\u{}""#,
            r#""\x1""#,
            r#""\q""#,
            r#""open"#,
            r#""escaped end\""#,
            r#""a"b"#,
            "bare",
        ] {
            assert!(unquote(literal).is_err(), "{literal}");
        }
    }

    #[test]
    fn an_escaped_quote_does_not_end_the_operand() {
        assert_eq!(
            split_mnemonic_operands(r#"Op r0, "say \"hi\", ok", "\\", 3"#),
            ["Op", "r0", r#""say \"hi\", ok""#, r#""\\""#, "3"]
        );
        assert_eq!(strip_comment(r#"Op "\\" // note"#), r#"Op "\\" "#);
        assert_eq!(
            strip_comment(r#"Op "a\" // b" // note"#),
            r#"Op "a\" // b" "#
        );
    }
}
