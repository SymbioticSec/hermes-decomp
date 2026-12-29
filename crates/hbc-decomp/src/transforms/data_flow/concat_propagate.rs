use crate::ir::{
    AssignTarget, BinaryOp, Binding, Constant, Expression, MutVisitor, Statement, Value,
};
use crate::transforms::effects::Effects;
use std::collections::BTreeMap;

// Propagates string concatenations across multiple assignments to reconstruct
// complete template literals.
//
// Example:
// ```javascript
// let r1 = "User ";
// let r2 = r1 + name;
// let r3 = r2 + " signed in.";
// console.log(r3);
// ```
// Becomes:
// ```javascript
// ...
// console.log(`User ${name} signed in.`);
// ```
pub fn propagate_concatenation(mut stmts: Vec<Statement>) -> Vec<Statement> {
    let mut visitor = ConcatPropagator::new();
    visitor.use_counts = count_register_uses(&stmts);
    visitor.visit_statement_list(&mut stmts);
    stmts
}

// The registers known to hold a string.
#[derive(Clone, Default)]
struct Strings {
    // Plain text, as a template without expressions.
    texts: BTreeMap<u32, Expression>,
    // Templates with expressions in them, and what evaluating those does.
    templates: BTreeMap<u32, (Expression, Effects)>,
}

impl Strings {
    fn text(&self, r: u32) -> Option<&Expression> {
        self.texts.get(&r)
    }

    fn template(&self, r: u32) -> Option<&Expression> {
        self.templates.get(&r).map(|(tmpl, _)| tmpl)
    }

    // Forgets the strings `effects` makes out of date: the ones in a register it
    // writes, and the ones with a part it may change.
    fn forget(&mut self, effects: &Effects) {
        for binding in &effects.writes {
            if let Binding::Register(r) = binding {
                self.texts.remove(r);
                self.templates.remove(r);
            }
        }
        self.templates
            .retain(|_, (_, parts)| !parts.conflicts_with(effects));
    }

    // Records what `r` holds, once `forget` has seen the assignment. A value
    // that runs code stays where it is: reading `r` must not run it again. One
    // that reads `r` itself (`r = `${r}!``) is about the previous value.
    fn track(&mut self, r: u32, tmpl: Expression) {
        if matches!(&tmpl, Expression::TemplateLiteral { expressions, .. } if expressions.is_empty())
        {
            self.texts.insert(r, tmpl);
            return;
        }
        let parts = Effects::of_expr(&tmpl);
        if !parts.runs_code && !parts.reads.contains(&Binding::Register(r)) {
            self.templates.insert(r, (tmpl, parts));
        }
    }
}

struct ConcatPropagator {
    strings: Strings,
    // Reads of each register over the whole body. A template with embedded
    // expressions is written into a use only when that is the register's single
    // read; copying it into several uses evaluates its parts once per copy
    // (`{ [prefix + "A"]: f }` came out with the key built three times).
    use_counts: BTreeMap<u32, usize>,
}

fn count_register_uses(stmts: &[Statement]) -> BTreeMap<u32, usize> {
    struct C(BTreeMap<u32, usize>);
    impl<'a> crate::ir::Visitor<'a> for C {
        fn visit_expression(&mut self, expr: &'a Expression) {
            if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
                *self.0.entry(*r).or_insert(0) += 1;
            }
            self.walk_expression(expr);
        }
    }
    let mut c = C(BTreeMap::new());
    for s in stmts {
        crate::ir::Visitor::visit_statement(&mut c, s);
    }
    c.0
}

impl ConcatPropagator {
    fn new() -> Self {
        Self {
            strings: Strings::default(),
            use_counts: BTreeMap::new(),
        }
    }

    fn build_template_literal(s: &str) -> Expression {
        Expression::TemplateLiteral {
            quasis: vec![s.to_string()],
            expressions: vec![],
        }
    }

    fn append_to_template(base: &Expression, addition: &Expression) -> Option<Expression> {
        if let Expression::TemplateLiteral {
            quasis,
            expressions,
        } = base
        {
            let mut new_quasis = quasis.clone();
            let mut new_exprs = expressions.clone();

            match addition {
                Expression::Value(Value::Constant(Constant::String(s))) => {
                    // Append to the last quasi
                    if let Some(last) = new_quasis.last_mut() {
                        last.push_str(s);
                    } else {
                        new_quasis.push(s.clone());
                    }
                }
                Expression::TemplateLiteral {
                    quasis: added,
                    expressions,
                } if !added.is_empty() => {
                    // Two templates in a row read as one
                    match new_quasis.last_mut() {
                        Some(last) => last.push_str(&added[0]),
                        None => new_quasis.push(added[0].clone()),
                    }
                    new_quasis.extend(added[1..].iter().cloned());
                    new_exprs.extend(expressions.iter().cloned());
                }
                _ => {
                    // Add as a new expression
                    new_exprs.push(addition.clone());
                    new_quasis.push(String::new()); // Followed by an empty quasi
                }
            }

            Some(Expression::TemplateLiteral {
                quasis: new_quasis,
                expressions: new_exprs,
            })
        } else {
            None
        }
    }

