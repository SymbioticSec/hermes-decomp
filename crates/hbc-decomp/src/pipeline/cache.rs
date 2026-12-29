// On-disk cache for the (expensive) whole-program analysis.
//
// `PipelineContext::build_with_options` takes several seconds on a large bundle
// because it runs the full analysis pipeline over every function. That work only
// depends on the bytecode itself *and the decompiler binary*, so we serialize
// the resulting context to disk keyed by:
//   - SHA-256 of the `.hbc` bytes
//   - a compile-time build fingerprint from build.rs (crate version, source
//     files, and embedded tables), which auto-invalidates on any rebuild with
//     no manual CACHE_VERSION bump required for output changes
//   - a manual CACHE_VERSION (schema / wire-format safety net)
//   - output-affecting options
// A later invocation on the same file with the same build deserializes the
// context (sub-second). Any mismatch rebuilds transparently.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::{ClosureContext, GlobalAnalysis, MetroRegistry};
use crate::error::Result;
use crate::file::BytecodeFile;
use crate::ir::Statement;
use crate::opcode::BytecodeFormat;

use super::context::PipelineContext;
use super::DecompileOptionsV2;

// Bump when the *on-disk schema* changes (header fields, snapshot layout) in a
// way that old entries must not be read. Pipeline *output* changes are covered
// by `binary_fingerprint()`, no need to bump for every decompiler fix.
pub const CACHE_VERSION: u32 = 6;
const MAGIC: [u8; 4] = *b"HDC1";

// Largest cache file read back or kept. A cache is a rebuildable optimization, so
// past this size it is not worth trusting a length found on disk.
const MAX_CACHE_FILE_BYTES: u64 = 256 * 1024 * 1024;

// Nesting the decoder accepts. The IR nests as deep as the source expressions do
// (a long `a + b + ...` chain is one node per term) and the decoder's default of
// 1024 refused every whole-bundle cache, so this has to stay well above that.
const MAX_CACHE_DEPTH: usize = 8192;

// Stack for the thread that decodes, which recurses once per level: at least
// 16 KiB for each of `MAX_CACHE_DEPTH`. Only the pages it touches take memory.
#[cfg(target_pointer_width = "64")]
const LOAD_STACK_SIZE: usize = 512 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
const LOAD_STACK_SIZE: usize = 128 * 1024 * 1024;

const CACHE_EXTENSION: &str = "hdcache";
const DEEP_SUFFIX: &str = "-deep";
const STABLE_SUFFIX: &str = "-stable";

// Standard cache path for an input file: a file named after the SHA-256 of its
// content, in `HERMES_DECOMP_CACHE_DIR` or else in the user's own cache directory
// (see `user_cache_dir`).
//
// The cache is never looked for next to the input. It holds the decompiled result
// itself, and its keys are all public, so whoever supplies a bundle could ship a
// matching `<input>.hdcache` that shows the analyst different code.
//
// Keying by content also lets every copy of one bundle share one cache.
pub fn default_cache_path(input: &Path) -> PathBuf {
    // An unreadable input cannot be decompiled either; its name just has to lead
    // to a path that is not beside it.
    let hash = std::fs::read(input)
        .map(|bytes| hash_bytes(&bytes))
        .unwrap_or_else(|_| hash_bytes(input.as_os_str().as_encoded_bytes()));
    cache_path_for(input, None, &hash, false)
}

/// Cache path for a file whose content hash (see [`content_hash`]) is already
/// known: `<dir>/<sha256>[-deep].hdcache`.
///
/// `cache_dir` is an explicit directory such as a `--cache-dir` argument; without
/// one the directory is the default one. `input` only documents the call site:
/// neither its name nor its directory takes part in the path.
pub fn cache_path_for(
    _input: &Path,
    cache_dir: Option<&Path>,
    content_hash: &[u8; 32],
    deep: bool,
) -> PathBuf {
    let dir = cache_dir.map_or_else(default_cache_dir, Path::to_path_buf);
    let mut name: String = content_hash.iter().map(|b| format!("{b:02x}")).collect();
    if deep {
        name.push_str(DEEP_SUFFIX);
    }
    dir.join(format!("{name}.{CACHE_EXTENSION}"))
}

