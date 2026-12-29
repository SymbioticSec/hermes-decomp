use super::closure_inference::infer_name_from_closure_usage;
use super::closure_usage::{
    collect_closure_usage_in_stmt, ident_from_property, is_closure_name, is_usable_object_key,
    unique_object_key, ClosureUsageInfo,
};
use super::slot_names::{is_factory_role, param_stored_in, separate_param_names, Slot, SlotNames};
use crate::analysis::metro::FactoryRoles;
use crate::analysis::{ClosureContext, ClosureSlotValue};
use crate::ir::{AssignTarget, Binding, Expression, Statement, Value, Visitor};
use std::collections::BTreeMap;

// Cross-function closure naming: aggregates the usage of a slot across every function
// that reads it, to infer one consistent name for it.
//
// If functions A, B, C all call `setToken()` on the same slot, we infer "authStore"
// once and apply it everywhere, no `authStore`/`authStore2` inconsistency.
//
// Object-key ground truth (`{ login: closure_1_0 }`) also fills the parent
// parameter that was stored into that slot, so `forgotPassword(arg0)` becomes
// `forgotPassword(login)`.
//
// Returns the number of closure variables renamed.
pub fn rename_closure_variables_cross_function(
    all_ir: &mut BTreeMap<u32, Vec<Statement>>,
    closure_ctx: &mut ClosureContext,
    param_names: &mut BTreeMap<u32, Vec<Option<String>>>,
) -> usize {
    // Phase 1: Collect usage per slot across ALL functions
    let mut table = SlotNames::build(all_ir, closure_ctx);
    let mut slot_usage: BTreeMap<Slot, ClosureUsageInfo> = BTreeMap::new();
    for (&func_id, stmts) in all_ir.iter() {
        let mut usage_map: BTreeMap<String, ClosureUsageInfo> = BTreeMap::new();
        for stmt in stmts {
            collect_closure_usage_in_stmt(stmt, &mut usage_map);
        }
        for (closure_name, info) in usage_map {
            let Some(slot) = table.slot(func_id, &closure_name) else {
                continue;
            };
            let agg = slot_usage.entry(slot).or_default();
            agg.properties.extend(info.properties);
            agg.methods.extend(info.methods);
            agg.object_keys.extend(info.object_keys);
            agg.called_as_function |= info.called_as_function;
            agg.indexed_accesses += info.indexed_accesses;
            agg.spread |= info.spread;
        }
    }

    // Phase 2: Infer one name per slot from the aggregated usage
    let mut slot_names: BTreeMap<Slot, String> = BTreeMap::new();
    for (&slot, info) in &slot_usage {
        // Try to get a name hint from ClosureContext (what value was stored in this slot)
        let slot_hint = closure_ctx
            .function_closures
            .get(&slot.0)
            .and_then(|ci| ci.slots.get(&slot.1))
            .map(|sv| match sv {
                ClosureSlotValue::Variable(v) => v.as_str(),
                ClosureSlotValue::Function { name: Some(n), .. } => n.as_str(),
                ClosureSlotValue::Constant(c) => c.as_str(),
                _ => "",
            })
            .filter(|s| !s.is_empty());
        let from_key = unique_object_key(info);
        let Some(inferred) = infer_name_from_closure_usage(info, slot_hint) else {
            continue;
        };
        // `lib`/`mod`/`obj` are type fallbacks. Do not paint a slot with them:
        // they stick and hide a later object-key name (`{ login: closure_1_0 }`
        // only appears after reconstruct).
        if from_key.is_none() && is_weak_usage_name(&inferred) {
            continue;
        }
        // An object key is ground truth for the parameter stored in the slot too.
        if from_key.as_deref() == Some(inferred.as_str()) {
            if let Some(idx) = param_stored_in(&table, slot, closure_ctx, param_names) {
                let owner = closure_ctx.scope_function(slot.0);
                fill_param_name(param_names, owner, idx, &inferred);
            }
        }
        slot_names.insert(slot, inferred);
    }

    // Phase 3: Rename each slot in its owner and in every function that reads it
    let mut total_renamed = table.rename(&slot_names, all_ir, closure_ctx);

    // After folding / reconstruct, `{ login: closure_1_0 }` (or `{ login: lib }`
    // if a weak name already stuck) is visible. Apply the key even when usage
    // collection saw no object literal.
    total_renamed += apply_object_key_literals(&mut table, all_ir, closure_ctx, param_names);
    separate_param_names(all_ir, closure_ctx, param_names);
    total_renamed
}

