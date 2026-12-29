use super::substitute::{substitute_stmt, substitute_terminator};
use crate::analysis::reaching::{BitReachingDefs, RegSig};
use crate::ir::{AssignTarget, Binding, BlockId, Expression, Statement, Value, CFG};
use std::collections::{BTreeMap, HashMap, HashSet};

// Replace every register read whose reaching definitions are ALL `globalThis`
// with `globalThis` itself. `globalThis` (GetGlobalObject) is an invariant,
// freely re-materialized value, so this substitution is always
// semantics-preserving.
//
// Motivation: the HBC >=97 register allocator aggressively reuses the register
// that held `globalThis` for unrelated later values (e.g. nested-ternary string
// results). The merge-freeze in `transform_to_ssa` then keeps that register
// under a single name, collapsing the two independent live ranges, producing
// corrupt output like `g = globalThis; ...; g = "pos"; g.print(...)`. Resolving
// the `globalThis` reads up front frees the register so only the later values
// occupy it, and the freeze stays correct. Must run BEFORE `transform_to_ssa`.
pub fn resolve_global_reads(cfg: &mut CFG) {
    let mut has_global_def = false;
    for block in cfg.blocks() {
        for stmt in &block.statements {
            if matches!(
                stmt,
                Statement::Assign {
                    target: AssignTarget::Binding(Binding::Register(_)),
                    value: Expression::Value(Value::Global),
                }
            ) {
                has_global_def = true;
                break;
            }
        }
        if has_global_def {
            break;
        }
    }
    if !has_global_def {
        return;
    }

    let rd = BitReachingDefs::analyze(cfg);
    let mut global_bits = vec![0u64; rd.words()];
    let mut candidate_regs: HashSet<u32> = HashSet::new();
    for block in cfg.blocks() {
        for (i, stmt) in block.statements.iter().enumerate() {
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value: Expression::Value(Value::Global),
            } = stmt
            {
                if let Some(d) = rd.def_id_at(block.id, i) {
                    global_bits[d / 64] |= 1u64 << (d % 64);
                    candidate_regs.insert(*r);
                }
            }
        }
    }

    for block_id in cfg.block_ids().collect::<Vec<_>>() {
        let mut copies: BTreeMap<u32, Expression> = BTreeMap::new();
        for &r in &candidate_regs {
            if rd.all_reaching_in_match(block_id, r, &global_bits) {
                copies.insert(r, Expression::Value(Value::Global));
            }
        }

        let block = match cfg.get_mut(block_id) {
            Some(b) => b,
            None => continue,
        };
        let stmts = std::mem::take(&mut block.statements);
        let mut new_stmts = Vec::with_capacity(stmts.len());

        for stmt in stmts {
            let new_stmt = if copies.is_empty() {
                stmt
            } else {
                substitute_stmt(&stmt, &copies)
            };
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                value,
            } = &new_stmt
            {
                if matches!(value, Expression::Value(Value::Global)) {
                    copies.insert(*r, Expression::Value(Value::Global));
                } else {
                    copies.remove(r);
                }
            }
            new_stmts.push(new_stmt);
        }

        if let Some(block) = cfg.get_mut(block_id) {
            block.statements = new_stmts;
            if !copies.is_empty() {
                block.terminator = substitute_terminator(&block.terminator, &copies);
            }
        }
    }
}

