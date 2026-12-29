use crate::ir::{
    AssignTarget, BinaryOp, Binding, BlockId, Constant, Expression, Statement, Terminator, UnaryOp,
    Value, Visitor, CFG,
};
use std::collections::{HashMap, HashSet};

// `Dec r6, r1` leaves `r1` alone, but `r6 = --r1` does not: a loop that tests the
// old value after computing the next one saw it changed under its feet. The
// update form is kept where the change lands in the register written anyway, or
// in a parameter nothing reads again. Everywhere else the value is spelled out.
pub(super) fn spell_out_increments(cfg: &mut CFG) {
    let mut facts = Facts::default();
    for block in cfg.blocks() {
        for stmt in &block.statements {
            facts.visit_statement(stmt);
        }
        match &block.terminator {
            Terminator::Branch { condition, .. } => facts.visit_expression(condition),
            Terminator::Return(Some(e)) | Terminator::Throw(e) => facts.visit_expression(e),
            Terminator::Switch { value, cases, .. } => {
                facts.visit_expression(value);
                for (case, _) in cases {
                    facts.visit_expression(case);
                }
            }
            Terminator::Jump(_) | Terminator::Return(None) | Terminator::None => {}
        }
    }

    let mut spelled_out = Vec::new();
    for block in cfg.blocks() {
        for (index, stmt) in block.statements.iter().enumerate() {
            let Some((target, op, operand)) = increment(stmt) else {
                continue;
            };
            let unobserved = match operand {
                Expression::Value(Value::Binding(Binding::Register(r))) => *r == target,
                Expression::Value(Value::Parameter(p)) => {
                    facts.parameter_reads.get(p) == Some(&1) && !runs_again(cfg, block.id)
                }
                _ => false,
            };
            if unobserved {
                continue;
            }
            let one = Expression::constant(Constant::Integer(1));
            let value = if op == UnaryOp::Dec {
                Expression::binary(BinaryOp::Sub, operand.clone(), one)
            } else if facts.is_number(operand, 0) {
                Expression::binary(BinaryOp::Add, operand.clone(), one)
            } else {
                // `"1" + 1` is not what `++` computes.
                let number = Expression::unary(UnaryOp::Plus, operand.clone());
                Expression::binary(BinaryOp::Add, number, one)
            };
            spelled_out.push((block.id, index, value));
        }
    }

    for (block, index, new_value) in spelled_out {
        if let Some(Statement::Assign { value, .. }) =
            cfg.get_mut(block).and_then(|b| b.statements.get_mut(index))
        {
            *value = new_value;
        }
    }
}

// `target = ++operand` or `target = --operand`.
fn increment(stmt: &Statement) -> Option<(u32, UnaryOp, &Expression)> {
    match stmt {
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(target)),
            value:
                Expression::Unary {
                    op: op @ (UnaryOp::Inc | UnaryOp::Dec),
                    operand,
                },
        } => Some((*target, *op, operand.as_ref())),
        _ => None,
    }
}

// Whether control can come back to a block it has left.
fn runs_again(cfg: &CFG, block: BlockId) -> bool {
    let successors = |b: BlockId| {
        let mut next = cfg.get(b).map(|b| b.successors()).unwrap_or_default();
        next.extend(
            cfg.exception_handlers
                .iter()
                .filter(|h| h.try_blocks.contains(&b))
                .map(|h| h.catch_block),
        );
        next
    };
    let mut seen = HashSet::new();
    let mut pending = successors(block);
    while let Some(next) = pending.pop() {
        if next == block {
            return true;
        }
        if seen.insert(next) {
            pending.extend(successors(next));
        }
    }
    false
}

// How deep to look through registers for a value's type.
const MAX_DEPTH: u8 = 8;

#[derive(Default)]
struct Facts<'a> {
    // Every value a register is given; `None` for one that is not an expression.
    values: HashMap<u32, Vec<Option<&'a Expression>>>,
    parameter_reads: HashMap<u32, usize>,
}

impl<'a> Visitor<'a> for Facts<'a> {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value,
            } => {
                self.values.entry(*r).or_default().push(Some(value));
                self.visit_expression(value);
            }
            Statement::Delete {
                target,
                result: Some(r),
            } => {
                self.values.entry(*r).or_default().push(None);
                self.visit_expression(target);
            }
            _ => self.walk_statement(stmt),
        }
    }

    fn visit_assign_target(&mut self, target: &'a AssignTarget) {
        if let AssignTarget::Binding(Binding::Register(r)) = target {
            self.values.entry(*r).or_default().push(None);
        }
        self.walk_assign_target(target);
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Value(Value::Parameter(p)) = expr {
            *self.parameter_reads.entry(*p).or_default() += 1;
        }
        self.walk_expression(expr);
    }
}

