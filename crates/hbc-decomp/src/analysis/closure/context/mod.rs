// Global closure context for cross-function resolution.
// Tracks parent-child relationships and environment slot assignments across all functions.

mod analyze;
mod async_prop;
mod helpers;
mod merge;
mod walk;

use super::info::{ClosureInfo, ClosureSlotValue};
use crate::ir::{NestedEnv, NESTED_ENV_LEVEL_BASE};
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ClosureContext {
    pub parent_function: BTreeMap<u32, u32>,
    pub function_closures: BTreeMap<u32, ClosureInfo>,
    pub function_names: BTreeMap<u32, String>,
    // Set of function IDs that are async (created with CreateAsyncClosure)
    pub async_functions: HashSet<u32>,
    // Set of function IDs that are generators (created with CreateGeneratorClosure)
    pub generator_functions: HashSet<u32>,
    // A block environment a function built on top of its own (a class
    // binding's scope) is a scope of its own between that function and the
    // closures created inside the block. It is given a synthetic id so it
    // takes part in the parent chain like a function would. Keyed by
    // (creating function, builder level), value: the synthetic id.
    #[serde(default)]
    pub block_scopes: BTreeMap<(u32, u32), u32>,
    // synthetic id -> the builder level its slots are addressed with inside
    // the creating function.
    #[serde(default)]
    pub block_level: BTreeMap<u32, u32>,
    // function -> (baked capture name -> (level, slot) it came from). A
    // capture whose ancestor slot had no name when it was baked prints as
    // `closure_N`, which says nothing about the level; the late inherit pass
    // resolves it from this record once the owner has named the slot.
    #[serde(default)]
    pub baked_captures: BTreeMap<u32, BTreeMap<String, (u32, u32)>>,
    // closure -> (function creating it -> the level that function addresses the
    // environment it creates it with). This, not the nesting of the functions,
    // is what the closure reads at level 1: a function without an environment
    // of its own passes on the one it was created with.
    #[serde(default)]
    pub closure_envs: BTreeMap<u32, BTreeMap<u32, u32>>,
    // block scope -> the (function, level) of the environment it hangs from.
    #[serde(default)]
    pub env_parents: BTreeMap<u32, (u32, u32)>,
    // (scope, slot) -> the block scope whose environment is kept in that slot.
    #[serde(default)]
    pub kept_envs: BTreeMap<(u32, u32), u32>,
    // The (scope, slot) pairs that go by the name of a global or a parameter they
    // are a copy of. Their function does not declare that name.
    #[serde(default)]
    pub unbound_copies: BTreeSet<(u32, u32)>,
}

// Synthetic ids count down from the top of the range; a bundle has far fewer
// than two billion functions, so they never meet a real id.
const FIRST_BLOCK_SCOPE_ID: u32 = u32::MAX - 1;

// How many environments one lookup may go through. Real chains are a few deep;
// the bound is for functions that create each other.
const MAX_ENV_HOPS: u32 = 4096;

/// What the builder recorded about the environments of one function.
#[derive(Debug, Clone, Default)]
pub struct FunctionEnvironments {
    pub function: u32,
    /// (closure, level of the environment it is created with)
    pub closures: Vec<(u32, u32)>,
    pub nested: Vec<NestedEnv>,
}

impl ClosureContext {
    pub fn new() -> Self {
        Self::default()
    }

    // The synthetic scope for the block environment `level` that `parent`
    // built, created on first use. The scope's parent is the function.
    pub fn block_scope(&mut self, parent: u32, level: u32) -> u32 {
        if let Some(&id) = self.block_scopes.get(&(parent, level)) {
            return id;
        }
        let id = FIRST_BLOCK_SCOPE_ID - self.block_scopes.len() as u32;
        self.block_scopes.insert((parent, level), id);
        self.block_level.insert(id, level);
        // A re-analysis hands ids out again while children still point at the
        // scope that had this one before. If `parent` sits below such a child,
        // that edge is stale and would close a loop: cut it.
        if let Some(stale) = self.child_of_in_chain(parent, id) {
            self.parent_function.remove(&stale);
        }
        self.parent_function.insert(id, parent);
        id
    }

