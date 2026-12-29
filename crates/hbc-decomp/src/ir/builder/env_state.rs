// Tracks which environment each register currently holds, as an IR *level*.
//
// Hermes bytecode:
//   CreateEnvironment r0            → r0 = the environment of this function
//   CreateFunctionEnvironment r0, n → the same, HBC ≥97
//   GetEnvironment r0, N            → r0 = the environment N hops above the one
//   GetParentEnvironment r0, N        the running closure was created with
//   GetEnvironment r0, rE, N        → r0 = the environment N hops above rE
//   LoadFromEnvironment rD, rE, S   → load slot S from the env in rE
//   StoreToEnvironment rE, S, rV    → store into slot S of the env in rE
//
// We lower Load/Store to `ClosureVar { level, slot }`:
//   level 0      this function's own environment
//   level 1, 2…  the environment the closure was created with, its parent, …
//   level ≥ NESTED_ENV_LEVEL_BASE
//                another environment this function handles: one it created for a
//                block or an inlined function, or one it loaded out of a slot
// Hop 0 of the bytecode is therefore level 1, whether or not the function has an
// environment of its own. What the levels past the base stand for is recorded in
// `NestedEnv`.

use std::collections::{BTreeMap, BTreeSet};

// Levels from this value up denote a nested environment. `encode_level_slot` keeps
// 8 bits of level and real nesting is a handful deep, so the upper half of the
// range is free.
pub const NESTED_ENV_LEVEL_BASE: u32 = 128;
const MAX_LEVEL: u32 = 255;

/// An environment of a function that is neither its own nor on its parent chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedEnv {
    /// The level this function addresses it with.
    pub level: u32,
    /// The level of the environment it was created in, when known.
    pub parent: Option<u32>,
    /// The (level, slot) it is kept in. Every function reading that slot gets the
    /// same environment.
    pub kept_in: Option<(u32, u32)>,
    /// Whether this function creates it.
    pub created: bool,
}

#[derive(Debug, Clone, Default)]
pub struct EnvRegMap {
    /// register → level of the environment it holds
    reg_level: BTreeMap<u32, u32>,
    /// register → the (level, slot) it was loaded from, for a register that later
    /// turns out to hold an environment
    reg_source_slot: BTreeMap<u32, (u32, u32)>,
    /// (level, slot) → level of the environment kept there
    kept_envs: BTreeMap<(u32, u32), u32>,
    /// level → nested environment
    nested: BTreeMap<u32, NestedEnv>,
    /// Whether the environment of the function itself has already been created.
    own_env_created: bool,
    /// registers written with something else since they last held an environment
    overwritten: BTreeSet<u32>,
}

