// Definition-site closure naming, infers names from what value is assigned to closure_N.

use super::closure_usage::{ident_from_property, is_closure_name};
use super::slot_names::{Slot, SlotNames};
use crate::analysis::ClosureContext;
use crate::ir::{
    AssignTarget, Binding, Constant, Expression, PropertyKey, Statement, Value, Visitor,
};
use std::collections::BTreeMap;

use super::closure_definitions::{collect_existing_names, make_unique_name};

// Rename closure variables based on their initialization expression (definition-site naming).
// Complements the usage-based `rename_closure_variables_cross_function` by looking
// at what value is assigned to `closure_N` in the function body.
//
// Returns the total number of variables renamed across all functions.
pub fn rename_closures_from_definitions(
    all_ir: &mut BTreeMap<u32, Vec<Statement>>,
    closure_ctx: Option<&mut ClosureContext>,
) -> usize {
    let Some(ctx) = closure_ctx else {
        return all_ir
            .values_mut()
            .map(|stmts| rename_closures_from_definitions_single(stmts))
            .sum();
    };
    let mut table = SlotNames::build(all_ir, ctx);
    let mut wanted: BTreeMap<Slot, String> = BTreeMap::new();
    for (&func, stmts) in all_ir.iter() {
        let mut inferred = BTreeMap::new();
        scan_closure_defs(stmts, &mut inferred);
        for (name, better) in inferred {
            if let Some(slot) = table.slot(func, &name) {
                wanted.entry(slot).or_insert(better);
            }
        }
    }
    table.rename(&wanted, all_ir, ctx)
}

fn rename_closures_from_definitions_single(stmts: &mut [Statement]) -> usize {
    let mut inferred = BTreeMap::new();
    scan_closure_defs(stmts, &mut inferred);
    if inferred.is_empty() {
        return 0;
    }

    let mut used_names = std::collections::HashSet::new();
    collect_existing_names(stmts, &mut used_names);
    let renames: BTreeMap<String, String> = inferred
        .into_iter()
        .map(|(name, better)| (name, make_unique_name(&better, &mut used_names)))
        .collect();
    crate::analysis::naming::rename_variables_in_stmts(stmts, &renames);
    renames.len()
}

// closure name -> the name its first telling definition suggests
fn scan_closure_defs(stmts: &[Statement], inferred: &mut BTreeMap<String, String>) {
    struct Defs<'a>(&'a mut BTreeMap<String, String>);
    impl Defs<'_> {
        fn record(&mut self, name: &str, value: &Expression) {
            if is_closure_name(name) && !self.0.contains_key(name) {
                if let Some(better) = infer_name_from_definition(value) {
                    self.0.insert(name.to_string(), better);
                }
            }
        }
    }
    impl<'b> Visitor<'b> for Defs<'_> {
        fn visit_statement(&mut self, stmt: &'b Statement) {
            match stmt {
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Variable(name)),
                    value,
                }
                | Statement::Let { name, value, .. } => self.record(name, value),
                _ => {}
            }
            self.walk_statement(stmt);
        }
    }
    let mut defs = Defs(inferred);
    for stmt in stmts {
        defs.visit_statement(stmt);
    }
}

// Infer a variable name from a definition expression.
fn infer_name_from_definition(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Call { callee, arguments } => infer_from_call(callee, arguments),
        Expression::Member {
            object, property, ..
        } => infer_from_member(object, property),
        Expression::New { callee, .. } => infer_from_new_call(callee),
        _ => None,
    }
}

// Infer name from a `new X()` constructor call.
fn infer_from_new_call(callee: &Expression) -> Option<String> {
    let name = match callee {
        Expression::Value(Value::Binding(Binding::Variable(n))) => n.as_str(),
        Expression::Member { property, .. } => {
            if let PropertyKey::Ident(n) = property {
                n.as_str()
            } else {
                return None;
            }
        }
        _ => return None,
    };
    match name {
        "Map" => Some("map".to_string()),
        "Set" => Some("set".to_string()),
        "WeakMap" => Some("weakMap".to_string()),
        "WeakSet" => Some("weakSet".to_string()),
        "WeakRef" => Some("weakRef".to_string()),
        "RegExp" => Some("pattern".to_string()),
        "AbortController" => Some("abortController".to_string()),
        "Promise" => Some("promise".to_string()),
        "XMLHttpRequest" => Some("xhr".to_string()),
        "EventEmitter" => Some("emitter".to_string()),
        _ => None,
    }
}

