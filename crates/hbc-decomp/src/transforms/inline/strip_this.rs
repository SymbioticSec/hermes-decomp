// Strip meaningless Hermes `this` arguments from calls.
//
// In Hermes bytecode, ALL function calls pass `this` as arguments[0].
// For non-method calls, this is meaningless (register reuse artifact).
// This pass strips it at the IR level so that dead assignment elimination
// can catch variables that were only used as `this` arguments.

use crate::ir::{AssignTarget, Expression, PropertyKey, Statement, Value};

// `HermesInternal.concat(a, b, c, ...)` (emitted for template literals / string
// concatenation) takes real operands, NOT a `this` receiver. Its first argument
// must never be stripped.
fn is_hermes_internal_concat(callee: &Expression) -> bool {
    if let Expression::Member {
        object, property, ..
    } = callee
    {
        let is_concat =
            matches!(property, PropertyKey::Ident(p) | PropertyKey::String(p) if p == "concat");
        if is_concat {
            return mentions_hermes_internal(object);
        }
    }
    false
}

// `Object.<name>`, regardless of how the global `Object` is rendered (bare
// variable, member on globalThis, etc.).
fn is_object_method(callee: &Expression, names: &[&str]) -> bool {
    matches!(
        callee,
        Expression::Member {
            object,
            property: PropertyKey::Ident(p) | PropertyKey::String(p),
            ..
        } if names.contains(&p.as_str()) && is_object_global(object)
    )
}

fn is_object_global(expr: &Expression) -> bool {
    match expr {
        Expression::Value(Value::Binding(crate::ir::Binding::Variable(v))) => v == "Object",
        Expression::Member {
            property: PropertyKey::Ident(p) | PropertyKey::String(p),
            ..
        } => p == "Object",
        _ => false,
    }
}

// What a call without a receiver passes in its place.
fn is_trivial_receiver(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Value(Value::Constant(crate::ir::Constant::Undefined) | Value::Global)
    )
}

fn mentions_hermes_internal(e: &Expression) -> bool {
    match e {
        Expression::Value(Value::Binding(crate::ir::Binding::Variable(v))) => v == "HermesInternal",
        Expression::Member {
            object, property, ..
        } => {
            matches!(property, PropertyKey::Ident(p) | PropertyKey::String(p) if p == "HermesInternal")
                || mentions_hermes_internal(object)
        }
        _ => false,
    }
}

// Strip meaningless `this` from Call expressions at the IR level.
// - For method calls (callee is Member, object == args[0]): strip args[0]
// - For variable callees (not Member): strip args[0] if non-trivial
// - For explicit .call (callee is Member with prop "call"): strip args[0] (function self-ref)
// - Keep args[0] only when it's needed (already undefined/global -> keep as-is for consistency)
pub fn strip_hermes_this(stmts: &mut [Statement]) {
    for stmt in stmts.iter_mut() {
        strip_this_in_stmt(stmt);
    }
}

fn strip_this_in_stmt(stmt: &mut Statement) {
    match stmt {
        Statement::Assign { target, value } => {
            strip_this_in_target(target);
            strip_this_in_expr(value);
        }
        Statement::Let { value, .. } => strip_this_in_expr(value),
        Statement::Expr(e) => strip_this_in_expr(e),
        Statement::Return(Some(e)) | Statement::Throw(e) => strip_this_in_expr(e),
        Statement::If {
            condition,
            then_body,
            else_body,
        } => {
            strip_this_in_expr(condition);
            strip_hermes_this(then_body);
            strip_hermes_this(else_body);
        }
        Statement::While { condition, body } | Statement::DoWhile { condition, body } => {
            strip_this_in_expr(condition);
            strip_hermes_this(body);
        }
        Statement::For {
            init,
            condition,
            update,
            body,
        } => {
            if let Some(s) = init {
                strip_this_in_stmt(s);
            }
            if let Some(e) = condition {
                strip_this_in_expr(e);
            }
            if let Some(s) = update {
                strip_this_in_stmt(s);
            }
            strip_hermes_this(body);
        }
        Statement::ForIn { object, body, .. } => {
            strip_this_in_expr(object);
            strip_hermes_this(body);
        }
        Statement::ForOf { iterable, body, .. } => {
            strip_this_in_expr(iterable);
            strip_hermes_this(body);
        }
        Statement::Block(inner) => strip_hermes_this(inner),
        Statement::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => {
            strip_hermes_this(try_body);
            strip_hermes_this(catch_body);
            strip_hermes_this(finally_body);
        }
        Statement::Switch {
            discriminant,
            cases,
            default,
        } => {
            strip_this_in_expr(discriminant);
            for (e, body) in cases.iter_mut() {
                strip_this_in_expr(e);
                strip_hermes_this(body);
            }
            if let Some(d) = default {
                strip_hermes_this(d);
            }
        }
        _ => {}
    }
}

