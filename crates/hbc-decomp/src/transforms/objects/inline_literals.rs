use super::drop_marked;
use crate::ir::{AssignTarget, Binding, Expression, MutVisitor, Statement, Value, Visitor};
use crate::transforms::effects::{can_move_to_read, Effects};
use std::collections::HashMap;

// Move each object or array literal that is used exactly once into its use, so
// a nest Hermes builds across several registers reads as one literal. Only
// literals made of constants and registers qualify, and only when none of those
// registers changes between the literal and its use.
pub(super) fn inline_single_use_literals(statements: &mut Vec<Statement>) {
    let mut registers: HashMap<u32, Occurrences> = HashMap::new();
    for (at, stmt) in statements.iter().enumerate() {
        Scan {
            at,
            registers: &mut registers,
        }
        .visit_statement(stmt);
    }

    let mut consumed = vec![false; statements.len()];
    // Going forward, an inner literal is already part of the outer one by the
    // time the outer one moves.
    for at in 0..statements.len() {
        let Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(reg)),
            value: value @ (Expression::Object { .. } | Expression::Array { .. }),
        } = &statements[at]
        else {
            continue;
        };
        let reg = *reg;
        let Some(user) = registers.get(&reg).and_then(|o| o.single_use_of(at)) else {
            continue;
        };
        let changes_before_use = |r: &u32| {
            registers
                .get(r)
                .is_some_and(|o| o.written_at.iter().any(|&w| at < w && w < user))
        };
        let mut parts = Vec::new();
        if !collect_parts(value, &mut parts) || parts.iter().any(changes_before_use) {
            continue;
        }
        let user_stmt = &statements[user];
        // Inside a loop the moved literal would create a new object every turn.
        if !is_simple(user_stmt)
            || !can_move_to_read(
                &Effects::of_expr(value),
                user_stmt,
                &Binding::Register(reg),
                &|_| None,
            )
        {
            continue;
        }
        let mut replace = Replace {
            reg,
            value: Some(value.clone()),
        };
        replace.visit_statement(&mut statements[user]);
        consumed[at] = replace.value.is_none();
    }
    drop_marked(statements, &consumed);
}

// Where a register is written and read, as indices into the statement list.
#[derive(Default)]
struct Occurrences {
    written_at: Vec<usize>,
    read_at: Vec<usize>,
}

impl Occurrences {
    // The statement that reads the register, when that is its only read and
    // statement `def`, before it, its only write.
    fn single_use_of(&self, def: usize) -> Option<usize> {
        match (self.written_at.as_slice(), self.read_at.as_slice()) {
            ([w], [r]) if *w == def && def < *r => Some(*r),
            _ => None,
        }
    }
}

struct Scan<'a> {
    at: usize,
    registers: &'a mut HashMap<u32, Occurrences>,
}

impl<'a> Visitor<'a> for Scan<'_> {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        if let Statement::Delete {
            result: Some(r), ..
        } = stmt
        {
            self.registers
                .entry(*r)
                .or_default()
                .written_at
                .push(self.at);
        }
        self.walk_statement(stmt);
    }

    fn visit_assign_target(&mut self, target: &'a AssignTarget) {
        if let AssignTarget::Binding(Binding::Register(r)) = target {
            self.registers
                .entry(*r)
                .or_default()
                .written_at
                .push(self.at);
        }
        self.walk_assign_target(target);
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
            self.registers.entry(*r).or_default().read_at.push(self.at);
        }
        self.walk_expression(expr);
    }
}

// The registers a literal is made of. False when it holds anything other than
// constants, registers and nested literals of those.
fn collect_parts(expr: &Expression, parts: &mut Vec<u32>) -> bool {
    match expr {
        Expression::Object { properties } => properties.iter().all(|p| {
            !matches!(p.key, crate::ir::PropertyKey::Computed(_)) && collect_parts(&p.value, parts)
        }),
        Expression::Array { elements } => {
            elements.iter().flatten().all(|e| collect_parts(e, parts))
        }
        Expression::Value(Value::Constant(_)) => true,
        Expression::Value(Value::Binding(Binding::Register(r))) => {
            parts.push(*r);
            true
        }
        _ => false,
    }
}

fn is_simple(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Assign { .. }
            | Statement::Let { .. }
            | Statement::Expr(_)
            | Statement::Return(_)
            | Statement::Throw(_)
    )
}

// Puts the value in place of the first read of the register.
struct Replace {
    reg: u32,
    value: Option<Expression>,
}

impl MutVisitor for Replace {
    fn visit_expression(&mut self, expr: &mut Expression) {
        if matches!(expr, Expression::Value(Value::Binding(Binding::Register(r))) if *r == self.reg)
        {
            if let Some(value) = self.value.take() {
                *expr = value;
            }
            return;
        }
        self.walk_expression(expr);
    }
}
