// Each test builds a control flow graph, recovers its structure, and runs both.
// A block `n` calls `b(n)`, and its branch or switch reads a variable of its
// own, so a run is the list of blocks that called and what was decided where.

use super::StructureAnalysis;
use crate::ir::{
    AssignTarget, BinaryOp, Binding, BlockId, CfgExceptionHandler, Constant, Expression,
    PropertyKey, Statement, Terminator, UnaryOp, Value, CFG,
};
use std::collections::HashMap;

const LIMIT: usize = 200;

fn var(name: &str) -> Expression {
    Expression::Value(Value::Binding(Binding::Variable(name.to_string())))
}

fn int(n: u32) -> Expression {
    Expression::constant(Constant::Integer(n as i32))
}

fn call(id: u32) -> Statement {
    Statement::Expr(Expression::call(var("b"), vec![int(id)]))
}

fn graph(blocks: u32) -> CFG {
    let mut cfg = CFG::new();
    for _ in 1..blocks {
        cfg.create_block();
    }
    cfg
}

fn end(cfg: &mut CFG, id: u32, terminator: Terminator) {
    if let Some(block) = cfg.get_mut(BlockId(id)) {
        block.set_terminator(terminator);
    }
}

fn branch(cfg: &mut CFG, id: u32, yes: u32, no: u32) {
    let terminator = Terminator::Branch {
        condition: var(&format!("c{id}")),
        true_target: BlockId(yes),
        false_target: BlockId(no),
    };
    end(cfg, id, terminator);
}

fn jump(cfg: &mut CFG, id: u32, to: u32) {
    end(cfg, id, Terminator::Jump(BlockId(to)));
}

fn calls(cfg: &mut CFG, ids: impl IntoIterator<Item = u32>) {
    for id in ids {
        if let Some(block) = cfg.get_mut(BlockId(id)) {
            block.push(call(id));
        }
    }
}

