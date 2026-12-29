// Opcode handlers for environment/closure operations.

use super::env_state::{EnvRegMap, NESTED_ENV_LEVEL_BASE};
use super::opcodes_flow::FlowResult;
use super::opcodes_load::{get_reg, reg_expr};
use crate::ir::{Binding, Expression, Statement};

// No visible JS statement comes out of the environment opcodes themselves: they
// only decide which level the loads and stores through a register get.
pub fn handle_create_environment(
    name: &str,
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    let dst = get_reg(&inst.operands, 0)?;
    match name {
        // An environment without a parent.
        "CreateTopLevelEnvironment" => {
            env_map.claim_created_env(dst, None);
        }
        // `dst, parent, size`: a block scope, or this function's own environment
        // in unoptimized code.
        "CreateEnvironment" | "CreateInnerEnvironment" if inst.operands.len() >= 3 => {
            let parent = get_reg(&inst.operands, 1)?;
            env_map.claim_env_in(dst, parent);
        }
        "CreateFunctionEnvironment" => {
            env_map.claim_function_env(dst);
        }
        // `CreateEnvironment dst`, which a function does once.
        _ => env_map.set_level(dst, 0),
    }
    Some(FlowResult::Noop)
}

// GetEnvironment rDst, hops        (up to HBC 96)
// GetParentEnvironment rDst, hops  (HBC ≥97)
// GetEnvironment rDst, rEnv, hops  (HBC ≥97)
// The two operand forms count from the environment the running closure was created
// with: hop 0 is the environment of the enclosing function, level 1.
pub fn handle_get_environment(
    name: &str,
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    let dst = get_reg(&inst.operands, 0)?;
    let hops = inst.operands.last()?.value.as_u32().unwrap_or(0);
    match name {
        "GetEnvironment" if inst.operands.len() >= 3 => {
            let base = get_reg(&inst.operands, 1)?;
            env_map.climb(dst, base, hops);
        }
        "GetEnvironment" | "GetParentEnvironment" => {
            env_map.set_level(dst, hops.saturating_add(1).min(NESTED_ENV_LEVEL_BASE - 1));
        }
        _ => env_map.set_level(dst, hops),
    }
    Some(FlowResult::Noop)
}

// GetClosureEnvironment rDst, rClosure, env of a closure value.
// Which environment that is depends on the closure, so its slots are kept apart
// from every other. Still a no-op for IR statements.
pub fn handle_get_closure_environment(
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    let dst = get_reg(&inst.operands, 0)?;
    env_map.claim_unknown_env(dst);
    Some(FlowResult::Noop)
}

// LoadFromEnvironment rDst, rEnv, slot
pub fn handle_load_from_environment(
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    let dst = get_reg(&inst.operands, 0)?;
    let env_reg = get_reg(&inst.operands, 1)?;
    let slot = inst.operands.get(2)?.value.as_u32()?;
    let level = env_map.env_level_of(env_reg);
    // Remember where this value came from: if it is used as an environment
    // later, that is what identifies it.
    env_map.set_source_slot(dst, level, slot);

    Some(FlowResult::Statement(Statement::Assign {
        target: crate::ir::AssignTarget::Binding(Binding::Register(dst)),
        value: Expression::Value(crate::ir::Value::Binding(Binding::ClosureVar {
            level,
            slot,
        })),
    }))
}

// StoreToEnvironment rEnv, slot, rValue
pub fn handle_store_to_environment(
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    let env_reg = get_reg(&inst.operands, 0)?;
    let slot = inst.operands.get(1)?.value.as_u32()?;
    let level = env_map.env_level_of(env_reg);

    // An environment stored into a slot is the one a load from that slot gives
    // back, here or in another closure.
    if let Some(value_reg) = get_reg(&inst.operands, 2) {
        env_map.keep_in_slot(value_reg, level, slot);
    }

    let value = reg_expr(&inst.operands, 2)?;

    Some(FlowResult::Statement(Statement::Assign {
        target: crate::ir::AssignTarget::Binding(Binding::ClosureVar { level, slot }),
        value,
    }))
}

pub fn handle_store_np_to_environment(
    inst: &crate::Instruction,
    env_map: &mut EnvRegMap,
) -> Option<FlowResult> {
    handle_store_to_environment(inst, env_map)
}
