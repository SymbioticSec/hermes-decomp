use crate::analysis::rename_registers;
use crate::ir::{
    AssignTarget, BinaryOp, Binding, Constant, Expression, PropertyKey, Statement, UnaryOp, Value,
};
use crate::transforms::effects::Effects;
use std::collections::BTreeMap;

// Detect for-in loop patterns and rebuild them as `for (key in object)`.
//
// Hermes lowers `for (k in o)` to the property-enumeration opcodes
// (GetPNameList / GetNextPName). After IR build + structure recovery the shape is:
//
//   keys = Object.keys(o)                 // GetPNameList (our lowering)
//   if (keys === undefined) {             // JmpUndefined: no enumerable props
//   } else {
//     cur = keys[idx]                     // first GetNextPName (peeled to header)
//     while (!(cur === undefined)) {      // JmpUndefined: enumeration exhausted
//       <body using cur>                  // the back-edge re-runs GetNextPName
//     }
//   }
//
// The internal index/advance of GetNextPName has no source-level form, so we
// match this whole shape and emit `for (cur in o) { <body> }`, dropping the
// enumeration plumbing (the per-iteration fetch is implied by for-in semantics).
//
// A variable the loop updates adds register copies in front of the fetch, as the
// header block starts by saving the value the last turn left (`total = next`).
// They run before every fetch, the failing last one included.
pub fn detect_for_in_loops(stmts: Vec<Statement>) -> Vec<Statement> {
    let stmts = recurse(stmts);
    let mut result: Vec<Statement> = Vec::new();
    let mut i = 0;
    while i < stmts.len() {
        if i + 1 < stmts.len() {
            if let Some(for_in) = try_match_for_in(&stmts[i], &stmts[i + 1]) {
                result.extend(for_in);
                i += 2;
                continue;
            }
        }
        result.push(stmts[i].clone());
        i += 1;
    }
    result
}

// Recurse into nested blocks first so inner for-in loops are rebuilt too.
fn recurse(stmts: Vec<Statement>) -> Vec<Statement> {
    stmts
        .into_iter()
        .map(|stmt| match stmt {
            Statement::While { condition, body } => Statement::While {
                condition,
                body: detect_for_in_loops(body),
            },
            Statement::DoWhile { body, condition } => Statement::DoWhile {
                body: detect_for_in_loops(body),
                condition,
            },
            Statement::If {
                condition,
                then_body,
                else_body,
            } => Statement::If {
                condition,
                then_body: detect_for_in_loops(then_body),
                else_body: detect_for_in_loops(else_body),
            },
            Statement::For {
                init,
                condition,
                update,
                body,
            } => Statement::For {
                init,
                condition,
                update,
                body: detect_for_in_loops(body),
            },
            Statement::ForIn {
                variable,
                object,
                body,
            } => Statement::ForIn {
                variable,
                object,
                body: detect_for_in_loops(body),
            },
            Statement::ForOf {
                variable,
                iterable,
                body,
            } => Statement::ForOf {
                variable,
                iterable,
                body: detect_for_in_loops(body),
            },
            Statement::Block(inner) => Statement::Block(detect_for_in_loops(inner)),
            Statement::TryCatch {
                try_body,
                catch_param,
                catch_body,
                finally_body,
            } => Statement::TryCatch {
                try_body: detect_for_in_loops(try_body),
                catch_param,
                catch_body: detect_for_in_loops(catch_body),
                finally_body: detect_for_in_loops(finally_body),
            },
            other => other,
        })
        .collect()
}

