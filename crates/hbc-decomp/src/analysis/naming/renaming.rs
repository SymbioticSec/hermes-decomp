use crate::ir::{AssignTarget, Binding, Expression, MutVisitor, PropertyKey, Statement, Value};
use std::collections::BTreeMap;

pub fn rename_registers(stmts: Vec<Statement>, names: &BTreeMap<u32, String>) -> Vec<Statement> {
    stmts.into_iter().map(|s| rename_stmt(s, names)).collect()
}

fn rename_stmt(stmt: Statement, names: &BTreeMap<u32, String>) -> Statement {
    match stmt {
        Statement::Assign { target, value } => Statement::Assign {
            target: rename_target(target, names),
            value: rename_expr(value, names),
        },
        // Without this, `delete r5[r4]` leaked Hermes register names into
        // the final JS (HBC96 reference bundle: 666+ register-name-leak hits).
        Statement::Delete { target, result } => Statement::Delete {
            target: rename_expr(target, names),
            result,
        },
        Statement::Expr(e) => Statement::Expr(rename_expr(e, names)),
        Statement::Return(Some(e)) => Statement::Return(Some(rename_expr(e, names))),
        Statement::Throw(e) => Statement::Throw(rename_expr(e, names)),
        Statement::CondGoto {
            condition,
            target,
            fallthrough,
        } => Statement::CondGoto {
            condition: rename_expr(condition, names),
            target,
            fallthrough,
        },
        Statement::If {
            condition,
            then_body,
            else_body,
        } => Statement::If {
            condition: rename_expr(condition, names),
            then_body: rename_registers(then_body, names),
            else_body: rename_registers(else_body, names),
        },
        Statement::While { condition, body } => Statement::While {
            condition: rename_expr(condition, names),
            body: rename_registers(body, names),
        },
        Statement::Block(inner) => Statement::Block(rename_registers(inner, names)),
        Statement::Let { name, value, kind } => Statement::Let {
            name,
            value: rename_expr(value, names),
            kind,
        },
        Statement::For {
            init,
            condition,
            update,
            body,
        } => Statement::For {
            init: init.map(|s| Box::new(rename_stmt(*s, names))),
            condition: condition.map(|e| rename_expr(e, names)),
            update: update.map(|s| Box::new(rename_stmt(*s, names))),
            body: rename_registers(body, names),
        },
        Statement::DoWhile { body, condition } => Statement::DoWhile {
            body: rename_registers(body, names),
            condition: rename_expr(condition, names),
        },
        Statement::ForIn {
            variable,
            object,
            body,
        } => Statement::ForIn {
            variable: rename_string_var(variable, names),
            object: rename_expr(object, names),
            body: rename_registers(body, names),
        },
        Statement::ForOf {
            variable,
            iterable,
            body,
        } => Statement::ForOf {
            variable: rename_string_var(variable, names),
            iterable: rename_expr(iterable, names),
            body: rename_registers(body, names),
        },
        Statement::Switch {
            discriminant,
            cases,
            default,
        } => Statement::Switch {
            discriminant: rename_expr(discriminant, names),
            cases: cases
                .into_iter()
                .map(|(val, body)| (rename_expr(val, names), rename_registers(body, names)))
                .collect(),
            default: default.map(|d| rename_registers(d, names)),
        },
        Statement::TryCatch {
            try_body,
            catch_param,
            catch_body,
            finally_body,
        } => Statement::TryCatch {
            try_body: rename_registers(try_body, names),
            catch_param: catch_param.map(|p| rename_string_var(p, names)),
            catch_body: rename_registers(catch_body, names),
            finally_body: rename_registers(finally_body, names),
        },
        Statement::Class {
            name,
            super_class,
            constructor,
            methods,
        } => {
            // Rename class name if it's a register pattern (r10xxx)
            let new_name =
                if let Some(reg_num) = name.strip_prefix('r').and_then(|s| s.parse::<u32>().ok()) {
                    names.get(&reg_num).cloned().unwrap_or(name)
                } else {
                    name
                };
            Statement::Class {
                name: new_name,
                super_class: super_class.map(|e| rename_expr(e, names)),
                constructor: constructor.map(|s| Box::new(rename_stmt(*s, names))),
                methods: methods
                    .into_iter()
                    .map(|mut m| {
                        m.value = rename_expr(m.value, names);
                        m
                    })
                    .collect(),
            }
        }
        other => other,
    }
}

// Rename a string variable that might be a register name (e.g., "r10027" → "key").
fn rename_string_var(var: String, names: &BTreeMap<u32, String>) -> String {
    if let Some(reg_num) = var.strip_prefix('r').and_then(|s| s.parse::<u32>().ok()) {
        names.get(&reg_num).cloned().unwrap_or(var)
    } else {
        var
    }
}