fn fill_param_name(
    param_names: &mut BTreeMap<u32, Vec<Option<String>>>,
    func_id: u32,
    idx: u32,
    name: &str,
) {
    let idx = idx as usize;
    if idx >= crate::analysis::ipa::MAX_PARAM_SLOTS {
        return;
    }
    let entry = param_names.entry(func_id).or_default();
    if entry.len() <= idx {
        entry.resize(idx + 1, None);
    }
    // Never collide with another parameter in this function.
    if entry
        .iter()
        .enumerate()
        .any(|(i, n)| i != idx && n.as_deref() == Some(name))
    {
        return;
    }
    match &entry[idx] {
        None => entry[idx] = Some(name.to_string()),
        Some(existing) if param_name_is_placeholder(existing) => {
            entry[idx] = Some(name.to_string());
        }
        Some(_) => {}
    }
}

fn param_name_is_placeholder(name: &str) -> bool {
    if name.starts_with("closure_") || name.starts_with("outer") {
        return true;
    }
    if let Some(rest) = name.strip_prefix("arg") {
        return rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit());
    }
    matches!(name, "first" | "second" | "third" | "fourth" | "last")
}

fn is_weak_usage_name(name: &str) -> bool {
    matches!(
        name,
        "lib" | "mod" | "obj" | "callback" | "arr" | "fn" | "table" | "ctor" | "store"
    )
}

fn is_renamable_from_object_key(name: &str) -> bool {
    is_closure_name(name) || param_name_is_placeholder(name) || is_weak_usage_name(name)
}

// Walk object literals and `obj.key = var` after folding/reconstruct, and name
// the captured slot / parameter from the key even when the value is no longer
// a raw `closure_*` (a prior pass may have painted it `lib`).
fn apply_object_key_literals(
    table: &mut SlotNames,
    all_ir: &mut BTreeMap<u32, Vec<Statement>>,
    closure_ctx: &mut ClosureContext,
    param_names: &mut BTreeMap<u32, Vec<Option<String>>>,
) -> usize {
    // slot -> unique key, or None if ambiguous
    let mut slot_keys: BTreeMap<Slot, Option<String>> = BTreeMap::new();
    // Same-function `{ login: arg0 }` / Parameter
    let mut direct_params: Vec<(u32, u32, String)> = Vec::new();

    for (&fid, stmts) in all_ir.iter() {
        let mut hits = ObjectKeyHits::default();
        for s in stmts {
            hits.visit_statement(s);
        }
        for hit in hits.0 {
            if !is_usable_object_key(&hit.key) {
                continue;
            }
            if let Some(idx) = hit.param {
                direct_params.push((fid, idx, hit.key.clone()));
            }
            let Some(var) = hit.var else { continue };
            if !is_renamable_from_object_key(&var) {
                continue;
            }
            if let Some(idx) = FactoryRoles::extract_param_index(&var) {
                direct_params.push((fid, idx, hit.key.clone()));
            }
            if let Some(slot) = table.slot(fid, &var) {
                if slot_is_metro_role(closure_ctx, slot) {
                    continue;
                }
                slot_keys
                    .entry(slot)
                    .and_modify(|key| {
                        if key.as_deref() != Some(hit.key.as_str()) {
                            *key = None;
                        }
                    })
                    .or_insert_with(|| Some(hit.key.clone()));
            }
        }
    }

    for (fid, idx, key) in &direct_params {
        fill_param_name(param_names, *fid, *idx, key);
    }

    let wanted: BTreeMap<Slot, String> = slot_keys
        .into_iter()
        .filter_map(|(slot, key)| Some((slot, key?)))
        .collect();
    for (&slot, key) in &wanted {
        if let Some(idx) = param_stored_in(table, slot, closure_ctx, param_names) {
            let owner = closure_ctx.scope_function(slot.0);
            fill_param_name(param_names, owner, idx, key);
        }
    }
    table.rename(&wanted, all_ir, closure_ctx)
}

#[derive(Default)]
struct ObjectKeyHits(Vec<ObjectKeyHit>);