/// SHA-256 of the bytecode, as [`cache_path_for`] expects it.
pub fn content_hash(bytes: &[u8]) -> [u8; 32] {
    hash_bytes(bytes)
}

fn default_cache_dir() -> PathBuf {
    user_cache_dir(|name| std::env::var_os(name)).unwrap_or_else(temp_cache_dir)
}

// The configured cache directory, or the per-user one of the platform. Relative
// base directories are ignored, as the XDG specification asks: they would resolve
// against the working directory, which may be the one holding the input.
fn user_cache_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = set("HERMES_DECOMP_CACHE_DIR") {
        return Some(dir);
    }
    let base = |name: &str| set(name).filter(|dir| dir.is_absolute());
    base("XDG_CACHE_HOME")
        .or_else(|| base("LOCALAPPDATA"))
        .or_else(|| base("HOME").map(|home| home.join(".cache")))
        .map(|dir| dir.join("hermes-decomp"))
}

// Last resort without a home directory. The temporary directory is shared, so the
// name can be taken by another user in advance; it is used only once it is known
// to be ours and closed to others.
fn temp_cache_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("hermes-decomp-cache");
    if claim_private_dir(&dir) {
        return dir;
    }
    // Not ours: use a name nobody could prepare, which makes this run a miss.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "hermes-decomp-cache-{}-{nanos}",
        std::process::id()
    ))
}

// Create `dir` for this user only, or confirm an existing one is a real directory
// this user owns: only the owner may change its mode.
#[cfg(unix)]
fn claim_private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if create_private_dir(dir).is_err() {
        return false;
    }
    std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir())
        && std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_ok()
}

#[cfg(not(unix))]
fn claim_private_dir(dir: &Path) -> bool {
    create_private_dir(dir).is_ok()
}

// `create_dir_all`, with the directories it creates closed to other users: a cache
// holds the full decompiled source. Existing directories keep their mode.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

