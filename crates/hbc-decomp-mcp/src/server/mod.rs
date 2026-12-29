// MCP server for the Hermes decompiler. Split into: `params` (tool parameter
// types), `tools_analyze` (read and analysis tools), `tools_write` (write path
// and RE tools). Each tool group builds its own router; `new` merges them.

mod bounds;
mod params;
mod tools_analyze;
mod tools_write;

use rmcp::ErrorData as McpError;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    model::{ServerCapabilities, ServerInfo},
    tool_handler, ServerHandler,
};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use hbc_decomp::opcode::BytecodeFormat;
use hbc_decomp::{BytecodeFile, DecompileOptionsV2, PipelineContext};

/// Policy restricting where MCP write tools may write files.
#[derive(Debug, Clone, Default)]
pub struct WritePolicy {
    /// If set, every write target must resolve inside this directory.
    pub allow_write_dir: Option<PathBuf>,
    /// If false (default), refuse to overwrite existing files.
    pub allow_overwrite: bool,
}

pub(crate) struct LoadedFile {
    pub(crate) file: BytecodeFile,
    pub(crate) format: BytecodeFormat,
    pub(crate) path: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) pipeline_ctx: Option<PipelineContext>,
    // Whether the cached `pipeline_ctx` was built in deep naming mode, so a request
    // that toggles deep rebuilds instead of returning the wrong-mode context.
    pub(crate) pipeline_deep: bool,
}

pub struct HermesService {
    loaded: Mutex<Option<LoadedFile>>,
    write_policy: WritePolicy,
    tool_router: ToolRouter<Self>,
}

impl Default for HermesService {
    fn default() -> Self {
        Self::with_policy(WritePolicy::default())
    }
}

impl HermesService {
    pub fn with_policy(write_policy: WritePolicy) -> Self {
        Self {
            loaded: Mutex::new(None),
            write_policy,
            tool_router: Self::analyze_router() + Self::write_router(),
        }
    }