struct ObjectKeyHit {
    key: String,
    var: Option<String>,
    param: Option<u32>,
}

impl<'a> Visitor<'a> for ObjectKeyHits {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        if let Statement::Assign {
            target: AssignTarget::Member { property, .. },
            value,
        } = stmt
        {
            self.record(property.clone(), value);
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        if let Expression::Object { properties } = expr {
            for p in properties {
                if let Some(key) = ident_from_property(&p.key) {
                    self.record(key, &p.value);
                }
            }
        }
        self.walk_expression(expr);
    }
}

impl ObjectKeyHits {
    fn record(&mut self, key: String, value: &Expression) {
        match value {
            Expression::Value(Value::Binding(Binding::Variable(n))) => self.0.push(ObjectKeyHit {
                key,
                var: Some(n.clone()),
                param: None,
            }),
            Expression::Value(Value::Parameter(idx)) => self.0.push(ObjectKeyHit {
                key,
                var: None,
                param: Some(*idx),
            }),
            _ => {}
        }
    }
}

fn slot_is_metro_role(closure_ctx: &ClosureContext, (scope, slot): Slot) -> bool {
    matches!(
        closure_ctx
            .function_closures
            .get(&scope)
            .and_then(|info| info.slots.get(&slot)),
        Some(ClosureSlotValue::Variable(v)) if is_factory_role(v)
    )
}

// Single-function fallback (for functions without a known parent in ClosureContext).
pub fn rename_closure_variables(stmts: &mut [Statement]) -> usize {
    let mut usage_map: BTreeMap<String, ClosureUsageInfo> = BTreeMap::new();
    for stmt in stmts.iter() {
        collect_closure_usage_in_stmt(stmt, &mut usage_map);
    }

    if usage_map.is_empty() {
        return 0;
    }

    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut used_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    collect_existing_names(stmts, &mut used_names);

    for (closure_name, info) in &usage_map {
        if let Some(inferred) = infer_name_from_closure_usage(info, None) {
            let unique = make_unique_name(&inferred, &mut used_names);
            renames.insert(closure_name.clone(), unique);
        }
    }

    if renames.is_empty() {
        return 0;
    }

    let count = renames.len();
    crate::analysis::naming::rename_variables_in_stmts(stmts, &renames);
    count
}

// Collect all non-closure variable names already in use in the statement tree.
pub(super) fn collect_existing_names(
    stmts: &[Statement],
    names: &mut std::collections::HashSet<String>,
) {
    for stmt in stmts {
        collect_names_in_stmt(stmt, names);
    }
}