    fn get_register(expr: &Expression) -> Option<u32> {
        if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
            Some(*r)
        } else {
            None
        }
    }

    fn is_string_or_template(expr: &Expression) -> bool {
        matches!(
            expr,
            Expression::TemplateLiteral { .. }
                | Expression::Value(Value::Constant(Constant::String(_)))
        )
    }

    fn expr_to_template_base(expr: &Expression) -> Expression {
        match expr {
            Expression::TemplateLiteral { .. } => expr.clone(),
            Expression::Value(Value::Constant(Constant::String(s))) => {
                Self::build_template_literal(s)
            }
            _ => Expression::TemplateLiteral {
                quasis: vec![String::new(), String::new()],
                expressions: vec![expr.clone()],
            },
        }
    }
}

impl MutVisitor for ConcatPropagator {
    fn visit_statement_list(&mut self, stmts: &mut Vec<Statement>) {
        // We process top-down linearly to follow data flow
        for stmt in stmts.iter_mut() {
            self.visit_statement(stmt);
        }
    }

    fn visit_statement(&mut self, stmt: &mut Statement) {
        match stmt {
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value,
            } => {
                // First, try replacing variables inside the value using walk_expression
                self.walk_expression(value);

                // Now analyze if this assignment creates or extends a tracked string
                let tracked = match &*value {
                    // Starts a string chain
                    Expression::Value(Value::Constant(Constant::String(s))) => {
                        Some(Self::build_template_literal(s))
                    }
                    // Either side being a string makes this a concatenation
                    Expression::Binary {
                        op: BinaryOp::Add,
                        left,
                        right,
                    } if Self::is_string_or_template(left)
                        || Self::is_string_or_template(right) =>
                    {
                        let base = Self::expr_to_template_base(left);
                        let new_tmpl = Self::append_to_template(&base, right);
                        if let Some(tmpl) = &new_tmpl {
                            *value = tmpl.clone(); // Update AST inline
                        }
                        new_tmpl
                    }
                    // Re-assignment of a tracked template literal
                    Expression::TemplateLiteral { .. } => Some(value.clone()),
                    _ => None,
                };
                let r = *r;
                self.strings.forget(&Effects::of_stmt(stmt));
                if let Some(tmpl) = tracked {
                    self.strings.track(r, tmpl);
                }
            }
            // A string assigned in a branch does not hold after the merge, nor in
            // the other branch (`x = x ?? "anon"` became "anon"). Each branch
            // starts from what held before it, and nothing is assumed after.
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                self.visit_expression(condition);
                self.strings.forget(&Effects::of_expr(condition));
                let before = self.strings.clone();
                self.visit_statement_list(then_body);
                self.strings = before;
                self.visit_statement_list(else_body);
                self.strings = Strings::default();
            }
            // A turn of a loop starts from what the last one left, a `case` may be
            // fallen into from the one above, and a `catch` starts anywhere in its
            // `try`. Only what the whole statement leaves alone holds inside.
            Statement::While { .. }
            | Statement::DoWhile { .. }
            | Statement::For { .. }
            | Statement::ForIn { .. }
            | Statement::ForOf { .. }
            | Statement::Switch { .. }
            | Statement::TryCatch { .. } => {
                self.strings.forget(&Effects::of_stmt(stmt));
                let before = std::mem::take(&mut self.strings);
                let mut arms = ArmVisitor {
                    propagator: self,
                    before,
                };
                arms.walk_statement(stmt);
                self.strings = Strings::default();
            }
            _ => {
                self.walk_statement(stmt);
                self.strings.forget(&Effects::of_stmt(stmt));
            }
        }
    }

    fn visit_expression(&mut self, expr: &mut Expression) {
        // Replace uses of the tracked string
        if let Some(r) = Self::get_register(expr) {
            let single_read = self.use_counts.get(&r).copied().unwrap_or(0) <= 1;
            let known = self
                .strings
                .text(r)
                .or_else(|| self.strings.template(r).filter(|_| single_read));
            if let Some(tmpl) = known {
                *expr = tmpl.clone();
                return;
            }
        }

        self.walk_expression(expr);
    }
}

// Visits the parts of a loop, a `switch` or a `try`, each from the strings that
// hold all through the statement.
struct ArmVisitor<'p> {
    propagator: &'p mut ConcatPropagator,
    before: Strings,
}

