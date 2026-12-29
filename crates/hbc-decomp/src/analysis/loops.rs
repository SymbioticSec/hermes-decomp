use crate::ir::{BlockId, Terminator, CFG};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

// Information about a detected loop.
#[derive(Debug, Clone)]
pub struct LoopInfo {
    pub header: BlockId,
    pub body: BTreeSet<BlockId>,
    pub exit: Option<BlockId>,
    pub back_edges: Vec<(BlockId, BlockId)>,
    pub is_do_while: bool,
}

// Detect all loops in the CFG using back-edge analysis.
//
// Strategy:
// 1. Compute Dominators for the CFG in O(N) space via immediate dominators.
// 2. Find Back-Edges: edges `A -> B` where `B` dominates `A`. `B` is the loop header.
// 3. Construct Loop Body: Start from `A` and walk predecessors backwards until reaching `B`.
// 4. Find Loop Exit: Successors of body nodes that are outside the body.
pub fn detect_loops(cfg: &CFG) -> Vec<LoopInfo> {
    let dom = DomTree::of(cfg);
    let mut loops = Vec::new();
    let mut back_edges = Vec::new();

    // Find back edges (edge to a dominator)
    for block in cfg.blocks() {
        for succ in block.successors() {
            if dom.dominates(succ, block.id) {
                back_edges.push((block.id, succ));
            }
        }
    }

    let mut headers: BTreeMap<BlockId, Vec<(BlockId, BlockId)>> = BTreeMap::new();
    for edge in back_edges {
        headers.entry(edge.1).or_default().push(edge);
    }

    for (header, edges) in headers {
        let mut body = BTreeSet::new();
        body.insert(header);

        for (from, _) in &edges {
            collect_loop_body(cfg, &dom, *from, header, &mut body);
        }

        // Find loop exit (successor of header not in body, or branch target out of body)
        let exit = find_loop_exit(cfg, header, &body);

        // Determine if this is a do-while (condition at end)
        let is_do_while = edges.iter().any(|(from, to)| {
            *to == header
                && cfg
                    .get(*from)
                    .map(|b| matches!(b.terminator, Terminator::Branch { .. }))
                    .unwrap_or(false)
        });

        loops.push(LoopInfo {
            header,
            body,
            exit,
            back_edges: edges,
            is_do_while,
        });
    }

    loops
}

fn collect_loop_body(
    cfg: &CFG,
    dom: &DomTree,
    node: BlockId,
    header: BlockId,
    body: &mut BTreeSet<BlockId>,
) {
    if body.contains(&node) {
        return;
    }
    body.insert(node);
    for pred in cfg.predecessors(node) {
        if pred != header {
            collect_loop_body(cfg, dom, pred, header, body);
        }
    }
    // A catch block in the loop is entered from its protected blocks. They are
    // part of the loop too (a `throw` inside the try has no normal successor,
    // so the walk above never reaches it), as long as the header dominates
    // them: a try that encloses the whole loop stays outside.
    for pred in cfg.exception_edge_sources(node) {
        if pred != header && dom.dominates(header, pred) {
            collect_loop_body(cfg, dom, pred, header, body);
        }
    }
}

fn find_loop_exit(cfg: &CFG, header: BlockId, body: &BTreeSet<BlockId>) -> Option<BlockId> {
    if let Some(exit) = common_loop_exit(cfg, body) {
        return Some(exit);
    }
    // The first exit in block order, the header's own first. A block that
    // only throws is taken only when there is nothing else.
    let mut candidates: Vec<BlockId> = Vec::new();
    for b in std::iter::once(header).chain(body.iter().copied()) {
        if let Some(block) = cfg.get(b) {
            candidates.extend(block.successors().into_iter().filter(|s| !body.contains(s)));
        }
    }
    let throws = |b: &BlockId| {
        cfg.get(*b)
            .is_some_and(|blk| matches!(blk.terminator, Terminator::Throw(_)))
    };
    candidates
        .iter()
        .find(|b| !throws(b))
        .or(candidates.first())
        .copied()
}

