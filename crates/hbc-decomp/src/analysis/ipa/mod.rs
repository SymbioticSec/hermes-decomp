mod arg_hints;
mod body_hints;
mod error_string_hints;
mod graph;
mod hints_tables;
pub(crate) mod inference;
mod property_accesses;
pub(crate) mod resolution;
mod structs;
pub(crate) mod traversal;

use crate::ir::Statement;
use graph::CallGraph;
use inference::{is_generic_name, vote_on_names};
use std::collections::BTreeMap;
use std::collections::HashSet;

// Upper bound on parameter-slot vectors. Parameter indices come from parsed
// IR; a corrupt index could otherwise drive `vec![None; idx + 1]` / `resize`
// to allocate gigabytes and abort the process. No real function approaches
// this many parameters.
pub(crate) const MAX_PARAM_SLOTS: usize = 1 << 16;
pub use resolution::FunctionNameIndex;
pub use structs::GlobalAnalysis;

use super::metro::registry::MetroRegistry;

// Maximum iterations for fixed-point propagation via param_links.
// Convergence typically occurs in 2-5 iterations; 20 guarantees termination.
const MAX_PARAM_LINK_ITERATIONS: usize = 20;

// Generic type names derived from a parameter's body usage (string/array/etc.
// methods). `vote_on_names` rejects these as "generic", so they're only used as
// a last-resort fallback, a typed name (`str`, `obj`) reads better than `argN`.
fn is_type_fallback_name(name: &str) -> bool {
    matches!(
        name,
        "str" | "num" | "obj" | "arr" | "fn" | "flag" | "promise" | "items"
    )
}