    // Validate an output file/directory path against the write policy and ensure
    // write tools can never clobber the currently loaded input bundle or escape
    // `allow_write_dir`.
    pub(crate) fn validate_write_path(
        &self,
        raw_path: &str,
        loaded_input: Option<&str>,
        is_dir: bool,
    ) -> Result<PathBuf, McpError> {
        if raw_path.trim().is_empty() || raw_path.contains('\0') {
            return Err(McpError::invalid_params("Invalid output path", None));
        }
        let target = normalize_path(Path::new(raw_path));

        if let Some(root) = &self.write_policy.allow_write_dir {
            let root_norm = std::fs::canonicalize(root).unwrap_or_else(|_| normalize_path(root));
            let resolved_target = resolve_for_containment(&target);
            if !resolved_target.starts_with(&root_norm) {
                return Err(McpError::invalid_params(
                    format!(
                        "Refusing to write outside allowed directory ({})",
                        root_norm.display()
                    ),
                    None,
                ));
            }
        }

        if let Some(input_str) = loaded_input {
            let input_norm = resolve_for_containment(&normalize_path(Path::new(input_str)));
            let target_norm = resolve_for_containment(&target);
            if target_norm == input_norm {
                return Err(McpError::invalid_params(
                    "Refusing to overwrite the currently loaded input .hbc file",
                    None,
                ));
            }
        }

        // Reject any symlink at the target path (including dangling symlinks,
        // for which `Path::exists()` returns false and `fs::write` would follow
        // them outside `--allow-write-dir`).
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(McpError::invalid_params(
                    format!("Refusing to write through symlink '{}'", target.display()),
                    None,
                ));
            }
            if !is_dir && !self.write_policy.allow_overwrite {
                return Err(McpError::invalid_params(
                    format!(
                        "Refusing to overwrite existing file '{}'; pass --allow-overwrite to allow overwriting",
                        target.display()
                    ),
                    None,
                ));
            }
        }

        Ok(target)
    }

    /// Write bytes safely after `validate_write_path`: uses `create_new(true)`
    /// when overwrite is disallowed (closing check-then-write races and
    /// refusing dangling symlinks atomically), or writes to a sibling temp file
    /// and renames when overwrite is allowed.
    pub(crate) fn write_file_safely(&self, target: &Path, bytes: &[u8]) -> Result<(), McpError> {
        use std::io::Write;
        if let Ok(meta) = std::fs::symlink_metadata(target) {
            if meta.file_type().is_symlink() {
                return Err(McpError::invalid_params(
                    format!("Refusing to write through symlink '{}'", target.display()),
                    None,
                ));
            }
        }
        if !self.write_policy.allow_overwrite {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)
                .map_err(|e| McpError::internal_error(format!("write: {e}"), None))?;
            f.write_all(bytes)
                .map_err(|e| McpError::internal_error(format!("write: {e}"), None))?;
            return Ok(());
        }
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("out");
        let tmp = parent.join(format!(
            ".{file_name}.hermes-mcp-tmp-{}",
            std::process::id()
        ));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| McpError::internal_error(format!("write temp: {e}"), None))?;
        if let Err(e) = f.write_all(bytes) {
            let _ = std::fs::remove_file(&tmp);
            return Err(McpError::internal_error(format!("write: {e}"), None));
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(McpError::internal_error(format!("rename: {e}"), None));
        }
        Ok(())
    }

    // Every tool body runs through one of these two, so this is the single
    // place where the work is moved onto a large-stack thread and panics are
    // caught before they can poison the session mutex.
    pub(crate) fn with_file<F, T>(&self, f: F) -> Result<T, McpError>
    where
        F: FnOnce(&LoadedFile) -> Result<T, McpError> + Send,
        T: Send,
    {
        let guard = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = guard.as_ref().ok_or_else(|| {
            McpError::invalid_params("No file loaded. Use load_file first.", None)
        })?;
        match run_scoped_catch_panic(move || f(loaded)) {
            Ok(res) => res,
            Err(msg) => Err(McpError::internal_error(
                format!("Internal error (panic recovered): {msg}"),
                None,
            )),
        }
    }

    pub(crate) fn with_file_mut<F, T>(&self, f: F) -> Result<T, McpError>
    where
        F: FnOnce(&mut LoadedFile) -> Result<T, McpError> + Send,
        T: Send,
    {
        let mut guard = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = guard.as_mut().ok_or_else(|| {
            McpError::invalid_params("No file loaded. Use load_file first.", None)
        })?;
        match run_scoped_catch_panic(move || f(loaded)) {
            Ok(res) => res,
            Err(msg) => Err(McpError::internal_error(
                format!("Internal error (panic recovered): {msg}"),
                None,
            )),
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_for_containment(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    // Walk up to the deepest existing ancestor (using `symlink_metadata` so a
    // dangling symlink is noticed rather than skipped as non-existent).
    let mut suffix = Vec::new();
    let mut cur = path;
    while std::fs::symlink_metadata(cur).is_err() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        } else {
            break;
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    base
}

pub(crate) fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

// Scoped counterpart of `hbc_decomp::run_with_large_stack` that catches panics
// and returns them as Err(String) instead of unwinding across locks.
fn run_scoped_catch_panic<T, F>(f: F) -> Result<T, String>
where
    T: Send,
    F: FnOnce() -> T + Send,
{
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("hbc-mcp-tool".into())
            .stack_size(hbc_decomp::LARGE_STACK_SIZE)
            .spawn_scoped(scope, f)
            .map_err(|e| format!("failed to spawn large-stack tool thread: {e}"))?;
        match handle.join() {
            Ok(value) => Ok(value),
            Err(payload) => Err(format_panic_payload(payload.as_ref())),
        }
    })
}

