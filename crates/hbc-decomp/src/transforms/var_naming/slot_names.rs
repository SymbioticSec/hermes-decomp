// One name per environment slot.
//
// A slot is written and read by several functions, and each of their bodies is
// named on its own. The program only means the same thing if they all use one name
// for the slot, and if that name reaches the slot from each of them: no other
// slot, local or global of that name in between. `SlotNames` knows which slot every
// name of every body stands for. Closure variables are turned into names through
// it, and every later pass that has a better name for a slot renames through it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rayon::prelude::*;

use super::closure_usage::is_closure_name;
use super::suggestions::sanitize_name;
use crate::analysis::metro::FactoryRoles;
use crate::analysis::naming::rename_variables_in_stmts;
use crate::analysis::{ClosureContext, ClosureSlotValue};
use crate::ir::{
    is_undefined_expr, AssignTarget, Binding, Expression, MutVisitor, Statement, Value, Visitor,
};

/// (scope id, slot number)
pub type Slot = (u32, u32);

// How far up the nesting a name is followed.
const MAX_NESTING: usize = 256;

/// What a binding is first given.
#[derive(Debug, Clone, PartialEq)]
pub enum Stored {
    Undefined,
    Name(String),
    Parameter(u32),
    Other,
}

impl Stored {
    fn of(value: &Expression) -> Self {
        match value {
            Expression::Value(Value::Binding(Binding::Variable(name))) => {
                Stored::Name(name.clone())
            }
            Expression::Value(Value::Parameter(index)) => Stored::Parameter(*index),
            _ if is_undefined_expr(value) => Stored::Undefined,
            _ => Stored::Other,
        }
    }
}

// The names one body uses.
#[derive(Default)]
struct Scan {
    // Binding -> (number of writes, first value). An `undefined` that comes before
    // any other value is a declaration and does not count.
    stores: HashMap<Binding, (u32, Stored)>,
    mentions: HashSet<String>,
    vars: BTreeSet<(u32, u32)>,
    // Names a rename does not reach: classes and JSX tags.
    fixed: HashSet<String>,
    creates: HashSet<u32>,
    // The value the next assignment target receives.
    pending: Option<Stored>,
}

impl Scan {
    fn of(stmts: &[Statement]) -> Self {
        let mut scan = Scan::default();
        for stmt in stmts {
            scan.visit_statement(stmt);
        }
        scan
    }

    fn mention(&mut self, binding: &Binding) {
        match binding {
            Binding::Variable(name) => {
                self.mentions.insert(name.clone());
            }
            Binding::ClosureVar { level, slot } => {
                self.vars.insert((*level, *slot));
            }
            Binding::Register(_) => {}
        }
    }

    fn store(&mut self, binding: Binding, value: Stored) {
        let entry = self.stores.entry(binding).or_insert((0, Stored::Undefined));
        if entry.0 == 0 {
            if value == Stored::Undefined {
                return;
            }
            entry.1 = value;
        }
        entry.0 += 1;
    }

    fn writes(&self, name: &str) -> Option<u32> {
        self.stores
            .get(&Binding::Variable(name.to_string()))
            .map(|(count, _)| *count)
    }
}

impl<'a> Visitor<'a> for Scan {
    fn visit_statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Assign { value, .. } => self.pending = Some(Stored::of(value)),
            Statement::Let { name, value, .. } => {
                self.store(Binding::Variable(name.clone()), Stored::of(value));
            }
            Statement::ForIn { variable, .. } | Statement::ForOf { variable, .. } => {
                self.store(Binding::Variable(variable.clone()), Stored::Other);
            }
            Statement::TryCatch {
                catch_param: Some(name),
                ..
            } => self.store(Binding::Variable(name.clone()), Stored::Other),
            Statement::Class {
                name,
                constructor,
                methods,
                ..
            } => {
                self.store(Binding::Variable(name.clone()), Stored::Other);
                self.fixed.insert(name.clone());
                if let Some(constructor) = constructor {
                    self.visit_statement(constructor);
                }
                for method in methods {
                    self.visit_expression(&method.value);
                }
            }
            _ => {}
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &'a Expression) {
        match expr {
            Expression::Value(Value::Binding(binding)) => self.mention(binding),
            Expression::Assignment { value, .. } => self.pending = Some(Stored::of(value)),
            Expression::Function { id, .. } => {
                self.creates.insert(id.0);
            }
            Expression::JSXElement { tag, .. } => {
                let root = tag.split('.').next().unwrap_or(tag);
                self.mentions.insert(root.to_string());
                self.fixed.insert(root.to_string());
            }
            _ => {}
        }
        self.walk_expression(expr);
    }

    fn visit_assign_target(&mut self, target: &'a AssignTarget) {
        // Anything but a plain target takes the value apart.
        let value = self.pending.take().unwrap_or(Stored::Other);
        if let AssignTarget::Binding(binding) = target {
            self.mention(binding);
            self.store(binding.clone(), value);
        }
        self.walk_assign_target(target);
    }

    fn visit_binding_def(&mut self, name: &'a str) {
        self.mentions.insert(name.to_string());
    }
}

#[derive(Default)]
struct SlotUse {
    // The functions whose source text uses the slot.
    users: BTreeSet<u32>,
    // Every (function, name) the slot is recorded under.
    names: BTreeSet<(u32, String)>,
    stores: u32,
    stored: Option<(u32, Stored)>,
}