// Infer name from a function call expression.
fn infer_from_call(callee: &Expression, arguments: &[Expression]) -> Option<String> {
    // Symbol("name") → nameSymbol
    let is_symbol = match callee {
        Expression::Value(Value::Binding(Binding::Variable(n))) => n == "Symbol",
        Expression::Member {
            object, property, ..
        } => {
            matches!(&**object, Expression::Value(Value::Binding(Binding::Variable(n))) if n == "Symbol")
                && matches!(property, PropertyKey::Ident(p) if p == "for")
        }
        _ => false,
    };
    if is_symbol {
        if let Some(name) = arguments.first().and_then(extract_string_value) {
            let sanitized = super::suggestions::sanitize_name(&name);
            if !sanitized.is_empty() && sanitized.len() <= 30 {
                return Some(format!("{sanitized}Symbol"));
            }
        }
        return Some("sym".to_string());
    }

    // Method calls: X.method(args)
    if let Expression::Member {
        object, property, ..
    } = callee
    {
        if let Some(method) = ident_from_property(property) {
            if method == "createContext" {
                return Some("context".to_string());
            }
            if method == "create" {
                if let Expression::Value(Value::Binding(Binding::Variable(obj_name))) = &**object {
                    if obj_name.contains("StyleSheet") {
                        return Some("styles".to_string());
                    }
                }
            }
            if method == "default" {
                if let Expression::Value(Value::Binding(Binding::Variable(obj_name))) = &**object {
                    if obj_name.contains("PrivateField") || obj_name.contains("privateField") {
                        if let Some(field_name) = arguments.first().and_then(extract_string_value) {
                            let sanitized = super::suggestions::sanitize_name(&field_name);
                            if !sanitized.is_empty() && sanitized.len() <= 20 {
                                return Some(format!("{sanitized}Field"));
                            }
                        }
                        return Some("field".to_string());
                    }
                }
            }
            if method.len() > 3
                && method.starts_with("get")
                && method.as_bytes()[3].is_ascii_uppercase()
            {
                return Some(to_camel_case(&method[3..]));
            }
            if method.len() > 3
                && method.starts_with("set")
                && method.as_bytes()[3].is_ascii_uppercase()
            {
                return Some(to_camel_case(&method[3..]));
            }
        }
    }

    None
}

// Infer name from a member access expression.
fn infer_from_member(object: &Expression, property: &PropertyKey) -> Option<String> {
    let prop = ident_from_property(property)?;

    if matches!(
        prop.as_str(),
        "prototype"
            | "exports"
            | "__esModule"
            | "__proto__"
            | "constructor"
            | "length"
            | "toString"
            | "valueOf"
    ) {
        return None;
    }

    if prop == "default" {
        if let Expression::Value(Value::Binding(Binding::Variable(obj_name))) = object {
            if !is_closure_name(obj_name) && !is_generic_var_name(obj_name) && obj_name.len() <= 25
            {
                return Some(obj_name.clone());
            }
        }
        return None;
    }

    let sanitized = super::suggestions::sanitize_name(&prop);
    if !sanitized.is_empty() && sanitized.len() <= 20 {
        return Some(sanitized);
    }

    None
}

fn extract_string_value(expr: &Expression) -> Option<String> {
    if let Expression::Value(Value::Constant(Constant::String(s))) = expr {
        Some(s.clone())
    } else {
        None
    }
}

fn is_generic_var_name(name: &str) -> bool {
    if name.starts_with("arg") && name[3..].chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if name.starts_with("tmp") {
        return true;
    }
    if name.starts_with('r') && name.len() > 1 && name[1..].chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    matches!(
        name,
        "obj"
            | "val"
            | "fn"
            | "mod"
            | "lib"
            | "callback"
            | "arr"
            | "result"
            | "undefined"
            | "null"
            | "self"
    )
}

// Convert PascalCase to camelCase.
fn to_camel_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => {
            let lower: String = c.to_lowercase().collect();
            format!("{}{}", lower, chars.collect::<String>())
        }
        None => String::new(),
    }
}
