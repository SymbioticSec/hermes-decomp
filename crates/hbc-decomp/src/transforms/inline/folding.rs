// Object/Array literal folding passes.

use crate::ir::{
    map_nested_bodies_mut, AssignTarget, Binding, Expression, ObjectProperty, PropertyKey,
    Statement, Value, VarKind,
};
use crate::transforms::effects::Effects;

// === Object literal folding pass ===
// Folds `obj = {}; obj.a = 1; obj.b = 2;` -> `obj = { a: 1, b: 2 }`

// Fold sequential property assignments into the preceding object literal initialization.
// Works on both `let obj = {}; obj.a = 1;` and `obj = {}; obj.a = 1;` patterns.
pub fn fold_object_literals(stmts: Vec<Statement>) -> Vec<Statement> {
    let mut result: Vec<Statement> = Vec::with_capacity(stmts.len());
    let mut iter = stmts.into_iter().peekable();

    while let Some(stmt) = iter.next() {
        // Try to detect an object initialization statement
        let (obj_name, mut properties, is_let, var_kind) = match &stmt {
            Statement::Let {
                name,
                value: Expression::Object { properties },
                kind,
            } => (name.clone(), properties.clone(), true, Some(*kind)),
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable(name)),
                value: Expression::Object { properties },
            } => (name.clone(), properties.clone(), false, None),
            _ => {
                let mut s = stmt;
                fold_object_literals_recurse(&mut s);
                result.push(s);
                continue;
            }
        };

        // Collect consecutive property assignments to this object
        let mut folded_count = 0;
        while let Some(next) = iter.peek() {
            match next {
                Statement::Assign {
                    target: AssignTarget::Member { object, property },
                    value,
                } => {
                    // Check object is Variable(obj_name)
                    if !matches!(object, Expression::Value(Value::Binding(Binding::Variable(n))) if n == &obj_name)
                    {
                        break;
                    }
                    // Don't fold if value references the object itself (e.g. obj.constructor = obj).
                    // A store to `__proto__` sets the prototype, a literal key would not.
                    if expr_references_var(value, &obj_name) || property == "__proto__" {
                        break;
                    }
                    // Check if property already exists -- if so, replace its value
                    let key = PropertyKey::Ident(property.clone());
                    if let Some(existing) = properties.iter_mut().find(|p| p.key == key) {
                        if existing.value.has_side_effects() || value.has_side_effects() {
                            break;
                        }
                        existing.value = value.clone();
                    } else {
                        properties.push(ObjectProperty {
                            key,
                            value: value.clone(),
                        });
                    }
                    folded_count += 1;
                    iter.next(); // consume
                }
                // Stop at any non-property-assignment statement
                _ => break,
            }
        }

        if folded_count > 0 {
            // Reconstruct with the folded properties
            let obj_expr = Expression::Object { properties };
            let mut s = if is_let {
                Statement::Let {
                    name: obj_name,
                    value: obj_expr,
                    kind: var_kind.unwrap_or(VarKind::Let),
                }
            } else {
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Variable(obj_name)),
                    value: obj_expr,
                }
            };
            fold_object_literals_recurse(&mut s);
            result.push(s);
        } else {
            let mut s = stmt;
            fold_object_literals_recurse(&mut s);
            result.push(s);
        }
    }

    result
}

fn fold_object_literals_recurse(stmt: &mut Statement) {
    map_nested_bodies_mut(stmt, fold_object_literals);
}

// Check if an expression references a specific variable name.
fn expr_references_var(expr: &Expression, var_name: &str) -> bool {
    Effects::of_expr(expr)
        .reads
        .iter()
        .any(|b| matches!(b, Binding::Variable(name) if name == var_name))
}

// === Array literal folding pass ===
// Folds `items = []; items[0] = x; items[1] = y;` -> `items = [x, y]`
// Also handles sparse arrays: `items = [, ]; items[0] = x; items[1] = y;` -> `items = [x, y]`

// Fold sequential index assignments into the preceding array literal initialization.
pub fn fold_array_literals(stmts: Vec<Statement>) -> Vec<Statement> {
    let mut result: Vec<Statement> = Vec::with_capacity(stmts.len());
    let mut iter = stmts.into_iter().peekable();

    while let Some(stmt) = iter.next() {
        // Try to detect an array initialization statement
        let (arr_name, mut elements, is_let, var_kind) = match &stmt {
            Statement::Let {
                name,
                value: Expression::Array { elements },
                kind,
            } => (name.clone(), elements.clone(), true, Some(*kind)),
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable(name)),
                value: Expression::Array { elements },
            } => (name.clone(), elements.clone(), false, None),
            _ => {
                let mut s = stmt;
                fold_array_literals_recurse(&mut s);
                result.push(s);
                continue;
            }
        };

        // Collect consecutive index assignments to this array
        let mut folded_count = 0;
        while let Some(next) = iter.peek() {
            match next {
                Statement::Assign {
                    target: AssignTarget::Index { object, key },
                    value,
                } => {
                    // Check object is Variable(arr_name)
                    if !matches!(object, Expression::Value(Value::Binding(Binding::Variable(n))) if n == &arr_name)
                    {
                        break;
                    }
                    // Check key is a constant integer index
                    let idx = match key {
                        Expression::Value(Value::Constant(crate::ir::Constant::Integer(i))) => {
                            *i as usize
                        }
                        _ => break,
                    };
                    // Don't fold if value references the array itself
                    if expr_references_var(value, &arr_name) {
                        break;
                    }
                    // Extend elements array if needed
                    while elements.len() <= idx {
                        elements.push(None);
                    }
                    elements[idx] = Some(value.clone());
                    folded_count += 1;
                    iter.next(); // consume
                }
                _ => break,
            }
        }

        if folded_count > 0 {
            let arr_expr = Expression::Array { elements };
            let mut s = if is_let {
                Statement::Let {
                    name: arr_name,
                    value: arr_expr,
                    kind: var_kind.unwrap_or(VarKind::Let),
                }
            } else {
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Variable(arr_name)),
                    value: arr_expr,
                }
            };
            fold_array_literals_recurse(&mut s);
            result.push(s);
        } else {
            let mut s = stmt;
            fold_array_literals_recurse(&mut s);
            result.push(s);
        }
    }

    result
}

fn fold_array_literals_recurse(stmt: &mut Statement) {
    map_nested_bodies_mut(stmt, fold_array_literals);
}