impl Facts<'_> {
    fn is_number(&self, expr: &Expression, depth: u8) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        match expr {
            Expression::Value(Value::Constant(Constant::Integer(_) | Constant::Number(_))) => true,
            Expression::Value(Value::Binding(Binding::Register(r))) => {
                self.values.get(r).is_some_and(|values| {
                    values
                        .iter()
                        .all(|v| v.is_some_and(|v| self.is_number(v, depth + 1)))
                })
            }
            Expression::Unary { op, .. } => matches!(
                op,
                UnaryOp::Plus | UnaryOp::Neg | UnaryOp::BitNot | UnaryOp::Inc | UnaryOp::Dec
            ),
            Expression::Binary { op, left, right } => match op {
                BinaryOp::Add => {
                    self.is_number(left, depth + 1) && self.is_number(right, depth + 1)
                }
                BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::Exp
                | BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::BitXor
                | BinaryOp::Shl
                | BinaryOp::Shr
                | BinaryOp::UShr => true,
                _ => false,
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::CFGBuilder;

    fn update(target: u32, op: UnaryOp, operand: Expression) -> Statement {
        Statement::assign_reg(target, Expression::unary(op, operand))
    }

    fn parameter(p: u32) -> Expression {
        Expression::Value(Value::Parameter(p))
    }

    fn one() -> Expression {
        Expression::constant(Constant::Integer(1))
    }

    // The value of the last statement of the entry block after the pass.
    fn spelled(stmts: Vec<Statement>, returned: Expression) -> Expression {
        let mut builder = CFGBuilder::new();
        for stmt in stmts {
            builder.emit(stmt);
        }
        builder.emit_return(Some(returned));
        let mut cfg = builder.finish();
        spell_out_increments(&mut cfg);
        match cfg.entry_block().statements.last() {
            Some(Statement::Assign { value, .. }) => value.clone(),
            other => panic!("expected an assignment, got {other:?}"),
        }
    }

    #[test]
    fn a_decrement_into_another_register_leaves_its_operand_alone() {
        let out = spelled(
            vec![update(6, UnaryOp::Dec, Expression::register(1))],
            Expression::register(1),
        );
        assert_eq!(
            out,
            Expression::binary(BinaryOp::Sub, Expression::register(1), one())
        );
    }

    #[test]
    fn an_increment_of_an_unknown_value_converts_it_first() {
        let operand = Expression::register(1);
        let out = spelled(
            vec![update(6, UnaryOp::Inc, operand.clone())],
            operand.clone(),
        );
        let number = Expression::unary(UnaryOp::Plus, operand);
        assert_eq!(out, Expression::binary(BinaryOp::Add, number, one()));
    }

    #[test]
    fn an_increment_of_a_number_is_a_plain_addition() {
        let operand = Expression::register(1);
        let out = spelled(
            vec![
                update(1, UnaryOp::Plus, parameter(1)),
                update(6, UnaryOp::Inc, operand.clone()),
            ],
            operand.clone(),
        );
        assert_eq!(out, Expression::binary(BinaryOp::Add, operand, one()));
    }

    #[test]
    fn an_update_nothing_else_sees_keeps_its_form() {
        let in_place = Expression::register(1);
        let kept = Expression::unary(UnaryOp::Inc, in_place.clone());
        assert_eq!(
            spelled(vec![update(1, UnaryOp::Inc, in_place.clone())], in_place),
            kept
        );
        let kept = Expression::unary(UnaryOp::Inc, parameter(1));
        assert_eq!(
            spelled(
                vec![update(6, UnaryOp::Inc, parameter(1))],
                Expression::register(6)
            ),
            kept
        );
    }

    #[test]
    fn a_parameter_read_again_is_not_updated() {
        let out = spelled(vec![update(6, UnaryOp::Dec, parameter(1))], parameter(1));
        assert_eq!(out, Expression::binary(BinaryOp::Sub, parameter(1), one()));
    }

    #[test]
    fn a_parameter_is_not_updated_on_every_turn_of_a_loop() {
        let mut builder = CFGBuilder::new();
        let body = builder.create_block();
        builder.emit_jump(body);
        builder.set_current_block(body);
        builder.emit(update(6, UnaryOp::Dec, parameter(1)));
        builder.emit_jump(body);
        let mut cfg = builder.finish();
        spell_out_increments(&mut cfg);
        let stmts = cfg.get(body).map(|b| b.statements.clone());
        assert_eq!(
            stmts,
            Some(vec![Statement::assign_reg(
                6,
                Expression::binary(BinaryOp::Sub, parameter(1), one())
            )])
        );
    }
}