    // The link in the parent chain of `from` whose parent is `target`, if the
    // chain goes through it.
    fn child_of_in_chain(&self, from: u32, target: u32) -> Option<u32> {
        let mut visited = HashSet::new();
        let mut current = from;
        while visited.insert(current) {
            let parent = *self.parent_function.get(&current)?;
            if parent == target {
                return Some(current);
            }
            current = parent;
        }
        None
    }

    // Record `parent` as the scope `child` was created in, unless that would make
    // `child` its own ancestor. Bytecode is free to say so (two functions that
    // create each other), but lexical nesting is a tree, and everything that
    // walks up the chain relies on reaching a root. The first edge seen, from the
    // lower function id, is the real nesting.
    pub(super) fn link_parent(&mut self, child: u32, parent: u32) {
        // A closure stored into a block scope is taken to be created in it. When
        // the bytecode says which environment it was created with, that decides.
        if self.is_block_scope(parent)
            && self.closure_envs.contains_key(&child)
            && self.slot_owner(child, 1) != Some(parent)
        {
            return;
        }
        self.set_parent(child, parent);
    }

    fn set_parent(&mut self, child: u32, parent: u32) {
        if child == parent || self.child_of_in_chain(parent, child).is_some() {
            return;
        }
        self.parent_function.insert(child, parent);
    }

    // The scope whose slots `func` reads and writes at `level`: `func` itself at
    // level 0, the block environment behind a level past `NESTED_ENV_LEVEL_BASE`,
    // otherwise the environment that many steps up the chain `func` was created
    // with.
    pub fn slot_owner(&self, func: u32, level: u32) -> Option<u32> {
        self.scope_at(func, level, &mut { MAX_ENV_HOPS })
    }

    fn scope_at(&self, func: u32, level: u32, fuel: &mut u32) -> Option<u32> {
        if level == 0 {
            return Some(func);
        }
        if level >= NESTED_ENV_LEVEL_BASE {
            return self.block_scopes.get(&(func, level)).copied();
        }
        let mut scope = self.closure_scope(func, fuel)?;
        for _ in 1..level {
            scope = self.enclosing_scope(scope, fuel)?;
        }
        Some(scope)
    }

    // The scope of the environment `func` is created with.
    fn closure_scope(&self, func: u32, fuel: &mut u32) -> Option<u32> {
        *fuel = fuel.checked_sub(1)?;
        let parent = self.parent_function.get(&func).copied();
        if let Some(envs) = self.closure_envs.get(&func) {
            // Created at several places: the one it is nested in, otherwise the
            // first that is not the function itself.
            let site = parent
                .map(|p| self.scope_function(p))
                .and_then(|creator| envs.get_key_value(&creator))
                .or_else(|| envs.iter().find(|(&creator, _)| creator != func));
            if let Some(scope) =
                site.and_then(|(&creator, &level)| self.scope_at(creator, level, fuel))
            {
                return Some(scope);
            }
        }
        parent
    }

    // The scope the environment of `scope` hangs from.
    fn enclosing_scope(&self, scope: u32, fuel: &mut u32) -> Option<u32> {
        if !self.is_block_scope(scope) {
            return self.closure_scope(scope, fuel);
        }
        *fuel = fuel.checked_sub(1)?;
        match self.env_parents.get(&scope) {
            Some(&(func, level)) => self.scope_at(func, level, fuel),
            None => self.parent_function.get(&scope).copied(),
        }
    }

