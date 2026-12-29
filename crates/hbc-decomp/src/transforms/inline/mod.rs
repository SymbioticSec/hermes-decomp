mod arguments;
mod captured;
mod cleanup;
mod counting;
mod declarations;
mod esm_cleanup;
mod folding;
mod inline_named;
mod reserved_words;
mod strip_this;

pub use arguments::simplify_arguments_copy;
pub use captured::names_used_by_descendants;
pub use cleanup::cleanup_noise;
pub use declarations::{
    extra_writes_from_nested_bodies, insert_declarations, insert_declarations_with_extra_writes,
    insert_declarations_with_outer, insert_declarations_with_slots,
};
pub use folding::{fold_array_literals, fold_object_literals};
pub use inline_named::{
    eliminate_immutable_aliases, inline_named_variables, inline_named_variables_keeping,
};
pub use reserved_words::{make_sanitized_names_distinct, rename_reserved_words};
pub use strip_this::strip_hermes_this;

use crate::ir::{AssignTarget, Binding, Expression, MutVisitor, Statement, Value, Visitor};
use crate::transforms::effects::{can_move_to_read, Effects, FreshObjects};
use std::collections::BTreeMap;

pub fn inline_expressions(mut stmts: Vec<Statement>) -> Vec<Statement> {
    let mut counter = UseCounter::new();
    counter.count_uses(&stmts);

    let mut inliner = ExpressionInliner::new(counter.use_count, counter.def_count);
    inliner.visit_statement_list(&mut stmts);

    stmts
}

struct UseCounter {
    use_count: BTreeMap<u32, usize>,
    def_count: BTreeMap<u32, usize>,
}

impl UseCounter {
    fn new() -> Self {
        Self {
            use_count: BTreeMap::new(),
            def_count: BTreeMap::new(),
        }
    }

    fn count_uses(&mut self, stmts: &[Statement]) {
        for stmt in stmts {
            self.visit_statement(stmt);
        }
    }
}

impl<'a> Visitor<'a> for UseCounter {
    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
            *self.use_count.entry(*r).or_insert(0) += 1;
        }
        self.walk_expression(expr);
    }

    fn visit_assign_target(&mut self, target: &'a AssignTarget) {
        if let AssignTarget::Binding(Binding::Register(r)) = target {
            *self.def_count.entry(*r).or_insert(0) += 1;
        }
        self.walk_assign_target(target);
    }
}

struct ExpressionInliner {
    // Map from register to its defining expression
    definitions: BTreeMap<u32, Expression>,
    // Count of uses for each register
    use_count: BTreeMap<u32, usize>,
    // Count of definitions for each register
    def_count: BTreeMap<u32, usize>,
}

impl ExpressionInliner {
    fn new(use_count: BTreeMap<u32, usize>, def_count: BTreeMap<u32, usize>) -> Self {
        Self {
            definitions: BTreeMap::new(),
            use_count,
            def_count,
        }
    }
}

// An assignment held back until the statement that reads its register shows up.
struct Pending {
    reg: u32,
    stmt: Statement,
    value: Expression,
    effects: Effects,
}

