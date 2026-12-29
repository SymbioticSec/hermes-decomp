// Per-function codegen from the precomputed pipeline context.
use super::super::{get_function_name, get_function_params};
use super::PipelineContext;
use crate::file::BytecodeFile;
use crate::ir::Statement;
use crate::transforms::{self, Codegen, CodegenOptions};
use std::collections::BTreeMap;
use std::sync::Arc;

impl PipelineContext {
    // Resolve the module a function belongs to (directly or via parent closures).
    pub(super) fn resolve_module_for_function(
        &self,
        function_id: u32,
    ) -> Option<&crate::analysis::MetroModule> {
        // Direct module factory
        if let Some(&mod_id) = self.registry.function_to_module.get(&function_id) {
            return self.registry.modules.get(&mod_id);
        }
        // Traverse parent closures with cycle detection
        if let Some(ctx) = &self.closure_ctx {
            let mut visited = std::collections::HashSet::new();
            visited.insert(function_id);
            let mut current = function_id;
            while let Some(&parent) = ctx.parent_function.get(&current) {
                if !visited.insert(parent) {
                    break;
                }
                if let Some(&mod_id) = self.registry.function_to_module.get(&parent) {
                    return self.registry.modules.get(&mod_id);
                }
                current = parent;
            }
        }
        None
    }

    // ESM maps for a function's enclosing Metro module, so nested/inlined
    // bodies resolve `require(id)` the same way the factory does. Without this,
    // inner generators render `v6OrEarlierAPIError(709)` instead of the module.
    pub(super) fn with_module_esm(
        &self,
        mut codegen: crate::transforms::Codegen,
        function_id: u32,
    ) -> crate::transforms::Codegen {
        let Some(module) = self.resolve_module_for_function(function_id) else {
            return codegen;
        };
        codegen = codegen.with_imports(self.build_import_map(module));
        let mut dep_names = BTreeMap::new();
        let mut dep_ids = BTreeMap::new();
        for (idx, &dep_id) in module.dependencies.iter().enumerate() {
            dep_ids.insert(idx as u32, dep_id);
            if let Some(dep_mod) = self.registry.modules.get(&dep_id) {
                if let Some(name) = &dep_mod.name {
                    if crate::analysis::metro::is_usable_module_specifier(name) {
                        dep_names.insert(idx as u32, name.clone());
                    } else {
                        dep_names.insert(idx as u32, format!("module_{dep_id}"));
                    }
                } else {
                    dep_names.insert(idx as u32, format!("module_{dep_id}"));
                }
            }
        }
        codegen
            .with_esm_mode(dep_names)
            .with_esm_module_meta(dep_ids)
    }

    // Build import map (absolute Metro id → specifier). Starts with this factory's
    // declared deps, then every named module in the registry so `importDefault(4)`
    // / `require(4)` in a nested body still resolve when 4 is not in the dep array.
    pub(super) fn build_import_map(
        &self,
        module: &crate::analysis::MetroModule,
    ) -> BTreeMap<u32, String> {
        let mut imports = BTreeMap::new();
        for &dep_id in &module.dependencies {
            if let Some(name) = self.named_specifier(dep_id) {
                imports.insert(dep_id, name);
            }
        }
        for (&id, dep_mod) in &self.registry.modules {
            if imports.contains_key(&id) {
                continue;
            }
            if let Some(name) = &dep_mod.name {
                if crate::analysis::metro::is_usable_module_specifier(name) {
                    imports.insert(id, name.clone());
                }
            }
        }
        imports
    }

    fn named_specifier(&self, id: u32) -> Option<String> {
        let name = self.registry.modules.get(&id)?.name.as_ref()?;
        if crate::analysis::metro::is_usable_module_specifier(name) {
            Some(name.clone())
        } else {
            None
        }
    }

