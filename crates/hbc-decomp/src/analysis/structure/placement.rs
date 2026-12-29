// Structure recovery for control flow that plain nesting cannot express.
//
// The usual walk (`recovery`) puts every block where it is first reached and
// lets the paths that reach it later fall through to it. When a later path is
// not next to that place, the walk loses the rest of it. This one never does:
//
// - Blocks where paths meet are placed by dominance: right after the branch
//   that dominates them, in the order control can go through them.
// - A path that reaches such a block without being next to it repeats the block
//   if it is short, and otherwise leaves a labelled block that ends in front of
//   it.
//
// A block may be repeated only so many times. Past that, or in a loop with
// several entries, a comment says where control goes and `lossy` is set.

use super::conditions::{not, Conditions};
use super::exceptions::{extract_catch_param, strip_exception_assign};
use super::{loop_label, Structure};
use crate::analysis::loops::LoopInfo;
use crate::ir::{
    AssignTarget, Binding, BlockId, CfgExceptionHandler, Constant, Expression, Statement,
    Terminator, CFG,
};
use std::collections::{BTreeMap, HashMap, HashSet};

// Blocks worth at most this many statements are repeated instead of jumped to.
const SHORT: usize = 6;
// Hard nesting cap so pathological CFGs (e.g. hundreds of chained try/catch
// handlers) never blow the thread stack.
const MAX_OPEN_DEPTH: usize = 256;

// A block that goes after the statement being recovered.
struct Fence {
    block: BlockId,
    // How many loops surround the place it goes to.
    loop_depth: usize,
    // The labelled block to leave to get there, once something needs it.
    label: Option<String>,
    // Whether any path ends up there, rather than in a copy.
    reached: bool,
}

pub(super) struct Placement<'a> {
    cfg: &'a CFG,
    loops: &'a [LoopInfo],
    try_starts: &'a BTreeMap<BlockId, Vec<&'a CfgExceptionHandler>>,
    conditions: &'a Conditions,
    dominance: Dominance,
    fences: Vec<Fence>,
    visited: HashSet<BlockId>,
    // The blocks being recovered, outermost first.
    open: Vec<BlockId>,
    // Set while a copy is being made, when blocks count against `budget`.
    copying: bool,
    budget: usize,
    // Total recursive visits & current recursion depth across enter/recover_tries/with_fences.
    visits: usize,
    max_visits: usize,
    depth: usize,
    labels: usize,
    switch_loop_depth: Option<usize>,
    lossy: bool,
}

// Recovers the whole function. The flag says whether some path was cut short.
pub(super) fn place_blocks<'a>(
    cfg: &'a CFG,
    loops: &'a [LoopInfo],
    try_starts: &'a BTreeMap<BlockId, Vec<&'a CfgExceptionHandler>>,
    conditions: &'a Conditions,
) -> (Structure, bool) {
    let mut placement = Placement {
        cfg,
        loops,
        try_starts,
        conditions,
        dominance: Dominance::of(cfg),
        fences: Vec::new(),
        visited: HashSet::new(),
        open: Vec::new(),
        copying: false,
        budget: 64 + 4 * cfg.block_count(),
        visits: 0,
        max_visits: 2048 + 16 * cfg.block_count(),
        depth: 0,
        labels: 0,
        switch_loop_depth: None,
        lossy: false,
    };
    let root = placement.recover(cfg.entry, &[]);
    (root, placement.lossy)
}