// `path` with the modes that change the analysis spelled out in its name, so that
// alternating between them keeps one entry each instead of rewriting one file.
// Callers that chose the path without knowing the options need no change.
fn path_for_options(path: &Path, options: &DecompileOptionsV2) -> PathBuf {
    let Some(stem) = path.file_stem() else {
        return path.to_path_buf();
    };
    let text = stem.to_string_lossy();
    let has_stable = text.ends_with(STABLE_SUFFIX);
    let has_deep = text
        .strip_suffix(STABLE_SUFFIX)
        .unwrap_or(&text)
        .ends_with(DEEP_SUFFIX);

    let mut name = stem.to_os_string();
    if options.deep && !has_deep {
        name.push(DEEP_SUFFIX);
    }
    if options.stable && !has_stable {
        name.push(STABLE_SUFFIX);
    }
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

// SHA-256 of the bytecode. A cryptographic digest means the key changes if any
// byte changes and distinct files never collide in practice (256-bit), so a
// cache is only ever reused for the exact same file.
fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

/// Identity of the decompiler build (SHA-256 of a compile-time fingerprint from
/// build.rs covering the crate version, every source file, and the embedded
/// format and builtin tables).
///
/// Any change to the decompiler produces a different fingerprint → automatic
/// cache miss on a rebuilt binary. A wrong key is only a miss (rebuild), never a
/// wrong result. The value is a compile-time constant, so this never reads the
/// executable at runtime.
pub fn binary_fingerprint() -> [u8; 32] {
    hash_bytes(env!("DECOMP_BUILD_FINGERPRINT").as_bytes())
}

// Only these options actually change the built context (see build_with_options).
fn options_key(options: &DecompileOptionsV2) -> u32 {
    (options.assembly_mode as u32)
        | ((options.include_offsets as u32) << 1)
        | ((options.deep as u32) << 2)
        | ((options.stable as u32) << 3)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CacheHeader {
    magic: [u8; 4],
    cache_version: u32,
    file_hash: [u8; 32],
    /// SHA-256 of the decompiler binary that produced this entry.
    binary_hash: [u8; 32],
    options_key: u32,
}

impl CacheHeader {
    // A cached entry is usable only if every field matches: same magic, same
    // cache format version, same bytecode, same decompiler binary, and same
    // output-affecting options.
    fn matches(&self, want: &CacheHeader) -> bool {
        self.magic == want.magic
            && self.cache_version == want.cache_version
            && self.file_hash == want.file_hash
            && self.binary_hash == want.binary_hash
            && self.options_key == want.options_key
    }
}

// Serializable mirror of PipelineContext. `inline_bodies` is stored as a plain
// map (the Arc is reconstructed on load); worklet_sources is copied verbatim.
#[derive(serde::Serialize, serde::Deserialize)]
struct PipelineSnapshot {
    all_ir: BTreeMap<u32, Vec<Statement>>,
    registry: MetroRegistry,
    closure_ctx: Option<ClosureContext>,
    global_analysis: GlobalAnalysis,
    inline_bodies: BTreeMap<u32, String>,
    worklet_sources: BTreeMap<String, String>,
}

// The same shape, borrowed. Serialising through it writes the cache without
// cloning every field first, which on a large bundle doubled the peak memory
// of the run for the few seconds the write took.
#[derive(serde::Serialize)]
struct PipelineSnapshotRef<'a> {
    all_ir: &'a BTreeMap<u32, Vec<Statement>>,
    registry: &'a MetroRegistry,
    closure_ctx: &'a Option<ClosureContext>,
    global_analysis: &'a GlobalAnalysis,
    inline_bodies: &'a BTreeMap<u32, String>,
    worklet_sources: &'a BTreeMap<String, String>,
}

impl PipelineContext {
    // Build the pipeline, using an on-disk cache at `cache_path` keyed by the
    // bytecode `bytes`. The deep and stable modes add a suffix to the file name. Any cache read/write failure (missing, corrupt, stale,
    // permission) silently falls back to a normal build, the cache is an
    // optimization, never a correctness dependency.
    pub fn build_cached(
        file: &BytecodeFile,
        format: &BytecodeFormat,
        options: &DecompileOptionsV2,
        bytes: &[u8],
        cache_path: &Path,
    ) -> Result<Self> {
        let header = CacheHeader {
            magic: MAGIC,
            cache_version: CACHE_VERSION,
            file_hash: hash_bytes(bytes),
            binary_hash: binary_fingerprint(),
            options_key: options_key(options),
        };
        let cache_path = path_for_options(cache_path, options);
        let cache_path = cache_path.as_path();

        if let Some(ctx) = load_on_own_stack(cache_path, &header) {
            log::debug!("[cache] hit: {}", cache_path.display());
            super::progress::status(format!(
                "cache hit: {} (skipping analysis)",
                cache_path.display()
            ));
            return Ok(ctx);
        }

        super::progress::status(format!(
            "cache miss: building analysis ({})",
            cache_path.display()
        ));
        let t = std::time::Instant::now();
        let ctx = Self::build_with_options(file, format, options)?;
        log::debug!("[cache] miss: built in {:.2?}", t.elapsed());

        if let Err(e) = try_save(cache_path, &header, &ctx) {
            log::debug!("[cache] save failed ({}): {e}", cache_path.display());
            super::progress::status(format!("cache save failed: {e}"));
        } else {
            log::debug!("[cache] wrote: {}", cache_path.display());
            super::progress::status(format!("cache written: {}", cache_path.display()));
        }

        Ok(ctx)
    }

    fn from_snapshot(snap: PipelineSnapshot) -> Self {
        // Derived from closure_ctx, so recompute rather than store in the cache.
        let mut child_functions: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        if let Some(cctx) = snap.closure_ctx.as_ref() {
            for (&child, &parent) in &cctx.parent_function {
                child_functions.entry(parent).or_default().push(child);
            }
        }
        let mut ctx = PipelineContext {
            all_ir: snap.all_ir,
            registry: snap.registry,
            closure_ctx: snap.closure_ctx,
            global_analysis: snap.global_analysis,
            inline_bodies: Arc::new(snap.inline_bodies),
            child_functions,
            ancestor_env_slots: BTreeMap::new(),
            captured_by_descendants: BTreeMap::new(),
            // A cached context was built without an artifact: the cache key does
            // not carry one, so a run that wants confirmed names bypasses it.
            cascade_names: BTreeMap::new(),
            worklet_sources: snap.worklet_sources,
        };
        // Also derived from closure_ctx; recompute rather than serialize.
        ctx.ancestor_env_slots = ctx.precompute_ancestor_env_slot_names();
        ctx.captured_by_descendants = ctx.compute_captured_by_descendants();
        ctx
    }

    fn snapshot_ref(&self) -> PipelineSnapshotRef<'_> {
        PipelineSnapshotRef {
            all_ir: &self.all_ir,
            registry: &self.registry,
            closure_ctx: &self.closure_ctx,
            global_analysis: &self.global_analysis,
            inline_bodies: &self.inline_bodies,
            worklet_sources: &self.worklet_sources,
        }
    }
}