pub struct SlotNames {
    scans: BTreeMap<u32, Scan>,
    by_name: BTreeMap<u32, BTreeMap<String, Slot>>,
    slots: BTreeMap<Slot, SlotUse>,
    // function -> name -> the slots that name has to reach from there
    visible: BTreeMap<u32, HashMap<String, Vec<Slot>>>,
    // function whose body was moved -> function that now holds it
    homes: BTreeMap<u32, u32>,
    // The slots that took the name of a global or a parameter they are a copy of.
    unbound_copies: BTreeSet<Slot>,
}

impl SlotNames {
    pub fn build(all_ir: &BTreeMap<u32, Vec<Statement>>, ctx: &ClosureContext) -> Self {
        // Bodies that were never named here carry their slots in the names.
        Self::build_from(all_ir, ctx, ctx.baked_captures.is_empty())
    }

    fn build_from(
        all_ir: &BTreeMap<u32, Vec<Statement>>,
        ctx: &ClosureContext,
        read_names: bool,
    ) -> Self {
        let scans: BTreeMap<u32, Scan> = all_ir
            .par_iter()
            .map(|(&func, stmts)| (func, Scan::of(stmts)))
            .collect();
        let homes = moved_bodies(all_ir, &scans, ctx);
        let mut table = SlotNames {
            scans,
            by_name: BTreeMap::new(),
            slots: BTreeMap::new(),
            visible: BTreeMap::new(),
            homes,
            unbound_copies: BTreeSet::new(),
        };
        if read_names {
            let funcs: Vec<u32> = all_ir.keys().copied().collect();
            for func in funcs {
                for (name, slot) in table.slots_from_names(func, ctx) {
                    table.add_name(func, name, slot);
                }
            }
        }
        for (&func, names) in &ctx.baked_captures {
            let moved = table.homes.contains_key(&func);
            for (name, &(level, slot)) in names {
                let Some(scope) = ctx.slot_owner(func, level) else {
                    continue;
                };
                // A name that is gone from a body constrains nothing there.
                let live = table
                    .scans
                    .get(&func)
                    .is_some_and(|scan| scan.mentions.contains(name));
                if live || moved || ctx.scope_function(scope) == func {
                    table.add_name(func, name.clone(), (scope, slot));
                }
            }
        }
        // The body a function took over still uses the names of its origin.
        let moved: Vec<(u32, u32)> = table.homes.iter().map(|(&f, &h)| (f, h)).collect();
        for (func, home) in moved {
            let Some(names) = table.by_name.get(&func).cloned() else {
                continue;
            };
            for (name, slot) in names {
                let mentioned = table
                    .scans
                    .get(&home)
                    .is_some_and(|scan| scan.mentions.contains(&name));
                if mentioned && table.slot(home, &name).is_none() {
                    table.add_name(home, name, slot);
                }
            }
        }
        table.count_stores();
        table.make_visible(ctx);
        table
    }

    /// The slot `name` stands for in the body of `func`.
    pub fn slot(&self, func: u32, name: &str) -> Option<Slot> {
        self.by_name.get(&func)?.get(name).copied()
    }

    /// The function that fills `slot` first, and with what, when it is written
    /// under a name of this table.
    pub fn stored(&self, slot: Slot) -> Option<&(u32, Stored)> {
        self.slots.get(&slot)?.stored.as_ref()
    }