impl EnvRegMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// The nested environments seen so far, in the order they were met.
    pub fn nested_envs(&self) -> impl Iterator<Item = &NestedEnv> {
        self.nested.values()
    }

    /// Register `reg` now holds the environment at `level`. An environment reached
    /// by walking the parent chain is not one loaded out of a slot, so any earlier
    /// provenance for this register is dropped.
    pub fn set_level(&mut self, reg: u32, level: u32) {
        self.reg_level.insert(reg, level);
        self.reg_source_slot.remove(&reg);
        self.overwritten.remove(&reg);
    }

    /// `reg` was just written with a value that is not an environment. Its level
    /// stays available, since instructions are visited in layout order and the
    /// write may belong to another path, but storing it no longer counts as
    /// storing an environment.
    pub fn overwrite(&mut self, reg: u32) {
        self.overwritten.insert(reg);
    }

    fn add_nested(
        &mut self,
        parent: Option<u32>,
        kept_in: Option<(u32, u32)>,
        created: bool,
    ) -> u32 {
        // Past the last level everything shares it, which only a function handling
        // more than a hundred environments reaches.
        let level = (NESTED_ENV_LEVEL_BASE + self.nested.len() as u32).min(MAX_LEVEL);
        self.nested.entry(level).or_insert(NestedEnv {
            level,
            parent,
            kept_in,
            created,
        });
        level
    }

    /// `reg` receives an environment created on top of the one the closure was
    /// created with. The first is the environment this function runs in, level 0.
    ///
    /// Hermes emits one `CreateFunctionEnvironment` for the function itself and one
    /// more per function inlined into it, all writing slot 0, slot 1 and so on.
    /// Reading them at a single level merges scopes that share nothing: a factory
    /// whose own slots start at 3 was given a slot 0 by a two slot child
    /// environment, so captures of slot 0 inherited that unrelated value's name.
    pub fn claim_function_env(&mut self, reg: u32) -> u32 {
        if self.own_env_created {
            return self.claim_created_env(reg, Some(1));
        }
        self.own_env_created = true;
        self.set_level(reg, 0);
        0
    }

    /// `reg` holds an environment this function just built on top of the one at
    /// level `parent` (a class binding's scope, a `let` inside a loop). Its slots
    /// are not the running environment's slots: giving it level 0 wrote a class
    /// constructor over the factory's `global` parameter under one name.
    pub fn claim_created_env(&mut self, reg: u32, parent: Option<u32>) -> u32 {
        let level = self.add_nested(parent, None, true);
        self.set_level(reg, level);
        level
    }

    /// `CreateEnvironment reg, parent, size`. Without optimizations this is also
    /// how a function creates its own environment.
    pub fn claim_env_in(&mut self, reg: u32, parent_reg: u32) -> u32 {
        let parent = self.env_level_of(parent_reg);
        if parent == 1 && !self.own_env_created {
            return self.claim_function_env(reg);
        }
        self.claim_created_env(reg, Some(parent))
    }

    /// `reg` holds an environment nothing is known about.
    pub fn claim_unknown_env(&mut self, reg: u32) -> u32 {
        let level = self.add_nested(None, None, false);
        self.set_level(reg, level);
        level
    }

    /// `reg` receives the environment `hops` above the one in `base`.
    pub fn climb(&mut self, reg: u32, base: u32, hops: u32) {
        let mut level = self.env_level_of(base);
        for remaining in (1..=hops).rev() {
            if level < NESTED_ENV_LEVEL_BASE {
                level = level.saturating_add(remaining);
                break;
            }
            // An environment somebody else created hangs, for all we can tell,
            // below the one it is kept in.
            level = self
                .nested
                .get(&level)
                .and_then(|env| env.parent.or(env.kept_in.map(|(l, _)| l)))
                .unwrap_or(1);
        }
        self.set_level(reg, level.min(MAX_LEVEL));
    }

    /// Level for an env register, defaulting to 0 (current) when unknown.
    pub fn level_of(&self, reg: u32) -> u32 {
        self.reg_level.get(&reg).copied().unwrap_or(0)
    }

    /// Record that `reg` received the value of slot `slot` of the environment at
    /// `level`. If that value turns out to be an environment itself, this is what
    /// tells the two apart.
    pub fn set_source_slot(&mut self, reg: u32, level: u32, slot: u32) {
        self.reg_source_slot.insert(reg, (level, slot));
    }

    /// `reg` is stored into slot `slot` of the environment at `level`. When it is
    /// an environment this function created, whoever loads that slot gets it.
    pub fn keep_in_slot(&mut self, reg: u32, level: u32, slot: u32) {
        if self.reg_source_slot.contains_key(&reg) || self.overwritten.contains(&reg) {
            return;
        }
        let Some(env) = self
            .reg_level
            .get(&reg)
            .and_then(|own| self.nested.get_mut(own))
        else {
            return;
        };
        if env.created {
            env.kept_in = Some((level, slot));
            self.kept_envs.insert((level, slot), env.level);
        }
    }

    /// The level to address `reg` with when it is used as an environment.
    ///
    /// A register loaded out of a slot holds a nested environment: Hermes parks an
    /// inner scope there and indexes it directly. Falling back to level 0 made its
    /// slots share a name with the current environment's slots, so a login token
    /// written to the inner slot 1 was read back under the name of the outer slot
    /// 1 and the output claimed `setJwt(password)`.
    pub fn env_level_of(&mut self, reg: u32) -> u32 {
        let Some(&kept_in) = self.reg_source_slot.get(&reg) else {
            return self.level_of(reg);
        };
        if let Some(&level) = self.kept_envs.get(&kept_in) {
            return level;
        }
        let level = self.add_nested(None, Some(kept_in), false);
        self.kept_envs.insert(kept_in, level);
        level
    }

    /// When `dst = src` (Mov), propagate env-level knowledge if `src` is known.
    pub fn copy_reg(&mut self, dst: u32, src: u32) {
        if self.overwritten.contains(&src) {
            self.overwritten.insert(dst);
        } else {
            self.overwritten.remove(&dst);
        }
        if let Some(&lvl) = self.reg_level.get(&src) {
            self.reg_level.insert(dst, lvl);
        } else {
            self.reg_level.remove(&dst);
        }
        match self.reg_source_slot.get(&src).copied() {
            Some(v) => {
                self.reg_source_slot.insert(dst, v);
            }
            None => {
                self.reg_source_slot.remove(&dst);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_registers_hold_the_current_environment() {
        let mut m = EnvRegMap::new();
        assert_eq!(m.claim_function_env(0), 0);
        m.set_level(1, 2);
        assert_eq!(m.level_of(0), 0);
        assert_eq!(m.level_of(1), 2);
        assert_eq!(m.level_of(99), 0);
    }

    // Every environment past the first gets slots of its own, and hangs where the
    // instruction says it was created.
    #[test]
    fn created_environments_stay_apart_and_know_their_parent() {
        let mut m = EnvRegMap::new();
        let own = m.claim_function_env(0);
        let inlined = m.claim_function_env(1);
        let block = m.claim_env_in(2, 1);
        assert_eq!(own, 0);
        assert!(inlined >= NESTED_ENV_LEVEL_BASE && block > inlined);
        let parents: Vec<_> = m.nested_envs().map(|e| (e.level, e.parent)).collect();
        assert_eq!(parents, [(inlined, Some(1)), (block, Some(inlined))]);
    }

    // hermesc -O0 (HBC 98): GetParentEnvironment r1, 0; CreateEnvironment r1, r1, 2
    #[test]
    fn an_environment_created_on_the_closure_environment_is_the_functions_own() {
        let mut m = EnvRegMap::new();
        m.set_level(1, 1);
        assert_eq!(m.claim_env_in(1, 1), 0);
        // The next one is a block scope beside it.
        m.set_level(2, 1);
        assert!(m.claim_env_in(3, 2) >= NESTED_ENV_LEVEL_BASE);
    }

    // An environment created here and then stored into a slot is the one a load
    // from that slot gives back.
    #[test]
    fn an_environment_kept_in_a_slot_is_recognized_when_loaded() {
        let mut m = EnvRegMap::new();
        m.set_level(1, 1);
        // CreateTopLevelEnvironment r5; StoreToEnvironment r1, 3, r5
        let created = m.claim_created_env(5, None);
        m.keep_in_slot(5, 1, 3);
        // LoadFromEnvironment r7, r1, 3
        m.set_source_slot(7, 1, 3);
        assert_eq!(m.env_level_of(7), created);
        assert_eq!(m.env_level_of(5), created);
        assert_eq!(m.nested_envs().next().and_then(|e| e.kept_in), Some((1, 3)));
        // Another slot holds another environment.
        m.set_source_slot(8, 1, 4);
        assert_ne!(m.env_level_of(8), created);
    }

    #[test]
    fn a_register_reused_for_a_value_is_not_kept_as_an_environment() {
        let mut m = EnvRegMap::new();
        m.claim_created_env(5, Some(0));
        m.overwrite(5);
        m.keep_in_slot(5, 0, 2);
        assert_eq!(m.nested_envs().next().and_then(|e| e.kept_in), None);
    }

    // Reaching an environment through the parent chain is not reaching one out of
    // a slot: the provenance must not survive.
    #[test]
    fn walking_the_parent_chain_clears_slot_provenance() {
        let mut m = EnvRegMap::new();
        m.set_source_slot(4, 0, 2);
        assert!(m.env_level_of(4) >= NESTED_ENV_LEVEL_BASE);
        m.set_level(4, 1);
        assert_eq!(m.env_level_of(4), 1);
    }

    #[test]
    fn climbing_starts_from_the_base_environment() {
        let mut m = EnvRegMap::new();
        // GetParentEnvironment r2, 0; GetEnvironment r1, r2, 1
        m.set_level(2, 1);
        m.climb(1, 2, 1);
        assert_eq!(m.level_of(1), 2);
        // Out of a block scope created in this function's own environment.
        m.claim_function_env(0);
        m.claim_env_in(3, 0);
        m.climb(4, 3, 1);
        assert_eq!(m.level_of(4), 0);
        m.climb(4, 3, 2);
        assert_eq!(m.level_of(4), 1);
    }

    #[test]
    fn copy_propagates_level() {
        let mut m = EnvRegMap::new();
        m.set_level(3, 1);
        m.copy_reg(5, 3);
        assert_eq!(m.level_of(5), 1);
        m.copy_reg(5, 7); // src unknown → clear
        assert_eq!(m.level_of(5), 0);
        assert!(!m.reg_level.contains_key(&5));

        // A Mov of a created environment carries that fact to the destination.
        let created = m.claim_created_env(3, Some(0));
        m.copy_reg(9, 3);
        m.keep_in_slot(9, 0, 1);
        m.set_source_slot(6, 0, 1);
        assert_eq!(m.env_level_of(6), created);
    }
}
