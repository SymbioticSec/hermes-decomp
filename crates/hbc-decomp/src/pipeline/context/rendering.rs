// Rendering: inline body building and this-usage detection helpers.

mod missing;

// Each pass peels one level of nesting. Five was short of the chains in a
// real bundle. Past the point where `{ ... }` holes stop decreasing, another
// pass only re-embeds a cycle (a function whose body refers to itself through
// another function) and the strings grow without filling anything.
const MAX_INLINE_BODY_PASSES: usize = 64;
// Upper bound on the total rendered text held in memory across all bodies.
// A whole-bundle output is about 130 MB; ten times that is already far past
// what any nesting depth needs, and the machine that runs this has 16 GB.
const MAX_INLINE_BODY_BYTES: usize = 1_200_000_000;
// The largest text one inline body may reach through embedding. A real
// function is far smaller; anything past this is nesting that repeats.
const MAX_INLINE_BODY_CHARS: usize = 32_000_000;

// The low bits of a function header's flags, as every version since HBC 59 lays
// them out: two for what the function may not be used for, then strict mode.
const FLAG_PROHIBIT_MASK: u8 = 0b011;
const FLAG_PROHIBIT_NONE: u8 = 0b010;
const FLAG_STRICT_MODE: u8 = 0b100;

// The first line of a function that starts strict code.
pub(super) const STRICT_DIRECTIVE: &str = "  \"use strict\";\n";

use crate::file::BytecodeFile;
use crate::ir::Statement;
use crate::transforms::{self, Codegen, CodegenOptions};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use super::super::get_function_params;
use super::PipelineContext;

impl PipelineContext {
    // Build pre-rendered inline function bodies for ALL functions.
    // Multi-pass approach for multi-level nesting support.
    pub(super) fn build_all_inline_bodies(&mut self, file: &BytecodeFile) {
        // Precompute IPA-renamed + cleaned statements once to avoid cloning per rendering pass
        let prepared = self.prepare_render_bodies(file);

        // Reverse dependency map: child function id -> parents that reference it by
        // id (`Expression::Function { id }`). A parent's rendered string only
        // changes between passes when one of the inline bodies it references
        // changed, so later passes re-render only the affected parents instead of
        // every function. This turns the multi-pass cost from passes x all
        // functions into all functions plus a quickly shrinking dirty set.
        let mut referenced_by: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (&func_id, (_, body_stmts)) in &prepared {
            let mut refs = Vec::new();
            collect_function_refs(body_stmts, &mut refs);
            refs.sort_unstable();
            refs.dedup();
            for child in refs {
                referenced_by.entry(child).or_default().push(func_id);
            }
        }

        // Pass 1: render every function against an empty inline map. Everything
        // produced counts as changed relative to that empty starting point.
        let mut current =
            self.render_prepared_bodies(file, &prepared, &Arc::new(BTreeMap::new()), None);
        let mut changed: Vec<u32> = current.keys().copied().collect();
        let mut holes = count_body_holes(&current);
        log::debug!(
            "[pipeline] inline bodies: {} prepared of {} ir, {} holes after pass 1",
            prepared.len(),
            self.all_ir.len(),
            holes
        );

        for _ in 1..MAX_INLINE_BODY_PASSES {
            // Dirty set: parents that reference a body which changed last pass.
            let mut dirty: BTreeSet<u32> = BTreeSet::new();
            for c in &changed {
                if let Some(parents) = referenced_by.get(c) {
                    dirty.extend(parents.iter().copied());
                }
            }
            if dirty.is_empty() {
                break;
            }

            let shared = Arc::new(std::mem::take(&mut current));
            let updated = self.render_prepared_bodies(file, &prepared, &shared, Some(&dirty));
            current = Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone());

            changed.clear();
            let mut capped = 0usize;
            for (id, body) in updated {
                // A body that grew past the cap keeps its previous rendering:
                // a function of that size only exists through embedding, and
                // holding it would let one pass take the whole run with it.
                if body.len() > MAX_INLINE_BODY_CHARS && current.contains_key(&id) {
                    capped += 1;
                    log::debug!(
                        "[pipeline] inline bodies: F{id} kept at its previous size, {} chars over cap",
                        body.len()
                    );
                    continue;
                }
                if current.get(&id).is_none_or(|prev| prev != &body) {
                    changed.push(id);
                }
                current.insert(id, body);
            }
            if capped > 0 {
                log::debug!(
                    "[pipeline] inline bodies: {capped} bodies over the size cap this pass"
                );
            }
            if changed.is_empty() {
                break;
            }
            // Every function referenced by id is embedded as text in its
            // parent, so the size of the map grows with each level of nesting
            // and, where one function is referenced from many sites, with the
            // number of sites. Past a fixed budget the run is no longer
            // rendering, it is copying: stop here and leave the rest as holes.
            let bytes: usize = current.values().map(String::len).sum();
            if bytes > MAX_INLINE_BODY_BYTES {
                log::debug!(
                    "[pipeline] inline bodies: {bytes} bytes after pass, over budget, stopping"
                );
                break;
            }
            holes = count_body_holes(&current);
        }
        log::debug!("[pipeline] inline bodies: {holes} holes after passes");