    /// Every slot whose names are all placeholders.
    pub fn unnamed(&self) -> impl Iterator<Item = Slot> + '_ {
        self.slots
            .iter()
            .filter(|(_, usage)| usage.names.iter().all(|(_, name)| is_closure_name(name)))
            .map(|(&slot, _)| slot)
    }

    fn home(&self, func: u32) -> u32 {
        self.homes.get(&func).copied().unwrap_or(func)
    }

    fn owner(&self, slot: Slot, ctx: &ClosureContext) -> u32 {
        self.home(ctx.scope_function(slot.0))
    }

    fn add_name(&mut self, func: u32, name: String, slot: Slot) {
        let user = self.home(func);
        let usage = self.slots.entry(slot).or_default();
        usage.users.insert(user);
        usage.names.insert((func, name.clone()));
        self.by_name.entry(func).or_default().insert(name, slot);
    }

    fn count_stores(&mut self) {
        for (func, names) in &self.by_name {
            if self.homes.contains_key(func) {
                continue;
            }
            let Some(scan) = self.scans.get(func) else {
                continue;
            };
            for (name, slot) in names {
                if let (Some(found), Some(usage)) = (
                    scan.stores.get(&Binding::Variable(name.clone())),
                    self.slots.get_mut(slot),
                ) {
                    usage.add_stores(*func, found);
                }
            }
        }
    }

    // The functions a name for `slot` has to pass through: its users, whatever is
    // nested between them and the owner, and the owner.
    fn region(&self, slot: Slot, ctx: &ClosureContext) -> BTreeSet<u32> {
        let owner = self.owner(slot, ctx);
        let mut region = BTreeSet::from([owner]);
        if let Some(usage) = self.slots.get(&slot) {
            for &user in &usage.users {
                region.extend(self.path(user, owner, ctx));
            }
        }
        region
    }

    fn path(&self, user: u32, owner: u32, ctx: &ClosureContext) -> Vec<u32> {
        let mut path = Vec::new();
        let mut current = user;
        for _ in 0..MAX_NESTING {
            path.push(current);
            if current == owner {
                break;
            }
            match ctx.parent_function.get(&current) {
                Some(&parent) => current = self.home(ctx.scope_function(parent)),
                None => break,
            }
        }
        path
    }

    fn make_visible(&mut self, ctx: &ClosureContext) {
        let mut visible: BTreeMap<u32, HashMap<String, Vec<Slot>>> = BTreeMap::new();
        for (&slot, usage) in &self.slots {
            let owner = self.owner(slot, ctx);
            for (func, name) in &usage.names {
                for step in self.path(self.home(*func), owner, ctx) {
                    let slots = visible
                        .entry(step)
                        .or_default()
                        .entry(name.clone())
                        .or_default();
                    if !slots.contains(&slot) {
                        slots.push(slot);
                    }
                }
            }
        }
        self.visible = visible;
    }

    // Whether every function in `region` reaches `slot` under `name`.
    fn is_free(
        &self,
        slot: Slot,
        name: &str,
        region: &BTreeSet<u32>,
        ctx: &ClosureContext,
    ) -> bool {
        if matches!(
            name,
            "undefined" | "arguments" | "eval" | "NaN" | "Infinity"
        ) {
            return false;
        }
        let owner = self.owner(slot, ctx);
        region.iter().all(|&func| {
            let taken = self
                .visible
                .get(&func)
                .and_then(|names| names.get(name))
                .is_some_and(|slots| slots.iter().any(|&other| other != slot));
            // A function expression binds its own name inside itself.
            let own_name = func != owner
                && ctx.function_names.get(&func).is_some_and(|n| n == name)
                && !self.holds_function(slot, func, ctx);
            let mentioned = self
                .scans
                .get(&func)
                .is_some_and(|scan| scan.mentions.contains(name))
                && self.slot(func, name) != Some(slot);
            !taken && !own_name && (!mentioned || self.is_copy_of(slot, name, func, ctx))
        })
    }

    fn holds_function(&self, slot: Slot, func: u32, ctx: &ClosureContext) -> bool {
        matches!(
            ctx.function_closures
                .get(&slot.0)
                .and_then(|info| info.slots.get(&slot.1)),
            Some(ClosureSlotValue::Function { id, .. }) if *id == func
        )
    }

    // Whether `slot` only ever holds a copy of what `name` is in `func`: a local of
    // the owner that never changes, or a global. The two can then share the name.
    fn is_copy_of(&self, slot: Slot, name: &str, func: u32, ctx: &ClosureContext) -> bool {
        let owner = self.owner(slot, ctx);
        let Some(usage) = self.slots.get(&slot) else {
            return false;
        };
        let is_copy = usage.stores == 1
            && matches!(&usage.stored, Some((f, Stored::Name(n))) if *f == owner && n == name);
        let writes = |func: u32| self.scans.get(&func).and_then(|scan| scan.writes(name));
        is_copy
            && if func == owner {
                writes(owner).unwrap_or(0) <= 1
            } else {
                writes(owner).is_none() && writes(func).is_none()
            }
    }

    // Remember a name the owner reads but does not bind itself: it must not declare
    // it either, that would hide the global or repeat the parameter.
    fn note_unbound_copy(&mut self, slot: Slot, name: &str, ctx: &ClosureContext) {
        let owner = self.owner(slot, ctx);
        let is_bound = self
            .scans
            .get(&owner)
            .is_some_and(|scan| scan.writes(name).is_some());
        if !is_bound && self.is_copy_of(slot, name, owner, ctx) {
            self.unbound_copies.insert(slot);
        }
    }

    // `wanted`, or the first numbered variant of it that reaches `slot` everywhere.
    fn pick(&self, slot: Slot, wanted: &str, ctx: &ClosureContext) -> String {
        let region = self.region(slot, ctx);
        let owner = self.owner(slot, ctx);
        // When a slot is a read-only copy of a global or parameter (e.g. `Promise`),
        // keep the exact name instead of prefixing `_` via `sanitize_name`, because
        // the owner will not re-declare it.
        let base = if !wanted.is_empty()
            && self.is_copy_of(slot, wanted, owner, ctx)
            && wanted
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            && !wanted.starts_with(|c: char| c.is_ascii_digit())
        {
            wanted.to_string()
        } else {
            sanitize_name(wanted)
        };
        // `closure_32` would read as slot 32.
        let separator = if base.ends_with(|c: char| c.is_ascii_digit()) {
            "v"
        } else {
            ""
        };
        let mut candidate = base.clone();
        let mut n = 2u32;
        while !self.is_free(slot, &candidate, &region, ctx) {
            candidate = format!("{base}{separator}{n}");
            n += 1;
        }
        candidate
    }

    /// Give each slot the wanted name, or a variant of it that is free, in every
    /// function that uses it. Returns how many names changed.
    pub fn rename(
        &mut self,
        wanted: &BTreeMap<Slot, String>,
        all_ir: &mut BTreeMap<u32, Vec<Statement>>,
        ctx: &mut ClosureContext,
    ) -> usize {
        let mut renames: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
        for (&slot, name) in wanted {
            let Some(usage) = self.slots.get(&slot) else {
                continue;
            };
            // The name also stands for a class, or for what the slot is a copy of.
            let shared = usage.names.iter().any(|(func, old)| {
                self.scans
                    .get(func)
                    .is_some_and(|scan| scan.fixed.contains(old))
                    || matches!(&usage.stored, Some((_, Stored::Name(n))) if n == old)
            });
            if shared {
                continue;
            }
            let new = self.pick(slot, name, ctx);
            let old_names: Vec<(u32, String)> = self.slots[&slot].names.iter().cloned().collect();
            for (func, old) in &old_names {
                if *old != new {
                    self.replace_name(*func, old, &new, slot);
                    renames
                        .entry(*func)
                        .or_default()
                        .insert(old.clone(), new.clone());
                }
            }
            for step in self.region(slot, ctx) {
                let names = self.visible.entry(step).or_default();
                for (_, old) in &old_names {
                    if let Some(slots) = names.get_mut(old) {
                        slots.retain(|&other| other != slot);
                    }
                }
                names.entry(new.clone()).or_default().push(slot);
            }
            self.note_unbound_copy(slot, &new, ctx);
            publish(ctx, slot, &new);
        }

        ctx.unbound_copies.append(&mut self.unbound_copies);
        let mut count = 0;
        for (func, names) in &renames {
            if let Some(stmts) = all_ir.get_mut(func) {
                rename_variables_in_stmts(stmts, names);
                count += names.len();
            }
            if let Some(records) = ctx.baked_captures.get_mut(func) {
                let origins: Vec<(String, (u32, u32))> = names
                    .iter()
                    .filter_map(|(old, new)| Some((new.clone(), records.remove(old)?)))
                    .collect();
                records.extend(origins);
            }
        }
        count
    }

    fn replace_name(&mut self, func: u32, old: &str, new: &str, slot: Slot) {
        if let Some(names) = self.by_name.get_mut(&func) {
            names.remove(old);
            names.insert(new.to_string(), slot);
        }
        if let Some(scan) = self.scans.get_mut(&func) {
            if scan.mentions.remove(old) {
                scan.mentions.insert(new.to_string());
            }
        }
        if let Some(usage) = self.slots.get_mut(&slot) {
            usage.names.remove(&(func, old.to_string()));
            usage.names.insert((func, new.to_string()));
        }
    }

    // A name for every closure variable of the bodies: function -> variable -> name.
    fn name_closure_vars(
        &mut self,
        ctx: &ClosureContext,
    ) -> BTreeMap<u32, BTreeMap<(u32, u32), String>> {
        let mut out: BTreeMap<u32, BTreeMap<(u32, u32), String>> = BTreeMap::new();
        let mut readers: BTreeMap<Slot, Vec<(u32, u32)>> = BTreeMap::new();
        for (&func, scan) in &self.scans {
            for &(level, slot) in &scan.vars {
                match ctx.slot_owner(func, level) {
                    Some(scope) => readers
                        .entry((scope, slot))
                        .or_default()
                        .push((func, level)),
                    None => {
                        out.entry(func)
                            .or_default()
                            .insert((level, slot), Value::closure_var_name(level, slot));
                    }
                }
            }
        }
        for (&slot, uses) in &readers {
            for &(func, level) in uses {
                let user = self.home(func);
                let usage = self.slots.entry(slot).or_default();
                usage.users.insert(user);
                let var = Binding::ClosureVar {
                    level,
                    slot: slot.1,
                };
                if let Some(found) = self.scans.get(&func).and_then(|s| s.stores.get(&var)) {
                    usage.add_stores(func, found);
                }
            }
        }
        for (&slot, uses) in &readers {
            // Already named, in this body or in another.
            let known = self.slots[&slot]
                .names
                .iter()
                .map(|(_, name)| name)
                .find(|name| !is_closure_name(name))
                .cloned();
            let value_name = ctx
                .function_closures
                .get(&slot.0)
                .map(|info| info.get_slot_name(slot.1))
                .filter(|name| !name.starts_with("closure_"));
            let name = known
                .or(value_name)
                .map(|wanted| self.pick(slot, &wanted, ctx));
            if let Some(name) = &name {
                self.note_unbound_copy(slot, name, ctx);
            }
            for &(func, level) in uses {
                // Without a name, say where the slot is. The passes that name it
                // later read the position back from this form.
                let name = name
                    .clone()
                    .unwrap_or_else(|| Value::closure_var_name(level, slot.1));
                out.entry(func)
                    .or_default()
                    .insert((level, slot.1), name.clone());
                self.add_name(func, name.clone(), slot);
                let owner = self.owner(slot, ctx);
                for step in self.path(self.home(func), owner, ctx) {
                    self.visible
                        .entry(step)
                        .or_default()
                        .entry(name.clone())
                        .or_default()
                        .push(slot);
                }
            }
        }
        out
    }

    // What the names of a body say about slots, for bodies that were named without
    // leaving a record: `closure_1_5` by position, `closure_5` as an own slot where
    // it is written and as one of the enclosing scope otherwise, and any other name
    // when exactly one slot in reach is called that.
    fn slots_from_names(&self, func: u32, ctx: &ClosureContext) -> Vec<(String, Slot)> {
        let Some(scan) = self.scans.get(&func) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for name in &scan.mentions {
            let slot = match parse_position(name) {
                Some((Some(level), slot)) => ctx.slot_owner(func, level).map(|s| (s, slot)),
                Some((None, slot)) => {
                    let level = u32::from(scan.writes(name).is_none());
                    ctx.slot_owner(func, level).map(|s| (s, slot))
                }
                None => slot_called(func, name, ctx),
            };
            if let Some(slot) = slot {
                found.push((name.clone(), slot));
            }
        }
        found.sort();
        found
    }
}

