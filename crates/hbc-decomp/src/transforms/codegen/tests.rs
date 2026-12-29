use super::*;
use crate::ir::{Constant, Expression};

#[test]
fn test_simple_codegen() {
    let stmts = vec![
        Statement::let_stmt("x", Expression::constant(Constant::Integer(42))),
        Statement::Return(Some(Expression::Value(crate::ir::Value::Binding(
            crate::ir::Binding::Register(0),
        )))),
    ];

    let mut codegen = Codegen::new(CodegenOptions::new());
    let output = codegen.generate_statements(&stmts);

    assert!(output.contains("let x = 42;"));
    assert!(output.contains("return r0;"));
}

#[test]
fn test_if_codegen() {
    let stmts = vec![Statement::If {
        condition: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Register(0))),
        then_body: vec![Statement::Return(Some(Expression::constant(
            Constant::Integer(1),
        )))],
        else_body: vec![Statement::Return(Some(Expression::constant(
            Constant::Integer(0),
        )))],
    }];

    let mut codegen = Codegen::new(CodegenOptions::new());
    let output = codegen.generate_statements(&stmts);

    assert!(output.contains("if (r0)"));
    assert!(output.contains("return 1;"));
    assert!(output.contains("return 0;"));
}
#[test]
fn test_require_import_comment() {
    // require(5) with import_map { 5 -> "react-native" } should add /* react-native */
    let mut imports = BTreeMap::new();
    imports.insert(5u32, "react-native".to_string());

    let codegen = Codegen::new(CodegenOptions::new()).with_imports(imports);
    let expr = Expression::call(
        Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
            "require".into(),
        ))),
        vec![
            Expression::constant(Constant::Undefined),
            Expression::constant(Constant::Integer(5)),
        ],
    );
    let result = codegen.generate_expr(&expr);
    assert!(
        result.contains("/* react-native */"),
        "Expected import comment, got: {}",
        result
    );
}

#[test]
fn test_for_of_uses_generate_expr() {
    let stmts = vec![Statement::ForOf {
        variable: "item".into(),
        iterable: Expression::call(
            Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                "require".into(),
            ))),
            vec![
                Expression::constant(Constant::Undefined),
                Expression::constant(Constant::Integer(3)),
            ],
        ),
        body: vec![Statement::Comment("body".into())],
    }];

    let mut imports = BTreeMap::new();
    imports.insert(3u32, "utils".to_string());
    let mut codegen = Codegen::new(CodegenOptions::new()).with_imports(imports);
    let output = codegen.generate_statements(&stmts);
    // ForOf should use generate_expr for iterable, which injects import comments
    assert!(
        output.contains("/* utils */"),
        "ForOf should use generate_expr for iterable, got: {}",
        output
    );
}

#[test]
fn test_switch_uses_generate_expr() {
    let stmts = vec![Statement::Switch {
        discriminant: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
            "x".into(),
        ))),
        cases: vec![(
            Expression::constant(Constant::Integer(1)),
            vec![Statement::Return(Some(Expression::constant(
                Constant::Integer(42),
            )))],
        )],
        default: None,
    }];

    let mut codegen = Codegen::new(CodegenOptions::new());
    let output = codegen.generate_statements(&stmts);
    assert!(output.contains("switch (x)"), "got: {}", output);
    assert!(output.contains("case 1:"), "got: {}", output);
    assert!(output.contains("return 42;"), "got: {}", output);
}

#[test]
fn test_class_super_uses_generate_expr() {
    let stmts = vec![Statement::Class {
        name: "MyClass".into(),
        super_class: Some(Expression::Value(crate::ir::Value::Binding(
            crate::ir::Binding::Variable("BaseClass".into()),
        ))),
        constructor: None,
        methods: vec![],
    }];

    let mut codegen = Codegen::new(CodegenOptions::new());
    let output = codegen.generate_statements(&stmts);
    assert!(
        output.contains("class MyClass extends BaseClass"),
        "got: {}",
        output
    );
}

