use super::{indent_multiline, Codegen};

// Deepest expression nesting the renderer follows before eliding the rest.
// Each level costs a few frames of `generate_expr`; the 64 MB worker stack
// holds this comfortably, the 8 MB main thread does not hold much more.
const MAX_EXPR_DEPTH: usize = 4096;

impl Codegen {
    // Generate code for an expression. Handles all types recursively so that
    // inline function bodies and import comments are applied at any nesting depth.
    pub(super) fn generate_expr(&self, expr: &crate::ir::Expression) -> String {
        let depth = self.expr_depth.get();
        if depth >= MAX_EXPR_DEPTH {
            return "/* expression nested too deep to render */ undefined".to_string();
        }
        self.expr_depth.set(depth + 1);
        let out = self.generate_expr_at_depth(expr);
        self.expr_depth.set(depth);
        out
    }

    fn generate_expr_at_depth(&self, expr: &crate::ir::Expression) -> String {
        use crate::ir::{Constant, Expression, Value};

        match expr {
            // A recovered name can be a reserved word (`return`, `function`);
            // the sanitiser gives it a leading underscore everywhere it is
            // printed, declarations included, so the references stay consistent.
            Expression::Value(Value::Binding(crate::ir::Binding::Variable(name))) => {
                crate::util::sanitize_identifier(name)
            }
            Expression::Value(v) => format!("{v}"),
            Expression::Binary { op, left, right } => {
                let prec = op.precedence();
                // Exponentiation (**) is right-associative: left needs higher threshold
                // All other operators are left-associative: right needs higher threshold
                let (l_prec, r_prec) = if matches!(op, crate::ir::BinaryOp::Exp) {
                    (prec + 1, prec) // right-assoc: parens on left if same prec
                } else {
                    (prec, prec + 1) // left-assoc: parens on right if same prec
                };
                let l = self.generate_expr_with_parens(left, l_prec);
                let r = self.generate_expr_with_parens(right, r_prec);
                // `-a ** 2` is a syntax error whatever the sign belongs to, a
                // unary operator or a negative constant.
                let l = if matches!(op, crate::ir::BinaryOp::Exp) && l.starts_with(['-', '+']) {
                    format!("({l})")
                } else {
                    l
                };
                // `??` does not mix with `&&` / `||` without parentheses. The
                // looser side already has them by precedence.
                let r = if matches!(op, crate::ir::BinaryOp::NullishCoalesce) && is_and_or(right) {
                    format!("({r})")
                } else {
                    r
                };
                let l = if matches!(op, crate::ir::BinaryOp::NullishCoalesce) && is_and_or(left) {
                    format!("({l})")
                } else {
                    l
                };
                format!("{l} {op} {r}")
            }
            Expression::Unary { op, operand } => {
                // Optimize !comparison → negated comparison (e.g., !(x < y) → x >= y)
                if matches!(op, crate::ir::UnaryOp::Not) {
                    if let Expression::Binary {
                        op: bin_op,
                        left,
                        right,
                    } = operand.as_ref()
                    {
                        let negated = match bin_op {
                            crate::ir::BinaryOp::Eq => Some(crate::ir::BinaryOp::Neq),
                            crate::ir::BinaryOp::Neq => Some(crate::ir::BinaryOp::Eq),
                            crate::ir::BinaryOp::StrictEq => Some(crate::ir::BinaryOp::StrictNeq),
                            crate::ir::BinaryOp::StrictNeq => Some(crate::ir::BinaryOp::StrictEq),
                            crate::ir::BinaryOp::Lt => Some(crate::ir::BinaryOp::Ge),
                            crate::ir::BinaryOp::Le => Some(crate::ir::BinaryOp::Gt),
                            crate::ir::BinaryOp::Gt => Some(crate::ir::BinaryOp::Le),
                            crate::ir::BinaryOp::Ge => Some(crate::ir::BinaryOp::Lt),
                            _ => None,
                        };
                        if let Some(neg_op) = negated {
                            let prec = neg_op.precedence();
                            let l = self.generate_expr_with_parens(left, prec);
                            let r = self.generate_expr_with_parens(right, prec + 1);
                            return format!("{l} {neg_op} {r}");
                        }
                        // Non-comparison binary: add parens to avoid precedence issues
                        return format!("{op}({})", self.generate_expr(operand));
                    }
                }
                // `++x` needs a variable or property; anything else keeps the numeric form.
                if matches!(op, crate::ir::UnaryOp::Inc | crate::ir::UnaryOp::Dec)
                    && !matches!(
                        operand.as_ref(),
                        Expression::Value(Value::Binding(_)) | Expression::Member { .. }
                    )
                {
                    let sign = if matches!(op, crate::ir::UnaryOp::Inc) {
                        '+'
                    } else {
                        '-'
                    };
                    return format!("({} {sign} 1)", self.generate_expr(operand));
                }
                // `void 0` is the compiler's spelling of `undefined`.
                if matches!(op, crate::ir::UnaryOp::Void) {
                    if matches!(
                        operand.as_ref(),
                        Expression::Value(Value::Constant(Constant::Integer(0)))
                            | Expression::Value(Value::Constant(Constant::Undefined))
                    ) {
                        return "undefined".to_string();
                    }
                }
                // A unary operator binds tighter than every operator but
                // member access and calls: `-(a + b)`, `typeof (a + b)`.
                match operand.as_ref() {
                    Expression::Binary { .. }
                    | Expression::Conditional { .. }
                    | Expression::Assignment { .. }
                    | Expression::Yield { .. }
                    | Expression::Function { .. } => {
                        format!("{op}({})", self.generate_expr(operand))
                    }
                    // `+(+x)` and `-(-x)` must not print as `++x` / `--x`,
                    // and `++` on a unary result needs the grouping anyway.
                    Expression::Unary { .. } => {
                        format!("{op}({})", self.generate_expr(operand))
                    }
                    _ => {
                        let inner = self.generate_expr(operand);
                        let op_text = op.to_string();
                        let sign = |c: char| c == '+' || c == '-';
                        // Whatever the node, two signs side by side would
                        // read as an increment.
                        if op_text.ends_with(sign) && inner.starts_with(sign) {
                            format!("{op}({inner})")
                        } else {
                            format!("{op}{inner}")
                        }
                    }
                }
            }
            Expression::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                // Ternary precedence is low; parenthesize nested ternaries on the
                // consequent, and arrows/functions/assignments in either branch
                // (`a ? (x) => x : y` is a SyntaxError without parens).
                const TERNARY_PREC: u8 = 2;
                format!(
                    "{} ? {} : {}",
                    self.generate_expr_with_parens(condition, TERNARY_PREC + 1),
                    self.generate_expr_with_parens(then_expr, TERNARY_PREC + 1),
                    self.generate_expr_with_parens(else_expr, TERNARY_PREC)
                )
            }
            Expression::Member {
                object,
                property,
                optional,
            } => {
                // Simplify _interopDefault(X).default → X, _interopRequireDefault(X).default → X
                // The interop wrapper + .default access cancel out
                if !*optional {
                    if let crate::ir::PropertyKey::Ident(prop) = property {
                        if prop == "default" {
                            if let Expression::Call {
                                callee: interop_callee,
                                arguments: interop_args,
                            } = object.as_ref()
                            {
                                if interop_args.len() == 1 {
                                    let is_interop = match interop_callee.as_ref() {
                                        Expression::Value(Value::Binding(
                                            crate::ir::Binding::Variable(n),
                                        )) => {
                                            n.contains("interop")
                                                || n == "_interopDefault"
                                                || n == "_interopRequireDefault"
                                                || n == "_interopNamespace"
                                        }
                                        _ => false,
                                    };
                                    if is_interop {
                                        return self.generate_expr(&interop_args[0]);
                                    }
                                }
                            }
                        }
                    }
                }
                // Simplify globalThis.X → X for well-known built-in globals
                if !*optional {
                    if let crate::ir::PropertyKey::Ident(name) = property {
                        let is_global =
                            match &**object {
                                Expression::Value(Value::Global) => true,
                                Expression::Value(Value::Binding(
                                    crate::ir::Binding::Variable(v),
                                )) if v == "globalThis" => true,
                                _ => false,
                            };
                        if is_global && crate::ir::expr::display::is_builtin_global(name) {
                            return name.clone();
                        }
                    }
                }
                let obj = self.generate_expr(object);
                // `function () {}.prototype` does not parse; the function
                // (or class) expression needs its parentheses as an object.
                // `0.toString()` reads the dot as a decimal point; a number
                // needs parentheses as an object too.
                let numeric = matches!(
                    object.as_ref(),
                    Expression::Value(Value::Constant(Constant::Integer(_)))
                        | Expression::Value(Value::Constant(Constant::Number(_)))
                );
                // `(a && b).c` reads `b.c` without the parentheses.
                let compound = matches!(
                    object.as_ref(),
                    Expression::Binary { .. }
                        | Expression::Conditional { .. }
                        | Expression::Assignment { .. }
                        | Expression::Unary { .. }
                );
                let obj = if numeric
                    || compound
                    || matches!(object.as_ref(), Expression::Function { .. })
                    || obj.starts_with("function")
                    || obj.starts_with("class ")
                    || obj.starts_with("async function")
                {
                    format!("({obj})")
                } else {
                    obj
                };
                let opt = if *optional { "?" } else { "" };
                // Post-render simplification: if the object rendered to "globalThis"
                // (e.g. from nested Member like scope.globalThis), also simplify builtins
                if opt.is_empty() {
                    if let crate::ir::PropertyKey::Ident(name) = property {
                        if obj == "globalThis" && crate::ir::expr::display::is_builtin_global(name)
                        {
                            return name.clone();
                        }
                    }
                }
                self.format_member_access(&obj, opt, property)
            }
            Expression::Call { callee, arguments } => {
                // In ESM mode, try to resolve require calls to readable require("moduleName")
                if self.esm_mode {
                    if let Some(mod_name) = self.resolve_require_module(expr) {
                        return format!("require(\"{mod_name}\")");
                    }
                }

                // Simplify X.apply(this, arguments) → X(...arguments)
                // This is the Babel _asyncToGenerator wrapper pattern
                // Hermes args can be either:
                //   3 args: [X (method this), this_value, arguments_array]
                //   2 args: [this_value, arguments_array]
                if let Expression::Member {
                    object,
                    property: crate::ir::PropertyKey::Ident(method),
                    ..
                } = callee.as_ref()
                {
                    if method == "apply" && arguments.len() >= 2 {
                        let args_obj = &arguments[arguments.len() - 1];
                        let args_str = self.generate_expr(args_obj);
                        if args_str == "arguments" {
                            let obj_str = self.generate_expr(object);
                            return format!("{obj_str}(...arguments)");
                        }
                    }
                }

                let mut comment = String::new();
                // function F(){}(args) is a SyntaxError; must be (function F(){})(args)
                let callee_str = match callee.as_ref() {
                    Expression::Function { .. } => {
                        format!("({})", self.generate_expr(callee))
                    }
                    _ => self.generate_expr(callee),
                };

                if callee_str == "require" {
                    if let Some(map) = &self.import_map {
                        let id_arg = if arguments.len() >= 2 {
                            if matches!(
                                &arguments[0],
                                Expression::Value(Value::Constant(Constant::Undefined))
                            ) {
                                arguments.get(1)
                            } else {
                                arguments.first()
                            }
                        } else {
                            arguments.first()
                        };
                        if let Some(Expression::Value(Value::Constant(Constant::Integer(id)))) =
                            id_arg
                        {
                            if let Some(name) = map.get(&(*id as u32)) {
                                comment = format!(" /* {name} */");
                            }
                        }
                    }
                }

                // Simplify HermesInternal.concat.call(a, b, c, ...) → a + b + c + ...
                // Also handles X.HermesInternal.concat.call(...) and HermesInternal.concat(...)
                if callee_str.ends_with("HermesInternal.concat.call")
                    || callee_str.ends_with("HermesInternal.concat")
                    || callee_str.ends_with("HermesInternal.HermesInternal.concat.call")
                    || callee_str.ends_with("HermesInternal.HermesInternal.concat")
                {
                    let is_call = callee_str.ends_with(".call");
                    // .call(thisArg, arg1, arg2, ...) → thisArg + arg1 + arg2 + ...
                    // direct(arg1, arg2, ...) → arg1 + arg2 + ...
                    let parts: Vec<String> =
                        arguments.iter().map(|a| self.generate_expr(a)).collect();
                    if parts.is_empty() {
                        return "\"\"".to_string();
                    }
                    // For .call(), first arg is `this` (typically "" or ``).
                    // Skip it if it's an empty string/template.
                    let start = if is_call {
                        let first = &parts[0];
                        if first == "\"\"" || first == "''" || first == "``" || first == "`\\``" {
                            1 // skip empty separator
                        } else {
                            0 // non-empty prefix, include it
                        }
                    } else {
                        0
                    };
                    if start >= parts.len() {
                        return "\"\"".to_string();
                    }
                    return parts[start..].join(" + ");
                }

                // Transform HermesBuiltin_* closure calls to clean JS equivalents
                // These are compiler-generated helper functions in the bytecode string table
                // Pattern 1: HermesBuiltin_X.call(thisArg, args...) → clean_name(args...)
                // Pattern 2: HermesBuiltin_X(args...) → clean_name(args...)
                if callee_str.contains("HermesBuiltin_") {
                    let is_dot_call = callee_str.ends_with(".call");
                    // Extract the builtin name (e.g., "getTemplateObject" from "HermesBuiltin_getTemplateObject.call")
                    let base = if is_dot_call {
                        callee_str.trim_end_matches(".call")
                    } else {
                        &callee_str
                    };
                    // Find the HermesBuiltin_ part and extract the suffix
                    if let Some(pos) = base.find("HermesBuiltin_") {
                        let builtin_name = &base[pos + "HermesBuiltin_".len()..];

                        // For .call(), skip first arg (thisArg)
                        let real_args: Vec<String> = if is_dot_call && arguments.len() > 1 {
                            arguments[1..]
                                .iter()
                                .map(|a| self.generate_expr(a))
                                .collect()
                        } else if is_dot_call {
                            vec![]
                        } else {
                            arguments.iter().map(|a| self.generate_expr(a)).collect()
                        };

                        // Map to clean JS equivalents
                        let clean_call = match builtin_name {
                            "copyDataProperties" => {
                                // copyDataProperties(target, source, excludes) → Object.assign(target, source)
                                format!("Object.assign({})", real_args.join(", "))
                            }
                            _ => {
                                // Strip prefix, keep as function call
                                format!("{}({})", builtin_name, real_args.join(", "))
                            }
                        };
                        return clean_call;
                    }
                }

                self.format_call(&callee_str, Some(callee.as_ref()), arguments, &comment)
            }
            Expression::New { callee, arguments } => {
                format!(
                    "new {}({})",
                    self.generate_expr(callee),
                    self.join_exprs(arguments)
                )
            }
            Expression::Array { elements } => {
                let elems: Vec<String> = elements
                    .iter()
                    .map(|e| {
                        e.as_ref()
                            .map(|x| self.generate_expr(x))
                            .unwrap_or_default()
                    })
                    .collect();
                let has_multiline = elems.iter().any(|e| e.contains('\n'));
                if has_multiline {
                    let indent = self.current_indent();
                    let inner_indent = format!("{indent}  ");
                    let items = elems
                        .iter()
                        .map(|e| indent_multiline(e, &inner_indent))
                        .collect::<Vec<_>>()
                        .join(",\n");
                    format!("[\n{items}\n{indent}]")
                } else {
                    format!("[{}]", elems.join(", "))
                }
            }
            Expression::Object { properties } => {
                if properties.is_empty() {
                    "{}".to_string()
                } else {
                    let props: Vec<String> =
                        properties.iter().map(|p| self.format_property(p)).collect();
                    let has_multiline = props.iter().any(|p| p.contains('\n'));
                    if has_multiline {
                        let indent = self.current_indent();
                        let inner_indent = format!("{indent}  ");
                        let items = props
                            .iter()
                            .map(|p| indent_multiline(p, &inner_indent))
                            .collect::<Vec<_>>()
                            .join(",\n");
                        format!("{{\n{items}\n{indent}}}")
                    } else {
                        format!("{{ {} }}", props.join(", "))
                    }
                }
            }
            Expression::Function {
                id,
                name,
                is_arrow,
                is_async,
                is_generator,
            } => {
                if let Some(rendered) = self.inline_bodies.get(&id.0) {
                    // Re-indent based on current context: first line stays, rest get current indent
                    if self.indent_level > 0 {
                        let indent = self.current_indent();
                        let mut lines = rendered.lines();
                        let mut result = String::new();
                        if let Some(first) = lines.next() {
                            result.push_str(first);
                        }
                        for line in lines {
                            result.push('\n');
                            if !line.is_empty() {
                                result.push_str(&indent);
                            }
                            result.push_str(line);
                        }
                        result
                    } else {
                        rendered.clone()
                    }
                } else {
                    let async_prefix = if *is_async { "async " } else { "" };
                    // Async generators (Babel pattern) render as async, not function*
                    let gen_star = if *is_generator && !*is_async { "*" } else { "" };
                    let hole = super::body_hole(id.0);
                    match (is_arrow, name) {
                        (true, Some(n)) => format!("{async_prefix}function {n}() {hole}"),
                        (true, None) => format!("{async_prefix}() => {hole}"),
                        (false, Some(n)) => {
                            format!("{async_prefix}function{gen_star} {n}() {hole}")
                        }
                        (false, None) => format!("{async_prefix}function{gen_star}() {hole}"),
                    }
                }
            }
            Expression::Assignment { target, value } => {
                // RHS may be an arrow/function that needs parens under assignment
                // only when nested further; bare `x = (a) => a` is fine unparenthesized
                // in JS, but we still parenthesize lower-precedence forms for safety.
                format!(
                    "{} = {}",
                    self.generate_assign_target(target),
                    self.generate_expr(value)
                )
            }
            Expression::Spread(inner) => format!("...{}", self.generate_expr(inner)),
            Expression::TemplateLiteral {
                quasis,
                expressions,
            } => {
                let mut out = String::from("`");
                for (i, quasi) in quasis.iter().enumerate() {
                    // Escape raw backticks / ${ / backslashes so nested template
                    // text doesn't terminate the outer literal early.
                    out.push_str(&escape_template_quasi(quasi));
                    if let Some(e) = expressions.get(i) {
                        out.push_str(&format!("${{{}}}", self.generate_expr(e)));
                    }
                }
                out.push('`');
                out
            }
            Expression::RegExp { pattern, flags } => format!("/{pattern}/{flags}"),
            Expression::Yield { value, delegate } => {
                if *delegate {
                    format!("yield* {}", self.generate_expr(value))
                } else {
                    format!("yield {}", self.generate_expr(value))
                }
            }
            Expression::Await(value) => format!("await {}", self.generate_expr(value)),
            Expression::JSXElement {
                tag,
                attributes,
                children,
            } => {
                use crate::ir::{Constant, Value};
                let mut attrs = Vec::new();
                for (key, val) in attributes {
                    if key == "..." {
                        // Spread props: `{...obj}`.
                        attrs.push(format!("{{...{}}}", self.generate_expr(val)));
                    } else if let Expression::Value(Value::Constant(Constant::String(s))) = val {
                        // String value → `name="..."` (idiomatic JSX, not `={"..."}`).
                        attrs.push(jsx_string_attribute(key, s));
                    } else if matches!(
                        val,
                        Expression::Value(Value::Constant(Constant::Bool(true)))
                    ) {
                        // `name={true}` → shorthand bare `name`.
                        attrs.push(key.clone());
                    } else {
                        attrs.push(format!("{}={{{}}}", key, self.generate_expr(val)));
                    }
                }
                // A Fragment carries an empty tag → `<>...</>`, EXCEPT when it
                // carries attributes (e.g. `key={...}`), which JSX syntax only
                // permits on an explicit `<Fragment key={...}>...</Fragment>`.
                let (open, close) = if tag.is_empty() {
                    if attrs.is_empty() {
                        (String::new(), String::new())
                    } else {
                        ("Fragment".to_string(), "Fragment".to_string())
                    }
                } else {
                    (tag.clone(), tag.clone())
                };
                let attr_str = if attrs.is_empty() {
                    String::new()
                } else {
                    format!(" {}", attrs.join(" "))
                };
                if children.is_empty() {
                    if open.is_empty() {
                        return "<></>".to_string();
                    }
                    format!("<{open}{attr_str} />")
                } else {
                    // A nested element renders inline; any other expression child
                    // (variable, call, string, ...) must be wrapped in `{ }`.
                    let child_str: Vec<String> = children
                        .iter()
                        .map(|c| match c {
                            crate::ir::Expression::JSXElement { .. } => self.generate_expr(c),
                            _ => format!("{{{}}}", self.generate_expr(c)),
                        })
                        .collect();
                    format!("<{open}{attr_str}>{}</{close}>", child_str.join(""))
                }
            }
            Expression::Unknown { opcode, operands } => {
                format!("/* {} {} */", opcode, operands.join(", "))
            }
        }
    }

    pub(super) fn generate_expr_with_parens(
        &self,
        expr: &crate::ir::Expression,
        parent_prec: u8,
    ) -> String {
        // Precedence (higher binds tighter). Forms with no rank are atomic (Value,
        // Member, Call, …) and never need parens as operands of binary ops.
        //
        // Critical case: arrow/function expressions bind *looser* than every
        // binary operator, so `x || (a) => {…}` is a SyntaxError, must emit
        // `x || ((a) => {…})`.
        let needs_parens = match expr {
            crate::ir::Expression::Binary { op, .. } => op.precedence() < parent_prec,
            crate::ir::Expression::Conditional { .. } => parent_prec > 2,
            crate::ir::Expression::Assignment { .. } => parent_prec > 1,
            crate::ir::Expression::Yield { .. } | crate::ir::Expression::Await(_) => {
                parent_prec > 2
            }
            crate::ir::Expression::Function { .. } => parent_prec > 0,
            // Only the base of `**` asks for 15, and `-a ** b` does not parse.
            crate::ir::Expression::Unary { .. } => parent_prec > 14,
            _ => false,
        };
        let s = self.generate_expr(expr);
        if needs_parens {
            format!("({s})")
        } else {
            s
        }
    }

    pub(super) fn join_exprs(&self, exprs: &[crate::ir::Expression]) -> String {
        exprs
            .iter()
            .map(|e| self.generate_expr(e))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn is_and_or(expr: &crate::ir::Expression) -> bool {
    use crate::ir::BinaryOp;
    matches!(
        expr,
        crate::ir::Expression::Binary {
            op: BinaryOp::And | BinaryOp::LogicalAnd | BinaryOp::Or | BinaryOp::LogicalOr,
            ..
        }
    )
}

// A string attribute. JSX attribute strings have no escapes: a backslash is a
// backslash, the first `"` ends the value and `&amp;` is decoded. A value that
// would need one goes in braces as an ordinary JavaScript string.
fn jsx_string_attribute(key: &str, value: &str) -> String {
    let quoted = format!("\"{value}\"");
    if value.contains('&') || format!("{value:?}") != quoted {
        format!("{key}={{{}}}", crate::util::escape_js_string(value))
    } else {
        format!("{key}={quoted}")
    }
}

// Escape a template-literal quasi so embedded `` ` `` / `${` / `\` don't break
// the surrounding backticks.
fn escape_template_quasi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push('\\');
                out.push('\\');
            }
            '`' => {
                out.push('\\');
                out.push('`');
            }
            '$' if chars.peek() == Some(&'{') => {
                out.push('\\');
                out.push('$');
            }
            _ => out.push(c),
        }
    }
    out
}
