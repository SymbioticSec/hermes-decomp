// Merge ancestor slot maps, reanalyze whole-program, IPA/Metro name hooks.
use super::super::info::{encode_level_slot, ClosureInfo, ClosureSlotValue};
use super::walk::is_parameter_placeholder;
use super::ClosureContext;
use crate::ir::{Statement, NESTED_ENV_LEVEL_BASE};
use std::collections::{BTreeMap, HashSet};

impl ClosureContext {
    pub fn get_closure_info_for(&self, function_id: u32) -> ClosureInfo {
        // IR contract (see ir/builder/env_state.rs):
        //   level 0 = this function's environment, keyed by the raw slot
        //   level 1, 2, … = the environment it was created with, its parent, …
        //   level ≥ NESTED_ENV_LEVEL_BASE = the block environments it handles
        // Every level is a scope of its own, so equal slot numbers never mix.
        let mut combined = self
            .function_closures
            .get(&function_id)
            .cloned()
            .unwrap_or_default();
        let mut levels: Vec<(u32, u32)> = self
            .block_scopes
            .range((function_id, 0)..=(function_id, u32::MAX))
            .map(|(&(_, level), &scope)| (level, scope))
            .collect();
        let mut seen = HashSet::from([function_id]);
        for level in 1..NESTED_ENV_LEVEL_BASE {
            match self.slot_owner(function_id, level) {
                Some(scope) if seen.insert(scope) => levels.push((level, scope)),
                _ => break,
            }
        }
        for (level, scope) in levels {
            let Some(info) = self.function_closures.get(&scope) else {
                continue;
            };
            for (&slot, value) in info.slots.iter().filter(|(&slot, _)| slot >> 24 == 0) {
                combined
                    .slots
                    .insert(encode_level_slot(level, slot), value.clone());
            }
        }
        combined
    }

    pub fn resolve_closure_var(
        &self,
        function_id: u32,
        level: u32,
        slot: u32,
    ) -> Option<ClosureSlotValue> {
        let owner = self.slot_owner(function_id, level)?;
        self.function_closures
            .get(&owner)?
            .slots
            .get(&slot)
            .cloned()
    }

    // For each function, if its closure slots store generic `argN` names,
    // replace them with the IPA-inferred names from the same function.
    pub fn update_with_ipa_names(&mut self, param_names: &BTreeMap<u32, Vec<Option<String>>>) {
        for (&func_id, info) in self.function_closures.iter_mut() {
            if let Some(names) = param_names.get(&func_id) {
                info.update_with_param_names(names);
            }
        }
    }

    /// Apply Metro factory param role names (`arg1`→`require`, …) only to
    /// functions that are actual Metro factories (`is_factory`).
    ///
    /// Must not be applied to arbitrary functions: their `argN` are normal
    /// parameters, not Metro roles (see Babel helpers mislabeled as `require`).
    pub fn apply_metro_factory_param_roles(
        &mut self,
        roles_for: impl Fn(u32) -> Option<crate::analysis::metro::FactoryRoles>,
    ) {
        for (&func_id, info) in self.function_closures.iter_mut() {
            if let Some(roles) = roles_for(func_id) {
                info.apply_metro_param_roles(&roles);
            }
        }
    }

    pub fn get_function_name(&self, function_id: u32) -> Option<&str> {
        self.function_names.get(&function_id).map(|s| s.as_str())
    }

    /// The scope `level` steps up the environment chain of `from_fn`: level 1 is
    /// the environment it was created with, level 2 the one that hangs from, …
    pub fn ancestor_at(&self, from_fn: u32, level: u32) -> Option<u32> {
        self.slot_owner(from_fn, level)
    }

    /// Re-scan all function IR to refresh slot maps and parent edges.
    ///
    /// Call after semantic naming / IPA so stores capture meaningful variable
    /// names, not only pre-naming `argN`/`tmp*`. Rebuilds `function_closures`
    /// while merging parent edges. Applies deferred level≥1 stores onto the
    /// correct ancestor (nested body writing into a parent env).
    pub fn reanalyze_all(&mut self, all_ir: &BTreeMap<u32, Vec<Statement>>) {
        // The environments come from the bytecode and stay as they are.
        self.function_closures.clear();
        let mut deferred: Vec<(u32, u32, u32, ClosureSlotValue)> = Vec::new();
        let mut keys: Vec<u32> = all_ir.keys().copied().collect();
        keys.sort();
        for fid in keys {
            let Some(stmts) = all_ir.get(&fid) else {
                continue;
            };
            self.analyze_function_collecting(fid, stmts, &mut deferred);
        }
        // Second pass: ancestor links and function names are complete.
        for (from_fn, level, slot, val) in deferred {
            // A nested body storing one of its own parameters (`logFn = fn`
            // inside `setLogFn(fn)`) says nothing about the slot's name: the
            // index is the nested function's, and read as the owner's it
            // named the slot after a factory role (`global`).
            if matches!(&val, ClosureSlotValue::Variable(v) if is_parameter_placeholder(v)) {
                continue;
            }
            if let Some(target) = self.ancestor_at(from_fn, level) {
                super::walk::trace_store(target, slot, &val);
                self.function_closures
                    .entry(target)
                    .or_default()
                    .store_slot(slot, val);
            }
        }
        self.enrich_function_slot_names();
    }

    /// Fill `Function { id, name: None }` slots with resolved `function_names`.
    pub fn enrich_function_slot_names(&mut self) {
        let names = self.function_names.clone();
        let taken: HashSet<&str> = names.values().map(String::as_str).collect();
        for info in self.function_closures.values_mut() {
            for value in info.slots.values_mut() {
                match value {
                    ClosureSlotValue::Function { id, name } => {
                        if name.is_none() {
                            if let Some(n) = names.get(id) {
                                *name = Some(n.clone());
                            }
                        }
                    }
                    // A slot named after the text of the string it holds
                    // (`"GuildSelector"`) must not take the name of a function
                    // of the bundle: `const GuildSelector = "GuildSelector"`
                    // next to `function GuildSelector` binds the name twice.
                    ClosureSlotValue::Constant(text) => {
                        if let Some(derived) = super::super::info::name_from_constant_text(text) {
                            if taken.contains(derived.as_str()) {
                                *value = ClosureSlotValue::Variable(format!("{derived}_str"));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