// `try_load` on a thread whose stack fits `MAX_CACHE_DEPTH`. A thread that cannot
// be started, or that panics on a damaged entry, is a miss.
fn load_on_own_stack(path: &Path, want: &CacheHeader) -> Option<PipelineContext> {
    let path = path.to_path_buf();
    let want = want.clone();
    std::thread::Builder::new()
        .name("hbc-cache-load".into())
        .stack_size(LOAD_STACK_SIZE)
        .spawn(move || try_load(&path, &want))
        .ok()?
        .join()
        .ok()?
}

fn try_load(path: &Path, want: &CacheHeader) -> Option<PipelineContext> {
    let f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CACHE_FILE_BYTES {
        log::debug!("[cache] ignored: not a file of at most {MAX_CACHE_FILE_BYTES} bytes");
        return None;
    }
    // `take` holds the limit even if the file grows while it is read.
    let mut reader = BufReader::new(f.take(MAX_CACHE_FILE_BYTES));
    let got: CacheHeader = match rmp_serde::decode::from_read(&mut reader) {
        Ok(h) => h,
        Err(e) => {
            log::debug!("[cache] unreadable header: {e}");
            return None;
        }
    };
    if !got.matches(want) {
        log::debug!(
            "[cache] stale: version {}/{} file {} binary {} options {}/{}",
            got.cache_version,
            want.cache_version,
            got.file_hash == want.file_hash,
            got.binary_hash == want.binary_hash,
            got.options_key,
            want.options_key
        );
        return None;
    }
    let t = std::time::Instant::now();
    // Past the depth limit this is a miss like any other; see `MAX_CACHE_DEPTH`.
    let mut de = rmp_serde::Deserializer::new(&mut reader);
    de.set_max_depth(MAX_CACHE_DEPTH);
    let snap: PipelineSnapshot = match serde::Deserialize::deserialize(&mut de) {
        Ok(s) => s,
        Err(e) => {
            log::debug!("[cache] unreadable snapshot: {e}");
            return None;
        }
    };
    log::debug!("[cache] snapshot decoded in {:.2?}", t.elapsed());
    Some(PipelineContext::from_snapshot(snap))
}

