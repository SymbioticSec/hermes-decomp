use super::effects::Effects;
use crate::ir::{
    stmt_has_side_effects, AssignTarget, Binding, Expression, ObjectProperty, PropertyKey,
    Statement, Value,
};

mod inline_literals;
mod slot_fills;

use inline_literals::inline_single_use_literals;
pub use slot_fills::fold_slot_index_fills;

#[cfg(test)]
mod tests;

pub fn transform_object_literals(statements: &mut Vec<Statement>) {
    // HBC ≥97 emits a shape-table object literal with placeholder values for
    // non-serializable properties (`{a:1, b:null}`), then fills them via
    // `PutOwnBySlotIdx obj, val, slot`, which lowers to `obj[slot] = val`. Fold
    // those slot fills back into the literal's Nth property before the rest of
    // the object-literal handling runs. Nested if/switch bodies are left
    // alone (see fold_slot_index_fills): folding them broke v98 generators.
    fold_slot_index_fills(statements);

    let mut consumed = vec![false; statements.len()];
    for i in 0..statements.len() {
        if consumed[i] {
            continue;
        }
        let Some(obj_reg) = new_object_reg(&statements[i]) else {
            continue;
        };
        let stores = collect_stores(statements, i, obj_reg, |stmt| {
            let property = stored_property(stmt, obj_reg)?;
            let mut effects = Effects::of_expr(&property.value);
            if let PropertyKey::Computed(key) = &property.key {
                effects.merge(&Effects::of_expr(key));
            }
            Some((effects, property))
        });
        let Some(&(last, _)) = stores.last() else {
            continue;
        };
        // The literal goes where its last store was. Hermes creates the object
        // first and computes the values afterwards; at the place of the
        // creation the literal would read values that do not exist yet
        // (`obj = { a: obj2 }; obj2 = { b: 1 }`).
        consumed[i] = true;
        let mut properties = Vec::with_capacity(stores.len());
        for (at, property) in stores {
            consumed[at] = true;
            properties.push(property);
        }
        consumed[last] = false;
        statements[last] = Statement::assign_reg(obj_reg, Expression::Object { properties });
    }
    drop_marked(statements, &consumed);

    // Nested literals come out innermost first (`r1 = {c:42}; r0 = {b:r1}`).
    // Put each one that is used once into the literal that uses it, so
    // `{a:{b:{c:42}}}` is reconstructed.
    inline_single_use_literals(statements);
}

// The stores that fill the object or array `reg`, created by statement `def`, as
// `(statement index, item)`. `as_store` recognizes one and gives the effects of
// the values it evaluates. A store is only taken while the ones before it can be
// evaluated at its place instead of their own, so the caller builds the literal
// where the last store is.
pub(super) fn collect_stores<T>(
    statements: &[Statement],
    def: usize,
    reg: u32,
    mut as_store: impl FnMut(&Statement) -> Option<(Effects, T)>,
) -> Vec<(usize, T)> {
    let object = Binding::Register(reg);
    let mut stores = Vec::new();
    // What the stores taken so far evaluate, and what ran since the last one.
    let mut moved = Effects::default();
    let mut crossed = Effects::default();
    for (j, stmt) in statements.iter().enumerate().skip(def + 1) {
        if let Some((effects, item)) = as_store(stmt) {
            if effects.reads.contains(&object) || moved.conflicts_with(&crossed) {
                break;
            }
            moved.merge(&effects);
            crossed = Effects::default();
            stores.push((j, item));
            continue;
        }
        if stmt_has_side_effects(stmt) {
            break;
        }
        let effects = Effects::of_stmt(stmt);
        if effects.reads.contains(&object) || effects.writes.contains(&object) {
            break;
        }
        crossed.merge(&effects);
    }
    stores
}

pub(super) fn drop_marked(statements: &mut Vec<Statement>, marked: &[bool]) {
    if marked.iter().any(|&m| m) {
        let mut marks = marked.iter();
        statements.retain(|_| !marks.next().copied().unwrap_or(false));
    }
}

// The register a statement puts a new, empty object into.
fn new_object_reg(stmt: &Statement) -> Option<u32> {
    let Statement::Assign {
        target: AssignTarget::Binding(Binding::Register(r)),
        value,
    } = stmt
    else {
        return None;
    };
    let is_new = match value {
        Expression::Object { properties } => properties.is_empty(),
        Expression::Unknown { opcode, .. } => {
            opcode == "NewObject" || opcode == "NewObjectWithBuffer"
        }
        _ => false,
    };
    is_new.then_some(*r)
}

// `r.key = value` or `r[key] = value` as a property of the literal. `__proto__`
// stays a store: as a literal key it would not define a property.
fn stored_property(stmt: &Statement, obj_reg: u32) -> Option<ObjectProperty> {
    let Statement::Assign { target, value } = stmt else {
        return None;
    };
    let (object, key) = match target {
        AssignTarget::Member { object, property } if property != "__proto__" => {
            (object, PropertyKey::Ident(property.clone()))
        }
        AssignTarget::Index { object, key } => {
            (object, PropertyKey::Computed(Box::new(key.clone())))
        }
        _ => return None,
    };
    if !matches!(object, Expression::Value(Value::Binding(Binding::Register(r))) if *r == obj_reg) {
        return None;
    }
    Some(ObjectProperty {
        key,
        value: value.clone(),
    })
}