    // Set up every environment the builder saw, before any body is analyzed.
    pub fn register_environments(&mut self, records: &[FunctionEnvironments]) {
        for record in records {
            for &(child, level) in &record.closures {
                self.set_creation_scope(child, record.function, level);
            }
            for env in record.nested.iter().filter(|env| env.created) {
                let scope = self.block_scope(record.function, env.level);
                if let Some(parent) = env.parent {
                    self.env_parents.insert(scope, (record.function, parent));
                }
            }
        }
        // An environment kept in a slot is the same scope for whoever loads it.
        // The slot may itself belong to a loaded environment, so repeat until
        // nothing new resolves.
        let mut pending: Vec<(u32, &NestedEnv, (u32, u32))> = records
            .iter()
            .flat_map(|record| {
                record
                    .nested
                    .iter()
                    .filter_map(move |env| Some((record.function, env, env.kept_in?)))
            })
            .collect();
        loop {
            let before = pending.len();
            pending.retain(|&(func, env, (level, slot))| {
                let Some(owner) = self.slot_owner(func, level) else {
                    return true;
                };
                if env.created {
                    if let Some(&scope) = self.block_scopes.get(&(func, env.level)) {
                        self.kept_envs.entry((owner, slot)).or_insert(scope);
                    }
                    return false;
                }
                match self.kept_envs.get(&(owner, slot)) {
                    Some(&scope) => {
                        self.block_scopes.insert((func, env.level), scope);
                        false
                    }
                    None => true,
                }
            });
            if pending.is_empty() {
                break;
            }
            if pending.len() == before {
                // Kept there by code that was not understood. The first reader
                // stands for it, so that the others still agree with it.
                let (func, env, (level, slot)) = pending.remove(0);
                let scope = self.block_scope(func, env.level);
                if let Some(owner) = self.slot_owner(func, level) {
                    self.kept_envs.entry((owner, slot)).or_insert(scope);
                }
            }
        }
    }

    pub fn is_block_scope(&self, id: u32) -> bool {
        self.block_level.contains_key(&id)
    }

    // The function whose body a scope id belongs to: the function itself, or
    // the function that built a block scope.
    pub fn scope_function(&self, id: u32) -> u32 {
        if self.is_block_scope(id) {
            self.parent_function.get(&id).copied().unwrap_or(id)
        } else {
            id
        }
    }

    // Names of the functions declared directly in the body of `scope` (block
    // scopes included): the identifiers a `class X` or `function X` binds at
    // that level, which a variable declared there cannot share.
    pub fn declared_function_names(&self, scope: u32) -> HashSet<String> {
        let owner = self.scope_function(scope);
        self.parent_function
            .iter()
            .filter(|(child, parent)| {
                !self.is_block_scope(**child) && self.scope_function(**parent) == owner
            })
            .filter_map(|(child, _)| self.function_names.get(child).cloned())
            .collect()
    }

    pub fn add_child(&mut self, parent: u32, child: u32) {
        // hermesc can create a closure of a function inside that very
        // function (a chainable API whose methods rebuild the chain). A
        // function is not its own parent; recording it as such made every
        // walk up the chain stop there and left the function without a module.
        if parent == child {
            return;
        }
        // Created with a block environment of `parent`: the block scope is the
        // parent, its slots are what the child reads at level 1.
        let block = self
            .closure_envs
            .get(&child)
            .and_then(|envs| envs.get(&parent))
            .filter(|&&level| level >= NESTED_ENV_LEVEL_BASE)
            .and_then(|&level| self.block_scopes.get(&(parent, level)).copied())
            .filter(|&scope| self.scope_function(scope) == parent);
        self.set_parent(child, block.unwrap_or(parent));
    }

    pub fn set_creation_scope(&mut self, child: u32, creator: u32, level: u32) {
        self.closure_envs
            .entry(child)
            .or_default()
            .entry(creator)
            .or_insert(level);
    }

    pub fn add_closure_info(&mut self, function_id: u32, info: ClosureInfo) {
        self.function_closures.insert(function_id, info);
    }

    pub fn add_function_name(&mut self, function_id: u32, name: String) {
        self.function_names.insert(function_id, name);
    }

    pub fn update_slot_variable(&mut self, function_id: u32, slot: u32, name: String) {
        if let Some(info) = self.function_closures.get_mut(&function_id) {
            if log::log_enabled!(target: "slotname", log::Level::Trace) {
                log::trace!(
                    target: "slotname",
                    "{function_id}:{slot} {:?} -> {name}",
                    info.slots.get(&slot)
                );
            }
            info.slots.insert(slot, ClosureSlotValue::Variable(name));
        }
    }