impl SlotUse {
    fn add_stores(&mut self, func: u32, (count, value): &(u32, Stored)) {
        if *count > 0 && self.stored.is_none() {
            self.stored = Some((func, value.clone()));
        }
        self.stores += count;
    }
}

// `closure_1_5` → (Some(1), 5); `closure_5` and `c5` → (None, 5).
fn parse_position(name: &str) -> Option<(Option<u32>, u32)> {
    if !is_closure_name(name) {
        return None;
    }
    let position = name.strip_prefix("closure_").or(name.strip_prefix('c'))?;
    match position.split_once('_') {
        Some((level, slot)) => Some((Some(level.parse().ok()?), slot.parse().ok()?)),
        None => Some((None, position.parse().ok()?)),
    }
}

fn slot_called(func: u32, name: &str, ctx: &ClosureContext) -> Option<Slot> {
    for level in 0..8 {
        let scope = ctx.slot_owner(func, level)?;
        let Some(info) = ctx.function_closures.get(&scope) else {
            continue;
        };
        let mut slots = info.slots.iter().filter_map(|(&slot, value)| match value {
            ClosureSlotValue::Variable(v) if v == name => Some(slot),
            _ => None,
        });
        if let (Some(slot), None) = (slots.next(), slots.next()) {
            return Some((scope, slot));
        }
    }
    None
}