#[test]
fn test_assign_target_member() {
    let codegen = Codegen::new(CodegenOptions::new());
    let target = crate::ir::AssignTarget::Member {
        object: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
            "obj".into(),
        ))),
        property: "prop".into(),
    };
    let result = codegen.generate_assign_target(&target);
    assert_eq!(result, "obj.prop");
}

#[test]
fn arrow_after_logical_or_is_parenthesized() {
    // `x || (arg0) => {…}` is a SyntaxError; need `x || ((arg0) => …)`.
    use crate::ir::{FunctionId, Value};
    let codegen = Codegen::new(CodegenOptions::new());
    let arrow = Expression::Function {
        id: FunctionId(99),
        name: None,
        is_arrow: true,
        is_async: false,
        is_generator: false,
    };
    let expr = Expression::Binary {
        op: crate::ir::BinaryOp::LogicalOr,
        left: Box::new(Expression::Value(Value::Binding(
            crate::ir::Binding::Variable("x".into()),
        ))),
        right: Box::new(arrow),
    };
    let out = codegen.generate_expr(&expr);
    assert!(
        out.contains("|| ((") || out.contains("|| (() =>"),
        "arrow RHS of || must be parenthesized, got: {out}"
    );
    // Must not be the bare invalid form `x || () =>`
    assert!(
        !out.contains("|| () =>") && !out.contains("|| (arg"),
        "unparenthesized arrow after || is invalid JS: {out}"
    );
}

#[test]
fn template_quasi_escapes_inner_backticks() {
    let codegen = Codegen::new(CodegenOptions::new());
    let expr = Expression::TemplateLiteral {
        quasis: vec!["warn: `nested` ".into(), "".into()],
        expressions: vec![Expression::Value(crate::ir::Value::Binding(
            crate::ir::Binding::Variable("x".into()),
        ))],
    };
    let out = codegen.generate_expr(&expr);
    assert!(
        out.contains("\\`nested\\`"),
        "inner backticks must be escaped, got: {out}"
    );
    assert!(out.starts_with('`') && out.ends_with('`'), "got: {out}");
    assert!(out.contains("${x}"), "got: {out}");
}

#[test]
fn test_assign_target_destructuring_array() {
    let codegen = Codegen::new(CodegenOptions::new());
    let target = crate::ir::AssignTarget::DestructuringArray(vec![
        Some((
            crate::ir::AssignTarget::Binding(crate::ir::Binding::Variable("a".into())),
            None,
        )),
        None,
        Some((
            crate::ir::AssignTarget::Binding(crate::ir::Binding::Variable("b".into())),
            None,
        )),
    ]);
    let result = codegen.generate_assign_target(&target);
    assert_eq!(result, "[a, , b]");
}

#[test]
fn test_esm_import_from_require() {
    // let x = require(0) with absolute module id 0 → import from import_map name
    let stmts = vec![Statement::let_stmt(
        "React",
        Expression::call(
            Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                "require".into(),
            ))),
            vec![
                Expression::constant(Constant::Undefined),
                Expression::constant(Constant::Integer(0)),
            ],
        ),
    )];

    let mut import_map = BTreeMap::new();
    import_map.insert(0u32, "react".to_string());
    // dep_names alone must not rename absolute ids (indices ≠ module ids).
    let mut dep_names = BTreeMap::new();
    dep_names.insert(0u32, "wrong-if-used".to_string());

    let mut codegen = Codegen::new(CodegenOptions::new())
        .with_imports(import_map)
        .with_esm_mode(dep_names);
    let output = codegen.generate_esm_module(&stmts, 42, Some("my-module"));
    assert!(
        output.contains("import React from \"react\""),
        "Expected import, got: {}",
        output
    );
    assert!(
        output.contains("// Module 42 (my-module)"),
        "Expected header, got: {}",
        output
    );
}