impl ExpressionInliner {
    // Whether an assignment waits for its single use instead of being emitted.
    // Only registers defined exactly once qualify. A register with multiple defs
    // is loop-carried or reassigned; inlining one of its definitions into a use
    // elsewhere (e.g. across a loop back-edge) is unsound, this is what silently
    // broke counting loops.
    fn deferred_register(&self, stmt: &Statement) -> Option<u32> {
        let Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(r)),
            value,
        } = stmt
        else {
            return None;
        };
        let uses = self.use_count.get(r).copied().unwrap_or(0);
        let defs = self.def_count.get(r).copied().unwrap_or(0);
        (uses == 1 && defs == 1 && !is_iterator_next_call(value)).then_some(*r)
    }

    // Settle every pending assignment before `stmt`: activate the ones it can
    // take, write out the ones that have to run first, and return the others.
    //
    // Going from the last one to the first, everything a value would move over is
    // already decided: the values `stmt` takes, and the ones written out before it.
    fn settle_pending(
        &mut self,
        pending: Vec<Pending>,
        stmt: &Statement,
        fresh: &FreshObjects,
        result: &mut Vec<Statement>,
    ) -> Vec<Pending> {
        if pending.is_empty() {
            return pending;
        }
        let has_side_effects = crate::ir::stmt_has_side_effects(stmt);
        let deferred = self.deferred_register(stmt).is_some();
        let mut statement = Effects::of_stmt_with(stmt, Some(fresh));
        let mut written_out = Effects::default();
        let mut waiting = Effects::default();
        let mut taken: BTreeMap<u32, Effects> = BTreeMap::new();
        let mut kept: Vec<Pending> = Vec::new();
        let mut flushed: Vec<Statement> = Vec::new();

        for p in pending.into_iter().rev() {
            let binding = Binding::Register(p.reg);
            if let Some(site) = use_site(stmt, p.reg) {
                let known = |b: &Binding| match b {
                    Binding::Register(r) => taken
                        .get(r)
                        .cloned()
                        .or_else(|| self.definitions.get(r).map(Effects::of_expr)),
                    _ => None,
                };
                // A value used inside a loop body would be evaluated again on
                // every iteration; one that runs code cannot move into an arm
                // either, it would run later and only on that path.
                let moves = site != UseSite::Loop
                    && !(site == UseSite::Branch && p.effects.runs_code)
                    && !p.effects.conflicts_with(&written_out)
                    && !(deferred && p.effects.conflicts_with(&waiting))
                    && can_move_to_read(&p.effects, stmt, &binding, &known);
                if moves {
                    statement.merge(&p.effects);
                    taken.insert(p.reg, p.effects);
                    self.definitions.insert(p.reg, p.value);
                    continue;
                }
            } else {
                // `stmt` stays put or waits in line itself. A waiting statement
                // keeps its turn, so only a redefinition matters to it.
                let blocked = has_side_effects
                    || p.effects.conflicts_with(&written_out)
                    || if deferred {
                        // Inlining the value at a later use would capture the NEW
                        // value of a register redefined here, not the one at the
                        // copy site (`tmp = sum; sum = undefined; print(tmp)`).
                        !p.effects.reads.is_disjoint(&statement.writes)
                    } else {
                        p.effects.conflicts_with(&statement)
                    };
                if !blocked {
                    waiting.merge(&p.effects);
                    kept.push(p);
                    continue;
                }
            }
            written_out.merge(&p.effects);
            flushed.push(p.stmt);
        }

        result.extend(flushed.into_iter().rev());
        kept.reverse();
        kept
    }
}

impl MutVisitor for ExpressionInliner {
    fn visit_statement_list(&mut self, stmts: &mut Vec<Statement>) {
        let mut result = Vec::new();
        let mut pending: Vec<Pending> = Vec::new();
        let mut fresh = FreshObjects::default();

        // Definitions activated by an enclosing statement stay active for this
        // whole list: the enclosing statement's single use may sit anywhere in
        // it, not only in its first statement.
        let outer = self.definitions.clone();

        // We drain the original statements and build them back
        let old_stmts = std::mem::take(stmts);

        for mut stmt in old_stmts {
            pending = self.settle_pending(pending, &stmt, &fresh, &mut result);
            fresh.observe(&stmt);

            // Recurse to apply the activated definitions
            self.visit_statement(&mut stmt);

            // Drop the definitions this statement activated, so they cannot
            // leak into the next one. Restoring the enclosing ones rather than
            // clearing everything matters in a nested list: clearing there wiped
            // a definition the enclosing statement had already consumed (its
            // assignment dropped), so a use after the body's first statement,
            // or in an `else` arm, read a register nothing assigned.
            self.definitions.clone_from(&outer);

            // Process the resulting statement for potential new pending
            if let Some(reg) = self.deferred_register(&stmt) {
                if let Statement::Assign { value, .. } = &stmt {
                    let value = value.clone();
                    pending.push(Pending {
                        reg,
                        effects: Effects::of_expr(&value),
                        stmt,
                        value,
                    });
                    continue; // Do not emit yet
                }
            }
            result.push(stmt);
        }

        result.extend(pending.into_iter().map(|p| p.stmt));

        *stmts = result;
    }