fn try_save(path: &Path, header: &CacheHeader, ctx: &PipelineContext) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir)?;
    }
    // Write to a temp file then rename, so a concurrent reader never sees a
    // half-written cache.
    // The temp name is unique per process: with a shared cache directory, two runs
    // may save the same entry at once, and must not write into one temp file.
    let tmp = path.with_extension(format!("{CACHE_EXTENSION}.{}.tmp", std::process::id()));
    let written = write_entry(&tmp, header, ctx).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        // Best effort: the error that matters is the one being returned.
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn write_entry(tmp: &Path, header: &CacheHeader, ctx: &PipelineContext) -> std::io::Result<()> {
    use std::io::Write;
    let map_err = |e: rmp_serde::encode::Error| std::io::Error::other(e.to_string());
    let mut writer = BufWriter::new(LimitedWriter {
        inner: std::fs::File::create(tmp)?,
        remaining: MAX_CACHE_FILE_BYTES,
    });
    rmp_serde::encode::write(&mut writer, header).map_err(map_err)?;
    rmp_serde::encode::write(&mut writer, &ctx.snapshot_ref()).map_err(map_err)?;
    writer.flush()
}

// Fails once more than `remaining` bytes are written: an entry too large to be
// read back must not fill the disk first.
struct LimitedWriter<W> {
    inner: W,
    remaining: u64,
}

