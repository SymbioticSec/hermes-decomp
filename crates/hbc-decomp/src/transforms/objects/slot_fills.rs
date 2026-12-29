use super::drop_marked;
use crate::ir::{
    stmt_has_side_effects, AssignTarget, Binding, Expression, ObjectProperty, Statement, Value,
};
use crate::transforms::effects::Effects;

// Fold `obj = { k0:v0, k1:<placeholder>, ... }; obj[N] = val` (a slot-index
// fill from PutOwnBySlotIdx) into the literal's Nth property. Only replaces a
// placeholder value (null/undefined/empty), which is what the shape-table form
// leaves for non-serializable property values, so a genuine numeric-key write
// is never absorbed. Matches both still-register objects and named
// Variable/Let objects (after register naming).
//
// The FOLD does NOT recurse into if/switch/try/loop: hoisting a value into the
// literal changes when it is evaluated, and nested folding rewrote the v98
// generator result object (`obj = {value, done}; obj[0] = V; return obj`)
// into a shape the reconstructor used to miss. Nested fills therefore stay as
// separate statements, but they are still renamed to their key by
// `rewrite_slot_index_names`, which does recurse.
pub fn fold_slot_index_fills(statements: &mut Vec<Statement>) {
    fold_fills(statements, |stmt, obj, properties| {
        slot_index_fill(stmt, obj, properties.len())
    });
    // `obj = { url: null, body: null }; obj.body = val` after slot-index fills
    // have already become named members.
    fold_fills(statements, |stmt, obj, properties| {
        let (name, value) = named_member_fill(stmt, obj)?;
        let slot = properties.iter().position(|p| prop_key_is(&p.key, &name))?;
        Some((slot, value))
    });
    // Fills we could not hoist (forward-ref values, or an `if` between slots)
    // still use a slot index. Rewrite `obj[N] = val` to `obj.key = val` from
    // the literal's Nth property name so the output matches the shape instead
    // of a numeric index. Evaluation order is unchanged.
    rewrite_slot_index_names(statements);
}

// Move the value of each fill of a placeholder property into the literal, which
// evaluates it earlier: a value that depends on something computed in between
// (`obj = {a: null}; config = {}; obj[0] = config`) stays a separate store.
fn fold_fills(
    statements: &mut Vec<Statement>,
    fill_of: impl Fn(&Statement, &ObjRef, &[ObjectProperty]) -> Option<(usize, Expression)>,
) {
    // Mark consumed fills and drop them all in one pass. Removing each fill inside
    // the loop shifts the tail on every fill, which is O(n^2) on a large function.
    let mut consumed = vec![false; statements.len()];
    for i in 0..statements.len() {
        let Some(obj) = object_literal_def(&statements[i]) else {
            continue;
        };
        let object = obj.binding();
        // What runs between the literal and the fill being looked at.
        let mut crossed = Effects::default();
        // The values already moved, by slot: the literal evaluates its
        // properties in slot order, whatever the order of the fills was.
        let mut folded: Vec<(usize, Effects)> = Vec::new();
        // The slots whose fill stayed where it was.
        let mut left: Vec<usize> = Vec::new();
        for j in i + 1..statements.len() {
            if consumed[j] {
                continue;
            }
            let fill = object_properties(&statements[i])
                .and_then(|properties| fill_of(&statements[j], &obj, properties));
            if let Some((slot, value)) = fill {
                let effects = Effects::of_expr(&value);
                if effects.reads.contains(&object) || left.contains(&slot) {
                    break;
                }
                let out_of_order = folded
                    .iter()
                    .any(|(s, e)| *s > slot && e.conflicts_with(&effects));
                if out_of_order || effects.conflicts_with(&crossed) {
                    // Leave this fill in place but keep folding the other slots,
                    // whose values may still move.
                    crossed.merge(&effects);
                    left.push(slot);
                    continue;
                }
                match object_properties_mut(&mut statements[i]) {
                    Some(properties) if is_placeholder(&properties[slot].value) => {
                        properties[slot].value = value;
                    }
                    _ => break,
                }
                consumed[j] = true;
                folded.push((slot, effects));
                continue;
            }
            if stmt_has_side_effects(&statements[j]) {
                break;
            }
            let effects = Effects::of_stmt(&statements[j]);
            if effects.reads.contains(&object) || effects.writes.contains(&object) {
                break;
            }
            crossed.merge(&effects);
        }
    }
    drop_marked(statements, &consumed);
}

fn named_member_fill(stmt: &Statement, obj: &ObjRef) -> Option<(String, Expression)> {
    let Statement::Assign {
        target: AssignTarget::Member { object, property },
        value,
    } = stmt
    else {
        return None;
    };
    let obj_now = match object {
        Expression::Value(Value::Binding(Binding::Register(r))) => ObjRef::Register(*r),
        Expression::Value(Value::Binding(Binding::Variable(n))) => ObjRef::Name(n.clone()),
        _ => return None,
    };
    if !obj_ref_eq(&obj_now, obj) {
        return None;
    }
    Some((property.clone(), value.clone()))
}

