// What the blocks in front of a branch compute, and whether it can be written
// inside the branch's own condition.
//
// Two shapes need the answer. A loop header runs before every test, so
// `len = a.length; while (i < len)` is only the same loop as the bytecode when
// `len` cannot change. And `if (a || b)` is two branch blocks sharing a target:
// without folding the second into the first, the shared target has no single
// place to go.

use crate::analysis::loops::LoopInfo;
use crate::ir::{
    AssignTarget, BinaryOp, Binding, BlockId, Constant, Expression, PropertyKey, Statement,
    Terminator, UnaryOp, Value, Visitor, CFG,
};
use crate::transforms::inline_expressions;
use std::collections::{HashMap, HashSet};

// `!e`, without stacking a second `!` on an operand that already has one.
pub(super) fn not(e: Expression) -> Expression {
    match e {
        Expression::Unary {
            op: UnaryOp::Not,
            operand,
        } => *operand,
        other => Expression::unary(UnaryOp::Not, other),
    }
}

fn is_negated(e: &Expression) -> bool {
    matches!(
        e,
        Expression::Unary {
            op: UnaryOp::Not,
            ..
        }
    )
}

// Register reads and writes over a whole function, and the registers that hold
// the key list of a `for..in`.
#[derive(Default)]
pub(crate) struct Conditions {
    reads: HashMap<u32, usize>,
    writes: HashMap<u32, usize>,
    key_lists: HashSet<u32>,
}

impl<'a> Visitor<'a> for Conditions {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Delete {
                result: Some(r), ..
            } => *self.writes.entry(*r).or_default() += 1,
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value,
            } if is_object_keys_call(value) => {
                self.key_lists.insert(*r);
            }
            _ => {}
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
            *self.reads.entry(*r).or_default() += 1;
        }
        self.walk_expression(expr);
    }

    fn visit_assign_target(&mut self, target: &'a AssignTarget) {
        if let AssignTarget::Binding(Binding::Register(r)) = target {
            *self.writes.entry(*r).or_default() += 1;
        }
        self.walk_assign_target(target);
    }
}

impl Conditions {
    pub(super) fn of(cfg: &CFG) -> Self {
        let mut found = Self::default();
        for block in cfg.blocks() {
            for stmt in &block.statements {
                found.visit_statement(stmt);
            }
            for_each_terminator_expression(&block.terminator, &mut |e| found.visit_expression(e));
        }
        found
    }

    // A condition equivalent to running `stmts` and then testing `condition`,
    // with the statements that may as well run once, ahead of it. `None` when
    // the statements do more than compute the condition.
    pub(super) fn fold(
        &self,
        stmts: &[Statement],
        condition: &Expression,
    ) -> Option<(Vec<Statement>, Expression)> {
        let mut ahead = Vec::new();
        let mut computed = Vec::new();
        for stmt in stmts {
            match stmt {
                Statement::Comment(_) => ahead.push(stmt.clone()),
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Register(r)),
                    value,
                } if self.writes.get(r) == Some(&1) => {
                    if self.reads.get(r) == Some(&1) {
                        computed.push(stmt.clone());
                    } else if matches!(value, Expression::Value(Value::Constant(_))) {
                        ahead.push(stmt.clone());
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        computed.push(Statement::Return(Some(condition.clone())));
        let mut folded = inline_expressions(computed);
        match (folded.pop(), folded.is_empty()) {
            (Some(Statement::Return(Some(condition))), true) => Some((ahead, condition)),
            _ => None,
        }
    }

    // The test of a loop whose header block is `stmts; if (condition)`, as the
    // statements to put before the loop and the `while` condition. `None` when
    // the header has to stay inside the loop.
    pub(super) fn loop_test(
        &self,
        stmts: &[Statement],
        condition: &Expression,
    ) -> Option<(Vec<Statement>, Expression)> {
        // The detectors that rebuild `for..of` and `for..in` look for the
        // header's step in front of the loop, and for its copy at the end of
        // the body.
        if stmts.is_empty() || self.is_enumeration_step(stmts, condition) {
            return Some((stmts.to_vec(), condition.clone()));
        }
        self.fold(stmts, condition)
    }

    // Whether a block advances an iterator or fetches the next key of a
    // `for..in`, then tests whether there was one.
    pub(super) fn is_enumeration_step(&self, stmts: &[Statement], condition: &Expression) -> bool {
        if stmts.iter().any(mentions_ensure_object) {
            return true;
        }
        let Some((left, right)) = strict_equality(condition) else {
            return false;
        };
        stmts.iter().any(|stmt| {
            let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(target)),
                value,
            } = stmt
            else {
                return false;
            };
            match value {
                Expression::Call { callee, arguments } => {
                    arguments.is_empty()
                        && matches!(
                            callee.as_ref(),
                            Expression::Member {
                                object,
                                property: PropertyKey::Ident(name),
                                ..
                            } if name == "next" && register_of(object).is_some()
                        )
                }
                Expression::Member {
                    object,
                    property: PropertyKey::Computed(_),
                    ..
                } => {
                    register_of(object).is_some_and(|r| self.key_lists.contains(&r))
                        && [(left, right), (right, left)].iter().any(|(a, b)| {
                            register_of(a) == Some(*target) && crate::ir::is_undefined_expr(b)
                        })
                }
                _ => false,
            }
        })
    }
}