#[test]
fn test_esm_renames_array_result_import_binding() {
    let req = |id: i32| {
        Expression::call(
            Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                "require".into(),
            ))),
            vec![
                Expression::constant(Constant::Undefined),
                Expression::constant(Constant::Integer(id)),
            ],
        )
    };
    let stmts = vec![
        Statement::let_stmt("ArrayResult", req(4)),
        Statement::let_stmt("ArrayResult1", req(3)),
    ];
    let mut import_map = BTreeMap::new();
    import_map.insert(4u32, "logger/Logger".to_string());
    import_map.insert(3u32, "Logger".to_string());
    let mut codegen = Codegen::new(CodegenOptions::new())
        .with_imports(import_map)
        .with_esm_mode(BTreeMap::new());
    let output = codegen.generate_esm_module(&stmts, 1, Some("GiftCodeUtils"));
    assert!(
        output.contains("import Logger from \"logger/Logger\""),
        "Expected Logger binding from path specifier, got: {output}"
    );
    assert!(
        output.contains("import Logger2 from \"Logger\"")
            || output.contains("import Logger from \"Logger\""),
        "Expected second Logger module binding, got: {output}"
    );
    assert!(
        !output.contains("ArrayResult"),
        "placeholder binding should be replaced, got: {output}"
    );
}

#[test]
fn test_esm_export_from_assign() {
    // exports.default = value should become `export default value`
    let stmts = vec![Statement::Assign {
        target: crate::ir::AssignTarget::Member {
            object: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                "exports".into(),
            ))),
            property: "default".into(),
        },
        value: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
            "MyComponent".into(),
        ))),
    }];

    let mut codegen = Codegen::new(CodegenOptions::new()).with_esm_mode(BTreeMap::new());
    let output = codegen.generate_esm_module(&stmts, 10, Some("my-component"));
    assert!(
        output.contains("export default MyComponent"),
        "Expected export, got: {}",
        output
    );
}

#[test]
fn test_esm_skip_esmodule_boilerplate() {
    // Assignments containing __esModule should be skipped
    let stmts = vec![
        Statement::Assign {
            target: crate::ir::AssignTarget::Member {
                object: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                    "exports".into(),
                ))),
                property: "__esModule".into(),
            },
            value: Expression::constant(Constant::Bool(true)),
        },
        Statement::Return(None),
    ];

    let mut codegen = Codegen::new(CodegenOptions::new()).with_esm_mode(BTreeMap::new());
    let output = codegen.generate_esm_module(&stmts, 1, None);
    // Should NOT contain __esModule or return
    assert!(
        !output.contains("__esModule"),
        "Expected skip, got: {}",
        output
    );
    assert!(
        !output.contains("return"),
        "Expected skip return, got: {}",
        output
    );
}

#[test]
fn test_esm_named_export() {
    // exports.foo = bar -> export const foo = bar
    let stmts = vec![Statement::Assign {
        target: crate::ir::AssignTarget::Member {
            object: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
                "exports".into(),
            ))),
            property: "loginWithToken".into(),
        },
        value: Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
            "fn42".into(),
        ))),
    }];

    let mut codegen = Codegen::new(CodegenOptions::new()).with_esm_mode(BTreeMap::new());
    let output = codegen.generate_esm_module(&stmts, 5, Some("auth"));
    assert!(
        output.contains("export const loginWithToken = fn42"),
        "Expected named export, got: {}",
        output
    );
}

// A module factory's own IR is only its top level: the functions rendered inside
// it are inlined as strings by the time ESM generation runs. Their writes still
// land on the module's bindings, and an ESM import binding cannot be written to,
// so the pipeline hands those write counts over and they must invalidate the
// import exactly like a top-level write does.
mod nested_write_import_tests {
    use super::super::{Codegen, CodegenOptions};
    use crate::ir::{Binding, Constant, Expression, Statement, Value};
    use std::collections::BTreeMap;

    fn require_module(id: i32) -> Expression {
        Expression::call(
            Expression::Value(Value::Binding(Binding::Variable("require".into()))),
            vec![
                Expression::constant(Constant::Undefined),
                Expression::constant(Constant::Integer(id)),
            ],
        )
    }