// The functions whose body now stands in another one: a generator or async wrapper
// takes over the body of the function it only creates and returns. The wrapper no
// longer creates that function then.
fn moved_bodies(
    all_ir: &BTreeMap<u32, Vec<Statement>>,
    scans: &BTreeMap<u32, Scan>,
    ctx: &ClosureContext,
) -> BTreeMap<u32, u32> {
    let parent = |func: u32| -> Option<u32> {
        let parent = ctx.scope_function(*ctx.parent_function.get(&func)?);
        ((ctx.is_generator(func) || ctx.is_async(func)) && parent != func).then_some(parent)
    };
    let creates = |parent: u32, func: u32| {
        scans
            .get(&parent)
            .is_none_or(|scan| scan.creates.contains(&func))
    };
    let mut homes = BTreeMap::new();
    for &func in ctx.generator_functions.iter().chain(&ctx.async_functions) {
        // Through wrappers that do nothing but return the next function, up to
        // the one that dropped its child.
        let mut current = func;
        for _ in 0..8 {
            let Some(up) = parent(current) else {
                break;
            };
            if !creates(up, current) {
                homes.insert(func, up);
                current = up;
                continue;
            }
            if homes.contains_key(&func) || all_ir.get(&up).is_none_or(|body| body.len() != 1) {
                break;
            }
            current = up;
        }
    }
    homes
}

// Let the closure context call the slot what the bodies call it.
fn publish(ctx: &mut ClosureContext, slot: Slot, new: &str) {
    if is_closure_name(new) {
        return;
    }
    let value = ctx
        .function_closures
        .entry(slot.0)
        .or_default()
        .slots
        .entry(slot.1)
        .or_insert(ClosureSlotValue::Unknown);
    match value {
        ClosureSlotValue::Function { name, .. } => *name = Some(new.to_string()),
        other => *other = ClosureSlotValue::Variable(new.to_string()),
    }
}

struct Replace<'a>(&'a BTreeMap<(u32, u32), String>);

impl Replace<'_> {
    fn replace(&self, binding: &mut Binding) {
        if let Binding::ClosureVar { level, slot } = binding {
            if let Some(name) = self.0.get(&(*level, *slot)) {
                *binding = Binding::Variable(name.clone());
            }
        }
    }
}

impl MutVisitor for Replace<'_> {
    fn visit_statement(&mut self, stmt: &mut Statement) {
        if let Statement::Class {
            constructor,
            methods,
            ..
        } = stmt
        {
            if let Some(constructor) = constructor {
                self.visit_statement(constructor);
            }
            for method in methods {
                self.visit_expression(&mut method.value);
            }
        }
        self.walk_statement(stmt);
    }

    fn visit_expression(&mut self, expr: &mut Expression) {
        if let Expression::Value(Value::Binding(binding)) = expr {
            self.replace(binding);
        }
        self.walk_expression(expr);
    }

    fn visit_assign_target(&mut self, target: &mut AssignTarget) {
        if let AssignTarget::Binding(binding) = target {
            self.replace(binding);
        }
        self.walk_assign_target(target);
    }
}

