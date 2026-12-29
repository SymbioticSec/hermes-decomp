use crate::ir::{stmt_uses_register, AssignTarget, Binding, Expression, Statement, Value};
use std::collections::HashMap;

pub(super) fn remove_dead_assignments(stmts: Vec<Statement>) -> Vec<Statement> {
    // A store `X = value` is dead when, scanning forward in this flat sequence, a
    // later statement overwrites X before anything reads it. The scan stops at the
    // first control-flow statement (if/loop/return/...), which could read X in a
    // branch, so only straight-line runs are considered (safe and covers the Metro
    // bootstrap's flat `__d(...)` list). A dead pure store is dropped entirely; a
    // dead store of a side-effecting call keeps the call and drops the target.
    let n = stmts.len();
    let mut dead: Vec<bool> = vec![false; n];
    let index = OverwriteIndex::new(&stmts);
    for (i, stmt) in stmts.iter().enumerate() {
        if let Statement::Assign { target, .. } = stmt {
            if let Some(key) = target_key(target) {
                if index.overwritten_before_read(&stmts, i + 1, &key) {
                    dead[i] = true;
                }
            }
        }
    }

    let mut result = Vec::with_capacity(n);
    for (i, stmt) in stmts.into_iter().enumerate() {
        if dead[i] {
            let Statement::Assign { target, value } = stmt else {
                unreachable!()
            };
            if is_trivial_value(&value) {
                // A pure copy or scalar constant carries no data, so a dead store of
                // it is pure noise and is dropped.
                continue;
            }
            // A literal object/array/string carries data a reader wants to see, so
            // the whole assignment is kept even when the store is dead. Register
            // reuse collapses several distinct literals onto one variable (`obj =
            // {A}; obj = {B}; exports = {a: obj, b: obj}`), and dropping the
            // overwritten ones would delete the A and B objects entirely. This holds
            // even when the literal reports side effects: an object whose method body
            // calls `require` (`{ inlineRequire() { return require(N) } }`) is side
            // effecting by that measure, but defining it runs nothing, so it must be
            // kept as an assignment rather than turned into a no-op object statement.
            if is_literal_data(&value) || !value.has_side_effects() {
                result.push(Statement::Assign { target, value });
                continue;
            }
            // A dead store of a bare side-effecting call keeps the call, drops the
            // target (`nativePerformanceNowResult = __d(...)` becomes `__d(...)`).
            result.push(Statement::Expr(value));
            continue;
        }
        let optimized = match stmt {
            Statement::If {
                condition,
                then_body,
                else_body,
            } => Statement::If {
                condition,
                then_body: remove_dead_assignments(then_body),
                else_body: remove_dead_assignments(else_body),
            },
            Statement::While { condition, body } => Statement::While {
                condition,
                body: remove_dead_assignments(body),
            },
            Statement::DoWhile { body, condition } => Statement::DoWhile {
                body: remove_dead_assignments(body),
                condition,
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
                body: remove_dead_assignments(body),
            },
            Statement::ForIn {
                variable,
                object,
                body,
            } => Statement::ForIn {
                variable,
                object,
                body: remove_dead_assignments(body),
            },
            Statement::ForOf {
                variable,
                iterable,
                body,
            } => Statement::ForOf {
                variable,
                iterable,
                body: remove_dead_assignments(body),
            },
            Statement::TryCatch {
                try_body,
                catch_body,
                finally_body,
                catch_param,
            } => Statement::TryCatch {
                // Inside a `try` with a `catch` or `finally`, any store before a
                // throwing operation is observable by the handler, so do not
                // eliminate stores inside `try_body`.
                try_body: if catch_body.is_empty() && finally_body.is_empty() {
                    remove_dead_assignments(try_body)
                } else {
                    try_body
                },
                catch_body: remove_dead_assignments(catch_body),
                finally_body: remove_dead_assignments(finally_body),
                catch_param,
            },
            Statement::Switch {
                discriminant,
                cases,
                default,
            } => Statement::Switch {
                discriminant,
                cases: cases
                    .into_iter()
                    .map(|(c, body)| (c, remove_dead_assignments(body)))
                    .collect(),
                default: default.map(remove_dead_assignments),
            },
            Statement::Block(inner) => Statement::Block(remove_dead_assignments(inner)),
            _ => stmt,
        };
        result.push(optimized);
    }

    result
}

// A value that carries no data worth preserving: a copy of another binding or a
// scalar constant. An object/array literal, a string, or any computed expression
// is NOT trivial (it holds data), so a dead store of it is kept.
fn is_trivial_value(e: &Expression) -> bool {
    use crate::ir::Constant;
    match e {
        Expression::Value(Value::Binding(Binding::Variable(_)))
        | Expression::Value(Value::Binding(Binding::Register(_)))
        | Expression::Value(Value::Parameter(_))
        | Expression::Value(Value::This) => true,
        Expression::Value(Value::Constant(c)) => {
            !matches!(c, Constant::String(_) | Constant::BigInt(_))
        }
        // `x.y` / `a[0]` on a trivial base is a copy, not new data.
        Expression::Member { object, .. } => is_trivial_value(object),
        _ => false,
    }
}