    fn generate(nested: &[(&str, usize)]) -> String {
        let stmts = vec![Statement::let_stmt("React", require_module(0))];
        let mut import_map = BTreeMap::new();
        import_map.insert(0u32, "react".to_string());
        let mut writes = BTreeMap::new();
        for (name, count) in nested {
            writes.insert((*name).to_string(), *count);
        }
        Codegen::new(CodegenOptions::new())
            .with_imports(import_map)
            .with_esm_mode(BTreeMap::new())
            .with_nested_writes(writes)
            .generate_esm_module(&stmts, 7, Some("m"))
    }

    #[test]
    fn a_name_no_nested_body_writes_stays_a_plain_import() {
        let out = generate(&[]);
        assert!(
            out.contains("import React from \"react\""),
            "expected a plain import, got: {out}"
        );
        assert!(
            !out.contains("React_mod"),
            "nothing forced an alias, got: {out}"
        );
    }

    #[test]
    fn a_name_written_by_an_inlined_body_gets_its_own_binding() {
        let out = generate(&[("React", 1)]);
        assert!(
            out.contains("import React_mod from \"react\""),
            "expected the import to move to its own binding, got: {out}"
        );
        assert!(
            out.contains("let React = React_mod;"),
            "expected a writable local alias, got: {out}"
        );
    }

    #[test]
    fn a_nested_write_to_another_name_leaves_the_import_alone() {
        let out = generate(&[("somethingElse", 4)]);
        assert!(
            out.contains("import React from \"react\""),
            "an unrelated name must not disturb the import, got: {out}"
        );
    }
}

#[test]
fn chained_global_alias_binding_is_kept() {
    use crate::ir::{PropertyKey, Value};
    let global_json = Expression::Member {
        object: Box::new(Expression::Value(Value::Global)),
        property: PropertyKey::Ident("JSON".into()),
        optional: false,
    };
    let value = Expression::Member {
        object: Box::new(global_json),
        property: PropertyKey::Ident("stringify".into()),
        optional: false,
    };
    assert!(!Codegen::is_global_alias_def("stringify", &value));
    let direct = Expression::Member {
        object: Box::new(Expression::Value(Value::Global)),
        property: PropertyKey::Ident("JSON".into()),
        optional: false,
    };
    assert!(Codegen::is_global_alias_def("JSON", &direct));
    // `counter` may change after the binding took its value.
    let own = Expression::member(Expression::Value(Value::Global), "counter");
    assert!(!Codegen::is_global_alias_def("counter", &own));
}

#[test]
fn test_inc_dec_print_as_update_not_plus_one() {
    // `x + 1` throws on a BigInt, so Inc/Dec must print as `++`/`--`.
    use crate::ir::{Binding, UnaryOp, Value};
    let reg = || Expression::Value(Value::Binding(Binding::Register(0)));
    let mut codegen = Codegen::new(CodegenOptions::new());
    let inc = Statement::let_stmt("a", Expression::unary(UnaryOp::Inc, reg()));
    let dec = Statement::let_stmt("b", Expression::unary(UnaryOp::Dec, reg()));
    let out = codegen.generate_statements(&[inc, dec]);
    assert!(out.contains("let a = ++r0;"), "{out}");
    assert!(out.contains("let b = --r0;"), "{out}");
}

fn named(n: &str) -> Expression {
    Expression::Value(crate::ir::Value::Binding(crate::ir::Binding::Variable(
        n.into(),
    )))
}

fn render(e: &Expression) -> String {
    Codegen::new(CodegenOptions::new()).generate_expr(e)
}

#[test]
fn a_unary_operator_groups_its_compound_operand() {
    use crate::ir::{BinaryOp, UnaryOp};
    let sum = || Expression::binary(BinaryOp::Add, named("a"), named("b"));
    assert_eq!(render(&Expression::unary(UnaryOp::Neg, sum())), "-(a + b)");
    assert_eq!(
        render(&Expression::unary(UnaryOp::TypeOf, sum())),
        "typeof (a + b)"
    );
    let or = Expression::binary(BinaryOp::LogicalOr, named("a"), named("b"));
    assert_eq!(
        render(&Expression::unary(UnaryOp::Void, or)),
        "void (a || b)"
    );
    assert_eq!(
        render(&Expression::unary(UnaryOp::TypeOf, named("a"))),
        "typeof a"
    );
}

