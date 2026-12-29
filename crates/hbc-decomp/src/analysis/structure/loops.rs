use super::conditions::not;
use super::recovery::{recover_structure, recover_structure_inner, recover_try};
use super::{RecoveryCtx, Structure};
use crate::analysis::loops::LoopInfo;
use crate::ir::{BlockId, CfgExceptionHandler, Expression, Terminator};

// The code after a loop. A path that is already placed elsewhere is still
// looked at: it may leave an outer loop from here.
fn after_loop(
    ctx: &mut RecoveryCtx<'_>,
    loop_info: &LoopInfo,
    loop_stack: &[&LoopInfo],
) -> Option<Structure> {
    let exit = loop_info.exit?;
    (!ctx.keep_machine_shape || !ctx.visited.contains(&exit))
        .then(|| recover_structure(ctx, exit, loop_stack))
}

pub(super) fn recover_loop(
    ctx: &mut RecoveryCtx<'_>,
    loop_info: &LoopInfo,
    loop_stack: &[&LoopInfo],
) -> Structure {
    ctx.visited.insert(loop_info.header);
    ctx.placed.insert(loop_info.header);

    let header = match ctx.cfg.get(loop_info.header) {
        Some(b) => b,
        None => return Structure::Block(loop_info.header, vec![]),
    };

    let header_stmts = header.statements.clone();

    let update_block = if loop_info.back_edges.len() == 1 {
        Some(loop_info.back_edges[0].0)
    } else {
        None
    };

    let make_loop = |body: Structure, condition: Expression| -> Structure {
        let loop_struct = if let Some(update_id) = update_block {
            if let Some((new_body, update_struct)) = split_update_from_body(body.clone(), update_id)
            {
                Structure::For {
                    init: Box::new(Structure::Block(BlockId(0), vec![])),
                    condition,
                    update: Box::new(update_struct),
                    body: Box::new(new_body),
                }
            } else {
                Structure::While {
                    condition,
                    body: Box::new(body),
                }
            }
        } else {
            Structure::While {
                condition,
                body: Box::new(body),
            }
        };

        let label_name = format!("label{}", loop_stack.len());
        Structure::Label(label_name, Box::new(loop_struct))
    };

    let mut new_stack = loop_stack.to_vec();
    new_stack.push(loop_info);

    match &header.terminator {
        Terminator::Branch {
            condition,
            true_target,
            false_target,
        } => {
            let condition = condition.clone();
            let true_target = *true_target;
            let false_target = *false_target;
            let true_in_loop = loop_info.body.contains(&true_target);
            let false_in_loop = loop_info.body.contains(&false_target);

            // Single-block do-while: the header branches back to itself, so its
            // own statements ARE the loop body. Emit `do { header } while(cond)`
            // instead of hoisting the body out and leaving the loop empty (which
            // silently dropped counting loops). A `continue` compiles to the
            // same branch in a loop of several blocks, which is not this.
            if (true_target == loop_info.header || false_target == loop_info.header)
                && (loop_info.body.len() == 1 || ctx.keep_machine_shape)
            {
                let loops_on_true = true_target == loop_info.header;
                let exit_target = if loops_on_true {
                    false_target
                } else {
                    true_target
                };
                let cond = if loops_on_true {
                    condition
                } else {
                    Expression::unary(crate::ir::UnaryOp::Not, condition)
                };
                let mut parts = vec![Structure::DoWhile {
                    body: Box::new(Structure::Block(loop_info.header, header_stmts)),
                    condition: cond,
                }];
                if !ctx.keep_machine_shape || !ctx.visited.contains(&exit_target) {
                    parts.push(recover_structure(ctx, exit_target, loop_stack));
                }
                return Structure::Sequence(parts);
            }

            // The header leaves the loop, but not to the loop's exit: the
            // exit is elsewhere (another way out is the common one) and this
            // edge goes to code of its own, typically a `throw`. That code
            // runs from inside the loop: `while (true) { if (!c) { .. } .. }`.
            // Emitting `while (c)` dropped it, as nothing else reaches it.
            let out_target = match (true_in_loop, false_in_loop) {
                (true, false) => Some(false_target),
                (false, true) => Some(true_target),
                _ => None,
            };
            if let Some(out) = out_target.filter(|&o| {
                loop_info.exit.is_some_and(|e| e != o)
                    && (!ctx.keep_machine_shape || !ctx.visited.contains(&o))
            }) {
                let (into, leave_cond) = if out == false_target {
                    (
                        true_target,
                        Expression::unary(crate::ir::UnaryOp::Not, condition),
                    )
                } else {
                    (false_target, condition)
                };
                let leave = recover_structure(ctx, out, &new_stack);
                let rest = recover_structure(ctx, into, &new_stack);
                let body = Structure::Sequence(vec![
                    Structure::Block(loop_info.header, header_stmts),
                    Structure::If {
                        condition: leave_cond,
                        then_: Box::new(leave),
                        else_: Box::new(Structure::Block(loop_info.header, vec![])),
                    },
                    rest,
                ]);
                let mut parts = vec![make_loop(
                    body,
                    Expression::constant(crate::ir::Constant::Bool(true)),
                )];
                parts.extend(after_loop(ctx, loop_info, loop_stack));
                return Structure::Sequence(parts);
            }

            if true_in_loop != false_in_loop {
                let (into, condition) = if true_in_loop {
                    (true_target, condition)
                } else {
                    (false_target, not(condition))
                };
                // The header runs before every test. What it computes goes into
                // the `while` condition; a header that does more stays in the
                // body, in front of an `if (..) break`.
                let test = if ctx.keep_machine_shape {
                    Some((header_stmts.clone(), condition.clone()))
                } else {
                    ctx.conditions.loop_test(&header_stmts, &condition)
                };
                let body = recover_structure(ctx, into, &new_stack);
                let (ahead, condition, body) = match test {
                    Some((ahead, condition)) => (ahead, condition, body),
                    None => (
                        vec![],
                        Expression::constant(crate::ir::Constant::Bool(true)),
                        Structure::Sequence(vec![
                            Structure::Block(loop_info.header, header_stmts),
                            Structure::If {
                                condition: not(condition),
                                then_: Box::new(Structure::Break(None)),
                                else_: Box::new(Structure::Block(loop_info.header, vec![])),
                            },
                            body,
                        ]),
                    ),
                };
                let mut parts = vec![Structure::Block(loop_info.header, ahead)];
                parts.push(make_loop(body, condition));
                parts.extend(after_loop(ctx, loop_info, loop_stack));
                Structure::Sequence(parts)
            } else {
                // The header's branch stays inside the loop on both sides, so
                // the header does NOT decide the loop exit: it is a conditional
                // *within* the loop body (the exit test lives at a back-edge
                // block). Structure the header's diamond the same way
                // `recover_structure` does, recover each arm only up to the
                // merge (post-dominator), emit the merge AFTER the `if`, so it
                // isn't absorbed into one arm, then wrap the whole body in a
                // loop so the exit `break` emitted deeper down is valid.
                let header_block = Structure::Block(loop_info.header, header_stmts);
                let body = if let Some(merge) = super::recovery::find_merge_point(
                    ctx.cfg,
                    loop_info.header,
                    true_target,
                    false_target,
                )
                // Arms that meet at the loop's own exit or header each end in
                // their `break` or `continue`.
                .filter(|&m| {
                    ctx.keep_machine_shape
                        || (loop_info.exit != Some(m) && !ctx.visited.contains(&m))
                }) {
                    let merge_was_visited = ctx.visited.contains(&merge);
                    if !merge_was_visited {
                        ctx.fence(merge, new_stack.len());
                    }
                    let then_ = recover_structure(ctx, true_target, &new_stack);
                    let else_ = recover_structure(ctx, false_target, &new_stack);
                    if !merge_was_visited {
                        ctx.unfence();
                    }
                    Structure::Sequence(vec![
                        header_block,
                        Structure::If {
                            condition,
                            then_: Box::new(then_),
                            else_: Box::new(else_),
                        },
                        recover_structure(ctx, merge, &new_stack),
                    ])
                } else {
                    let then_ = recover_structure(ctx, true_target, &new_stack);
                    let else_ = recover_structure(ctx, false_target, &new_stack);
                    Structure::Sequence(vec![
                        header_block,
                        Structure::If {
                            condition,
                            then_: Box::new(then_),
                            else_: Box::new(else_),
                        },
                    ])
                };
                let mut parts = vec![make_loop(
                    body,
                    Expression::constant(crate::ir::Constant::Bool(true)),
                )];
                parts.extend(after_loop(ctx, loop_info, loop_stack));
                Structure::Sequence(parts)
            }
        }
        Terminator::Jump(target) => {
            let target = *target;
            if loop_info.body.contains(&target) {
                // The header runs on every iteration, so its statements belong
                // inside the loop. A header that ends in a plain jump comes from
                // a block split, e.g. a `try` that opens the loop body: hoisting
                // it ran the per-iteration copy (`i2 = i`) only once.
                let body = recover_structure(ctx, target, &new_stack);
                let body = Structure::Sequence(vec![
                    Structure::Block(loop_info.header, header_stmts),
                    body,
                ]);
                let mut parts = Vec::new();
                parts.push(make_loop(
                    body,
                    Expression::constant(crate::ir::Constant::Bool(true)),
                ));
                // The code after the loop, as the branch-header case does. It
                // was dropped here, so a loop entered by a plain jump lost
                // everything after its exit (often the function's `return`).
                parts.extend(after_loop(ctx, loop_info, loop_stack));
                Structure::Sequence(parts)
            } else {
                let next = recover_structure(ctx, target, loop_stack);
                Structure::Sequence(vec![Structure::Block(loop_info.header, header_stmts), next])
            }
        }
        _ => {
            // Any other header terminator, in practice a `switch` (React's
            // `while (fiber !== null) { switch (fiber.tag) { .. } .. }`, after
            // the loop test is rotated to the bottom). The header is an
            // ordinary block of the body: walk it as such, with the loop not
            // started again, inside `while (true)`. The exits come out as
            // `break` and the back edges as `continue`. Returning the header
            // block alone dropped the switch and the whole loop body.
            drop(header_stmts);
            ctx.visited.remove(&loop_info.header);
            let saved = ctx.plain_header.replace(loop_info.header);
            let body = recover_structure_inner(ctx, loop_info.header, &new_stack);
            ctx.plain_header = saved;
            let mut parts = vec![make_loop(
                body,
                Expression::constant(crate::ir::Constant::Bool(true)),
            )];
            parts.extend(after_loop(ctx, loop_info, loop_stack));
            Structure::Sequence(parts)
        }
    }
}