fn collect_names_in_stmt(stmt: &Statement, names: &mut std::collections::HashSet<String>) {
    // A class binds its name like a `let` does; a capture named after
    // `NativeModules.ExternalPip` next to `class ExternalPip` does not parse.
    if let Statement::Class { name, .. } = stmt {
        names.insert(name.clone());
    }
    match stmt {
        Statement::Assign { target, value } => {
            if let AssignTarget::Binding(Binding::Variable(v)) = target {
                if !is_closure_name(v) {
                    names.insert(v.clone());
                }
            }
            collect_names_in_expr(value, names);
        }
        Statement::Let { name, value, .. } => {
            if !is_closure_name(name) {
                names.insert(name.clone());
            }
            collect_names_in_expr(value, names);
        }
        Statement::Expr(e) | Statement::Return(Some(e)) | Statement::Throw(e) => {
            collect_names_in_expr(e, names);
        }
        Statement::If {
            condition,
            then_body,
            else_body,
        } => {
            collect_names_in_expr(condition, names);
            for s in then_body {
                collect_names_in_stmt(s, names);
            }
            for s in else_body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::While { condition, body } | Statement::DoWhile { body, condition } => {
            collect_names_in_expr(condition, names);
            for s in body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::For {
            init,
            condition,
            update,
            body,
        } => {
            if let Some(s) = init {
                collect_names_in_stmt(s, names);
            }
            if let Some(e) = condition {
                collect_names_in_expr(e, names);
            }
            if let Some(s) = update {
                collect_names_in_stmt(s, names);
            }
            for s in body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::ForOf {
            variable,
            iterable,
            body,
        } => {
            names.insert(variable.clone());
            collect_names_in_expr(iterable, names);
            for s in body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::ForIn {
            variable,
            object,
            body,
        } => {
            names.insert(variable.clone());
            collect_names_in_expr(object, names);
            for s in body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => {
            for s in try_body {
                collect_names_in_stmt(s, names);
            }
            for s in catch_body {
                collect_names_in_stmt(s, names);
            }
            for s in finally_body {
                collect_names_in_stmt(s, names);
            }
        }
        Statement::Switch {
            discriminant,
            cases,
            default,
        } => {
            collect_names_in_expr(discriminant, names);
            for (e, stmts) in cases {
                collect_names_in_expr(e, names);
                for s in stmts {
                    collect_names_in_stmt(s, names);
                }
            }
            if let Some(stmts) = default {
                for s in stmts {
                    collect_names_in_stmt(s, names);
                }
            }
        }
        Statement::Block(stmts) => {
            for s in stmts {
                collect_names_in_stmt(s, names);
            }
        }
        _ => {}
    }
}

fn collect_names_in_expr(expr: &Expression, names: &mut std::collections::HashSet<String>) {
    match expr {
        Expression::Value(Value::Binding(Binding::Variable(v))) => {
            if !is_closure_name(v) {
                names.insert(v.clone());
            }
        }
        Expression::Call { callee, arguments } => {
            collect_names_in_expr(callee, names);
            for a in arguments {
                collect_names_in_expr(a, names);
            }
        }
        Expression::Member { object, .. } => {
            collect_names_in_expr(object, names);
        }
        Expression::Binary { left, right, .. } => {
            collect_names_in_expr(left, names);
            collect_names_in_expr(right, names);
        }
        Expression::Unary { operand, .. } => {
            collect_names_in_expr(operand, names);
        }
        Expression::Assignment { target, value } => {
            crate::ir::for_each_target_expression(target, &mut |e| collect_names_in_expr(e, names));
            collect_names_in_expr(value, names);
        }
        _ => {}
    }
}

// Generate a unique name that doesn't collide with existing names.
pub(super) fn make_unique_name(base: &str, used: &mut std::collections::HashSet<String>) -> String {
    let sanitized = super::suggestions::sanitize_name(base);
    if used.insert(sanitized.clone()) {
        return sanitized;
    }
    let mut counter = 2u32;
    loop {
        let candidate = format!("{sanitized}{counter}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        counter += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::ClosureInfo;
    use crate::ir::{ObjectProperty, PropertyKey};

    fn var(name: &str) -> Expression {
        Expression::Value(Value::Binding(Binding::Variable(name.to_string())))
    }

    fn object_with(key: &str, value: Expression) -> Expression {
        Expression::Object {
            properties: vec![ObjectProperty {
                key: PropertyKey::Ident(key.to_string()),
                value,
            }],
        }
    }

    #[test]
    fn object_key_names_captured_param() {
        // Parent (fid 1) stores param 0 into env slot 0. Child (fid 2) uses
        // `{ login: closure_1_0 }`. The key is ground truth for the param.
        let mut ctx = ClosureContext::new();
        ctx.add_child(1, 2);
        let mut info = ClosureInfo::new();
        info.store_slot(0, ClosureSlotValue::Variable("arg0".into()));
        ctx.add_closure_info(1, info);

        let mut all_ir = BTreeMap::new();
        all_ir.insert(
            1,
            vec![Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("closure_0".into())),
                value: Expression::Value(Value::Parameter(0)),
            }],
        );
        all_ir.insert(
            2,
            vec![Statement::Return(Some(object_with(
                "login",
                var("closure_1_0"),
            )))],
        );

        let mut param_names = BTreeMap::new();
        let renamed =
            rename_closure_variables_cross_function(&mut all_ir, &mut ctx, &mut param_names);
        assert!(renamed > 0, "child capture should be renamed");
        assert_eq!(
            param_names
                .get(&1)
                .and_then(|v| v.first())
                .cloned()
                .flatten(),
            Some("login".to_string())
        );

        let child = format!("{:?}", all_ir.get(&2).unwrap());
        assert!(
            child.contains("login"),
            "child body should use login, got {child}"
        );
        assert!(
            !child.contains("closure_1_0"),
            "child should not keep the diagnostic capture name, got {child}"
        );
    }

    #[test]
    fn object_key_overrides_placeholder_param() {
        let mut ctx = ClosureContext::new();
        ctx.add_child(1, 2);
        let mut info = ClosureInfo::new();
        info.store_slot(0, ClosureSlotValue::Variable("arg0".into()));
        ctx.add_closure_info(1, info);

        let mut all_ir = BTreeMap::new();
        all_ir.insert(
            1,
            vec![Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("closure_0".into())),
                value: Expression::Value(Value::Parameter(0)),
            }],
        );
        all_ir.insert(
            2,
            vec![Statement::Expr(object_with("login", var("closure_1_0")))],
        );

        let mut param_names = BTreeMap::new();
        param_names.insert(1, vec![Some("closure_1_6".into())]);
        rename_closure_variables_cross_function(&mut all_ir, &mut ctx, &mut param_names);
        assert_eq!(
            param_names
                .get(&1)
                .and_then(|v| v.first())
                .cloned()
                .flatten(),
            Some("login".to_string()),
            "object-key ground truth must replace a leaked closure_* param name"
        );
    }

    #[test]
    fn member_assign_key_names_capture() {
        let mut ctx = ClosureContext::new();
        ctx.add_child(1, 2);
        let mut info = ClosureInfo::new();
        info.store_slot(0, ClosureSlotValue::Variable("arg0".into()));
        ctx.add_closure_info(1, info);

        let mut all_ir = BTreeMap::new();
        all_ir.insert(1, vec![]);
        all_ir.insert(
            2,
            vec![Statement::Assign {
                target: AssignTarget::Member {
                    object: var("obj"),
                    property: "login".into(),
                },
                value: var("closure_1_0"),
            }],
        );

        let mut param_names = BTreeMap::new();
        rename_closure_variables_cross_function(&mut all_ir, &mut ctx, &mut param_names);
        assert_eq!(
            param_names
                .get(&1)
                .and_then(|v| v.first())
                .cloned()
                .flatten(),
            Some("login".to_string())
        );
    }

    #[test]
    fn recovers_login_from_already_renamed_lib() {
        // W10 painted the capture `lib` (type fallback). After reconstruct the
        // object key is visible as `{ login: lib }` and must still recover login.
        let mut ctx = ClosureContext::new();
        ctx.add_child(1, 2);
        let mut info = ClosureInfo::new();
        info.store_slot(0, ClosureSlotValue::Variable("lib".into()));
        ctx.add_closure_info(1, info);

        let mut all_ir = BTreeMap::new();
        all_ir.insert(
            1,
            vec![Statement::Assign {
                target: AssignTarget::Binding(Binding::Variable("lib".into())),
                value: Expression::Value(Value::Parameter(0)),
            }],
        );
        all_ir.insert(
            2,
            vec![Statement::Return(Some(object_with("login", var("lib"))))],
        );

        let mut param_names = BTreeMap::new();
        rename_closure_variables_cross_function(&mut all_ir, &mut ctx, &mut param_names);
        assert_eq!(
            param_names
                .get(&1)
                .and_then(|v| v.first())
                .cloned()
                .flatten(),
            Some("login".to_string())
        );
        let child = format!("{:?}", all_ir.get(&2).unwrap());
        assert!(
            child.contains("login") && !child.contains("Variable(\"lib\")"),
            "lib must be renamed to login, got {child}"
        );
    }

    #[test]
    fn does_not_rename_metro_require_from_object_key() {
        let mut ctx = ClosureContext::new();
        ctx.add_child(1, 2);
        let mut info = ClosureInfo::new();
        info.store_slot(1, ClosureSlotValue::Variable("require".into()));
        ctx.add_closure_info(1, info);

        let mut all_ir = BTreeMap::new();
        all_ir.insert(1, vec![]);
        all_ir.insert(
            2,
            vec![Statement::Return(Some(object_with(
                "login",
                var("closure_1_1"),
            )))],
        );

        let mut param_names = BTreeMap::new();
        rename_closure_variables_cross_function(&mut all_ir, &mut ctx, &mut param_names);
        assert!(
            !param_names.contains_key(&1)
                || param_names[&1]
                    .iter()
                    .all(|n| n.as_deref() != Some("login")),
            "must not steal the require slot name from an object key"
        );
        let child = format!("{:?}", all_ir.get(&2).unwrap());
        assert!(
            child.contains("require") || child.contains("closure_1_1"),
            "require capture must not become login, got {child}"
        );
    }
}
