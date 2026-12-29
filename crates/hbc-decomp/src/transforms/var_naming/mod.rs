mod analysis;
mod ancestor_inherit;
mod closure_def_naming;
mod closure_definitions;
mod closure_inference;
mod closure_usage;
mod renaming;
mod slot_names;
mod state;
mod suggestions;

use crate::ir::Statement;
use state::VariableNamer;

use analysis::analyze_stmt;
pub use ancestor_inherit::inherit_ancestor_closure_names;
pub use closure_def_naming::rename_closures_from_definitions;
pub use closure_definitions::{rename_closure_variables, rename_closure_variables_cross_function};
pub use slot_names::{
    captured_slot_names, name_closure_vars, name_closure_vars_of, own_slot_names,
    separate_param_names, unify_slot_names,
};

// Infer and apply better variable names.
//
// This is a two-pass transformation:
// 1. Analysis: Visit all statements to find "naming hints".
//    - Hints come from property accesses (`obj.length` -> `len`),
//    - Initializers (`fetch(...)` -> `response`),
//    - and object keys (`{ email: r0 }` -> `r0` is `email`).
// 2. Renaming: Apply the best found names to variables, replacing generic names like `r0`, `val`.
pub fn infer_variable_names(stmts: Vec<Statement>) -> Vec<Statement> {
    let mut namer = VariableNamer::new();

    // Reserve every name the function already uses, so an inferred name can never
    // land on a binding that is already live. Without this the pass could give two
    // distinct registers one name and collapse them into each other.
    for name in existing_names(&stmts) {
        namer.reserve(&name);
    }

    // First pass: analyze to infer names
    for stmt in &stmts {
        analyze_stmt(&mut namer, stmt);
    }

    // PHASE 2: Infer closure names from usage context
    // This analyzes how closures are used (e.g., .then() -> "promise") to suggest better names
    closure_usage::infer_closure_names_from_usage(&stmts, &mut namer);

    // Second pass: apply inferred names
    stmts
        .into_iter()
        .map(|s| renaming::rename_stmt(&namer, s))
        .collect()
}

