// What evaluating a piece of IR does, in the order JavaScript evaluates it.
//
// The passes that fold a value into its use move the evaluation of that value
// from its definition to the use. That is only sound when nothing it moves past
// can change what it evaluates to, or observe that it ran later: a property read
// may not cross a store or a call (`x = o.v; o.v = 9; return x`), a call may not
// cross another effect or a property read. `stmt_has_side_effects` only looks at
// the assigned value, so `o.v = 9` is not an effect to it; the passes that move
// values ask this module instead.

use crate::ir::expr::display::is_builtin_global;
use crate::ir::{
    AssignTarget, BinaryOp, Binding, Expression, PropertyKey, Statement, UnaryOp, Value, Visitor,
};
use std::collections::HashSet;

// One step of an evaluation.
pub(crate) enum Event<'e> {
    Read(&'e Binding),
    Write(Binding),
    // A property is read. A getter could run, which is ignored.
    ReadMemory,
    // A call, a store into a property, a suspension: anything that can run
    // unknown code or change a property.
    RunCode,
    // Alternatives: `Fork arm NextArm arm ... Join`. At most one arm runs.
    Fork,
    NextArm,
    Join,
}

struct Walker<'f, 'o> {
    // Registers holding an object literal nothing else refers to yet. Filling
    // one in is not a store anybody else can see.
    fresh: Option<&'o FreshObjects>,
    emit: &'f mut dyn FnMut(Event<'_>),
}

impl Walker<'_, '_> {
    fn arm(&mut self, body: &[Statement]) {
        for s in body {
            self.visit_statement(s);
        }
    }

    // The writes of an assignment, which happen once its value is known.
    fn store(&mut self, target: &AssignTarget) {
        match target {
            AssignTarget::Binding(b) => (self.emit)(Event::Write(b.clone())),
            AssignTarget::Member { object, .. } | AssignTarget::Index { object, .. } => {
                match object {
                    Expression::Value(Value::Binding(b @ Binding::Register(r)))
                        if self.fresh.is_some_and(|f| f.contains(*r)) =>
                    {
                        (self.emit)(Event::Write(b.clone()));
                    }
                    _ => (self.emit)(Event::RunCode),
                }
            }
            AssignTarget::DestructuringArray(slots) => {
                for (slot, _) in slots.iter().flatten() {
                    self.store(slot);
                }
            }
            AssignTarget::DestructuringArrayRest { elements, rest } => {
                for (slot, _) in elements.iter().flatten() {
                    self.store(slot);
                }
                self.store(rest);
            }
            AssignTarget::DestructuringObject(properties) => {
                for (_, slot, _) in properties {
                    self.store(slot);
                }
            }
            AssignTarget::DestructuringObjectRest { properties, rest } => {
                for (_, slot, _) in properties {
                    self.store(slot);
                }
                self.store(rest);
            }
            AssignTarget::Rest(inner) => self.store(inner),
        }
    }

    fn assign(&mut self, target: &AssignTarget, value: &Expression) {
        if !matches!(
            target,
            AssignTarget::Binding(_) | AssignTarget::Member { .. } | AssignTarget::Index { .. }
        ) {
            // A pattern reads the properties it names.
            (self.emit)(Event::ReadMemory);
        }
        self.walk_assign_target(target);
        self.visit_expression(value);
        self.store(target);
    }
}

