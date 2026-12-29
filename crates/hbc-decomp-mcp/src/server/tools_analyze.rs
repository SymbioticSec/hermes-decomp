// Read and analysis MCP tools (decompile, disasm, xref, modules, dump, ...).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{tool, tool_router, ErrorData as McpError};

use hbc_decomp::opcode::BytecodeFormat;
use hbc_decomp::{
    BytecodeFile, ClosureInfo, DebugInfo, DecompileOptionsV2, IRBuilder, IRBuilderOptions,
};

use super::bounds::{parse_globs, parse_id_ranges, truncate_at_line};
use super::params::*;
use super::{HermesService, LoadedFile};

const MAX_HBC_FILE_BYTES: u64 = 256 * 1024 * 1024;

fn cap_tool_output(text: String) -> String {
    let bounded = truncate_at_line(text, MAX_TOOL_OUTPUT_CHARS);
    if bounded.truncated {
        format!(
            "{}\n\n[truncated: kept {} of {} chars]",
            bounded.text, bounded.kept_chars, bounded.total_chars
        )
    } else {
        bounded.text
    }
}

#[tool_router(router = analyze_router, vis = "pub(crate)")]
impl HermesService {
    #[tool(
        description = "Load a Hermes bytecode (.hbc) file for analysis. Must be called before any other tool."
    )]
    fn load_file(
        &self,
        Parameters(params): Parameters<LoadFileParams>,
    ) -> Result<CallToolResult, McpError> {
        // Parsing does not go through with_file, so it gets its own large stack
        // and catches panics cleanly.
        let path = params.path.clone();
        let meta = std::fs::metadata(&path)
            .map_err(|_| McpError::invalid_params("Failed to load HBC file", None))?;
        if !meta.is_file() {
            return Err(McpError::invalid_params("Failed to load HBC file", None));
        }
        if meta.len() > MAX_HBC_FILE_BYTES {
            return Err(McpError::invalid_params(
                format!(
                    "File exceeds maximum allowed size ({} MiB)",
                    MAX_HBC_FILE_BYTES / (1024 * 1024)
                ),
                None,
            ));
        }
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            hbc_decomp::run_with_large_stack(move || {
                let bytes = std::fs::read(&path)
                    .map_err(|_| McpError::invalid_params("Failed to load HBC file", None))?;
                let file = BytecodeFile::parse_auto(&bytes)
                    .map_err(|_| McpError::invalid_params("Failed to load HBC file", None))?;
                let (format, _) = BytecodeFormat::for_version_or_latest(file.header.version)
                    .map_err(|e| {
                        McpError::invalid_params(format!("Unsupported version: {e}"), None)
                    })?;
                Ok::<_, McpError>((bytes, file, format))
            })
        }))
        .map_err(|p| {
            McpError::internal_error(
                format!(
                    "Internal parse panic: {}",
                    super::format_panic_payload(p.as_ref())
                ),
                None,
            )
        })?;
        let (bytes, file, format) = parsed?;

        let info = format!(
            "Loaded: {}\nVersion: {}\nFunctions: {}\nStrings: {}",
            params.path, file.header.version, file.header.function_count, file.header.string_count,
        );

        let mut guard = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(LoadedFile {
            file,
            format,
            path: params.path,
            bytes,
            pipeline_ctx: None,
            pipeline_deep: false,
        });
        Ok(CallToolResult::success(vec![ContentBlock::text(info)]))
    }

    #[tool(description = "Get file header info: version, function count, string count, file path.")]
    fn file_info(&self) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let file = &loaded.file;
            let info = format!(
                "Path: {}\nVersion: {}\nFunctions: {}\nStrings: {}\nGlobal code: function 0",
                loaded.path,
                file.header.version,
                file.header.function_count,
                file.header.string_count,
            );
            Ok(CallToolResult::success(vec![ContentBlock::text(info)]))
        })
    }

    #[tool(
        description = "Decompile a function to JavaScript in light mode, fast and for one function. For full quality with IPA naming, closures and ESM, use decompile_function_full."
    )]
    fn decompile_function(
        &self,
        Parameters(params): Parameters<DecompileFunctionParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let opts = DecompileOptionsV2 {
                resolve_strings: true,
                include_offsets: params.show_offsets || params.assembly,
                propagate: params.propagate,
                simplify: params.simplify,
                recover_structures: params.recover_structures,
                assembly_mode: params.assembly,
                deep: false,
                stable: false,
                cascade: None,
            };
            let code = if params.resolve_closures {
                let closure_ctx = hbc_decomp::build_closure_context(&loaded.file, &loaded.format)
                    .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
                hbc_decomp::decompile_function_v2_with_context(
                    &loaded.file,
                    &loaded.format,
                    params.function_id,
                    &opts,
                    Some(&closure_ctx),
                )
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?
            } else {
                hbc_decomp::decompile_function_v2(
                    &loaded.file,
                    &loaded.format,
                    params.function_id,
                    &opts,
                )
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?
            };
            Ok(CallToolResult::success(vec![ContentBlock::text(code)]))
        })
    }

    #[tool(
        description = "Decompile a function with the full pipeline (IPA naming, closures, ESM imports/exports, async detection). Higher quality but builds the full pipeline on first use."
    )]
    fn decompile_function_full(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            if params.function_id >= loaded.file.header.function_count {
                return Err(McpError::invalid_params(
                    format!(
                        "Function {} not found (bundle has {} functions)",
                        params.function_id, loaded.file.header.function_count
                    ),
                    None,
                ));
            }
            loaded.ensure_pipeline(params.deep)?;
            let pipeline = loaded.pipeline_ctx.as_ref().unwrap();
            let code = pipeline.generate_function_code(&loaded.file, params.function_id);
            Ok(CallToolResult::success(vec![ContentBlock::text(code)]))
        })
    }

    #[tool(
        description = "Decompile the bundle with the full pipeline (IPA, closures, ESM), grouped by Metro module. Filtered and bounded: select modules with modules (id ranges), module_name / exclude_module_name (globs) or from_module + module_depth (dependency subtree), and cap the output with max_chars (default 2000000). Output above the cap is cut at a line boundary and a second block reports truncated, total_chars and kept_chars. Without a filter, orphan functions are included."
    )]
    fn decompile_all(
        &self,
        Parameters(params): Parameters<DecompileAllParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            // Warm the in-memory context (and its on-disk cache) so the filtered
            // render below is served from the cache instead of re-analyzing.
            loaded.ensure_pipeline(params.deep)?;
            let opts = DecompileOptionsV2 {
                deep: params.deep,
                ..DecompileOptionsV2::optimized()
            };
            let filter = hbc_decomp::ModuleFilter {
                id_ranges: parse_id_ranges(params.modules.as_deref()),
                name_globs: parse_globs(params.module_name.as_deref()),
                exclude_globs: parse_globs(params.exclude_module_name.as_deref()),
                from: params.from_module,
                depth: params.module_depth,
            };
            let cache_path = hbc_decomp::default_cache_path(std::path::Path::new(&loaded.path));
            let code = hbc_decomp::decompile_filtered_v2_cached(
                &loaded.file,
                &loaded.format,
                &opts,
                Some(&filter),
                &loaded.bytes,
                &cache_path,
            )
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?;

            let bounded = truncate_at_line(code, params.max_chars);
            let summary = serde_json::json!({
                "truncated": bounded.truncated,
                "total_chars": bounded.total_chars,
                "kept_chars": bounded.kept_chars,
                "max_chars": params.max_chars,
                "filtered": !filter.is_empty(),
            });
            Ok(CallToolResult::success(vec![
                ContentBlock::text(bounded.text),
                ContentBlock::text(summary.to_string()),
            ]))
        })
    }

    #[tool(description = "Get structured JSON IR of a function. Useful for programmatic analysis.")]
    fn get_ir_json(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let opts = DecompileOptionsV2::optimized();
            let ir = hbc_decomp::generate_ir(
                &loaded.file,
                &loaded.format,
                params.function_id,
                &opts,
                None,
                true,
            )
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            let json = serde_json::to_string_pretty(&ir)
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
        })
    }

    #[tool(description = "Disassemble a function to raw Hermes bytecode instructions.")]
    fn disassemble(
        &self,
        Parameters(params): Parameters<DisasmParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let options = hbc_decomp::DisasmOptions {
                show_offsets: params.show_offsets,
                show_labels: true,
                resolve_strings: true,
                enable_color: false,
            };
            let asm = hbc_decomp::disassemble_function(
                &loaded.file,
                &loaded.format,
                params.function_id,
                &options,
            )
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            Ok(CallToolResult::success(vec![ContentBlock::text(asm)]))
        })
    }

    #[tool(description = "Search for cross references to a string or function ID in the bytecode.")]
    fn xref_search(
        &self,
        Parameters(params): Parameters<XrefParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            if params.query.trim().is_empty() {
                return Err(McpError::invalid_params(
                    "xref_search query must not be empty",
                    None,
                ));
            }
            let file = &loaded.file;
            let format = &loaded.format;
            let results = match params.kind.as_str() {
                "function" => {
                    let fid = params
                        .query
                        .parse::<u32>()
                        .map_err(|_| McpError::invalid_params("Invalid function ID", None))?;
                    hbc_decomp::analysis::find_function_refs(file, format, fid)
                }
                "string" => hbc_decomp::analysis::find_string_xrefs(file, format, &params.query),
                other => {
                    return Err(McpError::invalid_params(
                        format!("Unknown xref kind '{other}'. Valid: 'string', 'function'"),
                        None,
                    ));
                }
            };

            let mut output = format!(
                "Found {} cross-references for '{}':\n",
                results.len(),
                params.query
            );
            for xref in &results {
                let name = file
                    .string_at(file.function_headers[xref.function_id as usize].function_name())
                    .map(|e| e.value.as_str())
                    .unwrap_or("<anonymous>");
                output.push_str(&format!(
                    "  Function {} ({}) at offset {:04x}: {}\n",
                    xref.function_id, name, xref.offset, xref.opcode
                ));
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(
                cap_tool_output(output),
            )]))
        })
    }

    #[tool(description = "List all Metro modules in the React Native bundle.")]
    fn list_modules(
        &self,
        Parameters(params): Parameters<ListModulesParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            // Use the full pipeline so module names and exports are populated
            // (the lightweight registry only runs detection, no naming/exports).
            loaded.ensure_pipeline(false)?;
            let registry = &loaded.pipeline_ctx.as_ref().unwrap().registry;
            let mut modules: Vec<_> = registry.modules.values().collect();
            modules.sort_by_key(|m| m.module_id);
            let limit = params.limit.unwrap_or(modules.len()).min(modules.len());

            let mut output = format!("Found {} Metro modules:\n", modules.len());
            for m in modules.iter().take(limit) {
                let name_str = m
                    .name
                    .as_deref()
                    .map(|n| format!(" - {n}"))
                    .unwrap_or_default();
                let export_count = m.exports.len();
                output.push_str(&format!(
                    "  Module {} (F{}){} deps: {:?} exports: {}\n",
                    m.module_id, m.function_id, name_str, m.dependencies, export_count
                ));
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
        })
    }

    #[tool(description = "Show dependency tree for a Metro module.")]
    fn module_deps(
        &self,
        Parameters(params): Parameters<ModuleDepsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            // Full pipeline so the tree carries real module names.
            loaded.ensure_pipeline(false)?;
            let registry = &loaded.pipeline_ctx.as_ref().unwrap().registry;
            let tree = registry.get_dependency_tree(params.module_id, params.depth);
            Ok(CallToolResult::success(vec![ContentBlock::text(
                tree.format(0),
            )]))
        })
    }

    #[tool(
        description = "Dump strings, function headers, or identifiers from the HBC file. Useful for finding API keys, endpoints, secrets."
    )]
    fn dump(&self, Parameters(params): Parameters<DumpParams>) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let file = &loaded.file;
            let mut output = String::new();
            match params.kind.as_str() {
                "functions" => {
                    for (i, fh) in file.function_headers.iter().enumerate() {
                        let name = file
                            .string_at(fh.function_name())
                            .map(|e| e.value.clone())
                            .unwrap_or_default();
                        output.push_str(&format!(
                            "Function {}: name=\"{}\" params={} regs={} size={}\n",
                            i,
                            name,
                            fh.param_count(),
                            fh.frame_size(),
                            fh.bytecode_size_in_bytes()
                        ));
                    }
                }
                "identifiers" => {
                    // Dump identifier hash entries
                    for (i, entry) in file.identifier_hashes.iter().enumerate() {
                        output.push_str(&format!("Identifier {i}: hash=0x{entry:08x}\n"));
                    }
                    if file.identifier_hashes.is_empty() {
                        output.push_str("No identifier hash table found.\n");
                    }
                }
                "all" => {
                    output.push_str(&format!("=== {} strings ===\n", file.header.string_count));
                    for i in 0..file.header.string_count {
                        if let Some(s) = file.string_at(i) {
                            output.push_str(&format!("{}: {}\n", i, s.value));
                        }
                    }
                    output.push_str(&format!(
                        "\n=== {} functions ===\n",
                        file.header.function_count
                    ));
                    for (i, fh) in file.function_headers.iter().enumerate() {
                        let name = file
                            .string_at(fh.function_name())
                            .map(|e| e.value.clone())
                            .unwrap_or_default();
                        output.push_str(&format!(
                            "Function {}: name=\"{}\" params={} regs={} size={}\n",
                            i,
                            name,
                            fh.param_count(),
                            fh.frame_size(),
                            fh.bytecode_size_in_bytes()
                        ));
                    }
                }
                "strings" => {
                    for i in 0..file.header.string_count {
                        if let Some(s) = file.string_at(i) {
                            output.push_str(&format!("{}: {}\n", i, s.value));
                        }
                    }
                }
                other => {
                    return Err(McpError::invalid_params(
                        format!(
                            "Unknown dump kind '{other}'. Valid: 'strings', 'functions', 'identifiers', 'all'"
                        ),
                        None,
                    ));
                }
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(
                cap_tool_output(output),
            )]))
        })
    }

    #[tool(description = "List supported Hermes bytecode versions (HBC 40 to 99).")]
    fn list_versions(&self) -> Result<CallToolResult, McpError> {
        let versions = hbc_decomp::opcode::available_versions();
        let list = versions
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Supported Hermes bytecode versions: HBC 40-99.\nAvailable opcode tables: {list}"
        ))]))
    }

    // --- New tools ---

    #[tool(
        description = "Analyze closure variable slots for a function. Shows what parent variables are captured via the environment chain."
    )]
    fn closures(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let opts = DecompileOptionsV2::optimized();
            let stmts = hbc_decomp::generate_ir(
                &loaded.file,
                &loaded.format,
                params.function_id,
                &opts,
                None,
                true,
            )
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?;

            let info = ClosureInfo::analyze(&stmts);
            if info.slots.is_empty() {
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Function {} has no closure variable slots.",
                    params.function_id
                ))]));
            }

            let mut output = format!(
                "Function {} closure slots ({} total):\n",
                params.function_id,
                info.slots.len()
            );
            for (slot, value) in &info.slots {
                let desc = match value {
                    hbc_decomp::ClosureSlotValue::Function { id, name } => {
                        let name_str = name
                            .as_deref()
                            .map(|n| format!(" name=\"{n}\""))
                            .unwrap_or_default();
                        format!("Function(id={id}{name_str})")
                    }
                    hbc_decomp::ClosureSlotValue::Constant(s) => format!("Constant(\"{s}\")"),
                    hbc_decomp::ClosureSlotValue::RegExp => "RegExp".to_string(),
                    hbc_decomp::ClosureSlotValue::Variable(s) => format!("Variable(\"{s}\")"),
                    hbc_decomp::ClosureSlotValue::Unknown => "Unknown".to_string(),
                };
                output.push_str(&format!("  slot {slot}: {desc}\n"));
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
        })
    }

    #[tool(
        description = "Analyze dead code in the bundle. Returns unreachable functions not called from any Metro module entry point."
    )]
    fn dead_code(&self) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let analysis = hbc_decomp::analyze_module(&loaded.file, &loaded.format)
                .map_err(|e| McpError::internal_error(format!("{e}"), None))?;

            let total = loaded.file.header.function_count;
            let dead_count = analysis.dead_code.len();
            let pct = if total > 0 {
                (dead_count as f64 / total as f64) * 100.0
            } else {
                0.0
            };

            let mut output = format!(
                "Dead code analysis: {dead_count} dead functions out of {total} total ({pct:.1}%)\n\n"
            );

            if dead_count > 0 {
                let mut dead_ids: Vec<_> = analysis.dead_code.iter().copied().collect();
                dead_ids.sort();
                for &fid in dead_ids.iter().take(200) {
                    let name = loaded
                        .file
                        .function_headers
                        .get(fid as usize)
                        .and_then(|h| loaded.file.string_at(h.function_name()))
                        .map(|e| e.value.as_str())
                        .unwrap_or("<anonymous>");
                    output.push_str(&format!("  Function {fid} ({name})\n"));
                }
                if dead_count > 200 {
                    output.push_str(&format!("  ... and {} more\n", dead_count - 200));
                }
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
        })
    }

    #[tool(
        description = "Show debug info (source locations, variable names, scope chain) for a function, if available in the bytecode."
    )]
    fn debug_info(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let offset = loaded.file.header.debug_info_offset;
            if offset == 0 || offset == u32::MAX {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    "No debug info available in this bytecode file.",
                )]));
            }

            let debug = DebugInfo::parse(&loaded.bytes, offset)
                .map_err(|e| McpError::internal_error(format!("Debug parse error: {e}"), None))?;

            let mut output = String::new();

            // Source locations for this function
            if let Some(locations) = debug.source_locations.get(&params.function_id) {
                output.push_str(&format!(
                    "Source locations for function {} ({} entries):\n",
                    params.function_id,
                    locations.len()
                ));
                for loc in locations {
                    output.push_str(&format!(
                        "  offset {:04x}: line {} col {}",
                        loc.bytecode_offset, loc.line, loc.column
                    ));
                    if let Some(scope) = loc.scope_offset {
                        output.push_str(&format!(" scope={scope}"));
                    }
                    output.push('\n');
                }
            } else {
                output.push_str(&format!(
                    "No source locations for function {}.\n",
                    params.function_id
                ));
            }

            // Scope descriptors
            if !debug.scope_descriptors.is_empty() {
                output.push_str(&format!(
                    "\nScope descriptors ({} total):\n",
                    debug.scope_descriptors.len()
                ));
                for scope in &debug.scope_descriptors {
                    output.push_str(&format!("  offset {}: ", scope.offset));
                    if let Some(parent) = scope.parent_offset {
                        output.push_str(&format!("parent={parent} "));
                    }
                    if !scope.names.is_empty() {
                        output.push_str(&format!("vars=[{}]", scope.names.join(", ")));
                    }
                    output.push('\n');
                }
            }

            if output.is_empty() {
                output
                    .push_str("Debug info section exists but contains no data for this function.");
            }

            Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
        })
    }

    #[tool(
        description = "Generate Graphviz DOT representation of a function's control flow graph. Paste output into graphviz.org to visualize."
    )]
    fn graphviz(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let options = IRBuilderOptions {
                resolve_strings: true,
                include_offsets: false,
                ..Default::default()
            };
            let mut builder = IRBuilder::new(&loaded.file, &loaded.format, options);
            let cfg = builder
                .build_function(params.function_id)
                .map_err(|e| McpError::internal_error(format!("IR build error: {e}"), None))?;

            let function_name = loaded
                .file
                .function_headers
                .get(params.function_id as usize)
                .and_then(|h| loaded.file.string_at(h.function_name()))
                .map(|e| e.value.clone())
                .unwrap_or_else(|| format!("f{}", params.function_id));

            let dot = hbc_decomp::ir::generate_dot(&cfg, &function_name);
            Ok(CallToolResult::success(vec![ContentBlock::text(dot)]))
        })
    }

    #[tool(
        description = "Decompile a Metro module with full analysis (IPA, closures, ESM imports/exports). Builds the full pipeline on first use."
    )]
    fn decompile_module(
        &self,
        Parameters(params): Parameters<DecompileModuleParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            loaded.ensure_pipeline(false)?;
            let pipeline = loaded.pipeline_ctx.as_ref().unwrap();
            let module = pipeline
                .registry
                .modules
                .get(&params.module_id)
                .ok_or_else(|| {
                    McpError::invalid_params(format!("Module {} not found", params.module_id), None)
                })?;
            let function_id = module.function_id;
            let code = pipeline.generate_function_code(&loaded.file, function_id);
            Ok(CallToolResult::success(vec![ContentBlock::text(code)]))
        })
    }

    #[tool(description = "List exports of a Metro module (exported names and their function IDs).")]
    fn module_exports(
        &self,
        Parameters(params): Parameters<ModuleExportsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file_mut(|loaded| {
            // Use the full pipeline for exports (basic registry may have empty exports
            // since export analysis needs full IR)
            loaded.ensure_pipeline(false)?;
            let pipeline = loaded.pipeline_ctx.as_ref().unwrap();
            let module = pipeline
                .registry
                .modules
                .get(&params.module_id)
                .ok_or_else(|| {
                    McpError::invalid_params(format!("Module {} not found", params.module_id), None)
                })?;

            let name_str = module
                .name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();

            if module.exports.is_empty() {
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Module {}{} has no detected exports.",
                    params.module_id, name_str
                ))]));
            }

            let mut output = format!(
                "Module {}{} exports ({} total):\n",
                params.module_id,
                name_str,
                module.exports.len()
            );
            let mut exports: Vec<_> = module.exports.iter().collect();
            exports.sort_by_key(|(name, _)| (*name).clone());
            for (name, &func_id) in &exports {
                let func_name = loaded
                    .file
                    .function_headers
                    .get(func_id as usize)
                    .and_then(|h| loaded.file.string_at(h.function_name()))
                    .map(|e| e.value.as_str())
                    .unwrap_or("<anonymous>");
                output.push_str(&format!(
                    "  export \"{name}\" -> function {func_id} ({func_name})\n"
                ));
            }
            Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
        })
    }

    #[tool(
        description = "Dump a structural table from the HBC file. Table kinds are cjs-modules, regexp, obj-shapes, function-sources, string-kinds, sections, big-int, array-buffer. Set json=true for machine readable output."
    )]
    fn dump_table(
        &self,
        Parameters(params): Parameters<DumpTableParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let kind = hbc_decomp::TableKind::parse(&params.kind).ok_or_else(|| {
                McpError::invalid_params(
                    format!(
                        "Unknown table kind '{}'. Valid: cjs-modules, regexp, obj-shapes, function-sources, string-kinds, sections, big-int, array-buffer",
                        params.kind
                    ),
                    None,
                )
            })?;
            let text = if params.json {
                let value = hbc_decomp::dump_table_json(&loaded.file, kind);
                serde_json::to_string_pretty(&value)
                    .map_err(|e| McpError::internal_error(format!("{e}"), None))?
            } else {
                hbc_decomp::dump_table(&loaded.file, kind)
            };
            Ok(CallToolResult::success(vec![ContentBlock::text(
                cap_tool_output(text),
            )]))
        })
    }

    #[tool(
        description = "Build the bundle call graph as caller to callee edges. Optionally restrict to the subgraph reachable from a function up to a depth, or emit Graphviz DOT."
    )]
    fn callgraph(
        &self,
        Parameters(params): Parameters<CallgraphParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let output = hbc_decomp::render_call_graph(
                &loaded.file,
                &loaded.format,
                params.function_id,
                params.depth,
                params.dot,
            )
            .map_err(|e| McpError::internal_error(format!("{e}"), None))?;
            Ok(CallToolResult::success(vec![ContentBlock::text(
                cap_tool_output(output),
            )]))
        })
    }

    #[tool(
        description = "Get a one line metadata banner for a function. It reports id, name, param count, frame size, register counts, bytecode size, offset, flags and exception handler count."
    )]
    fn function_info(
        &self,
        Parameters(params): Parameters<FunctionIdParams>,
    ) -> Result<CallToolResult, McpError> {
        self.with_file(|loaded| {
            let banner = hbc_decomp::function_info_banner(&loaded.file, params.function_id)
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!("Function {} not found", params.function_id),
                        None,
                    )
                })?;
            Ok(CallToolResult::success(vec![ContentBlock::text(banner)]))
        })
    }
}