    pub fn mark_async(&mut self, function_id: u32) {
        self.async_functions.insert(function_id);
    }

    pub fn mark_generator(&mut self, function_id: u32) {
        self.generator_functions.insert(function_id);
    }

    pub fn is_async(&self, function_id: u32) -> bool {
        self.async_functions.contains(&function_id)
    }

    pub fn is_generator(&self, function_id: u32) -> bool {
        self.generator_functions.contains(&function_id)
    }

    // Propagate async flag from outer wrapper to inner generator.
    // In Hermes (via Babel), async functions compile as:
    //   1. An outer wrapper created via CreateGeneratorClosure (marked as generator)
    //   2. An inner generator (CreateGenerator) containing the actual body with yields
    //
    // Heuristic: iteratively mark generators as async if their parent is NOT a generator
    // OR if their parent is already marked as async. This handles the two-level chain:
    //   Metro factory → CreateGeneratorClosure(719) → CreateGenerator(720)
    //   719 gets async (parent is non-generator), then 720 gets async (parent 719 is async).
    //
    // Async is detected explicitly elsewhere: modern bytecode marks it via the
    // `CreateAsyncClosure` opcode, and the legacy Babel `_asyncToGenerator(
    // function*(){})` pattern is recognised by `detect_async_generator_wrappers`.
    // Here we only PROPAGATE that flag from an async wrapper to the inner
    // generator body it drives. We must NOT guess "async" from the parent merely
    // not being a generator, a real `function*` also has a non-generator parent,
}

#[cfg(test)]
mod block_scope_tests {
    use super::ClosureContext;
    use crate::analysis::closure::info::{encode_level_slot, ClosureSlotValue};
    use crate::ir::{
        AssignTarget, Binding, Expression, FunctionId, Statement, Value, NESTED_ENV_LEVEL_BASE,
    };

    #[test]
    fn a_closure_stored_in_a_block_scope_reads_that_scope_at_level_one() {
        let block = NESTED_ENV_LEVEL_BASE + 1;
        // Factory 1: slot 0 of its own env holds `global`; a block env holds the class.
        let factory = vec![
            Statement::Assign {
                target: AssignTarget::Binding(Binding::ClosureVar { level: 0, slot: 0 }),
                value: Expression::Value(Value::Binding(Binding::Variable("global".into()))),
            },
            Statement::Assign {
                target: AssignTarget::Binding(Binding::ClosureVar {
                    level: block,
                    slot: 0,
                }),
                value: Expression::Function {
                    id: FunctionId(7),
                    name: Some("MessageQueue".into()),
                    is_arrow: false,
                    is_async: false,
                    is_generator: false,
                },
            },
        ];
        let mut ctx = ClosureContext::new();
        ctx.analyze_function(1, &factory);
        ctx.analyze_function(7, &[]);

        // The constructor's parent is the block, whose parent is the factory.
        let scope = ctx.parent_function[&7];
        assert!(ctx.is_block_scope(scope));
        assert_eq!(ctx.parent_function[&scope], 1);

        // Inside the constructor, level 1 slot 0 is the class, level 2 slot 0 is `global`.
        let info = ctx.get_closure_info_for(7);
        assert!(matches!(
            info.slots.get(&encode_level_slot(1, 0)),
            Some(ClosureSlotValue::Function { id: 7, .. })
        ));
        assert!(matches!(
            info.slots.get(&encode_level_slot(2, 0)),
            Some(ClosureSlotValue::Variable(v)) if v == "global"
        ));

        // Inside the factory, the block store resolves under the builder level.
        let own = ctx.get_closure_info_for(1);
        assert_eq!(
            own.get_slot_name(encode_level_slot(block, 0)),
            "MessageQueue"
        );
        assert_eq!(own.get_slot_name(0), "global");
    }
}

#[cfg(test)]
mod environment_tests {
    use super::{ClosureContext, FunctionEnvironments};
    use crate::ir::NestedEnv;