pub fn run_ipa(
    functions: &BTreeMap<u32, Vec<Statement>>,
    metro_registry: &MetroRegistry,
    func_name_index: &FunctionNameIndex,
) -> GlobalAnalysis {
    let mut analysis = GlobalAnalysis {
        param_names: BTreeMap::new(),
        param_links: Vec::new(),
        graph: CallGraph::new(),
        dead_code: HashSet::new(),
    };
    let mut call_sites: BTreeMap<u32, Vec<Vec<Option<String>>>> = BTreeMap::new();
    let mut self_param_names: BTreeMap<u32, Vec<Vec<Option<String>>>> = BTreeMap::new();

    // Pass 1: Collect initial structural names and links
    let mut collect_ctx = traversal::CollectContext {
        graph: &mut analysis.graph,
        call_sites: &mut call_sites,
        self_param_names: &mut self_param_names,
        param_links: &mut analysis.param_links,
        metro_registry,
        func_name_index,
    };
    for (&func_id, stmts) in functions {
        traversal::collect_info(func_id, stmts, &mut collect_ctx);
    }
    // Explicitly end borrow of `analysis` fields through `collect_ctx`
    let _ = collect_ctx;

    // Type-only fallbacks (str/num/obj/...): voting rejects these as generic, but
    // a typed name still reads better than `argN`, so apply them last for params
    // that no semantic or propagated name ever filled. idx -> type name, first wins.
    let mut type_fallback: BTreeMap<u32, BTreeMap<usize, String>> = BTreeMap::new();

    // Pass 1b: Infer parameter names from body usage patterns
    for (&func_id, stmts) in functions {
        let body_hints = body_hints::infer_param_names_from_body(stmts);
        if !body_hints.is_empty() {
            let max_idx = (body_hints.iter().map(|(idx, _)| *idx).max().unwrap_or(0) as usize)
                .min(MAX_PARAM_SLOTS);
            let mut site = vec![None; max_idx + 1];
            for (idx, name) in body_hints {
                if (idx as usize) <= MAX_PARAM_SLOTS && is_type_fallback_name(&name) {
                    type_fallback
                        .entry(func_id)
                        .or_default()
                        .entry(idx as usize)
                        .or_insert_with(|| name.clone());
                }
                if site.get(idx as usize).is_none_or(|s| s.is_none()) && idx < site.len() as u32 {
                    site[idx as usize] = Some(name);
                }
            }
            self_param_names.entry(func_id).or_default().push(site);
        }
        // Pass 1c: Error-string hints (`throw new Error("… email …")` + param)
        let err_hints = error_string_hints::hints_from_error_strings(stmts);
        if !err_hints.is_empty() {
            let max_idx = err_hints.keys().copied().max().unwrap_or(0) as usize;
            if max_idx < MAX_PARAM_SLOTS {
                let mut site = vec![None; max_idx + 1];
                for (idx, names) in err_hints {
                    if let Some(name) = names.into_iter().next() {
                        if (idx as usize) < site.len() {
                            site[idx as usize] = Some(name);
                        }
                    }
                }
                self_param_names.entry(func_id).or_default().push(site);
            }
        }
    }

    // Initial vote based on bodies and call names
    for (&func_id, sites) in &call_sites {
        analysis
            .param_names
            .insert(func_id, vote_on_names(sites.clone()));
    }
    for (func_id, sites) in self_param_names {
        let structural = vote_on_names(sites);
        let existing = analysis
            .param_names
            .entry(func_id)
            .or_insert_with(|| vec![None; structural.len()]);
        for (i, name) in structural.into_iter().enumerate() {
            if i >= existing.len() {
                continue;
            }
            // A body-derived name fills an empty slot, and also overrides a callback
            // role guess (item, result, ...) from the call sites when the body found
            // a real name: the parameter's own usage is a better source than the
            // method that received it.
            let override_role = matches!(&name, Some(n) if !inference::is_callback_role_name(n))
                && matches!(&existing[i], Some(e) if inference::is_callback_role_name(e));
            let existing_placeholder = matches!(&existing[i], Some(e) if is_generic_name(e));
            if existing[i].is_none() || override_role || existing_placeholder {
                existing[i] = name;
            }
        }
    }

    // Index links by src and dst for faster lookup
    let mut links_by_src: BTreeMap<u32, Vec<structs::ParamLink>> = BTreeMap::new();
    let mut links_by_dst: BTreeMap<u32, Vec<structs::ParamLink>> = BTreeMap::new();

    for link in &analysis.param_links {
        links_by_src.entry(link.src_func).or_default().push(*link);
        links_by_dst.entry(link.dst_func).or_default().push(*link);
    }

    let post_order = analysis.graph.compute_post_order();
    let mut top_order = post_order.clone();
    top_order.reverse();

    // Pass 2: Propagate names across links using Topological Order
    // Iteration 1: Top-Down (Caller -> Callee)
    for &func_id in &top_order {
        let src_names = analysis
            .param_names
            .get(&func_id)
            .cloned()
            .unwrap_or_default();

        if let Some(links) = links_by_src.get(&func_id) {
            for link in links {
                if link.dst_param as usize >= MAX_PARAM_SLOTS {
                    continue;
                }
                if let Some(Some(name)) = src_names.get(link.src_param as usize) {
                    let entry = analysis.param_names.entry(link.dst_func).or_default();
                    if entry.len() <= link.dst_param as usize {
                        entry.resize(link.dst_param as usize + 1, None);
                    }

                    if entry[link.dst_param as usize].is_none() && !is_generic_name(name) {
                        entry[link.dst_param as usize] = Some(name.clone());
                    }
                }
            }
        }
    }

    // Iteration 2: Bottom-Up (Callee -> Caller)
    for &func_id in &post_order {
        let dst_names = analysis
            .param_names
            .get(&func_id)
            .cloned()
            .unwrap_or_default();

        if let Some(links) = links_by_dst.get(&func_id) {
            for link in links {
                if link.src_param as usize >= MAX_PARAM_SLOTS {
                    continue;
                }
                if let Some(Some(name)) = dst_names.get(link.dst_param as usize) {
                    let entry = analysis.param_names.entry(link.src_func).or_default();
                    if entry.len() <= link.src_param as usize {
                        entry.resize(link.src_param as usize + 1, None);
                    }

                    if entry[link.src_param as usize].is_none() && !is_generic_name(name) {
                        entry[link.src_param as usize] = Some(name.clone());
                    }
                }
            }
        }
    }

    // Iteration 3: Final Sweep (Fixed-point propagation via param_links)
    // Propagates names across function boundaries via param_links until no changes occur.
    for _ in 0..MAX_PARAM_LINK_ITERATIONS {
        let mut changes = false;
        let mut updates = Vec::new();

        for link in &analysis.param_links {
            if let Some(src_names) = analysis.param_names.get(&link.src_func) {
                if let Some(Some(name)) = src_names.get(link.src_param as usize) {
                    if !is_generic_name(name) {
                        updates.push((link.dst_func, link.dst_param as usize, name.clone()));
                    }
                }
            }

            if let Some(dst_names) = analysis.param_names.get(&link.dst_func) {
                if let Some(Some(name)) = dst_names.get(link.dst_param as usize) {
                    if !is_generic_name(name) {
                        updates.push((link.src_func, link.src_param as usize, name.clone()));
                    }
                }
            }
        }

        // One anchored name copied into every empty linked slot is how a single
        // identifier ended up on unrelated functions. A real forward touches a
        // handful of callees. A name queued for more destinations than this in
        // one sweep is a broadcast, and it is not applied.
        const MAX_LINK_FANOUT: usize = 8;
        let mut fanout: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (id, idx, name) in &updates {
            let empty = match analysis.param_names.get(id) {
                None => true,
                Some(entry) => entry.get(*idx).and_then(|s| s.as_ref()).is_none(),
            };
            if empty {
                *fanout.entry(name.clone()).or_default() += 1;
            }
        }
        for (id, idx, name) in updates {
            if fanout.get(&name).copied().unwrap_or(0) > MAX_LINK_FANOUT {
                continue;
            }
            let entry = analysis.param_names.entry(id).or_default();
            if entry.len() <= idx {
                entry.resize(idx + 1, None);
            }

            let current_is_none = entry[idx].is_none();
            if current_is_none {
                entry[idx] = Some(name);
                changes = true;
            }
        }

        if !changes {
            break;
        }
    }

    // Pass 4: type-name fallback for params no name ever reached. Dedupe within
    // each function (two `str` params would be `function(str, str)`, a syntax
    // error), and never collide with a name already chosen for another param.
    for (func_id, idx_names) in type_fallback {
        let entry = analysis.param_names.entry(func_id).or_default();
        let mut used: HashSet<String> = entry.iter().flatten().cloned().collect();
        let mut sorted: Vec<(usize, String)> = idx_names.into_iter().collect();
        sorted.sort_by_key(|(idx, _)| *idx);
        for (idx, base) in sorted {
            if entry.len() <= idx {
                entry.resize(idx + 1, None);
            }
            if entry[idx].is_some() {
                continue;
            }
            let mut name = base.clone();
            let mut n = 2;
            while used.contains(&name) {
                name = format!("{base}{n}");
                n += 1;
            }
            used.insert(name.clone());
            entry[idx] = Some(name);
        }
    }

    // Detect Dead Code: reachability must follow both direct calls AND closure /
    // function references (CreateClosure, exports, callbacks, async helpers, class
    // methods). Walking only `analysis.graph.calls` misses closures and marks ~92%
    // of a real React Native bundle as dead.
    let mut roots = Vec::new();
    for module in metro_registry.modules.values() {
        roots.push(module.function_id);
        for &export_fid in module.exports.values() {
            roots.push(export_fid);
        }
    }
    if !roots.contains(&0) && functions.contains_key(&0) {
        roots.push(0);
    }

    let mut reach_edges: BTreeMap<u32, Vec<u32>> = analysis.graph.calls.clone();
    for (&fid, stmts) in functions {
        let refs = collect_function_refs_in_stmts(stmts);
        if !refs.is_empty() {
            reach_edges.entry(fid).or_default().extend(refs);
        }
    }
    let reachable = bfs_reachable(&reach_edges, &roots);
    let all_funcs: HashSet<u32> = functions.keys().cloned().collect();
    analysis.dead_code = all_funcs.difference(&reachable).cloned().collect();

    // Diagnostics: report unresolved parameter slots so `--log ipa=trace` shows
    // where naming stopped. An unresolved slot is NOT automatically a bug: Hermes
    // stores parameter names only in `-g3` debug scope descriptors, which stripped
    // production bundles omit, so a parameter with no data-flow anchor (a property
    // key, string literal, or resolvable call site) has no name source in the
    // bytecode at all. For those, argN is correct, exactly as the reference
    // decompiler emits raw registers. We separate the slots by whether the
    // parameter is even referenced, but a referenced-yet-unresolved slot may be
    // either a missed anchor OR a genuinely anchorless value; distinguishing the
    // two needs the debug info / a full chain-walk, not available here.
    if log::log_enabled!(target: "ipa", log::Level::Trace) {
        let (mut resolved, mut used_unresolved, mut unreferenced) = (0usize, 0usize, 0usize);
        for (fid, names) in &analysis.param_names {
            let body = functions.get(fid);
            for (i, n) in names.iter().enumerate() {
                if n.is_some() {
                    resolved += 1;
                    continue;
                }
                let used = body.is_some_and(|stmts| param_is_referenced(stmts, i as u32));
                if used {
                    used_unresolved += 1;
                    log::trace!(target: "ipa", "unresolved param {i} of fn{fid}: used in body, no name source recovered (missed anchor or genuinely anchorless)");
                } else {
                    unreferenced += 1;
                    log::trace!(target: "ipa", "unresolved param {i} of fn{fid}: never referenced, argN is correct");
                }
            }
        }
        log::trace!(
            target: "ipa",
            "param naming summary: {resolved} named, {used_unresolved} used but unresolved (no recovered name source), {unreferenced} unreferenced"
        );
    }

    analysis
}