fn prop_key_is(key: &crate::ir::PropertyKey, name: &str) -> bool {
    matches!(key, crate::ir::PropertyKey::Ident(s) | crate::ir::PropertyKey::String(s) if s == name)
}

fn rewrite_slot_index_names(statements: &mut [Statement]) {
    let mut shapes: Vec<(ObjRef, Vec<String>)> = Vec::new();
    rewrite_slot_index_names_in(statements, &mut shapes);
}

// Unlike the folding above, this recurses into nested bodies. Renaming `obj[2]`
// to `obj.end` moves nothing and evaluates nothing, so it is safe inside a branch
// or a loop, and that is where most slot fills actually sit. Shapes from the
// enclosing scope stay visible inside a nested body, and any shape whose object is
// reassigned somewhere in that body is dropped afterwards so a later fill cannot
// be renamed against a stale key list.
fn rewrite_slot_index_names_in(
    statements: &mut [Statement],
    shapes: &mut Vec<(ObjRef, Vec<String>)>,
) {
    for stmt in statements.iter_mut() {
        if let Some((obj, keys)) = object_ident_keys(stmt) {
            shapes.retain(|(o, _)| !obj_ref_eq(o, &obj));
            shapes.push((obj, keys));
            continue;
        }
        let rewritten = (|| {
            let Statement::Assign {
                target: AssignTarget::Index { object, key },
                ..
            } = stmt
            else {
                return None;
            };
            let n = match key {
                Expression::Value(Value::Constant(crate::ir::Constant::Integer(n))) if *n >= 0 => {
                    *n as usize
                }
                _ => return None,
            };
            let obj_now = match object {
                Expression::Value(Value::Binding(Binding::Register(r))) => ObjRef::Register(*r),
                Expression::Value(Value::Binding(Binding::Variable(name))) => {
                    ObjRef::Name(name.clone())
                }
                _ => return None,
            };
            shapes
                .iter()
                .find(|(o, _)| obj_ref_eq(o, &obj_now))
                .and_then(|(_, keys)| {
                    keys.get(n).map(|name| AssignTarget::Member {
                        object: object.clone(),
                        property: name.clone(),
                    })
                })
        })();
        if let Some(new_target) = rewritten {
            if let Statement::Assign { target, .. } = stmt {
                *target = new_target;
            }
            continue;
        }
        if let Some((obj, _)) = shapes.iter().find(|(o, _)| obj_reassigned(stmt, o)) {
            let obj = match obj {
                ObjRef::Register(r) => ObjRef::Register(*r),
                ObjRef::Name(n) => ObjRef::Name(n.clone()),
            };
            shapes.retain(|(o, _)| !obj_ref_eq(o, &obj));
        }

        let mut inner = clone_shapes(shapes);
        crate::ir::map_nested_bodies_mut(stmt, |mut body| {
            rewrite_slot_index_names_in(&mut body, &mut inner);
            body
        });
        shapes.retain(|(o, _)| !reassigns_deep(stmt, o));
    }
}

fn clone_shapes(shapes: &[(ObjRef, Vec<String>)]) -> Vec<(ObjRef, Vec<String>)> {
    shapes
        .iter()
        .map(|(o, k)| {
            let o = match o {
                ObjRef::Register(r) => ObjRef::Register(*r),
                ObjRef::Name(n) => ObjRef::Name(n.clone()),
            };
            (o, k.clone())
        })
        .collect()
}

// Whether `obj` is reassigned anywhere inside `stmt`, at any depth.
fn reassigns_deep(stmt: &Statement, obj: &ObjRef) -> bool {
    use crate::ir::Visitor;
    struct V<'a> {
        obj: &'a ObjRef,
        found: bool,
    }
    impl<'a, 'b> Visitor<'b> for V<'a> {
        fn visit_statement(&mut self, s: &'b Statement) {
            if obj_reassigned(s, self.obj) {
                self.found = true;
            }
            self.walk_statement(s);
        }
    }
    let mut v = V { obj, found: false };
    v.visit_statement(stmt);
    v.found
}

fn expr_object_properties(expr: &Expression) -> Option<&[ObjectProperty]> {
    match expr {
        Expression::Object { properties } => Some(properties),
        // `NewObjectWithBufferAndParent` lowers to
        // `Object.assign(Object.create(proto), { k0: null, ... })`.
        Expression::Call { callee, arguments } if arguments.len() == 2 => {
            let is_assign = matches!(
                callee.as_ref(),
                Expression::Member {
                    property: crate::ir::PropertyKey::Ident(p),
                    ..
                } if p == "assign"
            );
            if is_assign {
                if let Expression::Object { properties } = &arguments[1] {
                    return Some(properties);
                }
            }
            None
        }
        _ => None,
    }
}