// Match `keys = Object.keys(obj)` followed by the enumeration `if`.
fn try_match_for_in(keys_stmt: &Statement, if_stmt: &Statement) -> Option<Vec<Statement>> {
    // [0] keys_reg = Object.keys(obj)
    let (keys_reg, obj_expr) = match keys_stmt {
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(r)),
            value,
        } => (*r, is_object_keys_call(value)?),
        _ => return None,
    };

    // [1] if (keys_reg === undefined) { <after> } else { <loop>; <after> }
    let (after, else_body) = match if_stmt {
        Statement::If {
            condition,
            then_body,
            else_body,
        } if is_undefined_check_eq(condition, keys_reg) => (then_body, else_body),
        _ => return None,
    };

    // else_body: [copies]; cur_reg = keys_reg[idx]; [label]; while (!(cur_reg === undefined)) { body }
    let mut rest = else_body.iter();
    let mut copies = Vec::new();
    let cur_reg = loop {
        match rest.next()? {
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value,
            } if is_index_into(value, keys_reg) => break *r,
            copy @ Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(_)),
                value: Expression::Value(_),
            } => copies.push(copy.clone()),
            Statement::Comment(_) => {}
            _ => return None,
        }
    };
    // The key of one turn is out of scope in the next.
    let touches_enumeration = |stmt: &Statement| {
        let effects = Effects::of_stmt(stmt);
        [cur_reg, keys_reg].iter().any(|r| {
            let register = Binding::Register(*r);
            effects.reads.contains(&register) || effects.writes.contains(&register)
        })
    };
    if copies.iter().any(touches_enumeration) {
        return None;
    }

    // A label comment may sit between the peeled fetch and the loop. An inner
    // loop's `continue label0` needs it.
    let mut label = None;
    let mut body = loop {
        match rest.next()? {
            Statement::Comment(text) => label = Some(text.clone()),
            Statement::While { condition, body } if is_undefined_check_neq(condition, cur_reg) => {
                break body.clone();
            }
            // The single block that leads back to the header reads as an update.
            Statement::For {
                init: None,
                condition: Some(condition),
                update: Some(update),
                body,
            } if is_undefined_check_neq(condition, cur_reg) => {
                let mut body = body.clone();
                let update = std::slice::from_ref::<Statement>(update);
                run_before_next_turn(&mut body, update, label.as_deref());
                break body;
            }
            _ => return None,
        }
    };
    // Whatever follows the loop in the else branch has to be what the other
    // branch does too, e.g. the `continue` of an outer loop.
    let is_code = |s: &&Statement| !matches!(s, Statement::Comment(_));
    if !rest.filter(is_code).eq(after.iter().filter(is_code)) {
        return None;
    }

    // Strip the enumeration back-edge fetch (`cur = keys[idx]`) and the trailing
    // `continue`, then bind the loop variable.
    body.retain(|s| {
        !matches!(s, Statement::Comment(c) if c == "continue")
            && !is_assign_of_index(s, cur_reg, keys_reg)
    });
    if matches!(body.last(), Some(Statement::Continue(None))) {
        body.pop();
    }

    let mut result = Vec::new();
    let mut trailing = Vec::new();
    if !copies.is_empty() {
        if breaks_out(&body, label.as_deref(), true) {
            // A `break` leaves without the copies of the last fetch, so they
            // cannot go after the loop. Run them when a turn ends instead.
            result.extend(copies.iter().cloned());
            run_before_next_turn(&mut body, &copies, label.as_deref());
        } else {
            body.splice(0..0, copies.iter().cloned());
            trailing = copies;
        }
    }

    let var_name = format!("key{cur_reg}");
    let mut map = BTreeMap::new();
    map.insert(cur_reg, var_name.clone());
    let body = rename_registers(body, &map);

    result.extend(label.map(Statement::Comment));
    result.push(Statement::ForIn {
        variable: var_name,
        object: obj_expr,
        body: detect_for_in_loops(body),
    });
    result.extend(trailing);
    result.extend(after.iter().cloned());
    Some(result)
}

// Whether a jump names the loop that `comment` (`label0:`) stands in front of.
fn names_loop(target: &str, comment: Option<&str>) -> bool {
    comment.and_then(|c| c.strip_suffix(':')) == Some(target)
}