    fn record(
        function: u32,
        closures: &[(u32, u32)],
        nested: Vec<NestedEnv>,
    ) -> FunctionEnvironments {
        FunctionEnvironments {
            function,
            closures: closures.to_vec(),
            nested,
        }
    }

    // `function a(p) { return function b() { return () => p; }; }` where `b` has no
    // environment of its own: the arrow is created with the one of `a`.
    #[test]
    fn a_function_without_environment_is_skipped() {
        let mut ctx = ClosureContext::new();
        ctx.register_environments(&[record(1, &[(2, 0)], vec![]), record(2, &[(3, 1)], vec![])]);
        ctx.add_child(1, 2);
        ctx.add_child(2, 3);
        assert_eq!(ctx.parent_function[&3], 2);
        assert_eq!(ctx.slot_owner(2, 1), Some(1));
        assert_eq!(ctx.slot_owner(3, 1), Some(1));
        assert_eq!(ctx.slot_owner(3, 2), None);
    }

    #[test]
    fn a_block_environment_hangs_from_the_one_it_was_created_in() {
        // Function 2 (in 1) inlines a function: its environment 128 is a sibling
        // of the own one, and closure 3 is created with it.
        let nested = NestedEnv {
            level: 128,
            parent: Some(1),
            kept_in: None,
            created: true,
        };
        let mut ctx = ClosureContext::new();
        ctx.register_environments(&[
            record(1, &[(2, 0)], vec![]),
            record(2, &[(3, 128)], vec![nested]),
        ]);
        ctx.add_child(1, 2);
        ctx.add_child(2, 3);
        let scope = ctx.slot_owner(2, 128).unwrap();
        assert_eq!(ctx.parent_function[&3], scope);
        assert_eq!(ctx.scope_function(scope), 2);
        assert_eq!(ctx.slot_owner(3, 1), Some(scope));
        assert_eq!(ctx.slot_owner(3, 2), Some(1));
    }

    #[test]
    fn an_environment_kept_in_a_slot_is_one_scope_for_every_function() {
        // The body of a generator (2) keeps its environment in slot 1 of the
        // wrapper (1); closure 3 of the wrapper loads it from there.
        let kept = NestedEnv {
            level: 128,
            parent: None,
            kept_in: Some((1, 1)),
            created: true,
        };
        let loaded = NestedEnv {
            created: false,
            ..kept.clone()
        };
        let mut ctx = ClosureContext::new();
        ctx.register_environments(&[
            record(1, &[(2, 0), (3, 0)], vec![]),
            record(2, &[], vec![kept]),
            record(3, &[], vec![loaded]),
        ]);
        let scope = ctx.slot_owner(2, 128);
        assert!(scope.is_some());
        assert_eq!(ctx.slot_owner(3, 128), scope);
    }
}

#[cfg(test)]
mod cycle_tests {
    use super::ClosureContext;

    fn assert_acyclic(ctx: &ClosureContext) {
        for &start in ctx.parent_function.keys() {
            let mut current = start;
            let mut hops = 0;
            while let Some(&parent) = ctx.parent_function.get(&current) {
                current = parent;
                hops += 1;
                assert!(hops <= ctx.parent_function.len(), "cycle through {start}");
            }
        }
    }

    #[test]
    fn a_function_is_never_its_own_ancestor() {
        let mut ctx = ClosureContext::new();
        ctx.add_child(0, 0);
        assert!(ctx.parent_function.is_empty());

        ctx.add_child(0, 1);
        ctx.add_child(1, 2);
        ctx.add_child(2, 1);
        ctx.add_child(2, 0);
        assert_acyclic(&ctx);
        assert_eq!(ctx.parent_function[&1], 0);
        assert_eq!(ctx.parent_function[&2], 1);
        assert_eq!(ctx.ancestor_at(2, 2), Some(0));
        assert_eq!(ctx.ancestor_at(2, u32::MAX), None);
    }

    #[test]
    fn a_function_can_still_move_to_another_parent() {
        let mut ctx = ClosureContext::new();
        ctx.add_child(0, 1);
        ctx.add_child(0, 2);
        ctx.add_child(2, 1);
        assert_eq!(ctx.parent_function[&1], 2);
        assert_acyclic(&ctx);
    }