fn rename_target(target: AssignTarget, names: &BTreeMap<u32, String>) -> AssignTarget {
    match target {
        AssignTarget::Binding(Binding::Register(r)) => {
            if let Some(name) = names.get(&r) {
                AssignTarget::Binding(Binding::Variable(name.clone()))
            } else {
                AssignTarget::Binding(Binding::Register(r))
            }
        }
        AssignTarget::Member { object, property } => AssignTarget::Member {
            object: rename_expr(object, names),
            property,
        },
        AssignTarget::Index { object, key } => AssignTarget::Index {
            object: rename_expr(object, names),
            key: rename_expr(key, names),
        },
        AssignTarget::DestructuringObject(props) => AssignTarget::DestructuringObject(
            props
                .into_iter()
                .map(|(k, t, def)| {
                    (
                        k,
                        rename_target(t, names),
                        def.map(|e| rename_expr(e, names)),
                    )
                })
                .collect(),
        ),
        AssignTarget::DestructuringObjectRest { properties, rest } => {
            AssignTarget::DestructuringObjectRest {
                properties: properties
                    .into_iter()
                    .map(|(k, t, def)| {
                        (
                            k,
                            rename_target(t, names),
                            def.map(|e| rename_expr(e, names)),
                        )
                    })
                    .collect(),
                rest: Box::new(rename_target(*rest, names)),
            }
        }
        AssignTarget::DestructuringArray(elements) => AssignTarget::DestructuringArray(
            elements
                .into_iter()
                .map(|e| {
                    e.map(|(t, def)| (rename_target(t, names), def.map(|d| rename_expr(d, names))))
                })
                .collect(),
        ),
        AssignTarget::DestructuringArrayRest { elements, rest } => {
            AssignTarget::DestructuringArrayRest {
                elements: elements
                    .into_iter()
                    .map(|e| {
                        e.map(|(t, def)| {
                            (rename_target(t, names), def.map(|d| rename_expr(d, names)))
                        })
                    })
                    .collect(),
                rest: Box::new(rename_target(*rest, names)),
            }
        }
        other => other,
    }
}

fn rename_expr(expr: Expression, names: &BTreeMap<u32, String>) -> Expression {
    match expr {
        Expression::Value(Value::Binding(Binding::Register(r))) => {
            if let Some(name) = names.get(&r) {
                Expression::Value(Value::Binding(Binding::Variable(name.clone())))
            } else {
                Expression::Value(Value::Binding(Binding::Register(r)))
            }
        }
        Expression::Binary { op, left, right } => Expression::Binary {
            op,
            left: Box::new(rename_expr(*left, names)),
            right: Box::new(rename_expr(*right, names)),
        },
        Expression::Unary { op, operand } => Expression::Unary {
            op,
            operand: Box::new(rename_expr(*operand, names)),
        },
        Expression::Call { callee, arguments } => Expression::Call {
            callee: Box::new(rename_expr(*callee, names)),
            arguments: arguments
                .into_iter()
                .map(|a| rename_expr(a, names))
                .collect(),
        },
        Expression::Member {
            object,
            property,
            optional,
        } => Expression::Member {
            object: Box::new(rename_expr(*object, names)),
            property: match property {
                PropertyKey::Computed(k) => PropertyKey::Computed(Box::new(rename_expr(*k, names))),
                other => other,
            },
            optional,
        },
        Expression::New { callee, arguments } => Expression::New {
            callee: Box::new(rename_expr(*callee, names)),
            arguments: arguments
                .into_iter()
                .map(|a| rename_expr(a, names))
                .collect(),
        },
        Expression::Conditional {
            condition,
            then_expr,
            else_expr,
        } => Expression::Conditional {
            condition: Box::new(rename_expr(*condition, names)),
            then_expr: Box::new(rename_expr(*then_expr, names)),
            else_expr: Box::new(rename_expr(*else_expr, names)),
        },
        Expression::Array { elements } => Expression::Array {
            elements: elements
                .into_iter()
                .map(|e| e.map(|ex| rename_expr(ex, names)))
                .collect(),
        },
        Expression::Object { properties } => Expression::Object {
            properties: properties
                .into_iter()
                .map(|mut p| {
                    p.value = rename_expr(p.value, names);
                    if let PropertyKey::Computed(k) = p.key {
                        p.key = PropertyKey::Computed(Box::new(rename_expr(*k, names)));
                    }
                    p
                })
                .collect(),
        },
        Expression::Assignment { target, value } => Expression::Assignment {
            target: Box::new(rename_target(*target, names)),
            value: Box::new(rename_expr(*value, names)),
        },
        Expression::Spread(inner) => Expression::Spread(Box::new(rename_expr(*inner, names))),
        Expression::TemplateLiteral {
            quasis,
            expressions,
        } => Expression::TemplateLiteral {
            quasis,
            expressions: expressions
                .into_iter()
                .map(|e| rename_expr(e, names))
                .collect(),
        },
        Expression::Yield { value, delegate } => Expression::Yield {
            value: Box::new(rename_expr(*value, names)),
            delegate,
        },
        Expression::Await(inner) => Expression::Await(Box::new(rename_expr(*inner, names))),
        other => other,
    }
}