// Answers the same questions the same way on both sides of a comparison: what
// block `n` decides the k-th time it is asked depends on nothing else.
struct World {
    seed: u64,
    asked: HashMap<String, u64>,
    trace: Vec<u32>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            seed,
            asked: HashMap::new(),
            trace: Vec::new(),
        }
    }

    fn answer(&mut self, name: &str) -> u64 {
        let times = self.asked.entry(name.to_string()).or_default();
        *times += 1;
        let mut random = Random(self.seed ^ (*times << 32));
        for byte in name.bytes() {
            random.0 ^= u64::from(byte);
            random.next();
        }
        random.next()
    }

    fn test(&mut self, e: &Expression) -> bool {
        match e {
            Expression::Value(Value::Constant(Constant::Bool(b))) => *b,
            Expression::Value(Value::Binding(Binding::Variable(name))) => {
                self.answer(name) % 2 == 0
            }
            Expression::Unary {
                op: UnaryOp::Not,
                operand,
            } => !self.test(operand),
            Expression::Binary {
                op: BinaryOp::LogicalAnd,
                left,
                right,
            } => self.test(left) && self.test(right),
            Expression::Binary {
                op: BinaryOp::LogicalOr,
                left,
                right,
            } => self.test(left) || self.test(right),
            other => panic!("unexpected condition {other:?}"),
        }
    }

    fn select(&mut self, e: &Expression) -> Expression {
        let Expression::Value(Value::Binding(Binding::Variable(name))) = e else {
            panic!("unexpected switch value {e:?}");
        };
        int((self.answer(name) % 5) as u32)
    }

    fn run_call(&mut self, stmt: &Statement) {
        if let Statement::Expr(Expression::Call { arguments, .. }) = stmt {
            if let Some(Expression::Value(Value::Constant(Constant::Integer(id)))) =
                arguments.first()
            {
                self.trace.push(*id as u32);
            }
        }
    }

    fn run_graph(&mut self, cfg: &CFG) {
        let mut at = cfg.entry;
        for _ in 0..LIMIT * 10 {
            let block = cfg.get(at).expect("jump to a missing block");
            for stmt in &block.statements {
                self.run_call(stmt);
            }
            at = match &block.terminator {
                Terminator::Jump(to) => *to,
                Terminator::Branch {
                    condition,
                    true_target,
                    false_target,
                } => {
                    if self.test(condition) {
                        *true_target
                    } else {
                        *false_target
                    }
                }
                Terminator::Switch {
                    value,
                    cases,
                    default,
                } => {
                    let value = self.select(value);
                    cases
                        .iter()
                        .find(|(case, _)| *case == value)
                        .map_or(*default, |(_, to)| *to)
                }
                _ => return,
            };
            if self.trace.len() > LIMIT {
                return;
            }
        }
    }

    fn run(&mut self, stmts: &[Statement]) -> Flow {
        let mut label: Option<&str> = None;
        for stmt in stmts {
            if let Statement::Comment(text) = stmt {
                label = text.strip_suffix(':');
                continue;
            }
            let flow = self.run_one(stmt, label.take());
            if flow != Flow::Next {
                return flow;
            }
        }
        Flow::Next
    }

    fn run_one(&mut self, stmt: &Statement, label: Option<&str>) -> Flow {
        let own = |l: &Option<String>| l.is_none() || l.as_deref() == label;
        match stmt {
            Statement::Return(_) | Statement::Throw(_) => Flow::End,
            Statement::Break(l) => Flow::Break(l.clone()),
            Statement::Continue(l) => Flow::Continue(l.clone()),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                if self.test(condition) {
                    self.run(then_body)
                } else {
                    self.run(else_body)
                }
            }
            Statement::While { condition, body } => {
                for _ in 0..LIMIT * 10 {
                    if self.trace.len() > LIMIT {
                        return Flow::End;
                    }
                    if !self.test(condition) {
                        return Flow::Next;
                    }
                    match self.run(body) {
                        Flow::Next => {}
                        Flow::Continue(l) if own(&l) => {}
                        Flow::Break(l) if own(&l) => return Flow::Next,
                        other => return other,
                    }
                }
                Flow::End
            }
            Statement::DoWhile { body, condition } => {
                for _ in 0..LIMIT * 10 {
                    let flow = self.run(body);
                    if flow != Flow::Next {
                        return flow;
                    }
                    if self.trace.len() > LIMIT {
                        return Flow::End;
                    }
                    if !self.test(condition) {
                        return Flow::Next;
                    }
                }
                Flow::End
            }
            Statement::Switch {
                discriminant,
                cases,
                default,
            } => {
                let value = self.select(discriminant);
                let body = cases
                    .iter()
                    .find(|(case, _)| *case == value)
                    .map(|(_, body)| body)
                    .or(default.as_ref());
                match body.map_or(Flow::Next, |body| self.run(body)) {
                    Flow::Break(None) => Flow::Next,
                    other => other,
                }
            }
            Statement::Block(body) => match self.run(body) {
                Flow::Break(Some(l)) if Some(l.as_str()) == label => Flow::Next,
                other => other,
            },
            // A test whose two ways lead to the same place.
            Statement::Expr(e @ Expression::Value(_)) => {
                self.test(e);
                Flow::Next
            }
            other => {
                self.run_call(other);
                Flow::Next
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Flow {
    Next,
    Break(Option<String>),
    Continue(Option<String>),
    End,
}

fn recovered(cfg: &CFG) -> Vec<Statement> {
    StructureAnalysis::analyze(cfg).root.to_statements(cfg)
}

fn assert_same_runs(cfg: &CFG, name: &str) {
    let stmts = recovered(cfg);
    assert!(
        !format!("{stmts:?}").contains("control continues at"),
        "{name}: a path was cut short"
    );
    for seed in 0..24 {
        let mut expected = World::new(seed);
        expected.run_graph(cfg);
        let mut actual = World::new(seed);
        actual.run(&stmts);
        // A run cut off by the limit may stop a few calls apart.
        let both = if expected.trace.len() > LIMIT {
            expected.trace.len().min(actual.trace.len()).max(LIMIT)
        } else {
            expected.trace.len().max(actual.trace.len())
        };
        let clip = |t: &[u32]| t[..t.len().min(both)].to_vec();
        assert_eq!(
            clip(&actual.trace),
            clip(&expected.trace),
            "{name}, seed {seed}:\n{stmts:#?}"
        );
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick(&mut self, from: &[u32]) -> u32 {
        from[self.below(from.len())]
    }
}

// Compiles a random program the way hermesc does: tests short-circuit through
// blocks of their own, and jumps to a jump go straight to its target.
struct Program {
    random: Random,
    cfg: CFG,
    next: u32,
}

impl Program {
    fn block(&mut self) -> u32 {
        let id = self.next;
        if id > 0 {
            self.cfg.create_block();
        }
        self.next += 1;
        if self.random.chance(70) {
            for _ in 0..=self.random.below(3) {
                calls(&mut self.cfg, [id]);
            }
        }
        id
    }

    fn test(&mut self, at: u32, yes: u32, no: u32, depth: usize) {
        if depth < 3 && self.random.chance(30) {
            let second = self.block();
            if self.random.chance(50) {
                self.test(at, second, no, depth + 1);
            } else {
                self.test(at, yes, second, depth + 1);
            }
            self.test(second, yes, no, depth + 1);
        } else {
            branch(&mut self.cfg, at, yes, no);
        }
    }

    fn body(&mut self, at: u32, depth: usize, loops: &[u32], exits: &[u32]) -> Option<u32> {
        let mut at = at;
        for _ in 0..=self.random.below(3) {
            at = self.statement(at, depth, loops, exits)?;
        }
        Some(at)
    }

    fn body_to(&mut self, at: u32, depth: usize, loops: &[u32], exits: &[u32], next: u32) {
        if let Some(last) = self.body(at, depth, loops, exits) {
            jump(&mut self.cfg, last, next);
        }
    }

    // One statement after block `at`. Returns the block that follows it.
    fn statement(&mut self, at: u32, depth: usize, loops: &[u32], exits: &[u32]) -> Option<u32> {
        let with = |list: &[u32], more: u32| [list, &[more]].concat();
        if depth == 0 || self.random.chance(20) {
            match self.random.below(10) {
                0 | 1 => {
                    end(&mut self.cfg, at, Terminator::Return(None));
                    return None;
                }
                2 | 3 if !exits.is_empty() => {
                    let to = self.random.pick(exits);
                    jump(&mut self.cfg, at, to);
                    return None;
                }
                4 if !loops.is_empty() => {
                    let to = self.random.pick(loops);
                    jump(&mut self.cfg, at, to);
                    return None;
                }
                _ => {}
            }
            let next = self.block();
            jump(&mut self.cfg, at, next);
            return Some(next);
        }
        let depth = depth - 1;
        match self.random.below(10) {
            0..=4 => {
                let (then_, else_, next) = (self.block(), self.block(), self.block());
                if self.random.chance(40) {
                    self.test(at, then_, next, 0);
                    end(&mut self.cfg, else_, Terminator::Return(None));
                } else {
                    self.test(at, then_, else_, 0);
                    self.body_to(else_, depth, loops, exits, next);
                }
                self.body_to(then_, depth, loops, exits, next);
                Some(next)
            }
            5..=7 => {
                let (top, bottom, next) = (self.block(), self.block(), self.block());
                let exits = with(exits, next);
                if self.random.chance(50) {
                    // `while`: tested at the top.
                    jump(&mut self.cfg, at, top);
                    self.test(top, bottom, next, 0);
                    self.body_to(bottom, depth, &with(loops, top), &exits, top);
                } else {
                    // `do..while`, with or without a guard: tested at the bottom.
                    if self.random.chance(50) {
                        self.test(at, top, next, 0);
                    } else {
                        jump(&mut self.cfg, at, top);
                    }
                    self.body_to(top, depth, &with(loops, bottom), &exits, bottom);
                    self.test(bottom, top, next, 0);
                }
                Some(next)
            }
            _ => {
                let next = self.block();
                let targets: Vec<u32> = (0..2 + self.random.below(3))
                    .map(|_| self.block())
                    .collect();
                let cases = targets
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (int(i as u32), BlockId(*t)))
                    .collect();
                let last = targets[targets.len() - 1];
                let default = if self.random.chance(50) { next } else { last };
                let terminator = Terminator::Switch {
                    value: var(&format!("s{at}")),
                    cases,
                    default: BlockId(default),
                };
                end(&mut self.cfg, at, terminator);
                let exits = with(exits, next);
                for (i, &target) in targets.iter().enumerate() {
                    // Some cases fall through to the one below.
                    let falls = self.random.chance(40);
                    let to = targets.get(i + 1).copied().filter(|_| falls);
                    self.body_to(target, depth, loops, &exits, to.unwrap_or(next));
                }
                Some(next)
            }
        }
    }

    fn compile(seed: u64) -> CFG {
        let mut program = Program {
            random: Random(seed),
            cfg: CFG::new(),
            next: 0,
        };
        let entry = program.block();
        let depth = 1 + program.random.below(4);
        if let Some(last) = program.body(entry, depth, &[], &[]) {
            end(&mut program.cfg, last, Terminator::Return(None));
        }
        thread_jumps(&mut program.cfg);
        program.cfg
    }
}

fn thread_jumps(cfg: &mut CFG) {
    let empty: HashMap<BlockId, BlockId> = cfg
        .blocks()
        .filter_map(|b| match b.terminator {
            Terminator::Jump(to) if b.statements.is_empty() && to != b.id => Some((b.id, to)),
            _ => None,
        })
        .collect();
    let target = |mut id: BlockId| {
        for _ in 0..5 {
            match empty.get(&id) {
                Some(&to) => id = to,
                None => break,
            }
        }
        id
    };
    for block in cfg.blocks_mut() {
        match &mut block.terminator {
            Terminator::Jump(to) => *to = target(*to),
            Terminator::Branch {
                true_target,
                false_target,
                ..
            } => {
                *true_target = target(*true_target);
                *false_target = target(*false_target);
            }
            Terminator::Switch { cases, default, .. } => {
                for (_, to) in cases {
                    *to = target(*to);
                }
                *default = target(*default);
            }
            _ => {}
        }
    }
}

#[test]
fn random_programs_run_the_same_after_recovery() {
    for seed in 0..600 {
        assert_same_runs(&Program::compile(seed), &format!("program {seed}"));
    }
}

#[test]
fn an_or_test_keeps_its_second_operand() {
    // if (c0 || c1) b(2); b(3);
    let mut cfg = graph(4);
    branch(&mut cfg, 0, 2, 1);
    branch(&mut cfg, 1, 2, 3);
    calls(&mut cfg, [2, 3]);
    jump(&mut cfg, 2, 3);
    end(&mut cfg, 3, Terminator::Return(None));

    assert_same_runs(&cfg, "or");
    let stmts = recovered(&cfg);
    let Some(Statement::If { condition, .. }) = stmts.first() else {
        panic!("expected one `if`, got {stmts:#?}");
    };
    assert_eq!(
        *condition,
        Expression::binary(BinaryOp::LogicalOr, var("c0"), var("c1"))
    );
}

#[test]
fn a_case_that_falls_through_runs_the_next_one() {
    // switch (s0) { case 0: b(1); case 1: b(2); break; case 2: return b(3); } b(4);
    let mut cfg = graph(5);
    let terminator = Terminator::Switch {
        value: var("s0"),
        cases: vec![
            (int(0), BlockId(1)),
            (int(1), BlockId(2)),
            (int(2), BlockId(3)),
        ],
        default: BlockId(4),
    };
    end(&mut cfg, 0, terminator);
    calls(&mut cfg, 1..5);
    jump(&mut cfg, 1, 2);
    jump(&mut cfg, 2, 4);
    end(&mut cfg, 3, Terminator::Return(None));
    end(&mut cfg, 4, Terminator::Return(None));
    assert_same_runs(&cfg, "fallthrough");
}

#[test]
fn a_loop_header_is_run_before_every_test() {
    // while ((b(1), c1)) b(2);
    let mut cfg = graph(4);
    jump(&mut cfg, 0, 1);
    branch(&mut cfg, 1, 2, 3);
    jump(&mut cfg, 2, 1);
    end(&mut cfg, 3, Terminator::Return(None));
    calls(&mut cfg, [1, 2, 3]);
    assert_same_runs(&cfg, "header");
}

#[test]
fn a_loop_bound_the_body_can_change_is_read_in_the_test() {
    // while (0 < q.length) b(2);
    let register = Expression::register;
    let mut cfg = graph(4);
    jump(&mut cfg, 0, 1);
    let test = Expression::binary(BinaryOp::Lt, int(0), register(5));
    if let Some(header) = cfg.get_mut(BlockId(1)) {
        header.push(Statement::assign_reg(
            5,
            Expression::member(var("q"), "length"),
        ));
        header.set_terminator(Terminator::Branch {
            condition: test,
            true_target: BlockId(2),
            false_target: BlockId(3),
        });
    }
    calls(&mut cfg, [2]);
    jump(&mut cfg, 2, 1);
    end(&mut cfg, 3, Terminator::Return(None));

    let stmts = recovered(&cfg);
    let condition = stmts.iter().find_map(|s| match s {
        Statement::While { condition, .. } => Some(condition),
        _ => None,
    });
    assert_eq!(
        condition,
        Some(&Expression::binary(
            BinaryOp::Lt,
            int(0),
            Expression::member(var("q"), "length")
        )),
        "{stmts:#?}"
    );
}

#[test]
fn a_key_fetch_stays_in_front_of_its_loop() {
    // `detect_for_in_loops` needs `cur = keys[i]` before the `while`.
    let register = Expression::register;
    let undefined = || Expression::constant(Constant::Undefined);
    let mut cfg = graph(4);
    if let Some(entry) = cfg.get_mut(BlockId(0)) {
        entry.push(Statement::assign_reg(
            1,
            Expression::call(Expression::member(var("Object"), "keys"), vec![var("o")]),
        ));
    }
    jump(&mut cfg, 0, 1);
    if let Some(header) = cfg.get_mut(BlockId(1)) {
        header.push(Statement::assign_reg(
            2,
            Expression::index(register(1), register(3)),
        ));
        header.set_terminator(Terminator::Branch {
            condition: Expression::binary(BinaryOp::StrictEq, register(2), undefined()),
            true_target: BlockId(3),
            false_target: BlockId(2),
        });
    }
    jump(&mut cfg, 2, 1);
    end(&mut cfg, 3, Terminator::Return(None));

    let stmts = recovered(&cfg);
    let fetch = stmts.iter().position(|s| {
        matches!(
            s,
            Statement::Assign {
                target: AssignTarget::Binding(Binding::Register(2)),
                value: Expression::Member {
                    property: PropertyKey::Computed(_),
                    ..
                },
            }
        )
    });
    let test = stmts
        .iter()
        .position(|s| matches!(s, Statement::While { .. }));
    assert!(fetch.is_some() && fetch < test, "{stmts:#?}");
}

#[test]
fn the_code_after_a_try_with_a_return_in_it_follows_the_catch() {
    // try { b(1); if (c1) return; } catch (e) { b(4); } b(5);
    let mut cfg = graph(6);
    jump(&mut cfg, 0, 1);
    branch(&mut cfg, 1, 2, 3);
    end(&mut cfg, 2, Terminator::Return(None));
    jump(&mut cfg, 3, 5);
    jump(&mut cfg, 4, 5);
    end(&mut cfg, 5, Terminator::Return(None));
    calls(&mut cfg, [1, 4, 5]);
    cfg.exception_handlers.push(CfgExceptionHandler {
        try_block_start: BlockId(1),
        catch_block: BlockId(4),
        try_blocks: vec![BlockId(1), BlockId(3)],
    });

    let stmts = recovered(&cfg);
    let Some(at) = stmts
        .iter()
        .position(|s| matches!(s, Statement::TryCatch { .. }))
    else {
        panic!("no try in {stmts:#?}");
    };
    assert!(stmts[at + 1..].contains(&call(5)), "{stmts:#?}");
    let Statement::TryCatch { catch_body, .. } = &stmts[at] else {
        unreachable!();
    };
    assert!(catch_body.contains(&call(4)) && !catch_body.contains(&call(5)));
}