    #[test]
    fn a_function_stored_in_its_own_block_scope_does_not_loop() {
        let mut ctx = ClosureContext::new();
        ctx.set_creation_scope(3, 3, 130);
        ctx.add_child(3, 3);
        let scope = ctx.block_scope(3, 130);
        ctx.link_parent(3, scope);
        assert_acyclic(&ctx);
        assert_eq!(ctx.scope_function(scope), 3);
    }

    #[test]
    fn a_reused_scope_id_does_not_close_a_loop_with_a_stale_child() {
        let mut ctx = ClosureContext::new();
        let scope = ctx.block_scope(1, 130);
        ctx.link_parent(7, scope);
        ctx.parent_function.remove(&scope);
        ctx.block_scopes.clear();
        ctx.block_level.clear();
        assert_eq!(ctx.block_scope(7, 130), scope);
        assert_acyclic(&ctx);
        assert_eq!(ctx.parent_function[&scope], 7);
    }

    #[test]
    fn walks_survive_a_context_that_already_has_a_cycle() {
        // The map is public and is also read back from the analysis cache.
        let mut ctx = ClosureContext::new();
        ctx.parent_function.insert(1, 2);
        ctx.parent_function.insert(2, 1);
        ctx.parent_function.insert(5, 5);
        assert_eq!(ctx.ancestor_at(1, 1), Some(2));
        assert_eq!(ctx.ancestor_at(1, u32::MAX), None);
        assert!(ctx.resolve_closure_var(1, u32::MAX - 1, 0).is_none());
        assert!(ctx.get_closure_info_for(1).slots.is_empty());
        assert_eq!(ctx.scope_function(5), 5);
        ctx.add_child(1, 9);
        assert_eq!(ctx.parent_function[&9], 1);
    }
}

#[cfg(test)]
mod constant_name_tests {
    use super::ClosureContext;
    use crate::analysis::closure::info::{ClosureInfo, ClosureSlotValue};

    #[test]
    fn a_numeric_constant_gives_its_slot_no_name() {
        use crate::ir::{AssignTarget, Binding, Constant, Expression, Statement, Value};
        // lodash's `MAX_ARRAY_INDEX = 4294967294`. The text of the number reached
        // the naming passes as a hint and came out as `let v4294967294 = ...`.
        let store = |slot, constant| Statement::Assign {
            target: AssignTarget::Binding(Binding::ClosureVar { level: 0, slot }),
            value: Expression::Value(Value::Constant(constant)),
        };
        let mut ctx = ClosureContext::new();
        ctx.analyze_function(
            1,
            &[
                store(0, Constant::Number(4294967294.0)),
                store(1, Constant::Integer(-1)),
                store(2, Constant::String("ADMINISTRATOR".into())),
            ],
        );
        let info = &ctx.function_closures[&1];
        for slot in [0, 1] {
            assert!(matches!(
                info.slots.get(&slot),
                Some(ClosureSlotValue::Constant(text)) if text.is_empty()
            ));
            assert_eq!(info.get_slot_name(slot), format!("c{slot}"));
        }
        assert_eq!(info.get_slot_name(2), "ADMINISTRATOR");
    }

    #[test]
    fn a_string_slot_does_not_take_the_name_of_a_function() {
        let mut ctx = ClosureContext::new();
        ctx.add_function_name(7, "GuildSelector".into());
        let mut info = ClosureInfo::new();
        info.store_slot(0, ClosureSlotValue::Constant("\"GuildSelector\"".into()));
        info.store_slot(1, ClosureSlotValue::Constant("\"ADMINISTRATOR\"".into()));
        ctx.add_closure_info(1, info);
        ctx.enrich_function_slot_names();
        let info = ctx.get_closure_info_for(1);
        assert_eq!(info.get_slot_name(0), "GuildSelector_str");
        assert_eq!(info.get_slot_name(1), "ADMINISTRATOR");
    }
}