fn expr_object_properties_mut(expr: &mut Expression) -> Option<&mut Vec<ObjectProperty>> {
    match expr {
        Expression::Object { properties } => Some(properties),
        Expression::Call { callee, arguments } if arguments.len() == 2 => {
            let is_assign = matches!(
                callee.as_ref(),
                Expression::Member {
                    property: crate::ir::PropertyKey::Ident(p),
                    ..
                } if p == "assign"
            );
            if is_assign {
                if let Expression::Object { properties } = &mut arguments[1] {
                    return Some(properties);
                }
            }
            None
        }
        _ => None,
    }
}

fn object_ident_keys(stmt: &Statement) -> Option<(ObjRef, Vec<String>)> {
    let (obj, props) = match stmt {
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(r)),
            value,
        } => {
            let properties = expr_object_properties(value)?;
            if properties.is_empty() {
                return None;
            }
            (ObjRef::Register(*r), properties)
        }
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Variable(name)),
            value,
        }
        | Statement::Let { name, value, .. } => {
            let properties = expr_object_properties(value)?;
            if properties.is_empty() {
                return None;
            }
            (ObjRef::Name(name.clone()), properties)
        }
        _ => return None,
    };
    let mut keys = Vec::with_capacity(props.len());
    for p in props {
        match &p.key {
            crate::ir::PropertyKey::Ident(s) => keys.push(s.clone()),
            _ => return None,
        }
    }
    Some((obj, keys))
}

fn obj_ref_eq(a: &ObjRef, b: &ObjRef) -> bool {
    match (a, b) {
        (ObjRef::Register(x), ObjRef::Register(y)) => x == y,
        (ObjRef::Name(x), ObjRef::Name(y)) => x == y,
        _ => false,
    }
}

enum ObjRef {
    Register(u32),
    Name(String),
}

impl ObjRef {
    fn binding(&self) -> Binding {
        match self {
            ObjRef::Register(r) => Binding::Register(*r),
            ObjRef::Name(n) => Binding::Variable(n.clone()),
        }
    }
}

fn object_literal_def(stmt: &Statement) -> Option<ObjRef> {
    if object_properties(stmt)?.is_empty() {
        return None;
    }
    match stmt {
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Register(r)),
            ..
        } => Some(ObjRef::Register(*r)),
        Statement::Assign {
            target: AssignTarget::Binding(Binding::Variable(name)),
            ..
        }
        | Statement::Let { name, .. } => Some(ObjRef::Name(name.clone())),
        _ => None,
    }
}

fn object_properties(stmt: &Statement) -> Option<&[ObjectProperty]> {
    match stmt {
        Statement::Assign { value, .. } | Statement::Let { value, .. } => {
            expr_object_properties(value)
        }
        _ => None,
    }
}

fn object_properties_mut(stmt: &mut Statement) -> Option<&mut Vec<ObjectProperty>> {
    match stmt {
        Statement::Assign { value, .. } | Statement::Let { value, .. } => {
            expr_object_properties_mut(value)
        }
        _ => None,
    }
}

// `obj[N] = val` with a constant N < prop_count → (N, val).
fn slot_index_fill(
    stmt: &Statement,
    obj: &ObjRef,
    prop_count: usize,
) -> Option<(usize, Expression)> {
    let Statement::Assign {
        target: AssignTarget::Index { object, key },
        value,
    } = stmt
    else {
        return None;
    };
    let matches_obj = match (obj, object) {
        (ObjRef::Register(r), Expression::Value(Value::Binding(Binding::Register(r2)))) => r == r2,
        (ObjRef::Name(n), Expression::Value(Value::Binding(Binding::Variable(n2)))) => n == n2,
        _ => false,
    };
    if !matches_obj {
        return None;
    }
    let n = match key {
        Expression::Value(Value::Constant(crate::ir::Constant::Integer(n))) if *n >= 0 => {
            *n as usize
        }
        _ => return None,
    };
    if n < prop_count {
        Some((n, value.clone()))
    } else {
        None
    }
}

fn obj_reassigned(stmt: &Statement, obj: &ObjRef) -> bool {
    match (obj, stmt) {
        (
            ObjRef::Register(r),
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r2)),
                ..
            },
        ) => r == r2,
        (
            ObjRef::Name(n),
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable(n2)),
                ..
            },
        ) => n == n2,
        (ObjRef::Name(n), Statement::Let { name, .. }) => name == n,
        _ => false,
    }
}

fn is_placeholder(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Value(Value::Constant(
            crate::ir::Constant::Null | crate::ir::Constant::Undefined
        ))
    )
}