fn register_of(e: &Expression) -> Option<u32> {
    match e {
        Expression::Value(Value::Binding(Binding::Register(r))) => Some(*r),
        _ => None,
    }
}

// The operands of `a === b`, `a !== b` or a negation of either.
fn strict_equality(e: &Expression) -> Option<(&Expression, &Expression)> {
    match e {
        Expression::Unary {
            op: UnaryOp::Not,
            operand,
        } => strict_equality(operand),
        Expression::Binary {
            op: BinaryOp::StrictEq | BinaryOp::StrictNeq,
            left,
            right,
        } => Some((left, right)),
        _ => None,
    }
}

fn is_object_keys_call(e: &Expression) -> bool {
    let Expression::Call { callee, .. } = e else {
        return false;
    };
    matches!(
        callee.as_ref(),
        Expression::Member {
            object,
            property: PropertyKey::Ident(name),
            ..
        } if name == "keys" && matches!(
            object.as_ref(),
            Expression::Value(Value::Binding(Binding::Variable(object))) if object == "Object"
        )
    )
}

// Hands every expression a terminator evaluates to `f`.
fn for_each_terminator_expression<'a>(
    terminator: &'a Terminator,
    f: &mut dyn FnMut(&'a Expression),
) {
    match terminator {
        Terminator::Branch { condition, .. } => f(condition),
        Terminator::Return(Some(e)) | Terminator::Throw(e) => f(e),
        Terminator::Switch { value, cases, .. } => {
            f(value);
            for (case, _) in cases {
                f(case);
            }
        }
        Terminator::Jump(_) | Terminator::Return(None) | Terminator::None => {}
    }
}

// Whether any expression below satisfies a test.
struct Mentions<F> {
    test: F,
    found: bool,
}

impl<'a, F: Fn(&Expression) -> bool> Visitor<'a> for Mentions<F> {
    fn visit_expression(&mut self, expr: &'a Expression) {
        if (self.test)(expr) {
            self.found = true;
        } else {
            self.walk_expression(expr);
        }
    }
}

// The spec iterator protocol of HBC < 74 checks each step's result.
fn mentions_ensure_object(stmt: &Statement) -> bool {
    let mut mentions = Mentions {
        test: |e: &Expression| {
            matches!(
                e,
                Expression::Member { property: PropertyKey::Ident(name), .. } if name == "ensureObject"
            )
        },
        found: false,
    };
    mentions.visit_statement(stmt);
    mentions.found
}

// The guards hermesc puts around an inlined builtin are folded away as whole
// `if` statements later, so their conditions have to stay on their own.
fn mentions_hermes_builtin(e: &Expression) -> bool {
    let mut mentions = Mentions {
        test: |e: &Expression| match e {
            Expression::Value(Value::Binding(Binding::Variable(name)))
            | Expression::Member {
                property: PropertyKey::Ident(name),
                ..
            } => name == "HermesBuiltin",
            _ => false,
        },
        found: false,
    };
    mentions.visit_expression(e);
    mentions.found
}

// Whether this is the inner function of a generator as HBC >= 97 compiles it: a
// resume state machine in plain opcodes. The pass that turns it back into
// `yield`s matches the exact statements structure recovery has always produced.
pub(super) fn is_resume_machine(cfg: &CFG) -> bool {
    let mut mentions = Mentions {
        test: |e: &Expression| {
            matches!(
                e,
                Expression::Value(Value::Constant(Constant::String(s)))
                    if s.contains("may not be called on executing generators")
            )
        },
        found: false,
    };
    for block in cfg.blocks() {
        for stmt in &block.statements {
            mentions.visit_statement(stmt);
        }
        for_each_terminator_expression(&block.terminator, &mut |e| mentions.visit_expression(e));
        if mentions.found {
            return true;
        }
    }
    false
}

fn copy_of(cfg: &CFG) -> Option<CFG> {
    let mut copy = CFG::new();
    while copy.block_count() < cfg.block_count() {
        copy.create_block();
    }
    for block in cfg.blocks() {
        *copy.get_mut(block.id)? = block.clone();
    }
    copy.entry = cfg.entry;
    copy.exception_handlers = cfg.exception_handlers.clone();
    copy.offset_to_block = cfg.offset_to_block.clone();
    Some(copy)
}