// A literal that holds data: an object or array literal, or a string/bigint
// constant. Kept as an assignment even when dead, and even when it reports side
// effects (a method body inside the object may reference a call).
fn is_literal_data(e: &Expression) -> bool {
    use crate::ir::Constant;
    matches!(
        e,
        Expression::Object { .. }
            | Expression::Array { .. }
            | Expression::Value(Value::Constant(Constant::String(_) | Constant::BigInt(_)))
    )
}

// Scan forward from `start` in a flat statement run: return true if `key` is
// overwritten by a full store before any statement reads it. Stops (returning
// false, i.e. treat as live) at the first control-flow statement, since a branch
// could read the value.
// Positions of every overwrite (per key) and every control-flow statement in one
// flat list, so `overwritten_before_read` only scans for reads up to the next
// overwrite of the same key instead of to the end of the straight-line run. Same
// answer as the plain forward scan: the scan can only return true at the first
// overwrite, and only if no statement up to and including it reads the key and
// no control-flow statement comes first.
struct OverwriteIndex {
    regs: HashMap<u32, Vec<usize>>,
    vars: HashMap<String, Vec<usize>>,
    barriers: Vec<usize>,
}

impl OverwriteIndex {
    fn new(stmts: &[Statement]) -> Self {
        let mut index = OverwriteIndex {
            regs: HashMap::new(),
            vars: HashMap::new(),
            barriers: Vec::new(),
        };
        for (j, stmt) in stmts.iter().enumerate() {
            if !is_straight_line(stmt) {
                index.barriers.push(j);
                continue;
            }
            match stmt {
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Register(r)),
                    ..
                } => index.regs.entry(*r).or_default().push(j),
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Variable(name)),
                    ..
                }
                | Statement::Let { name, .. } => {
                    index.vars.entry(name.clone()).or_default().push(j)
                }
                _ => {}
            }
        }
        index
    }

    fn overwritten_before_read(&self, stmts: &[Statement], start: usize, key: &Key) -> bool {
        let positions = match key {
            Key::Reg(r) => self.regs.get(r),
            Key::Var(name) => self.vars.get(name),
        };
        let Some(positions) = positions else {
            return false;
        };
        let Some(&o) = positions.get(positions.partition_point(|&j| j < start)) else {
            return false;
        };
        if let Some(&b) = self
            .barriers
            .get(self.barriers.partition_point(|&j| j < start))
        {
            if b < o {
                return false;
            }
        }
        debug_assert!(overwrites(&stmts[o], key));
        // For a named variable (which may be a captured closure slot), any
        // intervening call/effect between `start` and `o` can read the stored
        // value (`c = 1; show(); c = 2;`), so treat side-effecting statements
        // before `o` as potential reads.
        if matches!(key, Key::Var(_))
            && stmts[start..o].iter().any(crate::ir::stmt_has_side_effects)
        {
            return false;
        }
        !stmts[start..=o].iter().any(|stmt| uses_key(stmt, key))
    }
}

#[cfg(test)]
fn overwritten_before_read(stmts: &[Statement], start: usize, key: &Key) -> bool {
    for stmt in &stmts[start..] {
        if !is_straight_line(stmt) {
            return false;
        }
        if uses_key(stmt, key) {
            return false;
        }
        if overwrites(stmt, key) {
            return true;
        }
    }
    false
}

// A statement with no control flow of its own: a plain assignment or a bare
// expression. Anything else may read the value inside a branch/loop/return, so the
// forward scan stops there.
fn is_straight_line(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Assign { .. } | Statement::Expr(_) | Statement::Let { .. }
    )
}

// A location that a store can target and a later store can overwrite. Only simple
// register/variable targets are tracked; member/index stores are not dead-store
// candidates (they may alias).
enum Key {
    Reg(u32),
    Var(String),
}

fn target_key(target: &AssignTarget) -> Option<Key> {
    match target {
        AssignTarget::Binding(Binding::Register(r)) => Some(Key::Reg(*r)),
        AssignTarget::Binding(Binding::Variable(name)) => Some(Key::Var(name.clone())),
        _ => None,
    }
}

fn overwrites(stmt: &Statement, key: &Key) -> bool {
    match (stmt, key) {
        (
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                ..
            },
            Key::Reg(k),
        ) => r == k,
        (
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable(n)),
                ..
            },
            Key::Var(k),
        ) => n == k,
        (Statement::Let { name, .. }, Key::Var(k)) => name == k,
        _ => false,
    }
}

fn uses_key(stmt: &Statement, key: &Key) -> bool {
    match key {
        Key::Reg(r) => stmt_uses_register(stmt, *r),
        Key::Var(name) => stmt_uses_variable(stmt, name),
    }
}