impl<W: std::io::Write> std::io::Write for LimitedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(std::io::Error::other("analysis cache entry is too large"));
        }
        let n = self.inner.write(buf)?;
        self.remaining -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::metro::registry::{FactoryRoles, MetroModule};

    #[test]
    fn closure_context_with_block_scopes_roundtrips() {
        let mut ctx = crate::analysis::closure::ClosureContext::default();
        let scope = ctx.block_scope(7, 130);
        assert!(ctx.is_block_scope(scope));
        let bytes = rmp_serde::encode::to_vec(&ctx).expect("encode");
        let back: crate::analysis::closure::ClosureContext =
            rmp_serde::decode::from_slice(&bytes).expect("decode");
        assert_eq!(back.slot_owner(7, 130), Some(scope));
    }

    #[cfg(unix)]
    fn vars<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            set.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    // A directory of this test run, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("hdc-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn empty_context() -> PipelineContext {
        PipelineContext::from_snapshot(PipelineSnapshot {
            all_ir: BTreeMap::new(),
            registry: MetroRegistry::new(),
            closure_ctx: None,
            global_analysis: GlobalAnalysis::new(),
            inline_bodies: BTreeMap::new(),
            worklet_sources: BTreeMap::new(),
        })
    }

    fn some_header() -> CacheHeader {
        CacheHeader {
            magic: MAGIC,
            cache_version: CACHE_VERSION,
            file_hash: [1; 32],
            binary_hash: [2; 32],
            options_key: 0,
        }
    }

    #[test]
    fn cache_path_is_keyed_by_content_and_mode() {
        let dir = Path::new("/tmp/hdc");
        let path = |input: &str, bytes: &[u8], deep| {
            cache_path_for(Path::new(input), Some(dir), &content_hash(bytes), deep)
        };
        let a = path("a.hbc", b"bundle one", false);
        assert_eq!(a, path("copy/of/a.hbc", b"bundle one", false));
        assert_ne!(a, path("a.hbc", b"bundle two", false));
        assert_ne!(a, path("a.hbc", b"bundle one", true));
        assert_eq!(a.parent(), Some(dir));
        let name = a.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 64 + ".hdcache".len());
        assert!(name.ends_with(".hdcache"));
    }

    #[test]
    fn default_cache_path_ignores_the_input_directory() {
        let bundles = TempDir::new("bundles");
        std::fs::create_dir_all(&bundles.0).unwrap();
        for name in ["present.hbc", "missing.hbc"] {
            let input = bundles.0.join(name);
            if name == "present.hbc" {
                std::fs::write(&input, b"bundle").unwrap();
            }
            let path = default_cache_path(&input);
            assert!(!path.starts_with(&bundles.0), "{}", path.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_dir_prefers_the_explicit_setting_then_the_user_directory() {
        let all = [
            ("HERMES_DECOMP_CACHE_DIR", "/explicit"),
            ("XDG_CACHE_HOME", "/xdg"),
            ("HOME", "/home/me"),
        ];
        assert_eq!(user_cache_dir(vars(&all)), Some("/explicit".into()));
        assert_eq!(
            user_cache_dir(vars(&all[1..])),
            Some("/xdg/hermes-decomp".into())
        );
        assert_eq!(
            user_cache_dir(vars(&all[2..])),
            Some("/home/me/.cache/hermes-decomp".into())
        );
        assert_eq!(user_cache_dir(vars(&[])), None);
        // Empty and relative values do not count.
        assert_eq!(
            user_cache_dir(vars(&[
                ("HERMES_DECOMP_CACHE_DIR", ""),
                ("XDG_CACHE_HOME", "cache"),
                ("HOME", "/home/me"),
            ])),
            Some("/home/me/.cache/hermes-decomp".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn modes_that_change_the_analysis_get_their_own_file() {
        let options = |deep, stable| DecompileOptionsV2 {
            deep,
            stable,
            ..DecompileOptionsV2::optimized()
        };
        let named = |path: &str, deep, stable| {
            path_for_options(Path::new(path), &options(deep, stable))
                .to_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(named("/c/ab.hdcache", false, false), "/c/ab.hdcache");
        assert_eq!(named("/c/ab.hdcache", true, false), "/c/ab-deep.hdcache");
        assert_eq!(named("/c/ab.hdcache", false, true), "/c/ab-stable.hdcache");
        assert_eq!(
            named("/c/ab.hdcache", true, true),
            "/c/ab-deep-stable.hdcache"
        );
        // A path that already names the mode is left alone.
        for path in ["/c/ab-deep.hdcache", "/c/ab-deep-stable.hdcache"] {
            assert_eq!(named(path, true, path.contains("stable")), path);
        }
        assert_eq!(
            named("/c/ab-deep.hdcache", true, true),
            "/c/ab-deep-stable.hdcache"
        );
    }

    #[test]
    fn an_entry_is_saved_into_a_new_directory_and_loaded_back() {
        let dir = TempDir::new("save");
        let path = dir.0.join("nested").join("entry.hdcache");
        let header = some_header();
        try_save(&path, &header, &empty_context()).expect("directories are created");
        assert!(try_load(&path, &header).is_some());
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1, "no temporary file is left behind");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir.0).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "created for this user only");
        }
    }

    #[test]
    fn an_oversized_cache_file_is_not_read() {
        let dir = TempDir::new("size");
        let path = dir.0.join("entry.hdcache");
        let header = some_header();
        try_save(&path, &header, &empty_context()).unwrap();
        // Sparse: takes no space on disk.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(MAX_CACHE_FILE_BYTES + 1))
            .unwrap();
        assert!(try_load(&path, &header).is_none());
    }

    #[test]
    fn writing_past_the_limit_fails() {
        use std::io::Write;
        let mut writer = LimitedWriter {
            inner: Vec::new(),
            remaining: 4,
        };
        writer.write_all(b"1234").unwrap();
        assert!(writer.write_all(b"5").is_err());
        assert_eq!(writer.inner, b"1234");
    }

    #[test]
    fn a_deeply_nested_entry_is_a_miss_not_a_stack_overflow() {
        let dir = TempDir::new("depth");
        std::fs::create_dir_all(&dir.0).unwrap();
        let header = some_header();
        let mut nested = rmp_serde::to_vec(&header).unwrap();
        // The snapshot is a 6-element array; its first field maps function 0 to
        // statements, here `[Block([Block([...` without end.
        nested.extend_from_slice(&[0x96, 0x81, 0x00]);
        for _ in 0..200_000 {
            nested.extend_from_slice(&[0x91, 0x81, 0xa5]);
            nested.extend_from_slice(b"Block");
        }
        let path = dir.0.join("entry.hdcache");
        std::fs::write(&path, nested).unwrap();
        assert!(load_on_own_stack(&path, &header).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_shared_temporary_directory_is_not_trusted() {
        let dir = TempDir::new("claim");
        std::fs::create_dir_all(dir.0.join("elsewhere")).unwrap();
        let link = dir.0.join("cache");
        std::os::unix::fs::symlink(dir.0.join("elsewhere"), &link).unwrap();
        assert!(!claim_private_dir(&link));
        assert!(claim_private_dir(&dir.0.join("fresh")));
    }

    #[test]
    fn snapshot_roundtrip_preserves_registry_and_ir() {
        // Minimal but non-empty context.
        let mut registry = MetroRegistry::new();
        registry.modules.insert(
            7,
            MetroModule {
                module_id: 7,
                function_id: 42,
                name: Some("login".into()),
                dependencies: vec![1, 2],
                exports: std::collections::HashMap::from([("default".to_string(), 42)]),
                roles: FactoryRoles::from_param_count(7),
                name_from_default_export: false,
            },
        );
        let mut all_ir = BTreeMap::new();
        all_ir.insert(42u32, vec![crate::ir::Statement::Return(None)]);

        let ctx = PipelineContext {
            all_ir,
            registry,
            closure_ctx: None,
            global_analysis: GlobalAnalysis::new(),
            inline_bodies: Arc::new(BTreeMap::from([(42u32, "body".to_string())])),
            child_functions: BTreeMap::new(),
            ancestor_env_slots: BTreeMap::new(),
            captured_by_descendants: BTreeMap::new(),
            // A cached context was built without an artifact: the cache key does
            // not carry one, so a run that wants confirmed names bypasses it.
            cascade_names: BTreeMap::new(),
            worklet_sources: BTreeMap::new(),
        };

        // Serialize the snapshot and read it back.
        let bytes = rmp_serde::to_vec(&ctx.snapshot_ref()).expect("serialize");
        let snap: PipelineSnapshot = rmp_serde::from_slice(&bytes).expect("deserialize");
        let restored = PipelineContext::from_snapshot(snap);

        let m = restored.registry.modules.get(&7).expect("module preserved");
        assert_eq!(m.name.as_deref(), Some("login"));
        assert_eq!(m.dependencies, vec![1, 2]);
        assert_eq!(m.roles.module_idx, 4); // modern 7-param layout survived
        assert_eq!(m.exports.get("default"), Some(&42));
        assert!(restored.all_ir.contains_key(&42));
        assert_eq!(
            restored.inline_bodies.get(&42).map(String::as_str),
            Some("body")
        );
    }

    #[test]
    fn stale_header_is_rejected() {
        let want = CacheHeader {
            magic: MAGIC,
            cache_version: CACHE_VERSION,
            file_hash: [1u8; 32],
            binary_hash: [2u8; 32],
            options_key: 0,
        };
        // Same file must match itself.
        assert!(want.matches(&want));
        // A different bytecode hash must be rejected (stale, not a cache hit).
        let other_file = CacheHeader {
            file_hash: [9u8; 32],
            ..want
        };
        assert!(!want.matches(&other_file));
        // A different decompiler binary must be rejected (pipeline output change).
        let other_binary = CacheHeader {
            binary_hash: [3u8; 32],
            ..want
        };
        assert!(!want.matches(&other_binary));
        // A different cache-format version must be rejected.
        let other_version = CacheHeader {
            cache_version: CACHE_VERSION + 1,
            ..want
        };
        assert!(!want.matches(&other_version));
        // Different output-affecting options must be rejected.
        let other_opts = CacheHeader {
            options_key: 1,
            ..want
        };
        assert!(!want.matches(&other_opts));
    }

    #[test]
    fn binary_fingerprint_is_stable_and_derived_from_build() {
        let a = binary_fingerprint();
        let b = binary_fingerprint();
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
        // It is the SHA-256 of the compile-time build fingerprint, never a
        // zeroed or all-0xFF placeholder.
        assert_ne!(a, [0u8; 32]);
        assert_ne!(a, [0xFF; 32]);
    }
}
