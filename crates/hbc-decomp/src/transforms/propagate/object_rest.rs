use crate::ir::{AssignTarget, Binding, Expression, PropertyKey, Statement, Value, CFG};
use std::collections::HashSet;

// `const {a, ...rest} = source` compiles to
//   excluded = Object.create(null); excluded.a = 0
//   rest = copyDataProperties({}, source, excluded)
// and the builtin is lowered to `Object.assign`, which copies its third argument
// instead of leaving out its keys. Replace that argument by what it stands for:
//   rest = Object.assign({}, source); delete rest.a
//
// Runs on the bytecode as decoded, where a source call `Object.assign(a, b)` still
// reads the function out of a register and cannot be mistaken for the builtin.
pub(super) fn lower_object_rest(cfg: &mut CFG) {
    for block in cfg.blocks_mut() {
        if block.statements.iter().any(|s| builtin_copy(s).is_some()) {
            let statements = std::mem::take(&mut block.statements);
            block.statements = lower_in_block(statements);
        }
    }
}

fn lower_in_block(statements: Vec<Statement>) -> Vec<Statement> {
    let mut out: Vec<Statement> = Vec::with_capacity(statements.len());
    for mut stmt in statements {
        let Some((rest, excluded)) = builtin_copy(&stmt) else {
            out.push(stmt);
            continue;
        };
        let excluded = excluded_keys(&out, excluded);
        if let Statement::Assign {
            value: Expression::Call { arguments, .. },
            ..
        } = &mut stmt
        {
            arguments.truncate(2);
        }
        let Some((keys, stores)) = excluded else {
            out.push(stmt);
            out.push(Statement::Comment(
                "some keys are left out of this copy".to_string(),
            ));
            continue;
        };
        let mut index = 0;
        out.retain(|_| {
            index += 1;
            !stores.contains(&(index - 1))
        });
        out.push(stmt);
        out.extend(keys.into_iter().map(|property| Statement::Delete {
            target: Expression::Member {
                object: Box::new(Expression::register(rest)),
                property,
                optional: false,
            },
            result: None,
        }));
    }
    out
}

// `rest = Object.assign(target, source, excluded)` as emitted for the builtin:
// the register of `rest` and the excluded argument.
fn builtin_copy(stmt: &Statement) -> Option<(u32, &Expression)> {
    match stmt {
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(rest)),
            value: Expression::Call { callee, arguments },
        } if arguments.len() == 3 && is_global_object_method(callee, "assign") => {
            Some((*rest, &arguments[2]))
        }
        _ => None,
    }
}

fn is_global_object_method(callee: &Expression, name: &str) -> bool {
    let is_object = |e: &Expression| {
        matches!(
            e,
            Expression::Member { object, property: PropertyKey::Ident(p), .. }
                if p == "Object" && matches!(object.as_ref(), Expression::Value(Value::Global))
        )
    };
    matches!(
        callee,
        Expression::Member { object, property: PropertyKey::Ident(p), .. }
            if p == name && is_object(object)
    )
}

// The keys of the excluded object, read back from the statements that built it,
// and the positions of the stores that did nothing else. None when it was not
// built the way hermesc does.
fn excluded_keys(
    before: &[Statement],
    excluded: &Expression,
) -> Option<(Vec<PropertyKey>, HashSet<usize>)> {
    let Expression::Value(Value::Binding(Binding::Register(mut object))) = *excluded else {
        return None;
    };
    let mut keys = Vec::new();
    let mut stores = HashSet::new();
    // Registers written after the statement being looked at.
    let mut written_since: HashSet<u32> = HashSet::new();
    let mut created = false;
    for (at, stmt) in before.iter().enumerate().rev() {
        let Statement::Assign { target, value } = stmt else {
            continue;
        };
        match target {
            AssignTarget::Binding(Binding::Register(r)) if *r == object => {
                if let Expression::Value(Value::Binding(Binding::Register(source))) = value {
                    if written_since.contains(source) {
                        return None;
                    }
                    object = *source;
                } else {
                    let mut initial = created_keys(value)?;
                    initial.reverse();
                    keys.extend(initial);
                    created = true;
                    break;
                }
            }
            AssignTarget::Member {
                object: Expression::Value(Value::Binding(Binding::Register(r))),
                property,
            } if *r == object => {
                keys.push(PropertyKey::Ident(property.clone()));
                stores.insert(at);
            }
            AssignTarget::Index {
                object: Expression::Value(Value::Binding(Binding::Register(r))),
                key,
            } if *r == object => {
                match key {
                    Expression::Value(Value::Constant(_)) => {}
                    Expression::Value(Value::Binding(Binding::Register(k)))
                        if !written_since.contains(k) => {}
                    _ => return None,
                }
                keys.push(PropertyKey::Computed(Box::new(key.clone())));
                stores.insert(at);
            }
            _ => {}
        }
        if let AssignTarget::Binding(Binding::Register(r)) = target {
            written_since.insert(*r);
        }
    }
    keys.reverse();
    created.then_some((keys, stores))
}