/// Turn every closure variable into a name, and record which slot it stands for.
pub fn name_closure_vars(all_ir: &mut BTreeMap<u32, Vec<Statement>>, ctx: &mut ClosureContext) {
    let mut table = SlotNames::build_from(all_ir, ctx, false);
    let names = table.name_closure_vars(ctx);
    ctx.unbound_copies.append(&mut table.unbound_copies);
    for (func, names) in names {
        if let Some(stmts) = all_ir.get_mut(&func) {
            Replace(&names).visit_statement_list(stmts);
        }
        ctx.baked_captures
            .entry(func)
            .or_default()
            .extend(names.into_iter().map(|(var, name)| (name, var)));
    }
}

/// The same for the body of one function on its own.
pub fn name_closure_vars_of(
    func: u32,
    stmts: Vec<Statement>,
    ctx: &ClosureContext,
) -> Vec<Statement> {
    let mut bodies = BTreeMap::from([(func, stmts)]);
    let mut names = SlotNames::build_from(&bodies, ctx, false).name_closure_vars(ctx);
    let mut stmts = bodies.remove(&func).unwrap_or_default();
    if let Some(names) = names.remove(&func) {
        Replace(&names).visit_statement_list(&mut stmts);
    }
    stmts
}

/// Settle on one name for every slot that still goes by several, or by a position
/// that only means something inside one function. The owner of each slot gets a
/// record of it even when only its closures use it: it has to declare it.
pub fn unify_slot_names(
    all_ir: &mut BTreeMap<u32, Vec<Statement>>,
    ctx: &mut ClosureContext,
) -> usize {
    let mut table = SlotNames::build(all_ir, ctx);
    let mut wanted = BTreeMap::new();
    for (&slot, usage) in &table.slots {
        let distinct: BTreeSet<&str> = usage.names.iter().map(|(_, n)| n.as_str()).collect();
        let positional = |name: &str| matches!(parse_position(name), Some((Some(_), _)));
        if distinct.len() == 1 && !distinct.iter().any(|name| positional(name)) {
            continue;
        }
        let owner = ctx.scope_function(slot.0);
        let named = usage
            .names
            .iter()
            .filter(|(_, name)| !is_closure_name(name))
            .min_by_key(|(func, _)| *func != owner);
        let name = named.map_or_else(|| format!("closure_{}", slot.1), |(_, n)| n.clone());
        wanted.insert(slot, name);
    }
    let count = table.rename(&wanted, all_ir, ctx);
    for (&(scope, slot), usage) in &table.slots {
        if let Some((_, name)) = usage.names.iter().next() {
            let level = ctx.block_level.get(&scope).copied().unwrap_or(0);
            let owner = ctx.scope_function(scope);
            ctx.baked_captures
                .entry(owner)
                .or_default()
                .entry(name.clone())
                .or_insert((level, slot));
        }
    }
    count
}

/// Rename the parameters that hide a slot their function, or one nested in it,
/// uses under the same name. A slot that is only a copy of the parameter shares it.
pub fn separate_param_names(
    all_ir: &mut BTreeMap<u32, Vec<Statement>>,
    ctx: &ClosureContext,
    param_names: &mut BTreeMap<u32, Vec<Option<String>>>,
) -> usize {
    let table = SlotNames::build(all_ir, ctx);
    let mut count = 0;
    for (&func, names) in param_names.iter_mut() {
        let Some(visible) = table.visible.get(&func) else {
            continue;
        };
        for index in 0..names.len() {
            let Some(name) = names[index].clone() else {
                continue;
            };
            // The parameters of a module factory keep the names of their roles.
            if is_factory_role(&name) {
                continue;
            }
            let hides = visible.get(&name).is_some_and(|slots| {
                slots.iter().any(|&slot| {
                    let usage = &table.slots[&slot];
                    // Without any store left, what filled the slot was the
                    // parameter itself (`login = login`).
                    let is_copy = table.owner(slot, ctx) == func
                        && (usage.stores == 0
                            || usage.stores == 1
                                && usage.stored.as_ref().is_some_and(|(f, value)| {
                                    *f == func
                                        && (*value == Stored::Parameter(index as u32)
                                            || *value == Stored::Name(name.clone()))
                                }));
                    !is_copy
                })
            });
            if !hides {
                continue;
            }
            let scan = table.scans.get(&func);
            let new = (2u32..)
                .map(|n| format!("{name}{n}"))
                .find(|candidate| {
                    !visible.contains_key(candidate)
                        && scan.is_none_or(|scan| !scan.mentions.contains(candidate))
                        && !names.iter().flatten().any(|other| other == candidate)
                })
                .unwrap_or_else(|| format!("arg{index}"));
            // Where the parameter was already written under its name.
            if table.slot(func, &name).is_none() {
                if let Some(stmts) = all_ir.get_mut(&func) {
                    rename_variables_in_stmts(
                        stmts,
                        &BTreeMap::from([(name.clone(), new.clone())]),
                    );
                }
            }
            names[index] = Some(new);
            count += 1;
        }
    }
    count
}

pub(super) fn is_factory_role(name: &str) -> bool {
    matches!(
        name,
        "require"
            | "dependencyMap"
            | "exports"
            | "module"
            | "global"
            | "importDefault"
            | "importAll"
            | "args"
    )
}

/// The names each function uses for slots that another function owns.
pub fn captured_slot_names(
    all_ir: &BTreeMap<u32, Vec<Statement>>,
    ctx: &ClosureContext,
) -> BTreeMap<u32, HashSet<String>> {
    let table = SlotNames::build(all_ir, ctx);
    table
        .by_name
        .iter()
        .map(|(&func, names)| {
            let outer = names
                .iter()
                .filter(|(_, &slot)| table.owner(slot, ctx) != table.home(func))
                .map(|(name, _)| name.clone())
                .collect();
            (func, outer)
        })
        .collect()
}