// A loop whose header block also starts a `try` protecting part of the body:
// `while (true) { try { header; ... } catch { ... } }`. The header's own exit
// test is recovered inside the try as an ordinary `if (..) break`.
pub(super) fn recover_loop_with_try(
    ctx: &mut RecoveryCtx<'_>,
    loop_info: &LoopInfo,
    handlers: &[&CfgExceptionHandler],
    loop_stack: &[&LoopInfo],
) -> Structure {
    let mut new_stack = loop_stack.to_vec();
    new_stack.push(loop_info);
    let saved = ctx.plain_header.replace(loop_info.header);
    let body = recover_try(ctx, loop_info.header, handlers, &new_stack);
    ctx.plain_header = saved;
    let mut parts = vec![Structure::Label(
        format!("label{}", loop_stack.len()),
        Box::new(Structure::While {
            condition: Expression::constant(crate::ir::Constant::Bool(true)),
            body: Box::new(body),
        }),
    )];
    parts.extend(after_loop(ctx, loop_info, loop_stack));
    Structure::Sequence(parts)
}

pub(super) fn split_update_from_body(
    body: Structure,
    update_id: BlockId,
) -> Option<(Structure, Structure)> {
    match body {
        Structure::Sequence(mut parts) => {
            if parts.is_empty() {
                return None;
            }
            let last = parts.pop().unwrap();

            if let Structure::Block(id, ref _stmts) = last {
                if id == update_id {
                    let new_body = if parts.len() == 1 {
                        parts.into_iter().next().unwrap()
                    } else {
                        Structure::Sequence(parts)
                    };
                    return Some((new_body, last));
                }
            }

            if let Some((new_last, update)) = split_update_from_body(last.clone(), update_id) {
                parts.push(new_last);
                let new_body = Structure::Sequence(parts);
                return Some((new_body, update));
            }

            parts.push(last);
            None
        }
        Structure::Block(id, _) => {
            if id == update_id {
                return Some((Structure::Block(BlockId(0), vec![]), body));
            }
            None
        }
        _ => None,
    }
}