// `cfg` with every pair of branches that spells one `&&` or `||` test made a
// single branch. `None` when there is no such pair.
pub(super) fn fold_short_circuits(cfg: &CFG, loops: &[LoopInfo]) -> Option<CFG> {
    let conditions = Conditions::of(cfg);
    let mut folded = copy_of(cfg)?;
    let mut order: Vec<BlockId> = cfg.postorder();
    let mut changed = false;
    // Innermost pair first: `a && (b || c)` folds `b || c`, then the whole.
    loop {
        let before = order.len();
        for first in order.clone() {
            if let Some(second) = fold_pair(&mut folded, first, loops, &conditions) {
                order.retain(|b| *b != second);
            }
        }
        if order.len() == before {
            break;
        }
        changed = true;
    }
    changed.then_some(folded)
}

// Merges the branch block that `first` leads to into `first`, when only `first`
// leads there and both can go to the same place. Returns the emptied block.
fn fold_pair(
    cfg: &mut CFG,
    first: BlockId,
    loops: &[LoopInfo],
    conditions: &Conditions,
) -> Option<BlockId> {
    let block = cfg.get(first)?;
    let Terminator::Branch {
        condition: a,
        true_target,
        false_target,
    } = &block.terminator
    else {
        return None;
    };
    if true_target == false_target
        || mentions_hermes_builtin(a)
        || conditions.is_enumeration_step(&block.statements, a)
    {
        return None;
    }
    let (second, other, on_true) = [
        (*true_target, *false_target, true),
        (*false_target, *true_target, false),
    ]
    .into_iter()
    .find(|(second, other, _)| {
        cfg.get(*second).is_some_and(|b| {
            matches!(&b.terminator, Terminator::Branch { true_target: t, false_target: f, .. }
                if t != f && (t == other || f == other))
        }) && *second != first
            && *second != cfg.entry
            && !loops.iter().any(|l| l.header == *second)
            && cfg.predecessors(*second) == [first]
            && same_protection(cfg, first, *second)
    })?;

    let tail = cfg.get(second)?;
    let Terminator::Branch {
        condition: b,
        true_target: b_true,
        false_target: b_false,
    } = &tail.terminator
    else {
        return None;
    };
    if mentions_hermes_builtin(b) || conditions.is_enumeration_step(&tail.statements, b) {
        return None;
    }
    let (ahead, b) = conditions.fold(&tail.statements, b)?;
    let a = a.clone();

    // `second` runs when `a` holds (`on_true`) or when it does not; either way
    // the pair goes to `rest` only when `second` runs and picks it.
    let (b_picks_rest, rest) = if *b_false == other {
        (b, *b_true)
    } else {
        (not(b), *b_false)
    };
    let (condition, true_target, false_target) = if on_true {
        both(a, b_picks_rest, rest, other)
    } else {
        // `!a && rest` reads better as `a || !rest`, going the other way.
        either(a, not(b_picks_rest), other, rest)
    };

    let block = cfg.get_mut(first)?;
    block.statements.extend(ahead);
    block.terminator = Terminator::Branch {
        condition,
        true_target,
        false_target,
    };
    let emptied = cfg.get_mut(second)?;
    emptied.statements.clear();
    emptied.terminator = Terminator::None;
    for handler in &mut cfg.exception_handlers {
        handler.try_blocks.retain(|b| *b != second);
    }
    Some(second)
}

// `if (a && b) yes else no`, as `!(x || y)` when both sides are negations.
fn both(a: Expression, b: Expression, yes: BlockId, no: BlockId) -> (Expression, BlockId, BlockId) {
    if is_negated(&a) && is_negated(&b) {
        (
            Expression::binary(BinaryOp::LogicalOr, not(a), not(b)),
            no,
            yes,
        )
    } else {
        (Expression::binary(BinaryOp::LogicalAnd, a, b), yes, no)
    }
}

// `if (a || b) yes else no`, as `!(x && y)` when both sides are negations.
fn either(
    a: Expression,
    b: Expression,
    yes: BlockId,
    no: BlockId,
) -> (Expression, BlockId, BlockId) {
    if is_negated(&a) && is_negated(&b) {
        (
            Expression::binary(BinaryOp::LogicalAnd, not(a), not(b)),
            no,
            yes,
        )
    } else {
        (Expression::binary(BinaryOp::LogicalOr, a, b), yes, no)
    }
}

// Whether the same handlers cover both blocks, and none starts at, or is, the
// second one.
fn same_protection(cfg: &CFG, first: BlockId, second: BlockId) -> bool {
    cfg.exception_handlers.iter().all(|h| {
        h.try_block_start != second
            && h.catch_block != second
            && h.try_blocks.contains(&first) == h.try_blocks.contains(&second)
    })
}