    fn visit_statement(&mut self, stmt: &mut Statement) {
        // For a do-while, `walk_statement` visits the body before the condition,
        // and processing the body clears `self.definitions`, so a definition
        // activated for this statement (e.g. an inlined loop bound) would be lost
        // before the condition is reached. Inline the condition FIRST.
        if let Statement::DoWhile { body, condition } = stmt {
            self.visit_expression(condition);
            self.visit_statement_list(body);
            return;
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &mut Expression) {
        // First recurse into children
        self.walk_expression(expr);

        // Then modify this expression if it's a register use
        if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
            if let Some(def) = self.definitions.get(r) {
                *expr = def.clone();
            }
        }
    }
}

// Where a statement reads a register, relative to its own nested bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UseSite {
    // In the statement's own expressions (an `if` condition, an assigned value).
    Head,
    // Inside a nested body that runs at most once: an `if` arm, a `switch`
    // case, a block, a `try`.
    Branch,
    // Inside a loop body, which may run any number of times.
    Loop,
}

fn use_site(stmt: &Statement, reg: u32) -> Option<UseSite> {
    if !stmt_uses(stmt, reg) {
        return None;
    }
    let (bodies, is_loop) = nested_bodies(stmt);
    for body in bodies {
        for s in body {
            if let Some(inner) = use_site(s, reg) {
                return Some(if is_loop || inner == UseSite::Loop {
                    UseSite::Loop
                } else {
                    UseSite::Branch
                });
            }
        }
    }
    Some(UseSite::Head)
}

