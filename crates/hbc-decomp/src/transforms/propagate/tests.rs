use super::*;
use crate::ir::{CFGBuilder, Constant};

#[test]
fn test_constant_propagation() {
    let mut builder = CFGBuilder::new();
    builder.emit(Statement::assign_reg(
        0,
        Expression::constant(Constant::Integer(42)),
    ));
    builder.emit(Statement::assign_reg(
        1,
        Expression::Value(Value::Binding(Binding::Register(0))),
    ));
    builder.emit_return(Some(Expression::Value(Value::Binding(Binding::Register(
        1,
    )))));

    let mut cfg = builder.finish();
    propagate(&mut cfg, &PropagationConfig::new());

    let block = cfg.entry_block();
    // After propagation, r1 should be assigned 42, not r0
    if let Statement::Assign { value, .. } = &block.statements[1] {
        assert_eq!(*value, Expression::constant(Constant::Integer(42)));
    }
}

// A register-to-register copy whose source and use live in different blocks
// (the loop-latch shape `Mov r0, i; ...; Inc i, r0`) must be propagated.
#[test]
fn test_cross_block_copy_propagation() {
    // b0:  r5 = 0
    //      r0 = r5          ; copy (single def of r0)
    //      -> b1
    // b1:  r5 = r0 + 1      ; use of r0 -> should read r5
    //      return r5
    let mut builder = CFGBuilder::new();
    let b1 = builder.create_block();
    builder.emit(Statement::assign_reg(
        5,
        Expression::constant(Constant::Integer(0)),
    ));
    builder.emit(Statement::assign_reg(
        0,
        Expression::Value(Value::Binding(Binding::Register(5))),
    ));
    builder.emit_jump(b1);
    builder.set_current_block(b1);
    builder.emit(Statement::assign_reg(
        5,
        Expression::binary(
            crate::ir::BinaryOp::Add,
            Expression::register(0),
            Expression::constant(Constant::Integer(1)),
        ),
    ));
    builder.emit_return(Some(Expression::Value(Value::Binding(Binding::Register(
        5,
    )))));

    let mut cfg = builder.finish();
    propagate_copies(&mut cfg);

    let block = cfg.get(b1).unwrap();
    if let Statement::Assign {
        value: Expression::Binary { left, .. },
        ..
    } = &block.statements[0]
    {
        assert_eq!(
            **left,
            Expression::Value(Value::Binding(Binding::Register(5))),
            "cross-block copy r0=r5 should propagate into the increment"
        );
    } else {
        panic!("expected binary assignment");
    }
}

// Correctness guard: if the copy source is reassigned between the copy and
// the use, the copy must NOT be propagated (the values differ).
#[test]
fn test_copy_not_propagated_when_source_reassigned() {
    // b0:  r5 = 0
    //      r0 = r5          ; copy
    //      r5 = 99          ; source reassigned before the use
    //      -> b1
    // b1:  r7 = r0 + 1      ; use of r0 -> must stay r0 (r0 == 0, not 99)
    //      return r7
    let mut builder = CFGBuilder::new();
    let b1 = builder.create_block();
    builder.emit(Statement::assign_reg(
        5,
        Expression::constant(Constant::Integer(0)),
    ));
    builder.emit(Statement::assign_reg(
        0,
        Expression::Value(Value::Binding(Binding::Register(5))),
    ));
    builder.emit(Statement::assign_reg(
        5,
        Expression::constant(Constant::Integer(99)),
    ));
    builder.emit_jump(b1);
    builder.set_current_block(b1);
    builder.emit(Statement::assign_reg(
        7,
        Expression::binary(
            crate::ir::BinaryOp::Add,
            Expression::register(0),
            Expression::constant(Constant::Integer(1)),
        ),
    ));
    builder.emit_return(Some(Expression::Value(Value::Binding(Binding::Register(
        7,
    )))));

    let mut cfg = builder.finish();
    propagate_copies(&mut cfg);

    let block = cfg.get(b1).unwrap();
    if let Statement::Assign {
        value: Expression::Binary { left, .. },
        ..
    } = &block.statements[0]
    {
        assert_eq!(
            **left,
            Expression::Value(Value::Binding(Binding::Register(0))),
            "copy must not be propagated when the source was reassigned in between"
        );
    } else {
        panic!("expected binary assignment");
    }
}