// Cross-block copy propagation for register-to-register copies (`a = b`).
//
// The intra-block `propagate` pass cannot see a copy whose source and use live
// in different basic blocks. The classic example is a loop latch: Hermes emits
//
//     L_header:
//       ...
//       Mov  r0, r5          ; r0 = i   (a saved copy of the counter)
//       ...                  ; (branches -> separate blocks)
//     L_latch:
//       Inc  r5, r0          ; i = r0 + 1
//       JLess L_header, r5, len
//
// After SSA the copy becomes `tmp = i` in the header block and the increment
// `i = tmp + 1` in the latch block. Because they are in different blocks the
// intra-block pass never propagates `tmp := i`, and once the now-dead copy is
// removed the increment reads an undefined `tmp`. This pass propagates such
// copies globally, so the increment renders as `i = i + 1`.
//
// Correctness: a use of `a` may be replaced by `b` only when
//   1. `a` is defined exactly once (this copy), every use is reached solely by
//      it; and
//   2. `b` has not been redefined on any path from the copy to the use, checked
//      by requiring `b`'s reaching-definition set at the use to equal its set at
//      the copy. If `b` were reassigned in between, the two sets differ and the
//      copy is left in place (a still-valid, if redundant, statement).
//
// Must run AFTER `transform_to_ssa` (which gives the copy target its own single
// definition) and is idempotent, so it is safe within the propagation loop.
pub fn propagate_copies(cfg: &mut CFG) {
    // Count register definitions to identify single-def copy targets.
    let mut def_count: HashMap<u32, usize> = HashMap::new();
    for block in cfg.blocks() {
        for stmt in &block.statements {
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                ..
            } = stmt
            {
                *def_count.entry(*r).or_insert(0) += 1;
            }
        }
    }

    // Register-to-register copies `a = b` where `a` is defined exactly once.
    // `a` -> source register `b`, plus the copy's `(block, stmt_index)`.
    let mut copies: HashMap<u32, u32> = HashMap::new();
    let mut site_copies: HashMap<(BlockId, usize), Vec<u32>> = HashMap::new();
    let mut source_regs: HashSet<u32> = HashSet::new();
    for block in cfg.blocks() {
        for (i, stmt) in block.statements.iter().enumerate() {
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(a)),
                value: Expression::Value(Value::Binding(Binding::Register(b))),
            } = stmt
            {
                if a != b && def_count.get(a).copied().unwrap_or(0) == 1 {
                    copies.insert(*a, *b);
                    source_regs.insert(*b);
                    site_copies.entry((block.id, i)).or_default().push(*a);
                }
            }
        }
    }
    if copies.is_empty() {
        return;
    }

    let rd = BitReachingDefs::analyze(cfg);

    // Intern reaching-definition signatures per source register so comparing
    // two reaching sets is an O(1) integer comparison and active copies can be
    // looked up directly by `(source_reg, sig_id)` instead of scanning all copies.
    let mut sig_ids: HashMap<(u32, RegSig), usize> = HashMap::new();
    let mut next_sig = 0usize;
    let mut intern = |reg: u32, sig: RegSig| -> usize {
        *sig_ids.entry((reg, sig)).or_insert_with(|| {
            let id = next_sig;
            next_sig += 1;
            id
        })
    };

    // Pass 1: record each copy's source-register reaching signature at the copy site,
    // and group copies by `(source_reg, sig_id)`.
    let mut copies_by_sig: HashMap<(u32, usize), Vec<u32>> = HashMap::new();
    for block in cfg.blocks() {
        let mut cur_local: HashMap<u32, usize> = HashMap::new();
        for (i, stmt) in block.statements.iter().enumerate() {
            if let Some(targets) = site_copies.get(&(block.id, i)) {
                for &a in targets {
                    let b = copies[&a];
                    let sig = match cur_local.get(&b) {
                        Some(&d) => RegSig::Single(d),
                        None => rd.reg_in_signature(block.id, b),
                    };
                    let sid = intern(b, sig);
                    copies_by_sig.entry((b, sid)).or_default().push(a);
                }
            }
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                ..
            } = stmt
            {
                if source_regs.contains(r) {
                    if let Some(d) = rd.def_id_at(block.id, i) {
                        cur_local.insert(*r, d);
                    }
                }
            }
        }
    }

    let copy_expr = |b: u32| Expression::Value(Value::Binding(Binding::Register(b)));

    // Pass 2: substitute uses. Only source registers that have copies matching
    // their current reaching signature populate `active`.
    let source_list: Vec<u32> = source_regs.iter().copied().collect();
    for block_id in cfg.block_ids().collect::<Vec<_>>() {
        let mut active: BTreeMap<u32, Expression> = BTreeMap::new();
        let mut active_by_src: HashMap<u32, Vec<u32>> = HashMap::new();
        for &b in &source_list {
            let sig = rd.reg_in_signature(block_id, b);
            if let Some(&sid) = sig_ids.get(&(b, sig)) {
                if let Some(targets) = copies_by_sig.get(&(b, sid)) {
                    let expr = copy_expr(b);
                    for &a in targets {
                        active.insert(a, expr.clone());
                    }
                    active_by_src.insert(b, targets.clone());
                }
            }
        }

        let stmts = match cfg.get_mut(block_id) {
            Some(b) => std::mem::take(&mut b.statements),
            None => continue,
        };
        let mut new_stmts = Vec::with_capacity(stmts.len());
        for (i, stmt) in stmts.into_iter().enumerate() {
            let new_stmt = if active.is_empty() {
                stmt
            } else {
                substitute_stmt(&stmt, &active)
            };
            if let Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(r)),
                ..
            } = &new_stmt
            {
                if source_regs.contains(r) {
                    if let Some(old_targets) = active_by_src.remove(r) {
                        for a in old_targets {
                            active.remove(&a);
                        }
                    }
                    if let Some(d) = rd.def_id_at(block_id, i) {
                        if let Some(&sid) = sig_ids.get(&(*r, RegSig::Single(d))) {
                            if let Some(targets) = copies_by_sig.get(&(*r, sid)) {
                                let expr = copy_expr(*r);
                                for &a in targets {
                                    active.insert(a, expr.clone());
                                }
                                active_by_src.insert(*r, targets.clone());
                            }
                        }
                    }
                }
            }
            new_stmts.push(new_stmt);
        }
        if let Some(block) = cfg.get_mut(block_id) {
            block.statements = new_stmts;
            if !active.is_empty() {
                block.terminator = substitute_terminator(&block.terminator, &active);
            }
        }
    }
}