impl MutVisitor for ArmVisitor<'_> {
    fn visit_statement_list(&mut self, stmts: &mut Vec<Statement>) {
        self.propagator.strings = self.before.clone();
        self.propagator.visit_statement_list(stmts);
    }

    fn visit_statement(&mut self, stmt: &mut Statement) {
        self.propagator.strings = self.before.clone();
        self.propagator.visit_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &mut Expression) {
        self.propagator.strings = self.before.clone();
        self.propagator.visit_expression(expr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Constant;

    #[test]
    fn test_propagate_string_concat() {
        // r1 = "User "
        // r2 = r1 + x
        // r3 = r2 + " connected"
        // return r3

        let stmts = vec![
            Statement::assign_reg(
                1,
                Expression::constant(Constant::String("User ".to_string())),
            ),
            Statement::assign_reg(
                2,
                Expression::binary(
                    BinaryOp::Add,
                    Expression::register(1),
                    Expression::Value(Value::Binding(Binding::Variable("x".to_string()))),
                ),
            ),
            Statement::assign_reg(
                3,
                Expression::binary(
                    BinaryOp::Add,
                    Expression::register(2),
                    Expression::constant(Constant::String(" connected".to_string())),
                ),
            ),
            Statement::Return(Some(Expression::register(3))),
        ];

        let result = propagate_concatenation(stmts);

        // r3 should be replaced in the return statement
        if let Statement::Return(Some(Expression::TemplateLiteral {
            quasis,
            expressions,
        })) = &result[3]
        {
            assert_eq!(quasis, &vec!["User ".to_string(), " connected".to_string()]);
            assert_eq!(expressions.len(), 1);
            if let Expression::Value(Value::Binding(Binding::Variable(v))) = &expressions[0] {
                assert_eq!(v, "x");
            } else {
                panic!("Expected variable x");
            }
        } else {
            panic!("Expected template literal in return array");
        }
    }

    #[test]
    fn a_template_with_parts_is_not_copied_into_several_uses() {
        // r1 = "k"; r2 = r1 + x; f(r2); g(r2)
        let x = Expression::Value(Value::Binding(Binding::Variable("x".to_string())));
        let call = |name: &str, arg: Expression| {
            Statement::Expr(Expression::Call {
                callee: Box::new(Expression::Value(Value::Binding(Binding::Variable(
                    name.to_string(),
                )))),
                arguments: vec![arg],
            })
        };
        let stmts = vec![
            Statement::assign_reg(1, Expression::constant(Constant::String("k".to_string()))),
            Statement::assign_reg(
                2,
                Expression::binary(BinaryOp::Add, Expression::register(1), x),
            ),
            call("f", Expression::register(2)),
            call("g", Expression::register(2)),
        ];
        let out = propagate_concatenation(stmts);
        for s in &out[2..] {
            let text = s.to_string();
            assert!(
                !text.contains('`'),
                "register kept, not the template: {text}"
            );
        }
    }

    fn text(s: &str) -> Expression {
        Expression::constant(Constant::String(s.to_string()))
    }

    fn append(target: u32, left: u32, right: Expression) -> Statement {
        Statement::assign_reg(
            target,
            Expression::binary(BinaryOp::Add, Expression::register(left), right),
        )
    }

    #[test]
    fn an_accumulator_does_not_keep_its_first_value_in_a_loop() {
        // s = ""; do { s = s + r3; } while (r3); return s;
        let step = append(2, 2, Expression::register(3));
        let stmts = vec![
            Statement::assign_reg(2, text("")),
            Statement::DoWhile {
                body: vec![step],
                condition: Expression::register(3),
            },
            Statement::Return(Some(Expression::register(2))),
        ];
        assert_eq!(propagate_concatenation(stmts.clone()), stmts);
    }

    #[test]
    fn a_text_a_loop_leaves_alone_is_known_inside_it() {
        // sep = "-"; while (r3) { r4 = r4 + sep; }
        let stmts = vec![
            Statement::assign_reg(1, text("-")),
            Statement::While {
                condition: Expression::register(3),
                body: vec![append(4, 4, Expression::register(1))],
            },
        ];
        let out = propagate_concatenation(stmts);
        let Statement::While { body, .. } = &out[1] else {
            panic!("expected the loop, got {out:?}");
        };
        let Statement::Assign {
            value: Expression::TemplateLiteral { quasis, .. },
            ..
        } = &body[0]
        else {
            panic!("expected a template, got {body:?}");
        };
        assert_eq!(quasis, &["", "-"]);
    }

    #[test]
    fn a_text_set_in_one_branch_is_unknown_in_the_other() {
        let read = Statement::Expr(Expression::register(1));
        let stmts = vec![Statement::If {
            condition: Expression::register(3),
            then_body: vec![Statement::assign_reg(1, text("a"))],
            else_body: vec![read],
        }];
        assert_eq!(propagate_concatenation(stmts.clone()), stmts);
    }

    #[test]
    fn a_template_is_forgotten_when_one_of_its_parts_changes() {
        // r2 = "k" + r5; r5 = 1; return r2;
        let stmts = vec![
            Statement::assign_reg(
                2,
                Expression::binary(BinaryOp::Add, text("k"), Expression::register(5)),
            ),
            Statement::assign_reg(5, Expression::constant(Constant::Integer(1))),
            Statement::Return(Some(Expression::register(2))),
        ];
        let out = propagate_concatenation(stmts);
        assert_eq!(out[2], Statement::Return(Some(Expression::register(2))));
    }
}