// Whether a `break` in `stmts` leaves the loop labelled `label`. `own` tells
// whether a plain `break` here is one of that loop's.
fn breaks_out(stmts: &[Statement], label: Option<&str>, own: bool) -> bool {
    stmts.iter().any(|stmt| match stmt {
        Statement::Break(None) => own,
        Statement::Break(Some(target)) => names_loop(target, label),
        Statement::If {
            then_body,
            else_body,
            ..
        } => breaks_out(then_body, label, own) || breaks_out(else_body, label, own),
        Statement::Block(body) => breaks_out(body, label, own),
        Statement::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => [try_body, catch_body, finally_body]
            .into_iter()
            .any(|body| breaks_out(body, label, own)),
        Statement::Switch { cases, default, .. } => {
            cases.iter().any(|(_, body)| breaks_out(body, label, false))
                || default
                    .as_ref()
                    .is_some_and(|body| breaks_out(body, label, false))
        }
        Statement::While { body, .. }
        | Statement::DoWhile { body, .. }
        | Statement::For { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::ForOf { body, .. } => breaks_out(body, label, false),
        _ => false,
    })
}

// Makes `extra` run whenever a turn of the loop whose body is `body` ends and
// the next one is due: at the end of the body, and before each `continue`.
fn run_before_next_turn(body: &mut Vec<Statement>, extra: &[Statement], label: Option<&str>) {
    run_before_continue(body, extra, label, true);
    if !matches!(
        body.last(),
        Some(
            Statement::Continue(_)
                | Statement::Break(_)
                | Statement::Return(_)
                | Statement::Throw(_)
        )
    ) {
        body.extend(extra.iter().cloned());
    }
}

fn run_before_continue(
    stmts: &mut Vec<Statement>,
    extra: &[Statement],
    label: Option<&str>,
    own: bool,
) {
    let mut out = Vec::with_capacity(stmts.len());
    for mut stmt in std::mem::take(stmts) {
        match &mut stmt {
            Statement::Continue(target) => {
                let here = match target {
                    None => own,
                    Some(target) => names_loop(target, label),
                };
                if here {
                    out.extend(extra.iter().cloned());
                }
            }
            Statement::If {
                then_body,
                else_body,
                ..
            } => {
                run_before_continue(then_body, extra, label, own);
                run_before_continue(else_body, extra, label, own);
            }
            Statement::Block(body) => run_before_continue(body, extra, label, own),
            Statement::TryCatch {
                try_body,
                catch_body,
                finally_body,
                ..
            } => {
                for body in [try_body, catch_body, finally_body] {
                    run_before_continue(body, extra, label, own);
                }
            }
            Statement::Switch { cases, default, .. } => {
                for body in cases.iter_mut().map(|(_, body)| body).chain(default) {
                    run_before_continue(body, extra, label, own);
                }
            }
            Statement::While { body, .. }
            | Statement::DoWhile { body, .. }
            | Statement::For { body, .. }
            | Statement::ForIn { body, .. }
            | Statement::ForOf { body, .. } => run_before_continue(body, extra, label, false),
            _ => {}
        }
        out.push(stmt);
    }
    *stmts = out;
}

// `Object.keys(obj)` -> Some(obj)
fn is_object_keys_call(expr: &Expression) -> Option<Expression> {
    if let Expression::Call { callee, arguments } = expr {
        if arguments.len() == 1 {
            if let Expression::Member {
                object,
                property: PropertyKey::Ident(prop),
                ..
            } = callee.as_ref()
            {
                if prop == "keys" {
                    if let Expression::Value(Value::Binding(Binding::Variable(name))) =
                        object.as_ref()
                    {
                        if name == "Object" {
                            return Some(arguments[0].clone());
                        }
                    }
                }
            }
        }
    }
    None
}

// `reg[<anything>]`, the GetNextPName lowering (property at the internal index).
fn is_index_into(expr: &Expression, base_reg: u32) -> bool {
    if let Expression::Member {
        object,
        property: PropertyKey::Computed(_),
        ..
    } = expr
    {
        if let Expression::Value(Value::Binding(Binding::Register(r))) = object.as_ref() {
            return *r == base_reg;
        }
    }
    false
}

fn is_assign_of_index(stmt: &Statement, dst_reg: u32, base_reg: u32) -> bool {
    if let Statement::Assign {
        target: AssignTarget::Binding(Binding::Register(r)),
        value,
    } = stmt
    {
        return *r == dst_reg && is_index_into(value, base_reg);
    }
    false
}

// `reg === undefined`
fn is_undefined_check_eq(expr: &Expression, reg: u32) -> bool {
    if let Expression::Binary {
        op: BinaryOp::StrictEq,
        left,
        right,
    } = expr
    {
        return touches_undefined(left, right, reg);
    }
    false
}

// `reg !== undefined` or `!(reg === undefined)`
fn is_undefined_check_neq(expr: &Expression, reg: u32) -> bool {
    match expr {
        Expression::Binary {
            op: BinaryOp::StrictNeq,
            left,
            right,
        } => touches_undefined(left, right, reg),
        Expression::Unary {
            op: UnaryOp::Not,
            operand,
        } => is_undefined_check_eq(operand, reg),
        _ => false,
    }
}

fn touches_undefined(left: &Expression, right: &Expression, reg: u32) -> bool {
    let is_reg = |e: &Expression| matches!(e, Expression::Value(Value::Binding(Binding::Register(r))) if *r == reg);
    let is_undef =
        |e: &Expression| matches!(e, Expression::Value(Value::Constant(Constant::Undefined)));
    (is_reg(left) && is_undef(right)) || (is_reg(right) && is_undef(left))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: u32 = 1;
    const KEY: u32 = 2;
    const TOTAL: u32 = 3;
    const NEXT: u32 = 4;

    fn reg(r: u32) -> Expression {
        Expression::register(r)
    }

    fn var(name: &str) -> Expression {
        Expression::Value(Value::Binding(Binding::Variable(name.to_string())))
    }

    fn no_more(r: u32) -> Expression {
        Expression::binary(
            BinaryOp::StrictEq,
            reg(r),
            Expression::constant(Constant::Undefined),
        )
    }

    fn step(value: &str) -> Statement {
        Statement::assign_reg(NEXT, var(value))
    }

    // keys = Object.keys(o); if (keys === undefined) { after } else { loop; after }
    fn enumeration(
        copies: Vec<Statement>,
        body: Vec<Statement>,
        after: Vec<Statement>,
    ) -> Vec<Statement> {
        let mut else_body = copies;
        else_body.push(Statement::assign_reg(
            KEY,
            Expression::index(reg(KEYS), reg(9)),
        ));
        else_body.push(Statement::Comment("label0:".to_string()));
        else_body.push(Statement::While {
            condition: Expression::unary(UnaryOp::Not, no_more(KEY)),
            body,
        });
        else_body.extend(after.iter().cloned());
        vec![
            Statement::assign_reg(
                KEYS,
                Expression::call(Expression::member(var("Object"), "keys"), vec![var("o")]),
            ),
            Statement::If {
                condition: no_more(KEYS),
                then_body: after,
                else_body,
            },
        ]
    }

    fn body_of(stmts: &[Statement]) -> &[Statement] {
        stmts
            .iter()
            .find_map(|s| match s {
                Statement::ForIn { body, .. } => Some(body.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no for..in: {stmts:#?}"))
    }

    #[test]
    fn a_plain_enumeration_is_a_for_in() {
        let out = detect_for_in_loops(enumeration(
            vec![],
            vec![step("x"), Statement::Continue(None)],
            vec![],
        ));
        assert_eq!(body_of(&out), [step("x")]);
        assert_eq!(out.len(), 2, "the label and the loop: {out:#?}");
    }

    #[test]
    fn the_saved_total_is_copied_on_every_turn_and_after_the_last() {
        // for (k in o) { total = next; next = x; } total = next;
        let copy = Statement::assign_reg(TOTAL, reg(NEXT));
        let out = detect_for_in_loops(enumeration(vec![copy.clone()], vec![step("x")], vec![]));
        assert_eq!(body_of(&out), [copy.clone(), step("x")]);
        assert_eq!(out.last(), Some(&copy));
    }

    #[test]
    fn a_break_skips_the_copy_the_header_would_make() {
        let copy = Statement::assign_reg(TOTAL, reg(NEXT));
        let leave = |jump: Statement| Statement::If {
            condition: var("c"),
            then_body: vec![jump],
            else_body: vec![],
        };
        let out = detect_for_in_loops(enumeration(
            vec![copy.clone()],
            vec![
                leave(Statement::Break(None)),
                leave(Statement::Continue(None)),
                step("x"),
            ],
            vec![],
        ));
        assert_eq!(out.first(), Some(&copy));
        assert!(matches!(out.last(), Some(Statement::ForIn { .. })));
        assert_eq!(
            body_of(&out),
            [
                leave(Statement::Break(None)),
                Statement::If {
                    condition: var("c"),
                    then_body: vec![copy.clone(), Statement::Continue(None)],
                    else_body: vec![],
                },
                step("x"),
                copy,
            ]
        );
    }

    #[test]
    fn a_jump_both_branches_end_in_follows_the_loop() {
        let next = Statement::Continue(None);
        let out = detect_for_in_loops(enumeration(vec![], vec![step("x")], vec![next.clone()]));
        assert_eq!(body_of(&out), [step("x")]);
        assert_eq!(out.last(), Some(&next));
    }

    #[test]
    fn code_only_one_branch_runs_prevents_the_match() {
        let mut stmts = enumeration(vec![], vec![step("x")], vec![]);
        if let Some(Statement::If { then_body, .. }) = stmts.last_mut() {
            then_body.push(step("y"));
        }
        assert_eq!(detect_for_in_loops(stmts.clone()), stmts);
    }

    #[test]
    fn a_copy_of_the_previous_key_prevents_the_match() {
        let copy = Statement::assign_reg(TOTAL, reg(KEY));
        let stmts = enumeration(vec![copy], vec![step("x")], vec![]);
        assert_eq!(detect_for_in_loops(stmts.clone()), stmts);
    }
}