impl<'a> Visitor<'a> for Walker<'_, '_> {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Assign { target, value } => self.assign(target, value),
            Statement::Let { name, value, .. } => {
                self.visit_expression(value);
                (self.emit)(Event::Write(Binding::Variable(name.clone())));
            }
            Statement::Delete { target, result } => {
                self.visit_expression(target);
                (self.emit)(Event::RunCode);
                if let Some(r) = result {
                    (self.emit)(Event::Write(Binding::Register(*r)));
                }
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                self.visit_expression(condition);
                (self.emit)(Event::Fork);
                self.arm(then_body);
                (self.emit)(Event::NextArm);
                self.arm(else_body);
                (self.emit)(Event::Join);
            }
            Statement::Switch {
                discriminant,
                cases,
                default,
            } => {
                self.visit_expression(discriminant);
                for (case, _) in cases {
                    self.visit_expression(case);
                }
                (self.emit)(Event::Fork);
                for (_, body) in cases {
                    self.arm(body);
                    (self.emit)(Event::NextArm);
                }
                self.arm(default.as_deref().unwrap_or_default());
                (self.emit)(Event::Join);
            }
            Statement::ForOf { .. } | Statement::Class { .. } => {
                self.walk_statement(stmt);
                (self.emit)(Event::RunCode);
            }
            _ => self.walk_statement(stmt),
        }
    }

    fn visit_binding_def(&mut self, name: &'a str) {
        (self.emit)(Event::Write(Binding::Variable(name.to_string())));
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        match expr {
            Expression::Value(Value::Binding(b)) => (self.emit)(Event::Read(b)),
            Expression::Assignment { target, value } => self.assign(target, value),
            Expression::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                self.visit_expression(condition);
                (self.emit)(Event::Fork);
                self.visit_expression(then_expr);
                (self.emit)(Event::NextArm);
                self.visit_expression(else_expr);
                (self.emit)(Event::Join);
            }
            Expression::Binary {
                op:
                    BinaryOp::And
                    | BinaryOp::LogicalAnd
                    | BinaryOp::Or
                    | BinaryOp::LogicalOr
                    | BinaryOp::NullishCoalesce,
                left,
                right,
            } => {
                self.visit_expression(left);
                (self.emit)(Event::Fork);
                self.visit_expression(right);
                (self.emit)(Event::NextArm);
                (self.emit)(Event::Join);
            }
            _ => {
                self.walk_expression(expr);
                match expr {
                    Expression::Member { .. } if !is_builtin_read(expr) => {
                        (self.emit)(Event::ReadMemory);
                    }
                    Expression::Call { .. }
                    | Expression::New { .. }
                    | Expression::Await(_)
                    | Expression::Yield { .. }
                    | Expression::Unknown { .. }
                    | Expression::Unary {
                        op: UnaryOp::Delete,
                        ..
                    } => (self.emit)(Event::RunCode),
                    _ => {}
                }
            }
        }
    }
}

// `globalThis.Object`: a property read on paper, but one nothing rebinds.
fn is_builtin_read(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Member {
            object,
            property: PropertyKey::Ident(name),
            ..
        } if matches!(object.as_ref(), Expression::Value(Value::Global)) && is_builtin_global(name)
    )
}