// Whether a statement reads variable `name` anywhere in its expressions.
fn stmt_uses_variable(stmt: &Statement, name: &str) -> bool {
    use crate::ir::Visitor;
    struct V<'a> {
        name: &'a str,
        found: bool,
    }
    impl<'a> Visitor<'a> for V<'_> {
        fn visit_expression(&mut self, e: &'a Expression) {
            if let Expression::Value(Value::Binding(Binding::Variable(n))) = e {
                if n == self.name {
                    self.found = true;
                }
            }
            self.walk_expression(e);
        }
    }
    let mut v = V { name, found: false };
    v.visit_statement(stmt);
    v.found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Constant, PropertyKey};

    fn call(name: &str) -> Expression {
        // A call has side effects by default in `has_side_effects`.
        Expression::Call {
            callee: Box::new(Expression::Value(Value::Binding(Binding::Variable(
                name.into(),
            )))),
            arguments: vec![Expression::Value(Value::Constant(Constant::Integer(0)))],
        }
    }

    // The indexed check must agree with the plain forward scan at every position
    // of random flat lists mixing register/variable stores, reads, `let`s and
    // control flow.
    #[test]
    fn indexed_check_matches_forward_scan() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |n: u64| -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let names = ["a", "b", "c"];
        for _case in 0..400 {
            let len = next(30) as usize;
            let read = |next: &mut dyn FnMut(u64) -> u64| -> Expression {
                if next(2) == 0 {
                    Expression::Value(Value::Binding(Binding::Register(next(3) as u32)))
                } else {
                    Expression::Value(Value::Binding(Binding::Variable(
                        names[next(3) as usize].into(),
                    )))
                }
            };
            let mut stmts = Vec::new();
            for _ in 0..len {
                let value = if next(3) == 0 {
                    read(&mut next)
                } else {
                    Expression::Value(Value::Constant(Constant::Integer(1)))
                };
                stmts.push(match next(6) {
                    0 => Statement::Assign {
                        target: AssignTarget::Binding(Binding::Register(next(3) as u32)),
                        value,
                    },
                    1 => Statement::Assign {
                        target: AssignTarget::Binding(Binding::Variable(
                            names[next(3) as usize].into(),
                        )),
                        value,
                    },
                    2 => Statement::Let {
                        name: names[next(3) as usize].into(),
                        value,
                        kind: crate::ir::VarKind::Let,
                    },
                    3 => Statement::Expr(value),
                    4 => Statement::Return(Some(value)),
                    _ => Statement::Assign {
                        target: AssignTarget::Member {
                            object: read(&mut next),
                            property: "k".into(),
                        },
                        value,
                    },
                });
            }
            let index = OverwriteIndex::new(&stmts);
            for start in 0..=stmts.len() {
                let keys = [
                    Key::Reg(0),
                    Key::Reg(1),
                    Key::Reg(2),
                    Key::Var("a".into()),
                    Key::Var("b".into()),
                    Key::Var("c".into()),
                ];
                for key in &keys {
                    assert_eq!(
                        index.overwritten_before_read(&stmts, start, key),
                        overwritten_before_read(&stmts, start, key)
                    );
                }
            }
        }
    }

    #[test]
    fn dead_store_of_side_effecting_call_keeps_call_drops_target() {
        // `x = __d(0); x = __r(0);` -> the first store is dead, keep the call only.
        let stmts = vec![
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("x".into())),
                value: call("__d"),
            },
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("x".into())),
                value: call("__r"),
            },
        ];
        let out = remove_dead_assignments(stmts);
        // First becomes a bare Expr(call), second stays (last store, not overwritten).
        assert!(matches!(&out[0], Statement::Expr(Expression::Call { .. })));
        assert!(matches!(&out[1], Statement::Assign { .. }));
    }

    #[test]
    fn live_store_is_kept() {
        // `x = f(); g(x);` -> x is read, keep the assignment.
        let stmts = vec![
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("x".into())),
                value: call("f"),
            },
            Statement::Expr(Expression::Call {
                callee: Box::new(Expression::Value(Value::Binding(Binding::Variable(
                    "g".into(),
                )))),
                arguments: vec![Expression::Value(Value::Binding(Binding::Variable(
                    "x".into(),
                )))],
            }),
        ];
        let out = remove_dead_assignments(stmts);
        assert!(matches!(&out[0], Statement::Assign { .. }));
    }

    #[test]
    fn read_before_overwrite_is_kept() {
        // `x = f(); y.k = x; x = g();` -> next stmt reads x, so the first store lives.
        let stmts = vec![
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("x".into())),
                value: call("f"),
            },
            Statement::Assign {
                target: AssignTarget::Member {
                    object: Expression::Value(Value::Binding(Binding::Variable("y".into()))),
                    property: "k".into(),
                },
                value: Expression::Value(Value::Binding(Binding::Variable("x".into()))),
            },
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("x".into())),
                value: call("g"),
            },
        ];
        let out = remove_dead_assignments(stmts);
        assert!(matches!(&out[0], Statement::Assign { .. }));
        let _ = PropertyKey::Ident("k".into());
    }
}