fn strip_this_in_target(target: &mut AssignTarget) {
    match target {
        AssignTarget::Member { object, .. } => strip_this_in_expr(object),
        AssignTarget::Index { object, key } => {
            strip_this_in_expr(object);
            strip_this_in_expr(key);
        }
        _ => {}
    }
}

fn strip_this_in_expr(expr: &mut Expression) {
    match expr {
        Expression::Call { callee, arguments } => {
            // First recurse into sub-expressions
            strip_this_in_expr(callee);
            for arg in arguments.iter_mut() {
                strip_this_in_expr(arg);
            }
            // Now strip `this` (arguments[0]) if appropriate.
            // In Hermes bytecode, ALL function calls pass `this` as arguments[0].
            if arguments.is_empty() {
                return;
            }
            // Builtins whose first argument is a real operand, not a receiver.
            if is_hermes_internal_concat(callee) {
                return;
            }
            // `Object.create(parent)` synthesized from the NewObjectWithParent
            // opcode carries a single genuine argument and no ABI `this`
            // receiver. A real source `Object.create(proto)` compiles to a Call
            // with two arguments (receiver + proto), so only the single-arg form
            // is the synthetic one whose argument must be preserved.
            if arguments.len() == 1 && is_object_method(callee, &["create", "getPrototypeOf"]) {
                return;
            }
            // `Reflect.construct(callee, [args], newTarget)` synthesized from
            // `CallWithNewTarget` has 3 args with no ABI `this` receiver
            // (a real user call has 4 args starting with `Reflect`).
            if arguments.len() == 3
                && matches!(arguments.get(1), Some(Expression::Array { .. }))
                && matches!(
                    callee.as_ref(),
                    Expression::Member {
                        object,
                        property: PropertyKey::Ident(p),
                        ..
                    } if p == "construct"
                        && matches!(
                            object.as_ref(),
                            Expression::Member {
                                object: root,
                                property: PropertyKey::Ident(o),
                                ..
                            } if o == "Reflect" && matches!(root.as_ref(), Expression::Value(Value::Global))
                        )
                )
            {
                return;
            }
            // The builtins behind `{...o}`, `{a, ...rest} = o` and
            // `{__proto__: p, n: 3}` are lowered to these two, without a
            // receiver. In a real source call the receiver is `Object`;
            // anything else in front is the object being filled.
            if is_object_method(callee, &["assign", "setPrototypeOf"])
                && !is_object_global(&arguments[0])
                && !is_trivial_receiver(&arguments[0])
            {
                return;
            }
            // A reconstructed spread call (`f(...a)`) has a real first argument,
            // never a Hermes `this` receiver (which is a plain value).
            if matches!(arguments.first(), Some(Expression::Spread(_))) {
                return;
            }
            let first = &arguments[0];
            let should_strip = if let Expression::Member {
                object, property, ..
            } = callee.as_ref()
            {
                if matches!(property, PropertyKey::Ident(p) if p == "call") {
                    // Explicit .call() from source: strip the function self-reference (first arg),
                    // keeping the user-supplied receiver as the new first arg.
                    true
                } else {
                    // Member callee (method call): strip if object matches first arg (receiver IS the object)
                    // For non-matching (e.g., globalThis.func(garbage_this, ...)), also strip.
                    let is_method_call = **object == *first;
                    if is_method_call {
                        true // Standard method call: obj.method(obj, args) -> obj.method(args)
                    } else {
                        // Member on global or unrelated receiver -- always strip (garbage this)
                        true
                    }
                }
            } else {
                // Variable/non-member callee: only strip a trivial receiver
                // (undefined/global). A real receiver (`const push = arr.push;
                // Call(push, arr, x)`) must stay bound via `.call(arr, x)`.
                if !is_trivial_receiver(first) {
                    let f = std::mem::replace(callee.as_mut(), Expression::Value(Value::Global));
                    **callee = Expression::member(f, "call");
                    return;
                }
                true
            };
            if should_strip {
                arguments.remove(0);
            }
        }
        Expression::Binary { left, right, .. } => {
            strip_this_in_expr(left);
            strip_this_in_expr(right);
        }
        Expression::Unary { operand, .. } => strip_this_in_expr(operand),
        Expression::New { callee, arguments } => {
            strip_this_in_expr(callee);
            for a in arguments.iter_mut() {
                strip_this_in_expr(a);
            }
        }
        Expression::Member { object, .. } => strip_this_in_expr(object),
        Expression::Conditional {
            condition,
            then_expr,
            else_expr,
        } => {
            strip_this_in_expr(condition);
            strip_this_in_expr(then_expr);
            strip_this_in_expr(else_expr);
        }
        Expression::Array { elements } => {
            for e in elements.iter_mut().flatten() {
                strip_this_in_expr(e);
            }
        }
        Expression::Object { properties } => {
            for p in properties.iter_mut() {
                strip_this_in_expr(&mut p.value);
            }
        }
        Expression::Assignment { target, value } => {
            crate::ir::for_each_target_expression_mut(target, &mut strip_this_in_expr);
            strip_this_in_expr(value);
        }
        Expression::Spread(inner) => strip_this_in_expr(inner),
        Expression::TemplateLiteral { expressions, .. } => {
            for e in expressions.iter_mut() {
                strip_this_in_expr(e);
            }
        }
        Expression::Yield { value, .. } => strip_this_in_expr(value),
        Expression::Await(inner) => strip_this_in_expr(inner),
        _ => {}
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

    fn stripped(callee: Expression, arguments: Vec<Expression>) -> Vec<Expression> {
        let mut stmts = vec![Statement::Expr(Expression::call(callee, arguments))];
        strip_hermes_this(&mut stmts);
        match stmts.remove(0) {
            Statement::Expr(Expression::Call { arguments, .. }) => arguments,
            other => panic!("expected a call, got {other:?}"),
        }
    }

    #[test]
    fn the_target_of_a_builtin_copy_is_not_a_receiver() {
        // {__proto__: p, n: 3} -> Object.assign(Object.create(p), { n: 3 })
        let create = Expression::call(object_method("create"), vec![Expression::register(0)]);
        let rest = Expression::Object {
            properties: vec![ObjectProperty {
                key: PropertyKey::Ident("n".into()),
                value: Expression::constant(Constant::Integer(3)),
            }],
        };
        let arguments = vec![create, rest];
        assert_eq!(
            stripped(object_method("assign"), arguments.clone()),
            arguments
        );
        let empty = Expression::Object { properties: vec![] };
        let arguments = vec![empty, Expression::register(1)];
        assert_eq!(
            stripped(object_method("assign"), arguments.clone()),
            arguments
        );
    }

    #[test]
    fn the_receiver_of_a_source_call_is_stripped() {
        let object = Expression::member(Expression::Value(Value::Global), "Object");
        assert_eq!(
            stripped(
                object_method("assign"),
                vec![object, Expression::register(0), Expression::register(1)]
            ),
            vec![Expression::register(0), Expression::register(1)]
        );
    }
}