// Every variable name the statements already bind or read.
fn existing_names(stmts: &[Statement]) -> std::collections::HashSet<String> {
    use crate::ir::{AssignTarget, Expression, Value, Visitor};
    struct C<'a>(&'a mut std::collections::HashSet<String>);
    impl<'b> Visitor<'b> for C<'_> {
        fn visit_expression(&mut self, e: &'b Expression) {
            if let Expression::Value(Value::Binding(crate::ir::Binding::Variable(n))) = e {
                self.0.insert(n.clone());
            }
            self.walk_expression(e);
        }
        fn visit_assign_target(&mut self, t: &'b AssignTarget) {
            if let AssignTarget::Binding(crate::ir::Binding::Variable(n)) = t {
                self.0.insert(n.clone());
            }
            self.walk_assign_target(t);
        }
        // A `let`, a loop head, a catch parameter, a class name: every name a
        // statement introduces. A class named `ExternalPip` next to a slot
        // reading `NativeModules.ExternalPip` is what this guards.
        fn visit_binding_def(&mut self, name: &'b str) {
            self.0.insert(name.to_string());
        }
    }
    let mut out = std::collections::HashSet::new();
    {
        let mut c = C(&mut out);
        for s in stmts {
            c.visit_statement(s);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{AssignTarget, Expression, PropertyKey, Value};

    #[test]
    fn an_inferred_name_never_lands_on_a_live_binding() {
        // Register naming hands out one name per live register, so two distinct
        // objects arrive as `obj` and `obj1`. An inferred name that reused `obj`
        // for the second one merged them, and the config object rendered as
        // `obj.variations = obj`, a self reference losing the outer object.
        let stmts = vec![
            Statement::Let {
                name: "obj".to_string(),
                value: Expression::Value(Value::Constant(crate::ir::Constant::Integer(1))),
                kind: crate::ir::VarKind::Let,
            },
            Statement::Assign {
                target: AssignTarget::Member {
                    object: Expression::Value(Value::Binding(crate::ir::Binding::Variable(
                        "obj".to_string(),
                    ))),
                    property: "variations".to_string(),
                },
                value: Expression::Value(Value::Binding(crate::ir::Binding::Variable(
                    "obj1".to_string(),
                ))),
            },
        ];
        let out = infer_variable_names(stmts);
        let rendered = out
            .iter()
            .map(|s| format!("{s}"))
            .collect::<Vec<_>>()
            .join("");
        assert!(
            !rendered.contains("obj.variations = obj;"),
            "the two bindings must not collapse onto one name: {rendered}"
        );
    }

    #[test]
    fn test_fetch_naming() {
        // r0 = fetch(url) → response = fetch(url)
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
            value: Expression::Call {
                callee: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("fetch".to_string()),
                ))),
                arguments: vec![Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("url".to_string()),
                ))],
            },
        }];

        let result = infer_variable_names(stmts);

        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "response")
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_property_naming() {
        // r0 = obj.length → length = obj.length (raw property name preferred)
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
            value: Expression::Member {
                object: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("obj".to_string()),
                ))),
                property: PropertyKey::Ident("length".to_string()),
                optional: false,
            },
        }];

        let result = infer_variable_names(stmts);

        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "length")
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_http_query_object_named_request() {
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(2)),
            value: Expression::Object {
                properties: vec![
                    crate::ir::ObjectProperty {
                        key: PropertyKey::Ident("url".into()),
                        value: Expression::Value(Value::Binding(crate::ir::Binding::Variable(
                            "u".into(),
                        ))),
                    },
                    crate::ir::ObjectProperty {
                        key: PropertyKey::Ident("query".into()),
                        value: Expression::Value(Value::Binding(crate::ir::Binding::Variable(
                            "q".into(),
                        ))),
                    },
                ],
            },
        }];
        let result = infer_variable_names(stmts);
        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "request"),
                "got {target:?}"
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_new_instance_naming() {
        // r0 = new Date() → date = new Date()
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
            value: Expression::New {
                callee: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("Date".to_string()),
                ))),
                arguments: vec![],
            },
        }];

        let result = infer_variable_names(stmts);

        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "date")
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_binary_op_naming() {
        // r0 = a + b → sum = a + b
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
            value: Expression::Binary {
                op: crate::ir::BinaryOp::Add,
                left: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("a".to_string()),
                ))),
                right: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("b".to_string()),
                ))),
            },
        }];

        let result = infer_variable_names(stmts);

        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "sum")
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_array_index_zero_naming() {
        // r0 = arr[0] → first = arr[0]
        let stmts = vec![Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
            value: Expression::Member {
                object: Box::new(Expression::Value(Value::Binding(
                    crate::ir::Binding::Variable("items".to_string()),
                ))),
                property: PropertyKey::Index(0),
                optional: false,
            },
        }];

        let result = infer_variable_names(stmts);

        if let Statement::Assign { target, .. } = &result[0] {
            assert!(
                matches!(target, AssignTarget::Binding(crate::ir::Binding::Variable(n)) if n == "first")
            );
        } else {
            panic!("Expected assign statement");
        }
    }

    #[test]
    fn test_unique_names() {
        // Two fetch calls should get unique names
        let stmts = vec![
            Statement::Assign {
                target: AssignTarget::Binding(crate::ir::Binding::Register(0)),
                value: Expression::Call {
                    callee: Box::new(Expression::Value(Value::Binding(
                        crate::ir::Binding::Variable("fetch".to_string()),
                    ))),
                    arguments: vec![],
                },
            },
            Statement::Assign {
                target: AssignTarget::Binding(crate::ir::Binding::Register(1)),
                value: Expression::Call {
                    callee: Box::new(Expression::Value(Value::Binding(
                        crate::ir::Binding::Variable("fetch".to_string()),
                    ))),
                    arguments: vec![],
                },
            },
        ];

        let result = infer_variable_names(stmts);

        let names: Vec<_> = result
            .iter()
            .filter_map(|s| {
                if let Statement::Assign {
                    target: AssignTarget::Binding(crate::ir::Binding::Variable(n)),
                    ..
                } = s
                {
                    Some(n.clone())
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
    }

    #[test]
    fn a_rename_reaches_template_holes_and_destructuring_targets() {
        // `s` is one binding assigned in both arms of an if/else and read after
        // the join, so register naming hands it one name (`tmp`). The template
        // initializer renames it to `text`; the rename must reach every site,
        // the `${...}` read after the join included, or that read names a
        // binding nothing declares (`let text1 = `${tmp}C``).
        let var =
            |n: &str| Expression::Value(Value::Binding(crate::ir::Binding::Variable(n.into())));
        let assign = |n: &str, value: Expression| Statement::Assign {
            target: AssignTarget::Binding(crate::ir::Binding::Variable(n.into())),
            value,
        };
        let template =
            |quasis: &[&str], expressions: Vec<Expression>| Expression::TemplateLiteral {
                quasis: quasis.iter().map(|q| q.to_string()).collect(),
                expressions,
            };
        let stmts = vec![
            Statement::If {
                condition: var("c"),
                then_body: vec![assign("tmp", template(&["", "B"], vec![var("str")]))],
                else_body: vec![assign("tmp", template(&["", "b"], vec![var("str")]))],
            },
            assign("out", template(&["", "C"], vec![var("tmp")])),
            Statement::Assign {
                target: AssignTarget::DestructuringArray(vec![Some((
                    AssignTarget::Binding(crate::ir::Binding::Variable("tmp".into())),
                    None,
                ))]),
                value: var("pair"),
            },
        ];
        let rendered = infer_variable_names(stmts)
            .iter()
            .map(|s| format!("{s}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !rendered.contains("tmp"),
            "every site of the renamed binding must follow it:\n{rendered}"
        );
        assert!(rendered.contains("${text}C"), "{rendered}");
    }
}