        // Ids referenced from a rendered body but absent from the map (IR gen
        // skipped them, or they were dropped) stay as `{ ... }`. Build those
        // from bytecode once, then re-render only the parents that name them.
        // A module factory is referenced by the registration in the entry
        // function and is rendered as its module, never inline, so it is not
        // missing. Counting the 17k of them here used up the rebuild budget
        // before a single real gap was looked at.
        let missing = missing::ids_referenced_but_missing(
            &prepared,
            &current,
            &self.registry.function_to_module,
        );
        log::debug!(
            "[pipeline] inline bodies: {} referenced ids have no body",
            missing.len()
        );
        if !missing.is_empty() {
            let filled = self.render_missing_from_bytecode(file, &missing, &current);
            let mut dirty: BTreeSet<u32> = BTreeSet::new();
            for id in filled.keys() {
                if let Some(parents) = referenced_by.get(id) {
                    dirty.extend(parents.iter().copied());
                }
            }
            for (id, body) in filled {
                current.insert(id, body);
            }
            if !dirty.is_empty() {
                let shared = Arc::new(std::mem::take(&mut current));
                let updated = self.render_prepared_bodies(file, &prepared, &shared, Some(&dirty));
                current = Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone());
                for (id, body) in updated {
                    // Only keep a re-render that removes holes. A pass that
                    // copies a still-empty body into every caller multiplies them.
                    let old = current
                        .get(&id)
                        .map(|s| s.matches(crate::transforms::BODY_HOLE).count())
                        .unwrap_or(0);
                    if body.matches(crate::transforms::BODY_HOLE).count() <= old {
                        current.insert(id, body);
                    }
                }
            }
        }

        self.inline_bodies = Arc::new(current);
    }

    // The recovered worklet source for `func_id`, looked up by the function's
    // bytecode name (the join key, both the name and the source come from the
    // binary). Returns the source already shaped as a function expression.
    pub(super) fn worklet_source_for(&self, file: &BytecodeFile, func_id: u32) -> Option<String> {
        if self.worklet_sources.is_empty() {
            return None;
        }
        let name = file
            .function_headers
            .get(func_id as usize)
            .and_then(|h| file.string_at(h.function_name()))
            .map(|e| e.value.clone())?;
        let src = self.worklet_sources.get(&name)?;
        // The recovered text is the source of one function; an `export`
        // keyword on it belongs to the module it came from, not to the
        // expression position it is rendered in.
        let src = src
            .trim_start()
            .strip_prefix("export default ")
            .or_else(|| src.trim_start().strip_prefix("export "))
            .unwrap_or(src);
        Some(format!("/* worklet (recovered source) */ {src}"))
    }

    // Precompute IPA-renamed, cleaned, and declaration-inserted statements for all
    // non-factory functions. Each function is prepared independently from read only
    // shared state, so fan the work out across cores.
    // The names of a function's own environment slots that it has to declare
    // even when no statement of it does.
    pub(super) fn own_env_slot_names(&self, func_id: u32) -> HashSet<String> {
        let (Some(ctx), Some(stmts)) = (self.closure_ctx.as_ref(), self.all_ir.get(&func_id))
        else {
            return HashSet::new();
        };
        let none = HashSet::new();
        let captured = self.captured_by_descendants.get(&func_id).unwrap_or(&none);
        transforms::own_slot_names(func_id, stmts, captured, ctx)
    }

    // Names each function's nested functions read or write (see
    // `names_used_by_descendants`).
    pub(crate) fn compute_captured_by_descendants(&self) -> BTreeMap<u32, HashSet<String>> {
        let empty = BTreeMap::new();
        transforms::names_used_by_descendants(
            &self.all_ir,
            self.closure_ctx
                .as_ref()
                .map(|c| &c.parent_function)
                .unwrap_or(&empty),
        )
    }

    fn prepare_render_bodies(
        &self,
        file: &BytecodeFile,
    ) -> BTreeMap<u32, (Vec<String>, Vec<Statement>)> {
        // Env-slot names only (not every ancestor local), precomputed once on the
        // context so each function is O(slots), not O(ancestor-body-size).
        let ancestor_env = &self.ancestor_env_slots;
        let captured = &self.captured_by_descendants;
        self.all_ir
            .par_iter()
            .filter(|(func_id, _)| !self.registry.function_to_module.contains_key(func_id))
            .map(|(&func_id, stmts)| {
                let raw_params: Vec<String> =
                    if let Some(names) = self.global_analysis.param_names.get(&func_id) {
                        crate::pipeline::params_from_names(file, func_id, names, stmts)
                            .iter()
                            .map(|p| crate::util::sanitize_identifier(p))
                            .collect()
                    } else {
                        get_function_params(file, func_id)
                            .into_iter()
                            .map(|p| crate::util::sanitize_identifier(&p))
                            .collect()
                    };
                // Reserve local variables written in the body (excluding `argN`
                // placeholders and direct copies of a parameter) so a parameter
                // name never collides with a local like `self = this` or `arr = arr.pop()`.
                let occupied = collect_occupied_local_names(stmts);
                let params = make_params_distinct_avoiding(raw_params, &occupied);

                let mut body_stmts = stmts.clone();
                if self.global_analysis.param_names.contains_key(&func_id) {
                    let resolved_names: Vec<Option<String>> =
                        params.iter().cloned().map(Some).collect();
                    transforms::exports::rename_param_registers(&mut body_stmts, &resolved_names);
                }
                body_stmts = transforms::cleanup_noise(body_stmts);
                // Drop dead stores of a reused slot (`nativePerformanceNowResult =
                // __d(...)` repeated for every Metro module): keep the side-effecting
                // call, discard the useless assignment target. Runs here, on the
                // final named form, where these stores are consecutive.
                body_stmts = transforms::eliminate_dead_stores(body_stmts);
                // Drop dead argument-setup copies and other unread pure temps,
                // never a name a nested function still reads.
                let none = HashSet::new();
                let keep = captured.get(&func_id).unwrap_or(&none);
                body_stmts = transforms::remove_dead_temp_bindings_keeping(body_stmts, keep);
                transforms::rename_reserved_words(&mut body_stmts);
                transforms::make_sanitized_names_distinct(&mut body_stmts);
                // After the parameter rename, a copy named for the property
                // `kind` lands on the parameter: `kind = kind.kind`. Split it
                // before declarations so the fresh name is declared and the
                // later `kind.voiceState` reads stay on the object.
                body_stmts = transforms::repair_switch_clobbers(body_stmts);
                let extra = self.extra_writes_for_function(func_id);
                let empty = HashSet::new();
                let outer = ancestor_env.get(&func_id).unwrap_or(&empty);
                let own_slots = self.own_env_slot_names(func_id);
                transforms::insert_declarations_with_slots(
                    &mut body_stmts,
                    &params,
                    &extra,
                    outer,
                    &own_slots,
                );

                (func_id, (params, body_stmts))
            })
            .collect()
    }

    // Render pre-prepared function bodies, using `existing_inline` for nested
    // function references. When `only` is `Some`, render just that subset (the
    // parents whose referenced bodies changed in the previous pass); otherwise
    // render every function.
    fn render_prepared_bodies(
        &self,
        file: &BytecodeFile,
        prepared: &BTreeMap<u32, (Vec<String>, Vec<Statement>)>,
        existing_inline: &Arc<BTreeMap<u32, String>>,
        only: Option<&BTreeSet<u32>>,
    ) -> BTreeMap<u32, String> {
        // Each function body renders independently from the shared `existing_inline`
        // map (read only) into its own entry, so a pass over the functions is
        // embarrassingly parallel. On a large bundle this is the dominant cost, so
        // fan it out across cores.
        prepared
            .par_iter()
            .filter(|(func_id, _)| only.is_none_or(|s| s.contains(func_id)))
            .map(|(&func_id, (params, body_stmts))| {
                (
                    func_id,
                    self.render_one_body(file, func_id, params, body_stmts, existing_inline),
                )
            })
            .collect()
    }

    // Whether `func_id` is where strict code starts, so that its source has to say
    // so: `this` is `undefined` in a plain strict call and the global object
    // otherwise. What is nested in strict code or in a module is strict already.
    pub(super) fn starts_strict_code(
        &self,
        file: &BytecodeFile,
        func_id: u32,
        params: &[String],
    ) -> bool {
        let flags = |id: u32| {
            file.function_headers
                .get(id as usize)
                .map_or(0, |header| header.flags())
        };
        let is_entry = func_id == file.header.global_code_index;
        if !can_say_strict(flags(func_id), is_entry, params)
            || self.resolve_module_for_function(func_id).is_some()
        {
            return false;
        }
        let Some(ctx) = &self.closure_ctx else {
            return true;
        };
        let mut seen = HashSet::from([func_id]);
        let mut current = func_id;
        while let Some(&parent) = ctx.parent_function.get(&current) {
            if flags(parent) & FLAG_STRICT_MODE != 0 {
                return false;
            }
            if !seen.insert(parent) {
                break;
            }
            current = parent;
        }
        true
    }

    // Render a single function body to its final source string, using
    // `existing_inline` for any nested function references.
    fn render_one_body(
        &self,
        file: &BytecodeFile,
        func_id: u32,
        params: &[String],
        body_stmts: &[Statement],
        existing_inline: &Arc<BTreeMap<u32, String>>,
    ) -> String {
        {
            // If this is a Reanimated worklet, emit its original source recovered
            // from the embedded `__initData.code` string instead of decompiling
            // (the compiled form often mis-renders, e.g. as a `class`).
            if let Some(src) = self.worklet_source_for(file, func_id) {
                return src;
            }
            // Render the body with existing inline bodies for nested functions
            let mut inner_codegen = Codegen::new(CodegenOptions::default())
                .with_inline_bodies(Arc::clone(existing_inline));
            inner_codegen = self.with_module_esm(inner_codegen, func_id);
            let body = inner_codegen.generate_statements(body_stmts);
            // Indent body by one level (2 spaces) for proper nesting inside function { }
            let body_trimmed: String = body
                .trim_end()
                .lines()
                .map(|line| {
                    if line.is_empty() {
                        String::new()
                    } else {
                        format!("  {line}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let directive = self.starts_strict_code(file, func_id, params);
            let body_trimmed = if directive {
                format!("{STRICT_DIRECTIVE}{body_trimmed}")
            } else {
                body_trimmed
            };

            // Get function properties (is_arrow, etc.) from closure context and bytecode header
            let is_async = self
                .closure_ctx
                .as_ref()
                .is_some_and(|c| c.is_async(func_id));
            let is_generator = self
                .closure_ctx
                .as_ref()
                .is_some_and(|c| c.is_generator(func_id));
            // Async generators (Babel pattern) should render as async, not function*
            let is_generator = is_generator && !is_async;
            // Arrow heuristic: anonymous, not generator, doesn't use `this`
            // or `arguments` (an arrow has neither of its own).
            let uses_this = stmts_use_this(body_stmts) || stmts_use_arguments(body_stmts);
            // `super` is only legal in a method or in an arrow nested in one:
            // Babel's `_superprop_getX` helpers are arrows in the source, and a
            // `function` declaration reading `super.x` does not parse.
            let uses_super = stmts_use_super(body_stmts);
            let is_arrow = !is_generator && (!uses_this || uses_super);
            let func_name = file
                .function_headers
                .get(func_id as usize)
                .and_then(|h| file.string_at(h.function_name()))
                .filter(|e| {
                    !e.value.is_empty()
                        && crate::util::is_valid_identifier(&e.value)
                        && !crate::constants::is_reserved_word(&e.value)
                })
                .map(|e| e.value.clone());

            let async_prefix = if is_async { "async " } else { "" };
            let gen_star = if is_generator { "*" } else { "" };
            let params_str = params.join(", ");

            let rendered = if is_arrow && (func_name.is_none() || uses_super) {
                // Arrow function rendering
                if body_stmts.len() == 1 && !directive {
                    if let Statement::Return(Some(expr)) = &body_stmts[0] {
                        // Concise arrow: (params) => expr
                        let expr_str =
                            inner_codegen.generate_statements(&[Statement::Expr(expr.clone())]);
                        let expr_trimmed = expr_str.trim().trim_end_matches(';');
                        // Wrap in parens if it starts with { (object literal ambiguity)
                        if expr_trimmed.starts_with('{') {
                            format!("{async_prefix}({params_str}) => ({expr_trimmed})")
                        } else {
                            format!("{async_prefix}({params_str}) => {expr_trimmed}")
                        }
                    } else {
                        // Single non-return statement: block arrow
                        format!("{async_prefix}({params_str}) => {{\n{body_trimmed}\n}}")
                    }
                } else {
                    // Block arrow
                    format!("{async_prefix}({params_str}) => {{\n{body_trimmed}\n}}")
                }
            } else {
                // Regular function rendering
                match &func_name {
                    Some(n) => format!(
                        "{async_prefix}function{gen_star} {n}({params_str}) {{\n{body_trimmed}\n}}"
                    ),
                    None => format!(
                        "{async_prefix}function{gen_star}({params_str}) {{\n{body_trimmed}\n}}"
                    ),
                }
            };

            rendered
        }
    }

    // Env-slot names owned by ancestors of `func_id`. Generic ancestor locals
    // (`obj`, `_Error`) are excluded so children still get their own `let`. Reads the
    // map precomputed once on the context rather than rebuilding it per call.
    pub(super) fn ancestor_env_slot_names(&self, func_id: u32) -> HashSet<String> {
        self.ancestor_env_slots
            .get(&func_id)
            .cloned()
            .unwrap_or_default()
    }

    // The names each function uses for slots of the functions around it. Only
    // those are bound outside: a local that happens to be called like some slot
    // further up is still declared where it is written.
    pub(in crate::pipeline) fn precompute_ancestor_env_slot_names(
        &self,
    ) -> BTreeMap<u32, HashSet<String>> {
        match self.closure_ctx.as_ref() {
            Some(ctx) => transforms::captured_slot_names(&self.all_ir, ctx),
            None => BTreeMap::new(),
        }
    }
}

// Collect the ids of every function referenced by id (`Expression::Function { id }`)
// anywhere in `stmts`. These are the direct inline-body dependencies of the owning
// function: it re-renders when one of their rendered bodies changes.
// Whether a function is strict and may hold the directive that makes it so. Only
// the entry function and plain functions do: the methods of a class are strict
// without one. The directive is an error next to a default, a rest or a pattern.
fn can_say_strict(flags: u8, is_entry: bool, params: &[String]) -> bool {
    flags & FLAG_STRICT_MODE != 0
        && (is_entry || flags & FLAG_PROHIBIT_MASK == FLAG_PROHIBIT_NONE)
        && params.iter().all(|p| crate::util::is_valid_identifier(p))
}

fn count_body_holes(bodies: &BTreeMap<u32, String>) -> usize {
    bodies
        .values()
        .map(|s| s.matches(crate::transforms::BODY_HOLE).count())
        .sum()
}

fn collect_function_refs(stmts: &[crate::ir::Statement], out: &mut Vec<u32>) {
    use crate::ir::{Expression, Visitor};
    struct C<'a>(&'a mut Vec<u32>);
    impl<'a, 'b> Visitor<'b> for C<'a> {
        fn visit_expression(&mut self, e: &'b Expression) {
            if let Expression::Function { id, .. } = e {
                self.0.push(id.0);
            }
            self.walk_expression(e);
        }
        // The shared walk skips class method values and bodies (other passes
        // rely on that), but a class embeds each method's rendered text, so the
        // owner depends on it. Without this edge an owner rendered in pass 1
        // (an IIFE around a class, not a module factory) was never re-rendered
        // and kept `/* body not rendered */` for every callback in its methods.
        fn visit_statement(&mut self, s: &'b crate::ir::Statement) {
            if let crate::ir::Statement::Class { methods, .. } = s {
                for m in methods {
                    self.visit_expression(&m.value);
                    for st in m.body.iter().flatten() {
                        self.visit_statement(st);
                    }
                }
            }
            self.walk_statement(s);
        }
    }
    let mut c = C(out);
    for s in stmts {
        c.visit_statement(s);
    }
}

// Whether the body reads `arguments`. Function bodies are separate IR, so the
// walk never enters a nested function.
// Whether these statements read `super` (`super.x`, `super[x]`, `super.m()`).
// Nested function bodies are separate functions and decide for themselves.
fn stmts_use_super(stmts: &[crate::ir::Statement]) -> bool {
    use crate::ir::{Expression, Value, Visitor};
    struct S(bool);
    impl<'a> Visitor<'a> for S {
        fn visit_expression(&mut self, e: &'a Expression) {
            if matches!(e, Expression::Value(Value::Super)) {
                self.0 = true;
            }
            self.walk_expression(e);
        }
    }
    let mut s = S(false);
    for st in stmts {
        s.visit_statement(st);
    }
    s.0
}

pub(super) fn stmts_use_arguments(stmts: &[crate::ir::Statement]) -> bool {
    use crate::ir::{Expression, Value, Visitor};
    struct C(bool);
    impl<'a> Visitor<'a> for C {
        fn visit_expression(&mut self, e: &'a Expression) {
            if matches!(e, Expression::Value(Value::Arguments)) {
                self.0 = true;
            }
            self.walk_expression(e);
        }
    }
    let mut c = C(false);
    for s in stmts {
        c.visit_statement(s);
    }
    c.0
}

// Check if any statement in the list references `this` (non-recursing into nested functions).
pub(super) fn stmts_use_this(stmts: &[crate::ir::Statement]) -> bool {
    for stmt in stmts {
        if stmt_uses_this(stmt) {
            return true;
        }
    }
    false
}

fn stmt_uses_this(stmt: &crate::ir::Statement) -> bool {
    use crate::ir::Statement;
    match stmt {
        Statement::Expr(e) | Statement::Return(Some(e)) | Statement::Throw(e) => expr_uses_this(e),
        Statement::Assign { target, value } => target_uses_this(target) || expr_uses_this(value),
        Statement::Let { value, .. } => expr_uses_this(value),
        Statement::If {
            condition,
            then_body,
            else_body,
        } => expr_uses_this(condition) || stmts_use_this(then_body) || stmts_use_this(else_body),
        Statement::While { condition, body } | Statement::DoWhile { body, condition } => {
            expr_uses_this(condition) || stmts_use_this(body)
        }
        Statement::For {
            init,
            condition,
            update,
            body,
        } => {
            init.as_ref().is_some_and(|s| stmt_uses_this(s))
                || condition.as_ref().is_some_and(expr_uses_this)
                || update.as_ref().is_some_and(|s| stmt_uses_this(s))
                || stmts_use_this(body)
        }
        Statement::ForIn { object, body, .. } => expr_uses_this(object) || stmts_use_this(body),
        Statement::ForOf { iterable, body, .. } => expr_uses_this(iterable) || stmts_use_this(body),
        Statement::Block(inner) => stmts_use_this(inner),
        Statement::TryCatch {
            try_body,
            catch_body,
            finally_body,
            ..
        } => stmts_use_this(try_body) || stmts_use_this(catch_body) || stmts_use_this(finally_body),
        Statement::Switch {
            discriminant,
            cases,
            default,
        } => {
            expr_uses_this(discriminant)
                || cases
                    .iter()
                    .any(|(e, body)| expr_uses_this(e) || stmts_use_this(body))
                || default.as_ref().is_some_and(|d| stmts_use_this(d))
        }
        _ => false,
    }
}

fn expr_uses_this(expr: &crate::ir::Expression) -> bool {
    use crate::ir::{Expression, Value};
    match expr {
        // `new.target` has no meaning in an arrow either.
        Expression::Value(Value::This) | Expression::Value(Value::NewTarget) => true,
        Expression::Binary { left, right, .. } => expr_uses_this(left) || expr_uses_this(right),
        Expression::Unary { operand, .. } => expr_uses_this(operand),
        Expression::Call { callee, arguments } | Expression::New { callee, arguments } => {
            expr_uses_this(callee) || arguments.iter().any(expr_uses_this)
        }
        Expression::Member { object, .. } => expr_uses_this(object),
        Expression::Conditional {
            condition,
            then_expr,
            else_expr,
        } => expr_uses_this(condition) || expr_uses_this(then_expr) || expr_uses_this(else_expr),
        Expression::Array { elements } => elements.iter().flatten().any(expr_uses_this),
        Expression::Object { properties } => properties.iter().any(|p| expr_uses_this(&p.value)),
        Expression::Assignment { target, value } => {
            let mut hit = false;
            crate::ir::for_each_target_expression(target, &mut |e| hit |= expr_uses_this(e));
            hit || expr_uses_this(value)
        }
        Expression::Spread(inner) | Expression::Await(inner) => expr_uses_this(inner),
        Expression::Yield { value, .. } => expr_uses_this(value),
        Expression::TemplateLiteral { expressions, .. } => expressions.iter().any(expr_uses_this),
        Expression::Function { .. } => false, // Don't recurse into nested functions
        _ => false,
    }
}

fn target_uses_this(target: &crate::ir::AssignTarget) -> bool {
    use crate::ir::AssignTarget;
    match target {
        AssignTarget::Member { object, .. } => expr_uses_this(object),
        AssignTarget::Index { object, key } => expr_uses_this(object) || expr_uses_this(key),
        _ => false,
    }
}

fn is_arg_placeholder(name: &str) -> bool {
    name.strip_prefix("arg")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn is_param_copy_expr(expr: &crate::ir::Expression) -> bool {
    use crate::ir::{Binding, Expression, Value};
    match expr {
        Expression::Value(Value::Parameter(_)) => true,
        Expression::Value(Value::Binding(Binding::Variable(n))) => is_arg_placeholder(n),
        _ => false,
    }
}

/// Collect local variable names written or declared in a function body,
/// excluding `argN` placeholders and direct parameter copies. Parameter naming
/// avoids these so an inferred parameter name (like `self` or `arr`) never
/// collides with an independent local (`self = this`, `arr = arr.pop()`).
fn collect_occupied_local_names(stmts: &[Statement]) -> HashSet<String> {
    use crate::ir::{AssignTarget, Binding, Visitor};
    struct Collector(HashSet<String>);
    impl<'a> Visitor<'a> for Collector {
        fn visit_statement(&mut self, s: &'a Statement) {
            match s {
                Statement::Let { name, value, .. } => {
                    if !is_arg_placeholder(name) && !is_param_copy_expr(value) {
                        self.0.insert(name.clone());
                    }
                }
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Variable(name)),
                    value,
                } => {
                    if !is_arg_placeholder(name) && !is_param_copy_expr(value) {
                        self.0.insert(name.clone());
                    }
                }
                Statement::ForIn { variable, .. } | Statement::ForOf { variable, .. } => {
                    if !is_arg_placeholder(variable) {
                        self.0.insert(variable.clone());
                    }
                }
                Statement::TryCatch {
                    catch_param: Some(p),
                    ..
                } => {
                    self.0.insert(p.clone());
                }
                _ => {}
            }
            self.walk_statement(s);
        }
    }
    let mut c = Collector(HashSet::new());
    for s in stmts {
        c.visit_statement(s);
    }
    c.0
}

fn make_params_distinct_avoiding(params: Vec<String>, occupied: &HashSet<String>) -> Vec<String> {
    let mut used: HashSet<String> = occupied.clone();
    let mut out = Vec::with_capacity(params.len());
    for raw in params {
        if !used.contains(&raw) {
            used.insert(raw.clone());
            out.push(raw);
            continue;
        }
        let mut n = 2u32;
        loop {
            let cand = format!("{raw}{n}");
            if !used.contains(&cand) {
                used.insert(cand.clone());
                out.push(cand);
                break;
            }
            n += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_strict_function_says_so() {
        // Flags as hermesc writes them for HBC 96 and 98.
        let (sloppy, strict, arrow, class) = (0b010, 0b110, 0b101, 0b100);
        let params = [String::from("a")];
        assert!(can_say_strict(strict, false, &params));
        assert!(!can_say_strict(sloppy, false, &params));
        assert!(!can_say_strict(arrow, false, &params));
        assert!(!can_say_strict(class, false, &params));
        assert!(can_say_strict(class, true, &[]), "the entry function");
        for pattern in ["...rest", "a = 1", "{ a }"] {
            let params = [String::from(pattern)];
            assert!(!can_say_strict(strict, false, &params), "{pattern}");
        }
    }
}