// The statement lists nested directly in `stmt`, and whether they are loop bodies.
fn nested_bodies(stmt: &Statement) -> (Vec<&[Statement]>, bool) {
    match stmt {
        Statement::If {
            then_body,
            else_body,
            ..
        } => (vec![then_body, else_body], false),
        Statement::Switch { cases, default, .. } => (
            cases
                .iter()
                .map(|(_, body)| body.as_slice())
                .chain(default.as_deref())
                .collect(),
            false,
        ),
        Statement::Block(body) => (vec![body], false),
        Statement::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => (vec![try_body, catch_body, finally_body], false),
        Statement::While { body, .. }
        | Statement::DoWhile { body, .. }
        | Statement::For { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::ForOf { body, .. } => (vec![body], true),
        _ => (Vec::new(), false),
    }
}

// Helpers
fn stmt_uses(stmt: &Statement, reg: u32) -> bool {
    struct UsesRegister(u32, bool);
    impl<'a> Visitor<'a> for UsesRegister {
        fn visit_assign_target(&mut self, target: &'a AssignTarget) {
            if let AssignTarget::Binding(Binding::Register(r)) = target {
                if *r == self.0 {
                    self.1 = true;
                }
            }
            self.walk_assign_target(target);
        }
        fn visit_expression(&mut self, expr: &'a Expression) {
            if let Expression::Value(Value::Binding(Binding::Register(r))) = expr {
                if *r == self.0 {
                    self.1 = true;
                }
            }
            self.walk_expression(expr);
        }
    }
    let mut checker = UsesRegister(reg, false);
    checker.visit_statement(stmt);
    checker.1
}

// `R.next()` on a register may be Hermes' IteratorNext, which also sets `R` to
// `undefined` once exhausted. The register is an alias of the iterator whose
// done-check may read a different copy, so the call must stay in place rather
// than sink to its single use past those reads.
fn is_iterator_next_call(value: &Expression) -> bool {
    if let Expression::Call { callee, arguments } = value {
        if let (
            true,
            Expression::Member {
                object,
                property: crate::ir::PropertyKey::Ident(p),
                ..
            },
        ) = (arguments.is_empty(), callee.as_ref())
        {
            return p == "next"
                && matches!(
                    object.as_ref(),
                    Expression::Value(Value::Binding(Binding::Register(_)))
                );
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Constant, PropertyKey};

    #[test]
    fn test_inline_simple() {
        let stmts = vec![
            Statement::assign_reg(
                0,
                Expression::constant(Constant::String("test".to_string())),
            ),
            Statement::assign_reg(
                1,
                Expression::Member {
                    object: Box::new(Expression::Value(Value::Binding(Binding::Register(0)))),
                    property: PropertyKey::Ident("length".to_string()),
                    optional: false,
                },
            ),
        ];

        let result = inline_expressions(stmts);

        // r0 should be inlined into r1's expression
        assert!(result.len() <= 2);
    }

    fn reg(r: u32) -> Expression {
        Expression::Value(Value::Binding(Binding::Register(r)))
    }

    fn var(n: &str) -> Expression {
        Expression::Value(Value::Binding(Binding::Variable(n.into())))
    }

    fn call(callee: &str, arguments: Vec<Expression>) -> Statement {
        Statement::Expr(Expression::Call {
            callee: Box::new(var(callee)),
            arguments,
        })
    }

    fn member(object: Expression, property: &str) -> Expression {
        Expression::Member {
            object: Box::new(object),
            property: PropertyKey::Ident(property.into()),
            optional: false,
        }
    }

    fn render(stmts: &[Statement]) -> String {
        stmts.iter().map(|s| format!("{s:#}\n")).collect()
    }

    // Every register the statements read is assigned somewhere in them.
    fn assert_no_dangling_read(stmts: &[Statement]) {
        let mut counter = UseCounter::new();
        counter.count_uses(stmts);
        for r in counter.use_count.keys() {
            assert!(
                counter.def_count.contains_key(r),
                "r{r} is read but nothing assigns it:\n{}",
                render(stmts)
            );
        }
    }

    #[test]
    fn a_use_after_the_first_statement_of_a_branch_keeps_its_definition() {
        // r0 = o.load(); if (c) { print("first"); print(r0); }
        // The `if` uses r0, so r0's assignment was dropped to inline it, but the
        // inlining was undone by the then-body's first statement, and
        // `print(r0)` read a register nothing assigned (4.21.1: the
        // `CAPABILITY_PATHS.AUTO_COOL_VALID_VALUES` read inside a
        // `typeof f === "function"` guard came out as an undeclared `tmp28`).
        let load = Expression::Call {
            callee: Box::new(member(var("o"), "load")),
            arguments: vec![],
        };
        let stmts = vec![
            Statement::assign_reg(0, load),
            Statement::If {
                condition: var("c"),
                then_body: vec![
                    call(
                        "print",
                        vec![Expression::constant(Constant::String("first".into()))],
                    ),
                    call("print", vec![reg(0)]),
                ],
                else_body: vec![],
            },
        ];
        let out = inline_expressions(stmts);
        assert_no_dangling_read(&out);
        // A call stays where it was: moved into the branch it would run later
        // (after `print("first")`) and only when `c` holds.
        assert_eq!(out.len(), 2, "{}", render(&out));
    }

    #[test]
    fn a_pure_value_reaches_its_use_in_an_else_arm() {
        // r0 = o.a.b; if (c) { f(); } else { x = 1; g(r0); }  ->  ... else { x = 1; g(o.a.b); }
        let stmts = vec![
            Statement::assign_reg(0, member(member(var("o"), "a"), "b")),
            Statement::If {
                condition: var("c"),
                then_body: vec![call("f", vec![])],
                else_body: vec![
                    Statement::Assign {
                        target: AssignTarget::Binding(Binding::Variable("x".into())),
                        value: Expression::constant(Constant::Integer(1)),
                    },
                    call("g", vec![reg(0)]),
                ],
            },
        ];
        let out = inline_expressions(stmts);
        assert_no_dangling_read(&out);
        assert_eq!(out.len(), 1, "{}", render(&out));
        let Statement::If { else_body, .. } = &out[0] else {
            panic!("{}", render(&out));
        };
        assert!(
            render(else_body).contains("(o.a.b)"),
            "{}",
            render(else_body)
        );
    }

    #[test]
    fn a_value_used_in_a_loop_body_is_not_moved_into_it() {
        // r0 = o.a; while (c) { f(); g(r0); }: inlining would re-read `o.a` on
        // every iteration.
        let stmts = vec![
            Statement::assign_reg(0, member(var("o"), "a")),
            Statement::While {
                condition: var("c"),
                body: vec![call("f", vec![]), call("g", vec![reg(0)])],
            },
        ];
        let out = inline_expressions(stmts);
        assert_no_dangling_read(&out);
        assert_eq!(out.len(), 2, "{}", render(&out));
    }

    #[test]
    fn a_use_in_the_statement_itself_still_inlines() {
        // r0 = o.load(); if (r0) { f(); }  ->  if (o.load()) { f(); }
        let load = Expression::Call {
            callee: Box::new(member(var("o"), "load")),
            arguments: vec![],
        };
        let stmts = vec![
            Statement::assign_reg(0, load),
            Statement::If {
                condition: reg(0),
                then_body: vec![call("f", vec![])],
                else_body: vec![],
            },
        ];
        let out = inline_expressions(stmts);
        assert_eq!(out.len(), 1, "{}", render(&out));
    }

    #[test]
    fn a_property_read_stays_before_the_store_that_follows_it() {
        // r0 = o.v; o.v = 9; return r0;
        let stmts = vec![
            Statement::assign_reg(0, member(var("o"), "v")),
            Statement::Assign {
                target: AssignTarget::Member {
                    object: var("o"),
                    property: "v".into(),
                },
                value: Expression::constant(Constant::Integer(9)),
            },
            Statement::Return(Some(reg(0))),
        ];
        assert_eq!(inline_expressions(stmts.clone()), stmts);
    }

    #[test]
    fn a_property_read_does_not_enter_an_arm_past_a_call() {
        // r0 = o.a; if (c) { f(); g(r0); }: `f` may change `o.a`.
        let stmts = vec![
            Statement::assign_reg(0, member(var("o"), "a")),
            Statement::If {
                condition: var("c"),
                then_body: vec![call("f", vec![]), call("g", vec![reg(0)])],
                else_body: vec![],
            },
        ];
        assert_eq!(inline_expressions(stmts.clone()), stmts);
    }

    #[test]
    fn a_call_is_not_moved_behind_a_later_read() {
        // r0 = f(); r1 = o.v; return r1 + r0;  ->  r0 = f(); return o.v + r0;
        let sum = |left| Expression::binary(crate::ir::BinaryOp::Add, left, reg(0));
        let f = Expression::Call {
            callee: Box::new(var("f")),
            arguments: vec![],
        };
        let out = inline_expressions(vec![
            Statement::assign_reg(0, f.clone()),
            Statement::assign_reg(1, member(var("o"), "v")),
            Statement::Return(Some(sum(reg(1)))),
        ]);
        assert_eq!(
            out,
            vec![
                Statement::assign_reg(0, f),
                Statement::Return(Some(sum(member(var("o"), "v")))),
            ]
        );
    }

    #[test]
    fn a_read_still_reaches_the_object_literal_being_filled() {
        // r0 = {}; r1 = o.v; r0.a = 1; r0.b = r1;  ->  ... r0.b = o.v;
        let fill = |property: &str, value| Statement::Assign {
            target: AssignTarget::Member {
                object: reg(0),
                property: property.into(),
            },
            value,
        };
        let out = inline_expressions(vec![
            Statement::assign_reg(0, Expression::Object { properties: vec![] }),
            Statement::assign_reg(1, member(var("o"), "v")),
            fill("a", Expression::constant(Constant::Integer(1))),
            fill("b", reg(1)),
            Statement::Return(Some(reg(0))),
        ]);
        assert_eq!(out[2], fill("b", member(var("o"), "v")), "{}", render(&out));
    }
}
