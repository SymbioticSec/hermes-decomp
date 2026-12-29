// Variable definition/use counting and substitution functions for named variable inlining.

use crate::ir::{AssignTarget, Binding, Expression, MutVisitor, Statement, Value, Visitor};
use std::collections::BTreeMap;

// --- Counting ---

pub(super) fn count_var_defs_uses(
    stmts: &[Statement],
    defs: &mut BTreeMap<String, usize>,
    uses: &mut BTreeMap<String, usize>,
) {
    let mut counter = VarCounter { defs, uses };
    for stmt in stmts {
        counter.visit_statement(stmt);
    }
}

struct VarCounter<'c> {
    defs: &'c mut BTreeMap<String, usize>,
    uses: &'c mut BTreeMap<String, usize>,
}

impl<'a, 'c> Visitor<'a> for VarCounter<'c> {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Assign { target, value } => {
                if let AssignTarget::Binding(Binding::Variable(name)) = target {
                    *self.defs.entry(name.clone()).or_insert(0) += 1;
                }
                self.visit_assign_target(target);
                self.visit_expression(value);
            }
            Statement::Let { name, value, .. } => {
                *self.defs.entry(name.clone()).or_insert(0) += 1;
                self.visit_expression(value);
            }
            _ => self.walk_statement(stmt),
        }
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Value(Value::Binding(Binding::Variable(name))) = expr {
            *self.uses.entry(name.clone()).or_insert(0) += 1;
        }
        // Don't recurse into function bodies
        if matches!(expr, Expression::Function { .. }) {
            return;
        }
        self.walk_expression(expr);
    }
}

// --- Substitution ---

pub(super) fn substitute_vars_in_expr(
    expr: &mut Expression,
    pending: &BTreeMap<String, Expression>,
) {
    let mut substitutor = VarSubstitutor { pending };
    substitutor.visit_expression(expr);
}

// Substitute inside a whole statement, nested bodies included.
pub(super) fn substitute_vars_in_stmt(
    stmt: &mut Statement,
    pending: &BTreeMap<String, Expression>,
) {
    let mut substitutor = VarSubstitutor { pending };
    substitutor.visit_statement(stmt);
}

struct VarSubstitutor<'p> {
    pending: &'p BTreeMap<String, Expression>,
}

impl<'p> MutVisitor for VarSubstitutor<'p> {
    fn visit_expression(&mut self, expr: &mut Expression) {
        self.walk_expression(expr);
        if let Expression::Value(Value::Binding(Binding::Variable(name))) = expr {
            if let Some(replacement) = self.pending.get(name) {
                *expr = replacement.clone();
            }
        }
    }
}

// --- Apply pending to statement ---

pub(super) fn apply_pending_to_stmt(
    stmt: &mut Statement,
    pending: &mut BTreeMap<String, Expression>,
) {
    match stmt {
        Statement::Assign { target, value } => {
            let consumed_target = target.clone();
            apply_pending_to_target(target, pending);
            let consumed = value.clone();
            substitute_vars_in_expr(value, pending);
            remove_used_from_pending(&consumed, pending);
            remove_used_from_target(&consumed_target, pending);
        }
        Statement::Let { value, .. } => {
            let consumed = value.clone();
            substitute_vars_in_expr(value, pending);
            remove_used_from_pending(&consumed, pending);
        }
        Statement::Class {
            super_class: Some(sc),
            ..
        } => {
            let consumed = sc.clone();
            substitute_vars_in_expr(sc, pending);
            remove_used_from_pending(&consumed, pending);
        }
        Statement::Expr(e) => {
            let consumed = e.clone();
            substitute_vars_in_expr(e, pending);
            remove_used_from_pending(&consumed, pending);
        }
        Statement::Return(Some(e)) => {
            let consumed = e.clone();
            substitute_vars_in_expr(e, pending);
            remove_used_from_pending(&consumed, pending);
        }
        Statement::Throw(e) => {
            let consumed = e.clone();
            substitute_vars_in_expr(e, pending);
            remove_used_from_pending(&consumed, pending);
        }
        Statement::Delete { target, .. } => {
            let consumed = target.clone();
            substitute_vars_in_expr(target, pending);
            remove_used_from_pending(&consumed, pending);
        }
        _ => {
            // For structured statements (if/while/for/etc.), flush all pending first
            // because control flow makes ordering complex
        }
    }
}

fn apply_pending_to_target(target: &mut AssignTarget, pending: &mut BTreeMap<String, Expression>) {
    match target {
        AssignTarget::Member { object, .. } => substitute_vars_in_expr(object, pending),
        AssignTarget::Index { object, key } => {
            substitute_vars_in_expr(object, pending);
            substitute_vars_in_expr(key, pending);
        }
        _ => {}
    }
}

pub(super) fn flush_pending(
    pending: &mut BTreeMap<String, Expression>,
    result: &mut Vec<Statement>,
) {
    let items = std::mem::take(pending);
    for (name, value) in items {
        result.push(Statement::Assign {
            target: AssignTarget::Binding(Binding::Variable(name)),
            value,
        });
    }
}

// Collect all variable names referenced in an expression using the Visitor trait,
// then remove them from the pending map.
pub(super) fn remove_used_from_pending(
    expr: &Expression,
    pending: &mut BTreeMap<String, Expression>,
) {
    struct UsedVarCollector {
        names: Vec<String>,
    }
    impl<'a> Visitor<'a> for UsedVarCollector {
        fn visit_expression(&mut self, expr: &'a Expression) {
            if let Expression::Value(Value::Binding(Binding::Variable(name))) = expr {
                self.names.push(name.clone());
            }
            self.walk_expression(expr);
        }
    }
    let mut collector = UsedVarCollector { names: Vec::new() };
    collector.visit_expression(expr);
    for name in collector.names {
        pending.remove(&name);
    }
}

fn remove_used_from_target(target: &AssignTarget, pending: &mut BTreeMap<String, Expression>) {
    match target {
        AssignTarget::Member { object, .. } => remove_used_from_pending(object, pending),
        AssignTarget::Index { object, key } => {
            remove_used_from_pending(object, pending);
            remove_used_from_pending(key, pending);
        }
        _ => {}
    }
}