// `Object.create(null)`, or that with the constant keys filled in at once.
fn created_keys(value: &Expression) -> Option<Vec<PropertyKey>> {
    let Expression::Call { callee, arguments } = value else {
        return None;
    };
    match arguments.as_slice() {
        [_] if is_global_object_method(callee, "create") => Some(Vec::new()),
        [created, Expression::Object { properties }]
            if is_global_object_method(callee, "assign") && created_keys(created).is_some() =>
        {
            Some(properties.iter().map(|p| p.key.clone()).collect())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Constant, ObjectProperty};

    fn object_method(name: &str) -> Expression {
        Expression::member(
            Expression::member(Expression::Value(Value::Global), "Object"),
            name,
        )
    }

    fn int(n: i32) -> Expression {
        Expression::constant(Constant::Integer(n))
    }

    fn empty_object() -> Expression {
        Expression::Object { properties: vec![] }
    }

    fn create_null() -> Expression {
        Expression::call(
            object_method("create"),
            vec![Expression::constant(Constant::Null)],
        )
    }

    fn copy(arguments: Vec<Expression>) -> Statement {
        Statement::assign_reg(9, Expression::call(object_method("assign"), arguments))
    }

    fn delete(property: &str) -> Statement {
        Statement::Delete {
            target: Expression::member(Expression::register(9), property),
            result: None,
        }
    }

    #[test]
    fn excluded_keys_are_deleted_from_the_copy() {
        // v96: r1 = Object.create(null); r1.a = 0; r5 = {}; r3 = r1; copy(r5, r2, r3)
        let source = Expression::Value(Value::Parameter(0));
        let lowered = lower_in_block(vec![
            Statement::assign_reg(1, create_null()),
            Statement::Assign {
                target: AssignTarget::Member {
                    object: Expression::register(1),
                    property: "a".into(),
                },
                value: int(0),
            },
            Statement::assign_reg(5, empty_object()),
            Statement::assign_reg(3, Expression::register(1)),
            copy(vec![
                Expression::register(5),
                source.clone(),
                Expression::register(3),
            ]),
        ]);
        assert_eq!(
            lowered[lowered.len() - 2..],
            [copy(vec![Expression::register(5), source]), delete("a")]
        );
        assert!(!lowered.iter().any(|s| matches!(
            s,
            Statement::Assign {
                target: AssignTarget::Member { .. },
                ..
            }
        )));
    }

    #[test]
    fn constant_keys_come_from_the_object_buffer() {
        // v98: r4 = Object.assign(Object.create(null), {a: 0, b: 0})
        let properties = ["a", "b"]
            .map(|k| ObjectProperty {
                key: PropertyKey::Ident(k.into()),
                value: int(0),
            })
            .to_vec();
        let lowered = lower_in_block(vec![
            Statement::assign_reg(
                4,
                Expression::call(
                    object_method("assign"),
                    vec![create_null(), Expression::Object { properties }],
                ),
            ),
            copy(vec![
                empty_object(),
                Expression::register(2),
                Expression::register(4),
            ]),
        ]);
        assert_eq!(lowered[2..], [delete("a"), delete("b")]);
    }

    #[test]
    fn a_plain_spread_is_left_alone() {
        let spread = vec![copy(vec![empty_object(), Expression::register(2)])];
        assert_eq!(lower_in_block(spread.clone()), spread);
    }
}