pub(crate) fn for_each_event(stmt: &Statement, emit: &mut dyn FnMut(Event<'_>)) {
    Walker { fresh: None, emit }.visit_statement(stmt);
}

// Everything a statement or an expression does, whatever the order.
#[derive(Debug, Clone, Default)]
pub(crate) struct Effects {
    pub(crate) runs_code: bool,
    pub(crate) reads_memory: bool,
    pub(crate) reads: HashSet<Binding>,
    pub(crate) writes: HashSet<Binding>,
}

impl Effects {
    pub(crate) fn of_expr(expr: &Expression) -> Self {
        let mut effects = Self::default();
        let mut emit = |event: Event<'_>| effects.record(event);
        let mut walker = Walker {
            fresh: None,
            emit: &mut emit,
        };
        walker.visit_expression(expr);
        effects
    }

    pub(crate) fn of_stmt(stmt: &Statement) -> Self {
        Self::of_stmt_with(stmt, None)
    }

    pub(crate) fn of_stmt_with(stmt: &Statement, fresh: Option<&FreshObjects>) -> Self {
        let mut effects = Self::default();
        let mut emit = |event: Event<'_>| effects.record(event);
        let mut walker = Walker {
            fresh,
            emit: &mut emit,
        };
        walker.visit_statement(stmt);
        effects
    }

    fn record(&mut self, event: Event<'_>) {
        match event {
            Event::Read(b) => {
                self.reads.insert(b.clone());
            }
            Event::Write(b) => {
                self.writes.insert(b);
            }
            Event::ReadMemory => self.reads_memory = true,
            Event::RunCode => self.runs_code = true,
            Event::Fork | Event::NextArm | Event::Join => {}
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.runs_code |= other.runs_code;
        self.reads_memory |= other.reads_memory;
        self.reads.extend(other.reads.iter().cloned());
        self.writes.extend(other.writes.iter().cloned());
    }

    // Whether the two cannot trade places. A captured variable may be read by
    // any code that runs, so writing one keeps its place among the calls. The
    // reads are not held back the same way: hermesc itself keeps the value of a
    // variable nothing reassigns across calls.
    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        self.held_back_by(other) || other.held_back_by(self)
    }

    fn held_back_by(&self, other: &Self) -> bool {
        let captured = |b: &Binding| matches!(b, Binding::ClosureVar { .. });
        other.runs_code
            && (self.runs_code
                || self.reads_memory
                || self.writes.iter().any(captured)
                || self.reads.iter().any(captured))
            || other
                .writes
                .iter()
                .any(|b| self.reads.contains(b) || self.writes.contains(b))
    }
}

// Where a statement first reads a binding.
pub(crate) struct FirstRead {
    // What the statement evaluates before that read.
    pub(crate) before: Effects,
    // The read is in an arm that may not run.
    pub(crate) conditional: bool,
}

// `known` gives the effects of the bindings whose value is folded into the same
// statement: reading one of them evaluates that value.
pub(crate) fn first_read(
    stmt: &Statement,
    binding: &Binding,
    known: &dyn Fn(&Binding) -> Option<Effects>,
) -> Option<FirstRead> {
    let mut before = Effects::default();
    // Per open fork: the state its arms start from, and what its finished arms did.
    let mut forks: Vec<(Effects, Effects)> = Vec::new();
    let mut found = None;
    for_each_event(stmt, &mut |event| {
        if found.is_some() {
            return;
        }
        match event {
            Event::Read(b) if b == binding => {
                found = Some(FirstRead {
                    before: std::mem::take(&mut before),
                    conditional: !forks.is_empty(),
                });
            }
            Event::Read(b) => match known(b) {
                Some(effects) => before.merge(&effects),
                None => before.record(Event::Read(b)),
            },
            Event::Fork => forks.push((before.clone(), Effects::default())),
            Event::NextArm => {
                if let Some((start, done)) = forks.last_mut() {
                    done.merge(&before);
                    before = start.clone();
                }
            }
            Event::Join => {
                if let Some((_, done)) = forks.pop() {
                    before.merge(&done);
                }
            }
            other => before.record(other),
        }
    });
    found
}

// Whether a value with these effects can be evaluated where `stmt` reads
// `binding` instead of right before `stmt`. Says nothing about a read inside a
// loop body, which the callers handle themselves.
pub(crate) fn can_move_to_read(
    value: &Effects,
    stmt: &Statement,
    binding: &Binding,
    known: &dyn Fn(&Binding) -> Option<Effects>,
) -> bool {
    // A loop evaluates its condition again on every turn.
    let reevaluated = match stmt {
        Statement::While { condition, .. } | Statement::DoWhile { condition, .. } => {
            Effects::of_expr(condition).reads.contains(binding)
        }
        Statement::For { init, .. } => !init
            .as_deref()
            .is_some_and(|i| Effects::of_stmt(i).reads.contains(binding)),
        _ => false,
    };
    if reevaluated && (value.runs_code || value.conflicts_with(&Effects::of_stmt(stmt))) {
        return false;
    }
    first_read(stmt, binding, known).is_some_and(|read| {
        !(read.conditional && value.runs_code) && !value.conflicts_with(&read.before)
    })
}

// The registers holding an object or array literal that nothing else can reach:
// it was created in this statement list and only ever stored into since.
#[derive(Debug, Default)]
pub(crate) struct FreshObjects(HashSet<u32>);

impl FreshObjects {
    fn contains(&self, reg: u32) -> bool {
        self.0.contains(&reg)
    }

    pub(crate) fn observe(&mut self, stmt: &Statement) {
        let mut filled = false;
        let effects = match stmt {
            Statement::Assign {
                target:
                    AssignTarget::Member {
                        object: Expression::Value(Value::Binding(Binding::Register(r))),
                        ..
                    },
                value,
            } if self.contains(*r) => {
                filled = true;
                Effects::of_expr(value)
            }
            Statement::Assign {
                target:
                    AssignTarget::Index {
                        object: Expression::Value(Value::Binding(Binding::Register(r))),
                        key,
                    },
                value,
            } if self.contains(*r) => {
                filled = true;
                let mut effects = Effects::of_expr(key);
                effects.merge(&Effects::of_expr(value));
                effects
            }
            _ if self.0.is_empty() => Effects::default(),
            _ => Effects::of_stmt(stmt),
        };
        for binding in effects.reads.iter().chain(&effects.writes) {
            if let Binding::Register(r) = binding {
                self.0.remove(r);
            }
        }
        if !filled {
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value: Expression::Object { .. } | Expression::Array { .. },
            } = stmt
            {
                self.0.insert(*r);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Constant;

    fn var(name: &str) -> Expression {
        Expression::Value(Value::Binding(Binding::Variable(name.into())))
    }

    fn call(callee: &str, arguments: Vec<Expression>) -> Expression {
        Expression::call(var(callee), arguments)
    }

    fn store(object: Expression, property: &str, value: Expression) -> Statement {
        Statement::Assign {
            target: AssignTarget::Member {
                object,
                property: property.into(),
            },
            value,
        }
    }

    fn nothing_known(_: &Binding) -> Option<Effects> {
        None
    }

    fn moves(value: &Expression, stmt: &Statement) -> bool {
        can_move_to_read(
            &Effects::of_expr(value),
            stmt,
            &Binding::Variable("t".into()),
            &nothing_known,
        )
    }

    #[test]
    fn a_property_read_does_not_cross_a_store_or_a_call() {
        let read = Effects::of_expr(&Expression::member(var("o"), "v"));
        let one = Expression::constant(Constant::Integer(1));
        assert!(read.conflicts_with(&Effects::of_stmt(&store(var("p"), "w", one.clone()))));
        assert!(read.conflicts_with(&Effects::of_stmt(&Statement::Expr(call("f", vec![])))));
        // It may cross another read, and a constant crosses anything.
        assert!(!read.conflicts_with(&read));
        assert!(!Effects::of_expr(&one).conflicts_with(&Effects::of_expr(&call("f", vec![]))));
    }

    #[test]
    fn a_builtin_global_is_not_a_property_read() {
        let global = |name: &str| Expression::member(Expression::Value(Value::Global), name);
        assert!(!Effects::of_expr(&global("Object")).reads_memory);
        assert!(Effects::of_expr(&global("counter")).reads_memory);
    }

    #[test]
    fn the_order_inside_the_reading_statement_counts() {
        let read = Expression::member(var("o"), "v");
        // return f(t, g())  ->  return f(o.v, g())
        let before = Statement::Return(Some(call("f", vec![var("t"), call("g", vec![])])));
        assert!(moves(&read, &before));
        // return f(g(), t): `g` could change `o.v`.
        let after = Statement::Return(Some(call("f", vec![call("g", vec![]), var("t")])));
        assert!(!moves(&read, &after));
        // return o.v + t, with t = g(): `g` ran before the read.
        let sum = Statement::Return(Some(Expression::binary(BinaryOp::Add, read, var("t"))));
        assert!(!moves(&call("g", vec![]), &sum));
    }

    #[test]
    fn the_arms_of_a_branch_do_not_run_one_after_the_other() {
        let branch = Statement::If {
            condition: var("c"),
            then_body: vec![Statement::Expr(call("f", vec![]))],
            else_body: vec![Statement::Expr(call("g", vec![var("t")]))],
        };
        assert!(moves(&Expression::member(var("o"), "v"), &branch));
        // A call would only run on one path.
        assert!(!moves(&call("h", vec![]), &branch));
    }

    #[test]
    fn a_loop_condition_is_evaluated_again() {
        let loop_over = |body: Vec<Statement>| Statement::While {
            condition: Expression::binary(BinaryOp::Lt, var("i"), var("t")),
            body,
        };
        let length = Expression::member(var("a"), "length");
        assert!(moves(&length, &loop_over(vec![])));
        assert!(!moves(
            &length,
            &loop_over(vec![Statement::Expr(call("f", vec![]))])
        ));
    }

    #[test]
    fn filling_a_new_object_is_not_a_store_until_it_escapes() {
        let object = Expression::register(0);
        let fill = store(object.clone(), "a", var("x"));
        let mut fresh = FreshObjects::default();
        fresh.observe(&Statement::assign_reg(
            0,
            Expression::Object { properties: vec![] },
        ));
        assert!(!Effects::of_stmt_with(&fill, Some(&fresh)).runs_code);
        fresh.observe(&fill);
        assert!(!Effects::of_stmt_with(&fill, Some(&fresh)).runs_code);
        fresh.observe(&Statement::Expr(call("f", vec![object])));
        assert!(Effects::of_stmt_with(&fill, Some(&fresh)).runs_code);
    }
}