#[test]
fn the_base_of_an_exponent_is_never_a_bare_unary() {
    use crate::ir::{BinaryOp, UnaryOp};
    let two = || Expression::constant(Constant::Integer(2));
    let pow = |base| render(&Expression::binary(BinaryOp::Exp, base, two()));
    assert_eq!(
        pow(Expression::unary(UnaryOp::Neg, named("a"))),
        "(-a) ** 2"
    );
    assert_eq!(
        pow(Expression::unary(UnaryOp::TypeOf, named("a"))),
        "(typeof a) ** 2"
    );
    assert_eq!(
        pow(Expression::constant(Constant::Integer(-1))),
        "(-1) ** 2"
    );
    assert_eq!(pow(named("a")), "a ** 2");
    let negative_power = Expression::binary(
        BinaryOp::Exp,
        named("a"),
        Expression::unary(UnaryOp::Neg, named("b")),
    );
    assert_eq!(render(&negative_power), "a ** -b");
}

#[test]
fn nullish_never_mixes_with_and_or_unparenthesized() {
    use crate::ir::BinaryOp;
    let or = || Expression::binary(BinaryOp::LogicalOr, named("b"), named("c"));
    let nullish = |l, r| Expression::binary(BinaryOp::NullishCoalesce, l, r);
    assert_eq!(render(&nullish(named("a"), or())), "a ?? (b || c)");
    assert_eq!(render(&nullish(or(), named("a"))), "(b || c) ?? a");
}

#[test]
fn negative_zero_is_printed_with_its_sign() {
    assert_eq!(render(&Expression::constant(Constant::Number(-0.0))), "-0");
    assert_eq!(render(&Expression::constant(Constant::Number(0.0))), "0");
}

#[test]
fn jsx_strings_that_need_an_escape_go_in_braces() {
    let element = |value: &str| {
        render(&Expression::JSXElement {
            tag: "a".into(),
            attributes: vec![(
                "t".to_string(),
                Expression::constant(Constant::String(value.into())),
            )],
            children: vec![],
        })
    };
    assert_eq!(element("plain é"), "<a t=\"plain é\" />");
    assert_eq!(element("say \"hi\""), "<a t={\"say \\\"hi\\\"\"} />");
    assert_eq!(element("a\\b"), "<a t={\"a\\\\b\"} />");
    assert_eq!(element("a\nb"), "<a t={\"a\\nb\"} />");
    assert_eq!(element("&amp;"), "<a t={\"&amp;\"} />");
}

#[test]
fn a_proto_property_is_written_with_a_computed_key() {
    // `{ __proto__: 5 }` would set the prototype instead of defining a property.
    let codegen = Codegen::new(CodegenOptions::new());
    for key in [
        crate::ir::PropertyKey::Ident("__proto__".into()),
        crate::ir::PropertyKey::Computed(Box::new(Expression::constant(Constant::String(
            "__proto__".into(),
        )))),
    ] {
        let object = Expression::Object {
            properties: vec![crate::ir::ObjectProperty {
                key,
                value: Expression::constant(Constant::Integer(5)),
            }],
        };
        assert_eq!(codegen.generate_expr(&object), "{ [\"__proto__\"]: 5 }");
    }
}

#[test]
fn a_label_is_printed_in_front_of_what_a_jump_leaves() {
    let label = |l: &str| Statement::Comment(format!("{l}:"));
    let leave = |l: &str| Statement::Break(Some(l.to_string()));
    let mut codegen = Codegen::new(CodegenOptions::new());
    let out = codegen.generate_statements(&[
        label("block0"),
        Statement::Block(vec![
            label("label0"),
            Statement::While {
                condition: named("c"),
                body: vec![leave("block0")],
            },
        ]),
    ]);
    assert!(out.starts_with("block0:\n"), "{out}");
    assert!(out.contains("break block0;"), "{out}");
    assert!(!out.contains("label0:"), "nothing jumps to it: {out}");
}
