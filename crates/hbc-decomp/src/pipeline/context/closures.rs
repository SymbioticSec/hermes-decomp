// Closure re-analysis + IR resolve for all functions.
use super::PipelineContext;
use crate::analysis::ClosureContext;
use crate::ir::Statement;
use std::collections::BTreeMap;

impl PipelineContext {
    /// Resolve `ClosureVar` nodes using the closure context slot maps.
    ///
    /// `reanalyze`: when true, rebuild slot maps + parent edges from the current
    /// IR (must still contain `Binding::ClosureVar` targets / raw env stores).
    /// Use this on the **first** resolve pass only. A second pass after variables are
    /// already renamed must set `reanalyze: false` — re-scanning then would drop
    /// env-slot stores (they became plain `Variable` names) and wipe parent maps.
    pub(super) fn resolve_all_closures(
        all_ir: &mut BTreeMap<u32, Vec<Statement>>,
        closure_ctx: &mut ClosureContext,
        reanalyze: bool,
        prepare: impl FnOnce(&mut ClosureContext),
    ) {
        if reanalyze {
            closure_ctx.reanalyze_all(all_ir);
        }
        prepare(closure_ctx);
        if reanalyze {
            // Metro/IPA may have renamed factory slots after reanalyze.
            closure_ctx.enrich_function_slot_names();
        }

        if all_ir
            .values()
            .any(|stmts| Self::body_has_closure_var(stmts))
        {
            crate::transforms::name_closure_vars(all_ir, closure_ctx);
        }
    }

    fn body_has_closure_var(stmts: &[Statement]) -> bool {
        use crate::ir::{AssignTarget, Binding, Visitor};
        struct HasClosure(bool);
        impl Visitor<'_> for HasClosure {
            fn visit_expression(&mut self, e: &crate::ir::Expression) {
                if matches!(
                    e,
                    crate::ir::Expression::Value(crate::ir::Value::Binding(
                        Binding::ClosureVar { .. }
                    ))
                ) {
                    self.0 = true;
                    return;
                }
                if !self.0 {
                    self.walk_expression(e);
                }
            }
            fn visit_assign_target(&mut self, t: &AssignTarget) {
                if matches!(t, AssignTarget::Binding(Binding::ClosureVar { .. })) {
                    self.0 = true;
                    return;
                }
                if !self.0 {
                    self.walk_assign_target(t);
                }
            }
        }
        let mut v = HasClosure(false);
        for s in stmts {
            v.visit_statement(s);
            if v.0 {
                return true;
            }
        }
        false
    }
}