// A parameter staged through a copy chain (`r1 = r0; r0 = Parameter`) whose use
// is in a later block must resolve to the parameter, not stay a dangling copy.
// Every register is defined once here (as SSA guarantees), so the chain is safe.
#[test]
fn test_param_copy_chain_resolves_across_blocks() {
    // b0:  r0 = Parameter(0)
    //      r1 = r0            ; copy of the param
    //      r2 = r1            ; second copy staged for a later use
    //      -> b1
    // b1:  return r2          ; must resolve to Parameter(0)
    let mut builder = CFGBuilder::new();
    let b1 = builder.create_block();
    builder.emit(Statement::assign_reg(
        0,
        Expression::Value(Value::Parameter(0)),
    ));
    builder.emit(Statement::assign_reg(
        1,
        Expression::Value(Value::Binding(Binding::Register(0))),
    ));
    builder.emit(Statement::assign_reg(
        2,
        Expression::Value(Value::Binding(Binding::Register(1))),
    ));
    builder.emit_jump(b1);
    builder.set_current_block(b1);
    builder.emit_return(Some(Expression::Value(Value::Binding(Binding::Register(
        2,
    )))));

    let mut cfg = builder.finish();
    propagate(&mut cfg, &PropagationConfig::new());

    let block = cfg.get(b1).unwrap();
    assert_eq!(
        block.terminator,
        crate::ir::Terminator::Return(Some(Expression::Value(Value::Parameter(0)))),
        "a param copy chain must resolve to the parameter in a later block"
    );
}

fn global(name: &str) -> Expression {
    Expression::member(Expression::Value(Value::Global), name)
}

fn propagated(statements: Vec<Statement>, result: Expression) -> CFG {
    let mut builder = CFGBuilder::new();
    for s in statements {
        builder.emit(s);
    }
    builder.emit_return(Some(result));
    let mut cfg = builder.finish();
    propagate(&mut cfg, &PropagationConfig::new());
    cfg
}

#[test]
fn a_global_read_is_not_repeated_after_a_call() {
    // r1 = globalThis.n; r2 = r3(); return r1
    let call = Expression::call(Expression::register(3), vec![]);
    let cfg = propagated(
        vec![
            Statement::assign_reg(1, global("n")),
            Statement::assign_reg(2, call.clone()),
        ],
        Expression::register(1),
    );
    assert_eq!(
        cfg.entry_block().terminator,
        crate::ir::Terminator::Return(Some(Expression::register(1)))
    );
    // Nothing reassigns `Object`, so that one still goes through.
    let cfg = propagated(
        vec![
            Statement::assign_reg(1, global("Object")),
            Statement::assign_reg(2, call),
        ],
        Expression::register(1),
    );
    assert_eq!(
        cfg.entry_block().terminator,
        crate::ir::Terminator::Return(Some(global("Object")))
    );
}

#[test]
fn a_captured_variable_read_is_not_repeated_after_it_is_written() {
    // r1 = c; c = 5; return r1
    let captured = Binding::ClosureVar { level: 0, slot: 0 };
    let cfg = propagated(
        vec![
            Statement::assign_reg(1, Expression::Value(Value::Binding(captured.clone()))),
            Statement::Assign {
                target: AssignTarget::Binding(captured),
                value: Expression::constant(Constant::Integer(5)),
            },
        ],
        Expression::register(1),
    );
    assert_eq!(
        cfg.entry_block().terminator,
        crate::ir::Terminator::Return(Some(Expression::register(1)))
    );
}

#[test]
fn the_receiver_of_a_method_call_is_kept_across_its_arguments() {
    // r1 = globalThis.foo; r2 = r1.bar; r3 = r4(); r5 = r2.call(r1, r3)
    let cfg = propagated(
        vec![
            Statement::assign_reg(1, global("foo")),
            Statement::assign_reg(2, Expression::member(Expression::register(1), "bar")),
            Statement::assign_reg(3, Expression::call(Expression::register(4), vec![])),
            Statement::assign_reg(
                5,
                Expression::call(
                    Expression::register(2),
                    vec![Expression::register(1), Expression::register(3)],
                ),
            ),
        ],
        Expression::register(5),
    );
    assert_eq!(
        cfg.entry_block().statements[3],
        Statement::assign_reg(
            5,
            Expression::call(
                Expression::register(2),
                vec![global("foo"), Expression::register(3)],
            ),
        )
    );
}