    // Write counts for free variables mutated in descendant closures of `function_id`.
    // Used so parent scopes emit `let` instead of `const` when children reassign.
    pub(super) fn extra_writes_for_function(&self, function_id: u32) -> BTreeMap<String, usize> {
        if self.closure_ctx.is_none() {
            return BTreeMap::new();
        }
        // parent -> children was inverted once at build time (self.child_functions).
        let children = &self.child_functions;
        // Collect all descendants (BFS)
        let mut nested_ids = Vec::new();
        let mut stack: Vec<u32> = children.get(&function_id).cloned().unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            nested_ids.push(id);
            if let Some(kids) = children.get(&id) {
                stack.extend(kids.iter().copied());
            }
        }
        let bodies: Vec<&[Statement]> = nested_ids
            .iter()
            .filter_map(|id| self.all_ir.get(id).map(|s| s.as_slice()))
            .collect();
        transforms::extra_writes_from_nested_bodies(&bodies)
    }

    // Generate decompiled code for a single function using cached analysis.
    pub fn generate_function_code(&self, file: &BytecodeFile, function_id: u32) -> String {
        // Reanimated worklet: emit its recovered original source.
        if let Some(src) = self.worklet_source_for(file, function_id) {
            return format!("{src}\n");
        }
        let Some(statements) = self.all_ir.get(&function_id) else {
            return format!("// Error: no IR for function {function_id}\n");
        };

        let mut statements = statements.clone();

        // Apply IPA parameter names to the IR
        if let Some(param_names) = self.global_analysis.param_names.get(&function_id) {
            transforms::exports::rename_param_registers(&mut statements, param_names);
        }

        // Lightweight cleanup after IPA renames (self-assignments, reserved words)
        statements = transforms::cleanup_noise(statements);
        // Drop dead stores of a reused slot (the entry function's
        // `nativePerformanceNowResult = __d(...)` repeated per Metro module): keep
        // the side-effecting call, discard the useless assignment target.
        statements = transforms::eliminate_dead_stores(statements);
        // Drop dead argument-setup copies (`let tmp19 = tmp12; ...` left over when a
        // call was rebuilt from its source registers) and other unread pure temps,
        // never a name a nested function still reads.
        let none = std::collections::HashSet::new();
        let keep = self
            .captured_by_descendants
            .get(&function_id)
            .unwrap_or(&none);
        statements = transforms::remove_dead_temp_bindings_keeping(statements, keep);
        // Fold the long `__d(factory, id, deps)` registration run (the modules it
        // wires are already rendered above) into a single marker comment.
        statements = transforms::collapse_metro_registry(statements);
        transforms::rename_reserved_words(&mut statements);
        transforms::make_sanitized_names_distinct(&mut statements);
        // Same collision as prepare_render_bodies: the parameter rename is
        // what makes `kind = kind.kind` clobber the object.
        statements = transforms::repair_switch_clobbers(statements);

        // Get function name
        // A name the bytecode confirmed for a proposal wins over the one the
        // string table carries, which for an obfuscated helper is absent anyway.
        let function_name = match self.cascade_names.get(&function_id) {
            Some(name) => name.clone(),
            None => get_function_name(file, function_id),
        };

        // Get params with IPA names
        let params = if let Some(names) = self.global_analysis.param_names.get(&function_id) {
            crate::pipeline::params_from_names(
                file,
                function_id,
                names,
                self.all_ir
                    .get(&function_id)
                    .map(|s| s.as_slice())
                    .unwrap_or(&[]),
            )
        } else {
            get_function_params(file, function_id)
        };

        // Resolve module context and build import map
        let module = self.resolve_module_for_function(function_id);
        let import_map = module.map(|m| self.build_import_map(m));

        // Use pre-built inline bodies for nested function rendering
        let codegen_options = CodegenOptions::default();
        let mut codegen =
            Codegen::new(codegen_options).with_inline_bodies(Arc::clone(&self.inline_bodies));
        if let Some(imports) = import_map {
            codegen = codegen.with_imports(imports);
        }

        // Check if this is a module factory (directly)
        let is_factory = self.registry.function_to_module.contains_key(&function_id);

        if is_factory {
            // Build dep_names (index→name) for ESM mode
            let module = match self.registry.get_module_for_function(function_id) {
                Some(m) => m,
                None => {
                    // Registry inconsistency: function_to_module contains key but get_module_for_function returns None
                    return format!("// Error: module not found for function {function_id}\n");
                }
            };
            let mut dep_names = BTreeMap::new();
            let mut dep_ids = BTreeMap::new();
            for (idx, &dep_id) in module.dependencies.iter().enumerate() {
                dep_ids.insert(idx as u32, dep_id);
                if let Some(dep_mod) = self.registry.modules.get(&dep_id) {
                    if let Some(name) = &dep_mod.name {
                        if crate::analysis::metro::is_usable_module_specifier(name) {
                            dep_names.insert(idx as u32, name.clone());
                        } else {
                            dep_names.insert(idx as u32, format!("module_{dep_id}"));
                        }
                    } else {
                        dep_names.insert(idx as u32, format!("module_{dep_id}"));
                    }
                }
            }
            codegen = codegen
                .with_esm_mode(dep_names)
                .with_esm_module_meta(dep_ids);
            let extra = self.extra_writes_for_function(function_id);
            transforms::insert_declarations_with_extra_writes(&mut statements, &params, &extra);
            codegen = codegen.with_nested_writes(extra);
            codegen.generate_esm_module(&statements, module.module_id, module.name.as_deref())
        } else {
            // Insert const/let declarations into the IR before codegen.
            // Nested functions must not redeclare ancestor env slots.
            let extra = self.extra_writes_for_function(function_id);
            let outer = self.ancestor_env_slot_names(function_id);
            let own_slots = self.own_env_slot_names(function_id);
            transforms::insert_declarations_with_slots(
                &mut statements,
                &params,
                &extra,
                &outer,
                &own_slots,
            );

            let body = codegen.generate_statements(&statements);

            let is_async = self
                .closure_ctx
                .as_ref()
                .is_some_and(|c| c.is_async(function_id));
            let is_generator = self
                .closure_ctx
                .as_ref()
                .is_some_and(|c| c.is_generator(function_id));
            // Async generators (Babel pattern) render as async, not function*
            let is_generator = is_generator && !is_async;
            let async_prefix = if is_async { "async " } else { "" };
            let gen_star = if is_generator { "*" } else { "" };
            let params_str = params.join(", ");

            let mut output = String::new();
            output.push_str(&format!(
                "{async_prefix}function{gen_star} {function_name}({params_str}) {{\n"
            ));
            if self.starts_strict_code(file, function_id, &params) {
                output.push_str(super::rendering::STRICT_DIRECTIVE);
            }

            for line in body.lines() {
                output.push_str("  ");
                output.push_str(line);
                output.push('\n');
            }
            output.push_str("}\n");
            output
        }
    }
}