// Rename variables in statements in-place.
pub fn rename_variables_in_stmts(stmts: &mut [Statement], renames: &BTreeMap<String, String>) {
    if log::log_enabled!(target: "renames", log::Level::Trace) {
        for (old, new) in renames {
            log::trace!(target: "renames", "{old} -> {new}");
        }
    }
    let mut rename = RenameVariables(renames);
    for stmt in stmts {
        rename.visit_statement(stmt);
    }
}

// Every place a variable is read, written or declared. Leaving one out splits the
// binding in two: destructuring targets and JSX attributes were, once.
struct RenameVariables<'a>(&'a BTreeMap<String, String>);

impl RenameVariables<'_> {
    fn rename(&self, name: &mut String) {
        if let Some(new) = self.0.get(name) {
            *name = new.clone();
        }
    }
}

impl MutVisitor for RenameVariables<'_> {
    fn visit_statement(&mut self, stmt: &mut Statement) {
        // The name of a class and the parameters of its methods are not variables of
        // this body.
        if let Statement::Class {
            super_class,
            constructor,
            methods,
            ..
        } = stmt
        {
            if let Some(super_class) = super_class {
                self.visit_expression(super_class);
            }
            if let Some(constructor) = constructor {
                self.visit_statement(constructor);
            }
            for method in methods {
                self.visit_expression(&mut method.value);
            }
            return;
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &mut Expression) {
        if let Expression::Value(Value::Binding(Binding::Variable(name))) = expr {
            self.rename(name);
        }
        self.walk_expression(expr);
    }

    fn visit_assign_target(&mut self, target: &mut AssignTarget) {
        if let AssignTarget::Binding(Binding::Variable(name)) = target {
            self.rename(name);
        }
        self.walk_assign_target(target);
    }

    fn visit_binding_def(&mut self, name: &mut String) {
        self.rename(name);
    }
}

#[cfg(test)]
mod tests {
    use super::rename_variables_in_stmts;
    use crate::ir::{Binding, Expression, Statement, Value};
    use std::collections::BTreeMap;

    fn var(n: &str) -> Expression {
        Expression::Value(Value::Binding(Binding::Variable(n.into())))
    }

    #[test]
    fn a_read_inside_a_template_literal_or_spread_is_renamed() {
        // The import binding `_module` became `clamp`, but the read inside
        // `${_module.isMissing(null)},` kept the old name: a ReferenceError.
        let renames = BTreeMap::from([("_module".to_string(), "clamp".to_string())]);
        let mut stmts = vec![
            Statement::Expr(Expression::TemplateLiteral {
                quasis: vec![String::new(), ",".into()],
                expressions: vec![var("_module")],
            }),
            Statement::Expr(Expression::Spread(Box::new(var("_module")))),
        ];
        rename_variables_in_stmts(&mut stmts, &renames);
        assert_eq!(
            stmts,
            vec![
                Statement::Expr(Expression::TemplateLiteral {
                    quasis: vec![String::new(), ",".into()],
                    expressions: vec![var("clamp")],
                }),
                Statement::Expr(Expression::Spread(Box::new(var("clamp")))),
            ]
        );
    }

    #[test]
    fn destructuring_targets_and_jsx_attributes_are_renamed() {
        use crate::ir::AssignTarget;
        let renames = BTreeMap::from([("tmp".to_string(), "first".to_string())]);
        let mut stmts = vec![
            Statement::Assign {
                target: AssignTarget::DestructuringArray(vec![Some((
                    AssignTarget::Binding(Binding::Variable("tmp".into())),
                    None,
                ))]),
                value: var("pair"),
            },
            Statement::Expr(Expression::JSXElement {
                tag: "View".into(),
                attributes: vec![("style".into(), var("tmp"))],
                children: vec![],
            }),
        ];
        rename_variables_in_stmts(&mut stmts, &renames);
        let text = format!("{stmts:?}");
        assert!(!text.contains("tmp"), "{text}");
        assert_eq!(text.matches("first").count(), 2);
    }
}