// When the loop leaves through several blocks and all of them flow into one
// of them, that one is the real exit. This is the shape of a `break` out of a
// `try` with a `finally`: Hermes copies the finally body onto the break path,
// so the break goes to that copy and the copy falls into the block after the
// loop. Picking the copy as the exit (the first exit in block order) left the
// loop's own condition with nowhere to break to, and it was dropped.
fn common_loop_exit(cfg: &CFG, body: &BTreeSet<BlockId>) -> Option<BlockId> {
    let mut exits: Vec<BlockId> = Vec::new();
    for &b in body {
        if let Some(block) = cfg.get(b) {
            for succ in block.successors() {
                if !body.contains(&succ) && !exits.contains(&succ) {
                    exits.push(succ);
                }
            }
        }
    }
    // An exit block that only throws is not where the loop goes on to: with
    // it picked as the exit, `default: throw ..` in a loop's switch became
    // the code after the loop and the real exit became the throw's `break`.
    let before = exits.len();
    let throws = |b: BlockId| {
        cfg.get(b)
            .is_some_and(|blk| matches!(blk.terminator, Terminator::Throw(_)))
    };
    if exits.iter().any(|&e| !throws(e)) {
        exits.retain(|&e| !throws(e));
    }
    if exits.len() == 1 && before > 1 {
        return Some(exits[0]);
    }
    if exits.len() < 2 {
        return None;
    }
    let reaches = |from: BlockId, to: BlockId| -> bool {
        let mut seen: HashSet<BlockId> = HashSet::new();
        let mut stack = vec![from];
        while let Some(n) = stack.pop() {
            if n == to {
                return true;
            }
            if body.contains(&n) || !seen.insert(n) {
                continue;
            }
            if let Some(block) = cfg.get(n) {
                stack.extend(block.successors());
            }
        }
        false
    };
    if let Some(e) = exits
        .iter()
        .copied()
        .find(|&e| exits.iter().all(|&o| o == e || reaches(o, e)))
    {
        return Some(e);
    }
    // No exit is reached from all the others, but they may still meet
    // outside the loop: `if (sib) { ..; return } .. while (c)` leaves through
    // two blocks that both fall into the function's one `return`. That join
    // is the exit, and the two paths to it become the loop's `break`s.
    let mut seen: HashSet<BlockId> = HashSet::new();
    let mut queue = std::collections::VecDeque::from([exits[0]]);
    while let Some(n) = queue.pop_front() {
        if body.contains(&n) || !seen.insert(n) {
            continue;
        }
        if exits.iter().all(|&o| reaches(o, n)) {
            return Some(n);
        }
        if let Some(block) = cfg.get(n) {
            queue.extend(block.successors());
        }
    }
    None
}

struct DomTree {
    /// Maps each reachable `BlockId` to its 1-based RPO index (`1..=order.len()`).
    /// Index `0` is a virtual super-root connecting all entry/orphan-catch roots.
    rpo_of: HashMap<BlockId, usize>,
    /// RPO blocks; `order[idx - 1]` is the `BlockId` for 1-based index `idx`.
    order: Vec<BlockId>,
    /// Immediate dominator in 1-based RPO indices (`0` = virtual super-root).
    idom: Vec<usize>,
}

impl DomTree {
    fn of(cfg: &CFG) -> Self {
        const UNSET: usize = usize::MAX;

        // Exception catch blocks are entered from their protected try blocks
        // (and act as additional roots only when their protected range is empty).
        let mut exception_succs: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
        let mut exception_preds: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
        for h in &cfg.exception_handlers {
            let preds = exception_preds.entry(h.catch_block).or_default();
            for &b in &h.try_blocks {
                if b != h.catch_block {
                    preds.push(b);
                    exception_succs.entry(b).or_default().push(h.catch_block);
                }
            }
        }

        let mut root_list: Vec<BlockId> = vec![cfg.entry];
        let mut extra_roots: Vec<BlockId> = exception_preds
            .iter()
            .filter(|(_, p)| p.is_empty())
            .map(|(c, _)| *c)
            .filter(|&c| c != cfg.entry)
            .collect();
        extra_roots.sort_unstable();
        root_list.extend(extra_roots);
        let root_set: HashSet<BlockId> = root_list.iter().copied().collect();

        // Iterative DFS from all roots over normal + exception edges to build RPO
        // of reachable blocks. Every non-root reachable block is guaranteed to have
        // its DFS parent at a strictly smaller RPO index.
        let mut visited: HashSet<BlockId> = HashSet::new();
        let mut postorder: Vec<BlockId> = Vec::new();
        for &root in &root_list {
            if !visited.insert(root) {
                continue;
            }
            let succs_for = |b: BlockId| -> Vec<BlockId> {
                let mut v = cfg.get(b).map(|blk| blk.successors()).unwrap_or_default();
                if let Some(ex) = exception_succs.get(&b) {
                    v.extend(ex.iter().copied());
                }
                v
            };
            let mut stack: Vec<(BlockId, Vec<BlockId>, usize)> = vec![(root, succs_for(root), 0)];
            while let Some((b, succs, idx)) = stack.last_mut() {
                if *idx < succs.len() {
                    let s = succs[*idx];
                    *idx += 1;
                    if cfg.get(s).is_some() && visited.insert(s) {
                        stack.push((s, succs_for(s), 0));
                    }
                } else {
                    postorder.push(*b);
                    stack.pop();
                }
            }
        }
        postorder.reverse();
        let order = postorder;

        let n = order.len();
        let mut rpo_of: HashMap<BlockId, usize> = HashMap::with_capacity(n);
        for (i, &b) in order.iter().enumerate() {
            rpo_of.insert(b, i + 1);
        }

        // Precompute predecessor RPO indices for each reachable block in O(V + E).
        let mut preds_rpo: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
        for (i, &b) in order.iter().enumerate() {
            let src = i + 1;
            if let Some(blk) = cfg.get(b) {
                for s in blk.successors() {
                    if let Some(&dst) = rpo_of.get(&s) {
                        preds_rpo[dst].push(src);
                    }
                }
            }
            if let Some(ex) = exception_succs.get(&b) {
                for &s in ex {
                    if let Some(&dst) = rpo_of.get(&s) {
                        preds_rpo[dst].push(src);
                    }
                }
            }
        }

        // Cooper, Harvey & Kennedy iterative immediate-dominator algorithm.
        let mut idom: Vec<usize> = vec![UNSET; n + 1];
        idom[0] = 0;
        let mut is_root: Vec<bool> = vec![false; n + 1];
        for (i, &b) in order.iter().enumerate() {
            if root_set.contains(&b) {
                idom[i + 1] = 0;
                is_root[i + 1] = true;
            }
        }

        let intersect = |idom: &[usize], mut a: usize, mut b: usize| -> usize {
            while a != b {
                while a > b {
                    a = idom[a];
                }
                while b > a {
                    b = idom[b];
                }
            }
            a
        };

        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..=n {
                if is_root[b] {
                    continue;
                }
                let mut new_idom = UNSET;
                for &p in &preds_rpo[b] {
                    if idom[p] == UNSET {
                        continue;
                    }
                    new_idom = if new_idom == UNSET {
                        p
                    } else {
                        intersect(&idom, p, new_idom)
                    };
                }
                if new_idom != UNSET && idom[b] != new_idom {
                    idom[b] = new_idom;
                    changed = true;
                }
            }
        }