// Whether parameter `idx` is referenced anywhere in a function body. Used only by
// the `--log ipa=trace` diagnostics to tell a broken naming chain (the parameter
// is used, so a name should have reached it) from an exhausted one (never used).
fn param_is_referenced(stmts: &[Statement], idx: u32) -> bool {
    use crate::ir::{Expression, Value, Visitor};
    struct Find {
        idx: u32,
        found: bool,
    }
    impl<'a> Visitor<'a> for Find {
        fn visit_expression(&mut self, e: &'a Expression) {
            if let Expression::Value(Value::Parameter(i)) = e {
                if *i == self.idx {
                    self.found = true;
                }
            }
            self.walk_expression(e);
        }
    }
    let mut f = Find { idx, found: false };
    for s in stmts {
        f.visit_statement(s);
    }
    f.found
}

fn collect_function_refs_in_stmts(stmts: &[Statement]) -> Vec<u32> {
    use crate::ir::{Expression, Visitor};
    struct RefCollector {
        refs: Vec<u32>,
    }
    impl<'a> Visitor<'a> for RefCollector {
        fn visit_expression(&mut self, e: &'a Expression) {
            if let Expression::Function { id, .. } = e {
                self.refs.push(id.0);
            }
            self.walk_expression(e);
        }
    }
    let mut c = RefCollector { refs: Vec::new() };
    for s in stmts {
        c.visit_statement(s);
    }
    c.refs
}

fn bfs_reachable(edges: &BTreeMap<u32, Vec<u32>>, roots: &[u32]) -> HashSet<u32> {
    let mut visited = HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    for &r in roots {
        if visited.insert(r) {
            queue.push_back(r);
        }
    }
    while let Some(curr) = queue.pop_front() {
        if let Some(nexts) = edges.get(&curr) {
            for &n in nexts {
                if visited.insert(n) {
                    queue.push_back(n);
                }
            }
        }
    }
    visited
}