impl<'a> Placement<'a> {
    // What a jump to `id` turns into.
    fn recover(&mut self, id: BlockId, stack: &[&'a LoopInfo]) -> Structure {
        for (i, info) in stack.iter().enumerate().rev() {
            if info.header == id {
                return Structure::Continue(loop_label(
                    i,
                    stack.len(),
                    false,
                    self.switch_loop_depth,
                ));
            }
            if info.exit == Some(id) {
                return Structure::Break(loop_label(i, stack.len(), true, self.switch_loop_depth));
            }
        }

        if let Some(i) = self.fences.iter().rposition(|f| f.block == id) {
            let is_next = i + 1 == self.fences.len() && self.fences[i].loop_depth == stack.len();
            if is_next {
                self.fences[i].reached = true;
                return Structure::Block(id, vec![]);
            }
            if self.dominance.cost(id) <= SHORT && self.can_copy(id) {
                return self.copy(id, stack);
            }
            let labels = &mut self.labels;
            let fence = &mut self.fences[i];
            fence.reached = true;
            let label = fence.label.get_or_insert_with(|| {
                *labels += 1;
                format!("block{}", *labels - 1)
            });
            return Structure::Break(Some(label.clone()));
        }

        let visited = self.visited.contains(&id);
        if self.depth >= MAX_OPEN_DEPTH
            || self.visits >= self.max_visits
            || ((visited || self.copying) && !self.can_copy(id))
        {
            self.lossy = true;
            return Structure::Block(
                id,
                vec![Statement::Comment(format!("control continues at {id}"))],
            );
        }
        if visited {
            self.copy(id, stack)
        } else {
            self.enter(id, stack)
        }
    }

    fn can_copy(&self, id: BlockId) -> bool {
        self.budget > 0 && !self.open.contains(&id)
    }

    fn copy(&mut self, id: BlockId, stack: &[&'a LoopInfo]) -> Structure {
        let visited = std::mem::take(&mut self.visited);
        let copying = std::mem::replace(&mut self.copying, true);
        let copy = self.enter(id, stack);
        self.copying = copying;
        self.visited = visited;
        copy
    }

    // Recovers `id` here, with everything that starts at it.
    fn enter(&mut self, id: BlockId, stack: &[&'a LoopInfo]) -> Structure {
        self.visits += 1;
        if self.depth >= MAX_OPEN_DEPTH || self.visits > self.max_visits {
            self.lossy = true;
            return Structure::Block(
                id,
                vec![Statement::Comment(format!("control continues at {id}"))],
            );
        }
        self.depth += 1;
        self.visited.insert(id);
        if self.copying {
            self.budget = self.budget.saturating_sub(1);
        }
        self.open.push(id);

        let handlers = self.try_starts.get(&id).cloned().unwrap_or_default();
        let info = self.loops.iter().find(|l| l.header == id);
        let recovered = match info {
            // The protected ranges end inside the loop: each iteration enters
            // the `try` again.
            Some(info) if !handlers.is_empty() && self.protects_part_of(&handlers, info) => {
                let mut inner = stack.to_vec();
                inner.push(info);
                let body = self.recover_tries(&handlers, id, &inner, None);
                self.finish_loop(vec![], always(), body, info, stack)
            }
            _ => self.recover_tries(&handlers, id, stack, info),
        };

        self.open.pop();
        self.depth -= 1;
        recovered
    }

    fn protects_part_of(&self, handlers: &[&CfgExceptionHandler], info: &LoopInfo) -> bool {
        handlers.iter().all(|h| {
            self.cfg
                .exception_edge_sources(h.catch_block)
                .iter()
                .all(|b| info.body.contains(b))
        })
    }

    // The `try` statements that start at `id`, `handlers[0]` outermost, around
    // the loop it heads (`info`) or its own block.
    fn recover_tries(
        &mut self,
        handlers: &[&'a CfgExceptionHandler],
        id: BlockId,
        stack: &[&'a LoopInfo],
        info: Option<&'a LoopInfo>,
    ) -> Structure {
        let Some((handler, inner)) = handlers.split_first() else {
            return match info {
                Some(info) => self.recover_loop(info, stack),
                None => self.recover_block(id, stack),
            };
        };
        if self.depth >= MAX_OPEN_DEPTH || self.visits >= self.max_visits {
            self.lossy = true;
            return match info {
                Some(info) => self.recover_loop(info, stack),
                None => self.recover_block(id, stack),
            };
        }
        self.depth += 1;
        let catch = handler.catch_block;
        let after = self.after_try(id, catch, stack);
        let res = self.with_fences(after, stack, |this| {
            let try_body = this.recover_tries(inner, id, stack, info);
            let catch_param = this
                .cfg
                .get(catch)
                .and_then(|b| extract_catch_param(&b.statements));
            let catch_body = if this.depth >= MAX_OPEN_DEPTH
                || this.visits >= this.max_visits
                || this.open.contains(&catch)
                || ((this.visited.contains(&catch) || this.copying) && !this.can_copy(catch))
            {
                this.lossy = true;
                Structure::Block(
                    catch,
                    vec![Statement::Comment(format!("control continues at {catch}"))],
                )
            } else if this.visited.contains(&catch) {
                strip_exception_assign(this.copy(catch, stack))
            } else {
                strip_exception_assign(this.enter(catch, stack))
            };
            Structure::TryCatch {
                try_body: Box::new(try_body),
                catch_param,
                catch_body: Box::new(catch_body),
            }
        });
        self.depth -= 1;
        res
    }

    // The blocks that go after a `try` starting at `id`: the ones outside the
    // protected range where paths meet, or the only way out of the range.
    fn after_try(&self, id: BlockId, catch: BlockId, stack: &[&'a LoopInfo]) -> Vec<BlockId> {
        let region: HashSet<BlockId> = self.cfg.exception_edge_sources(catch).into_iter().collect();
        let mut after = self.meeting_points(id, stack);
        after.retain(|m| !region.contains(m));

        let mut ways_out: Vec<BlockId> = Vec::new();
        for block in region.iter().filter_map(|b| self.cfg.get(*b)) {
            for next in block.successors() {
                if next != catch
                    && !region.contains(&next)
                    && !ways_out.contains(&next)
                    && !stack
                        .iter()
                        .any(|l| l.header == next || l.exit == Some(next))
                {
                    ways_out.push(next);
                }
            }
        }
        if let [way_out] = ways_out[..] {
            if !after.contains(&way_out)
                && !self.is_fence(way_out)
                && self.dominance.dominates(id, way_out)
                && !self.only_returns(way_out)
            {
                after.push(way_out);
            }
        }
        after.sort_by_key(|b| self.dominance.position(*b));
        after
    }

    // `return x`, which the compiler leaves just outside the range of the `try`
    // it was written in.
    fn only_returns(&self, id: BlockId) -> bool {
        self.cfg.get(id).is_some_and(|block| {
            matches!(
                block.terminator,
                Terminator::Return(None | Some(Expression::Value(_)))
            ) && block.statements.iter().all(is_plain_copy)
        })
    }

    fn is_fence(&self, id: BlockId) -> bool {
        self.fences.iter().any(|f| f.block == id)
    }

    // The blocks where paths that split at or after `id` meet again and that
    // have no place yet, in the order control goes through them.
    fn meeting_points(&self, id: BlockId, stack: &[&'a LoopInfo]) -> Vec<BlockId> {
        self.dominance
            .children(id)
            .iter()
            .copied()
            .filter(|&m| {
                self.dominance.ways_into(m) >= 2
                    && !self.is_fence(m)
                    && !stack.iter().any(|l| l.header == m || l.exit == Some(m))
                    && !self
                        .cfg
                        .exception_handlers
                        .iter()
                        .any(|h| h.catch_block == m)
            })
            .collect()
    }

    // The meeting points to place after the branch at `id`. A short one that
    // another follows is repeated on each path instead.
    fn merges(&self, id: BlockId, stack: &[&'a LoopInfo]) -> Vec<BlockId> {
        let points = self.meeting_points(id, stack);
        let last = points.last().copied();
        points
            .into_iter()
            .filter(|&m| Some(m) == last || self.dominance.cost(m) > SHORT)
            .collect()
    }

    // Recovers `core`, then each of `after`.
    fn with_fences(
        &mut self,
        after: Vec<BlockId>,
        stack: &[&'a LoopInfo],
        core: impl FnOnce(&mut Self) -> Structure,
    ) -> Structure {
        for &block in after.iter().rev() {
            self.fences.push(Fence {
                block,
                loop_depth: stack.len(),
                label: None,
                reached: false,
            });
        }
        let mut result = core(self);
        for _ in after {
            let Some(fence) = self.fences.pop() else {
                break;
            };
            if let Some(label) = fence.label {
                result = Structure::LabeledBlock(label, Box::new(result));
            }
            if fence.reached {
                let next = self.recover(fence.block, stack);
                result = Structure::Sequence(vec![result, next]);
            }
        }
        result
    }

    fn recover_block(&mut self, id: BlockId, stack: &[&'a LoopInfo]) -> Structure {
        let Some(block) = self.cfg.get(id) else {
            log::warn!("Block {id} not found in CFG during structure recovery");
            return Structure::Block(id, vec![]);
        };
        let mut stmts = block.statements.clone();
        let next = match &block.terminator {
            Terminator::Return(value) => {
                stmts.push(Statement::Return(value.clone()));
                return Structure::Block(id, stmts);
            }
            Terminator::Throw(value) => {
                stmts.push(Statement::Throw(value.clone()));
                return Structure::Block(id, stmts);
            }
            Terminator::None => return Structure::Block(id, stmts),
            Terminator::Jump(target) => self.recover(*target, stack),
            Terminator::Branch {
                condition,
                true_target,
                false_target,
            } if true_target == false_target => {
                stmts.push(Statement::Expr(condition.clone()));
                self.recover(*true_target, stack)
            }
            Terminator::Branch {
                condition,
                true_target,
                false_target,
            } => {
                let merges = self.merges(id, stack);
                self.with_fences(merges, stack, |this| {
                    this.recover_branch(condition, *true_target, *false_target, stack)
                })
            }
            Terminator::Switch {
                value,
                cases,
                default,
            } => {
                let merges = self.merges(id, stack);
                self.with_fences(merges, stack, |this| {
                    this.recover_switch(value, cases, *default, stack)
                })
            }
        };
        Structure::Sequence(vec![Structure::Block(id, stmts), next])
    }

    fn recover_branch(
        &mut self,
        condition: &Expression,
        true_target: BlockId,
        false_target: BlockId,
        stack: &[&'a LoopInfo],
    ) -> Structure {
        // `if (done) break; else ..`, whichever way round the branch goes.
        let exit = stack.last().and_then(|l| l.exit);
        let (condition, first, second) = if exit == Some(false_target) && exit != Some(true_target)
        {
            (not(condition.clone()), false_target, true_target)
        } else {
            (condition.clone(), true_target, false_target)
        };
        let then_ = Box::new(self.recover(first, stack));
        let else_ = Box::new(self.recover(second, stack));
        Structure::If {
            condition,
            then_,
            else_,
        }
    }

    fn recover_switch(
        &mut self,
        value: &Expression,
        cases: &[(Expression, BlockId)],
        default: BlockId,
        stack: &[&'a LoopInfo],
    ) -> Structure {
        // A `break` out of the innermost loop needs its label in here.
        let saved = self.switch_loop_depth.replace(stack.len());
        let mut bodies: BTreeMap<BlockId, Structure> = BTreeMap::new();
        for target in cases.iter().map(|(_, t)| *t).chain([default]) {
            bodies
                .entry(target)
                .or_insert_with(|| self.recover(target, stack));
        }
        self.switch_loop_depth = saved;
        Structure::Switch {
            discriminant: value.clone(),
            cases: cases
                .iter()
                .map(|(case, target)| (case.clone(), bodies[target].clone()))
                .collect(),
            default: Box::new(bodies[&default].clone()),
        }
    }

    fn recover_loop(&mut self, info: &'a LoopInfo, stack: &[&'a LoopInfo]) -> Structure {
        let header = info.header;
        let mut inner = stack.to_vec();
        inner.push(info);

        let Some(block) = self.cfg.get(header) else {
            return Structure::Block(header, vec![]);
        };
        if let Terminator::Branch {
            condition,
            true_target,
            false_target,
        } = &block.terminator
        {
            let (yes, no) = (*true_target, *false_target);
            if yes != no {
                // The block is the whole loop: `do { header } while (test)`.
                if info.body.len() == 1 && (yes == header || no == header) {
                    let (condition, out) = if yes == header {
                        (condition.clone(), no)
                    } else {
                        (not(condition.clone()), yes)
                    };
                    let body = Structure::Block(header, block.statements.clone());
                    let next = self.recover(out, stack);
                    return Structure::Sequence(vec![
                        Structure::DoWhile {
                            body: Box::new(body),
                            condition,
                        },
                        next,
                    ]);
                }

                let test = if info.exit == Some(no) {
                    Some((condition.clone(), yes))
                } else if info.exit == Some(yes) {
                    Some((not(condition.clone()), no))
                } else {
                    None
                };
                let test = test.and_then(|(condition, into)| {
                    self.conditions
                        .loop_test(&block.statements, &condition)
                        .map(|(ahead, condition)| (ahead, condition, into))
                });
                if let Some((ahead, condition, into)) = test {
                    let merges = self.merges(header, &inner);
                    let body = self.with_fences(merges, &inner, |this| this.recover(into, &inner));
                    return self.finish_loop(ahead, condition, body, info, stack);
                }
            }
        }

        // The header is an ordinary block of the body. Its way out comes out as
        // a `break`.
        let body = self.recover_block(header, &inner);
        self.finish_loop(vec![], always(), body, info, stack)
    }

    fn finish_loop(
        &mut self,
        ahead: Vec<Statement>,
        condition: Expression,
        body: Structure,
        info: &LoopInfo,
        stack: &[&'a LoopInfo],
    ) -> Structure {
        let mut parts = vec![
            Structure::Block(info.header, ahead),
            Structure::Label(
                format!("label{}", stack.len()),
                Box::new(Structure::While {
                    condition,
                    body: Box::new(body),
                }),
            ),
        ];
        if let Some(exit) = info.exit {
            parts.push(self.recover(exit, stack));
        }
        Structure::Sequence(parts)
    }
}

fn always() -> Expression {
    Expression::constant(Constant::Bool(true))
}

fn is_plain_copy(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Comment(_)
            | Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(_)),
                value: Expression::Value(_),
            }
    )
}

// The dominator tree over normal and exception edges.
struct Dominance {
    // Reverse postorder position of every reachable block.
    position: HashMap<BlockId, usize>,
    idom: HashMap<BlockId, BlockId>,
    // Blocks immediately dominated by each block, in reverse postorder.
    children: HashMap<BlockId, Vec<BlockId>>,
    // Statements in the blocks each block dominates, itself included, plus one
    // per block for its jump.
    cost: HashMap<BlockId, usize>,
    // Normal edges into each block, back edges left out.
    ways_into: HashMap<BlockId, usize>,
}

impl Dominance {
    fn of(cfg: &CFG) -> Self {
        let mut successors: HashMap<BlockId, Vec<BlockId>> = cfg
            .blocks()
            .map(|block| (block.id, block.successors()))
            .collect();
        for handler in &cfg.exception_handlers {
            for block in &handler.try_blocks {
                if let Some(next) = successors.get_mut(block) {
                    next.push(handler.catch_block);
                }
            }
        }

        let order = reverse_postorder(cfg.entry, &successors);
        let position: HashMap<BlockId, usize> =
            order.iter().enumerate().map(|(i, b)| (*b, i)).collect();
        let mut predecessors: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
        for block in &order {
            for next in &successors[block] {
                let known = predecessors.entry(*next).or_default();
                if !known.contains(block) {
                    known.push(*block);
                }
            }
        }

        // Cooper, Harvey and Kennedy's iteration.
        let mut idom: HashMap<BlockId, BlockId> = HashMap::from([(cfg.entry, cfg.entry)]);
        let mut changed = true;
        while changed {
            changed = false;
            for block in order.iter().skip(1) {
                let common = predecessors
                    .get(block)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|p| idom.contains_key(p))
                    .reduce(|mut a, mut b| {
                        while a != b {
                            if position[&a] > position[&b] {
                                a = idom[&a];
                            } else {
                                b = idom[&b];
                            }
                        }
                        a
                    });
                if let Some(common) = common {
                    changed |= idom.insert(*block, common) != Some(common);
                }
            }
        }

        let mut children: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
        for block in order.iter().skip(1) {
            children.entry(idom[block]).or_default().push(*block);
        }
        let mut cost: HashMap<BlockId, usize> = HashMap::new();
        for block in order.iter().rev() {
            let own = 1 + cfg.get(*block).map_or(0, |b| {
                b.statements.iter().filter(|s| !is_plain_copy(s)).count()
            });
            let below: usize = children
                .get(block)
                .into_iter()
                .flatten()
                .map(|child| cost[child])
                .sum();
            cost.insert(*block, own + below);
        }

        let mut dominance = Self {
            position,
            idom,
            children,
            cost,
            ways_into: HashMap::new(),
        };
        let mut ways_into: HashMap<BlockId, usize> = HashMap::new();
        for block in order.iter().filter_map(|b| cfg.get(*b)) {
            let next: HashSet<BlockId> = block.successors().into_iter().collect();
            for target in next {
                if !dominance.dominates(target, block.id) {
                    *ways_into.entry(target).or_default() += 1;
                }
            }
        }
        dominance.ways_into = ways_into;
        dominance
    }

    fn position(&self, id: BlockId) -> usize {
        self.position.get(&id).copied().unwrap_or(usize::MAX)
    }

    fn children(&self, id: BlockId) -> &[BlockId] {
        self.children
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn cost(&self, id: BlockId) -> usize {
        self.cost.get(&id).copied().unwrap_or(usize::MAX)
    }

    fn ways_into(&self, id: BlockId) -> usize {
        self.ways_into.get(&id).copied().unwrap_or(0)
    }

    fn dominates(&self, a: BlockId, b: BlockId) -> bool {
        let mut at = b;
        while self.position(at) > self.position(a) {
            match self.idom.get(&at) {
                Some(&up) if up != at => at = up,
                _ => return false,
            }
        }
        at == a
    }
}

fn reverse_postorder(entry: BlockId, successors: &HashMap<BlockId, Vec<BlockId>>) -> Vec<BlockId> {
    let mut seen = HashSet::from([entry]);
    let mut order = Vec::new();
    let mut stack = vec![(entry, 0)];
    while let Some((block, next)) = stack.last_mut() {
        match successors.get(block).and_then(|s| s.get(*next)) {
            Some(&target) => {
                *next += 1;
                if successors.contains_key(&target) && seen.insert(target) {
                    stack.push((target, 0));
                }
            }
            None => {
                order.push(*block);
                stack.pop();
            }
        }
    }
    order.reverse();
    order
}