/// The names of the slots `func` owns and has to declare at its top: they belong to
/// the whole function, or nothing in it gives them a value. `captured` holds the
/// names its nested functions use.
pub fn own_slot_names(
    func: u32,
    stmts: &[Statement],
    captured: &HashSet<String>,
    ctx: &ClosureContext,
) -> HashSet<String> {
    let Some(records) = ctx.baked_captures.get(&func) else {
        return HashSet::new();
    };
    let scan = Scan::of(stmts);
    records
        .iter()
        .filter(|(name, &(level, slot))| {
            let owned = ctx.slot_owner(func, level).is_some_and(|scope| {
                ctx.scope_function(scope) == func && !ctx.unbound_copies.contains(&(scope, slot))
            });
            let used = scan.mentions.contains(*name) || captured.contains(*name);
            owned && used && (level == 0 || scan.writes(name).is_none())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// The parameter of the owner that `slot` is filled with.
pub fn param_stored_in(
    table: &SlotNames,
    slot: Slot,
    ctx: &ClosureContext,
    param_names: &BTreeMap<u32, Vec<Option<String>>>,
) -> Option<u32> {
    let owner = ctx.scope_function(slot.0);
    let by_name = |name: &str| {
        FactoryRoles::extract_param_index(name).or_else(|| {
            let names = param_names.get(&owner)?;
            let index = names.iter().position(|n| n.as_deref() == Some(name))?;
            Some(index as u32)
        })
    };
    let recorded = match ctx
        .function_closures
        .get(&slot.0)
        .and_then(|info| info.slots.get(&slot.1))
    {
        Some(ClosureSlotValue::Variable(name)) => by_name(name),
        _ => None,
    };
    recorded.or_else(|| match table.stored(slot)? {
        (func, Stored::Parameter(index)) if *func == owner => Some(*index),
        (func, Stored::Name(name)) if *func == owner => by_name(name),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::closure::context::FunctionEnvironments;
    use crate::ir::{Constant, FunctionId};

    fn slot_var(level: u32, slot: u32) -> Binding {
        Binding::ClosureVar { level, slot }
    }

    fn read(binding: Binding) -> Expression {
        Expression::Value(Value::Binding(binding))
    }

    fn var(name: &str) -> Expression {
        read(Binding::Variable(name.into()))
    }

    fn assign(target: Binding, value: Expression) -> Statement {
        Statement::Assign {
            target: AssignTarget::Binding(target),
            value,
        }
    }

    fn function(id: u32) -> Expression {
        Expression::Function {
            id: FunctionId(id),
            name: None,
            is_arrow: false,
            is_async: false,
            is_generator: false,
        }
    }

    fn param(index: u32) -> Expression {
        Expression::Value(Value::Parameter(index))
    }

    fn add(left: Expression, right: Expression) -> Expression {
        Expression::Binary {
            op: crate::ir::BinaryOp::Add,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    // `closures`: (creator, child, level of the environment)
    fn program(
        bodies: Vec<(u32, Vec<Statement>)>,
        closures: &[(u32, u32, u32)],
    ) -> (BTreeMap<u32, Vec<Statement>>, ClosureContext) {
        let all_ir: BTreeMap<u32, Vec<Statement>> = bodies.into_iter().collect();
        let records: Vec<FunctionEnvironments> = all_ir
            .keys()
            .map(|&function| FunctionEnvironments {
                function,
                closures: closures
                    .iter()
                    .filter(|(creator, ..)| *creator == function)
                    .map(|&(_, child, level)| (child, level))
                    .collect(),
                nested: vec![],
            })
            .collect();
        let mut ctx = ClosureContext::new();
        ctx.register_environments(&records);
        ctx.reanalyze_all(&all_ir);
        (all_ir, ctx)
    }

    fn text(stmts: &[Statement]) -> String {
        stmts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_placeholder_says_where_its_slot_is() {
        assert_eq!(parse_position("closure_1_0"), Some((Some(1), 0)));
        assert_eq!(parse_position("closure_0"), Some((None, 0)));
        assert_eq!(parse_position("closure_1_6"), Some((Some(1), 6)));
        assert_eq!(parse_position("c3"), Some((None, 3)));
        assert_eq!(parse_position("closure_3v2"), None);
        assert_eq!(parse_position("login"), None);
    }

    // function a(p) { return function (q) { return function (r) { return p + q; } } }
    // Both parameters sit in slot 0 of their function.
    #[test]
    fn equal_slot_numbers_of_nested_functions_keep_apart() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 0), param(0)),
                        Statement::Return(Some(function(2))),
                    ],
                ),
                (
                    2,
                    vec![
                        assign(slot_var(0, 0), param(0)),
                        Statement::Return(Some(function(3))),
                    ],
                ),
                (
                    3,
                    vec![Statement::Return(Some(add(
                        read(slot_var(2, 0)),
                        read(slot_var(1, 0)),
                    )))],
                ),
            ],
            &[(1, 2, 0), (2, 3, 0)],
        );
        name_closure_vars(&mut all_ir, &mut ctx);
        unify_slot_names(&mut all_ir, &mut ctx);
        let table = SlotNames::build(&all_ir, &ctx);
        let name_in = |func: u32, slot: Slot| {
            table.by_name[&func]
                .iter()
                .find(|(_, &s)| s == slot)
                .map(|(name, _)| name.clone())
                .unwrap()
        };
        assert_eq!(name_in(1, (1, 0)), name_in(3, (1, 0)));
        assert_eq!(name_in(2, (2, 0)), name_in(3, (2, 0)));
        assert_ne!(name_in(3, (1, 0)), name_in(3, (2, 0)));
    }

    // function mk() { var c = 0; return function (v) { c = v; }; }, where the local
    // `v` of the setter must not swallow the write.
    #[test]
    fn a_capture_never_takes_the_name_of_a_local_it_is_set_from() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 0), Expression::constant(Constant::Null)),
                        Statement::Return(Some(function(2))),
                    ],
                ),
                (
                    2,
                    vec![
                        assign(Binding::Variable("value".into()), param(0)),
                        assign(slot_var(1, 0), var("value")),
                    ],
                ),
            ],
            &[(1, 2, 0)],
        );
        ctx.update_slot_variable(1, 0, "value".into());
        name_closure_vars(&mut all_ir, &mut ctx);
        assert!(text(&all_ir[&2]).contains("value2 = value"));
        assert!(text(&all_ir[&1]).contains("value2 = null"));
    }

    #[test]
    fn a_slot_that_copies_a_local_shares_its_name() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 0), Expression::constant(Constant::Undefined)),
                        assign(Binding::Variable("logger".into()), function(3)),
                        assign(slot_var(0, 0), var("logger")),
                        Statement::Return(Some(function(2))),
                    ],
                ),
                (2, vec![Statement::Return(Some(read(slot_var(1, 0))))]),
                (3, vec![]),
            ],
            &[(1, 2, 0), (1, 3, 0)],
        );
        ctx.update_slot_variable(1, 0, "logger".into());
        name_closure_vars(&mut all_ir, &mut ctx);
        assert!(text(&all_ir[&2]).contains("return logger;"));
    }

    // `var P = Promise` captured by a closure: called `Promise`, it must not be
    // declared, or the closure would read `undefined`.
    #[test]
    fn a_copy_of_a_global_is_not_declared() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 0), var("Promise")),
                        assign(slot_var(0, 1), Expression::constant(Constant::Null)),
                        Statement::Return(Some(function(2))),
                    ],
                ),
                (
                    2,
                    vec![Statement::Return(Some(add(
                        read(slot_var(1, 0)),
                        read(slot_var(1, 1)),
                    )))],
                ),
            ],
            &[(1, 2, 0)],
        );
        ctx.update_slot_variable(1, 0, "Promise".into());
        ctx.update_slot_variable(1, 1, "count".into());
        name_closure_vars(&mut all_ir, &mut ctx);
        assert!(text(&all_ir[&2]).contains("Promise + count"));
        let captured = Scan::of(&all_ir[&2]).mentions;
        let own = own_slot_names(1, &all_ir[&1], &captured, &ctx);
        assert_eq!(own, HashSet::from(["count".to_string()]));
    }

    #[test]
    fn a_rename_reaches_every_function_and_avoids_their_locals() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 4), param(0)),
                        Statement::Expr(function(2)),
                    ],
                ),
                (
                    2,
                    vec![
                        assign(Binding::Variable("token".into()), param(0)),
                        Statement::Return(Some(function(3))),
                    ],
                ),
                (3, vec![Statement::Return(Some(read(slot_var(1, 4))))]),
            ],
            // Function 2 has no environment and passes on the one of 1.
            &[(1, 2, 0), (2, 3, 1)],
        );
        name_closure_vars(&mut all_ir, &mut ctx);
        assert!(text(&all_ir[&3]).contains("closure_1_4"));
        let mut table = SlotNames::build(&all_ir, &ctx);
        let wanted = BTreeMap::from([((1, 4), "token".to_string())]);
        assert_eq!(table.rename(&wanted, &mut all_ir, &mut ctx), 2);
        // `token` of function 2 stands between the owner and the reader.
        assert!(text(&all_ir[&1]).contains("token2 = "));
        assert!(text(&all_ir[&3]).contains("return token2;"));
        assert_eq!(ctx.baked_captures[&3]["token2"], (1, 4));
    }

    #[test]
    fn a_parameter_does_not_hide_the_slot_it_is_stored_in() {
        let (mut all_ir, mut ctx) = program(
            vec![
                (
                    1,
                    vec![
                        assign(slot_var(0, 0), Expression::constant(Constant::Null)),
                        Statement::Return(Some(function(2))),
                    ],
                ),
                (2, vec![assign(slot_var(1, 0), param(0))]),
            ],
            &[(1, 2, 0)],
        );
        ctx.update_slot_variable(1, 0, "count".into());
        name_closure_vars(&mut all_ir, &mut ctx);
        let mut params = BTreeMap::from([(2, vec![Some("count".to_string())])]);
        assert_eq!(separate_param_names(&mut all_ir, &ctx, &mut params), 1);
        assert_eq!(params[&2][0].as_deref(), Some("count2"));
    }
}