        Self {
            rpo_of,
            order,
            idom,
        }
    }

    /// Returns true iff reachable block `a` dominates reachable block `b`.
    fn dominates(&self, a: BlockId, b: BlockId) -> bool {
        let (Some(&a_idx), Some(&b_idx)) = (self.rpo_of.get(&a), self.rpo_of.get(&b)) else {
            return false;
        };
        let mut cur = b_idx;
        while cur > a_idx {
            let up = self.idom[cur];
            if up == usize::MAX || up >= cur {
                return false;
            }
            cur = up;
        }
        cur == a_idx
    }
}

pub fn compute_dominators(cfg: &CFG) -> BTreeMap<BlockId, HashSet<BlockId>> {
    let tree = DomTree::of(cfg);
    let mut dom: BTreeMap<BlockId, HashSet<BlockId>> = BTreeMap::new();
    for (i, &b) in tree.order.iter().enumerate() {
        let mut set = HashSet::new();
        let mut cur = i + 1;
        while cur != 0 && cur != usize::MAX {
            set.insert(tree.order[cur - 1]);
            let up = tree.idom[cur];
            if up >= cur {
                break;
            }
            cur = up;
        }
        dom.insert(b, set);
    }
    dom
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Constant, Expression, Value};

    #[test]
    fn detect_loops_handles_large_branch_chain_in_linear_space() {
        // 4000-branch chain (~8001 blocks): previously allocated O(N^2) HashSets
        // in compute_dominators and timed out on Issue #34 workloads.
        let mut cfg = CFG::new();
        let n = 4000usize;
        let mut conds = Vec::with_capacity(n);
        let mut thens = Vec::with_capacity(n);
        conds.push(cfg.entry);
        thens.push(cfg.create_block());
        for _ in 1..n {
            conds.push(cfg.create_block());
            thens.push(cfg.create_block());
        }
        let ret_id = cfg.create_block();
        for i in 0..n {
            let next_id = if i + 1 < n { conds[i + 1] } else { ret_id };
            cfg.get_mut(conds[i]).unwrap().terminator = Terminator::Branch {
                condition: Expression::Value(Value::Constant(Constant::Bool(true))),
                true_target: thens[i],
                false_target: next_id,
            };
            cfg.get_mut(thens[i]).unwrap().terminator = Terminator::Return(Some(
                Expression::Value(Value::Constant(Constant::Number(i as f64))),
            ));
        }
        cfg.get_mut(ret_id).unwrap().terminator = Terminator::Return(None);

        let loops = detect_loops(&cfg);
        assert!(loops.is_empty());
    }
}