#[cfg(test)]
fn run_scoped_with_large_stack<T, F>(f: F) -> T
where
    T: Send,
    F: FnOnce() -> T + Send,
{
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("hbc-mcp-tool".into())
            .stack_size(hbc_decomp::LARGE_STACK_SIZE)
            .spawn_scoped(scope, f)
            .expect("failed to spawn large-stack tool thread");
        match handle.join() {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

impl LoadedFile {
    fn ensure_pipeline(&mut self, deep: bool) -> Result<(), McpError> {
        if self.pipeline_ctx.is_none() || self.pipeline_deep != deep {
            let cache_path = hbc_decomp::default_cache_path(std::path::Path::new(&self.path));
            let options = DecompileOptionsV2 {
                deep,
                ..DecompileOptionsV2::optimized()
            };
            let ctx = PipelineContext::build_cached(
                &self.file,
                &self.format,
                &options,
                &self.bytes,
                &cache_path,
            )
            .map_err(|e| McpError::internal_error(format!("Pipeline build error: {e}"), None))?;
            self.pipeline_ctx = Some(ctx);
            self.pipeline_deep = deep;
        }
        Ok(())
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for HermesService {
    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::default();
        info.server_info.name = "hermes-mcp".into();
        info.server_info.version = env!("CARGO_PKG_VERSION").into();
        info.instructions = Some(
            "Hermes bytecode decompiler for React Native apps (HBC 40 to 99). Load a .hbc file with load_file, then use the decompile, disassemble, xref and module tools to analyze. Use decompile_function for quick single function output, or decompile_function_full and decompile_module for full quality analysis with IPA naming and ESM imports and exports. For structural inspection use dump_table (kinds cjs-modules, regexp, obj-shapes, function-sources, string-kinds, sections, big-int, array-buffer), callgraph (caller to callee edges, optional DOT), and function_info (per function metadata banner).".into()
        );
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Recursion deep enough to blow a 2 MB stack (the frame is padded so the
    // optimizer cannot shrink it) but comfortably inside 64 MB.
    fn deep(n: u32) -> u32 {
        let pad = [n; 32];
        if n == 0 {
            return std::hint::black_box(pad)[0];
        }
        std::hint::black_box(pad);
        1 + deep(n - 1)
    }

    #[test]
    fn scoped_helper_runs_deep_recursion_and_borrows() {
        let data = [1u32, 2, 3];
        let sum = run_scoped_with_large_stack(|| data.iter().sum::<u32>() + deep(50_000));
        assert_eq!(sum, 6 + 50_000);
    }

    #[test]
    fn lib_helper_runs_deep_recursion() {
        assert_eq!(hbc_decomp::run_with_large_stack(|| deep(50_000)), 50_000);
    }

    #[test]
    fn panics_are_resumed_on_the_caller() {
        let r =
            std::panic::catch_unwind(|| run_scoped_with_large_stack(|| -> u32 { panic!("boom") }));
        assert!(r.is_err());
        let r = std::panic::catch_unwind(|| {
            hbc_decomp::run_with_large_stack(|| -> u32 { panic!("boom") })
        });
        assert!(r.is_err());
    }

    #[test]
    fn catch_panic_recovers_without_poisoning_lock() {
        let err = run_scoped_catch_panic(|| -> u32 { panic!("kaboom") }).unwrap_err();
        assert!(err.contains("kaboom"));
    }

    #[test]
    fn write_policy_blocks_escape_and_overwrite() {
        let tmp = std::env::temp_dir().join(format!("hermes-mcp-pol-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let existing = tmp.join("existing.txt");
        std::fs::write(&existing, b"keep").unwrap();

        let svc = HermesService::with_policy(WritePolicy {
            allow_write_dir: Some(tmp.clone()),
            allow_overwrite: false,
        });
        // Escape attempt rejected.
        assert!(svc
            .validate_write_path(&tmp.join("../escape.hbc").to_string_lossy(), None, false)
            .is_err());
        // Overwrite of existing file rejected by default.
        assert!(svc
            .validate_write_path(&existing.to_string_lossy(), None, false)
            .is_err());
        // Fresh file inside allowed dir accepted.
        assert!(svc
            .validate_write_path(&tmp.join("fresh.hbc").to_string_lossy(), None, false)
            .is_ok());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
