// End-to-end: the built `hermes-decomp` binary against every bytecode file of
// the per-version corpus, each in its own process.
//
// The round-trip script compares outputs, but a decompile that aborts (a
// stack overflow, an out-of-memory kill) only counted as "no decompiled
// output" there and never failed a gate: issue #24 (a JSX props object
// holding an element built from itself) overflowed the stack on every
// version for weeks. Here every bytecode file must decompile in a child
// process, exit 0 within a time budget, produce output, and that output must
// parse under node when node is available. A crash in the child is a failed
// test, not a crashed test harness.
//
// The corpus is generated (`scripts/build/build_corpus.sh`); without it the
// test fails and says so, unless HBC_CORPUS_OPTIONAL is set (CI).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PER_FILE_BUDGET: Duration = Duration::from_secs(60);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn corpus_files() -> Vec<PathBuf> {
    let base = repo_root().join("examples/react-native");
    let mut out = Vec::new();
    let Ok(versions) = std::fs::read_dir(&base) else {
        return out;
    };
    for v in versions.flatten() {
        let expressions = v.path().join("expressions");
        let Ok(snippets) = std::fs::read_dir(&expressions) else {
            continue;
        };
        for s in snippets.flatten() {
            let hbc = s.path().join("bytecode.hbc");
            if hbc.is_file() {
                out.push(hbc);
            }
        }
        let metro = v.path().join("metro.hbc");
        if metro.is_file() {
            out.push(metro);
        }
    }
    out.sort();
    out
}

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// Run the decompiler on one file. `Err` carries the reason.
fn decompile(hbc: &Path, out: &Path) -> Result<(), String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes-decomp"))
        .arg("decompile")
        .arg(hbc)
        .arg("--no-cache")
        .arg("-o")
        .arg(out)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut stderr = String::new();
                if let Some(mut s) = child.stderr.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut stderr);
                }
                let tail: String = stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
                return Err(format!("exit {status}: {tail}"));
            }
            Ok(None) if start.elapsed() > PER_FILE_BUDGET => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no exit within {PER_FILE_BUDGET:?}"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("wait: {e}")),
        }
    }
}

// JSX output is outside node's grammar; the parse check skips it, as the
// repository's syntax check does for whole bundles.
fn looks_like_jsx(js: &Path) -> bool {
    let text = std::fs::read_to_string(js).unwrap_or_default();
    let open = text.contains('<')
        && text.lines().any(|l| {
            l.find('<').is_some_and(|i| {
                l[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
            })
        });
    open && (text.contains("/>") || text.contains("</"))
}

fn parses_under_node(js: &Path) -> Result<(), String> {
    if looks_like_jsx(js) {
        return Ok(());
    }
    let output = Command::new("node")
        .arg("--check")
        .arg(js)
        .output()
        .map_err(|e| format!("node: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    Err(err.lines().take(3).collect::<Vec<_>>().join(" | "))
}

#[test]
fn every_corpus_file_decompiles_in_its_own_process() {
    let files = corpus_files();
    if files.is_empty() {
        if std::env::var_os("HBC_CORPUS_OPTIONAL").is_some() {
            eprintln!("skipped: no corpus (HBC_CORPUS_OPTIONAL set)");
            return;
        }
        panic!(
            "no corpus under examples/react-native: run scripts/build/fetch_hermesc.sh then \
             scripts/build/build_corpus.sh, or set HBC_CORPUS_OPTIONAL=1 to skip"
        );
    }
    let check_syntax = node_available();
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let mut failures: Vec<String> = Vec::new();
    for (i, hbc) in files.iter().enumerate() {
        let rel = hbc
            .strip_prefix(repo_root())
            .unwrap_or(hbc)
            .display()
            .to_string();
        let out = tmp.join(format!("{i}.js"));
        if let Err(e) = decompile(hbc, &out) {
            failures.push(format!("{rel}: {e}"));
            continue;
        }
        let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            failures.push(format!("{rel}: empty output"));
            continue;
        }
        if check_syntax {
            if let Err(e) = parses_under_node(&out) {
                failures.push(format!("{rel}: output does not parse: {e}"));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        failures.is_empty(),
        "{} of {} corpus files failed:\n  {}",
        failures.len(),
        files.len(),
        failures.join("\n  ")
    );
}

// The crash regressions, as tracked bytecode a few hundred bytes each, so
// they run everywhere, CI included, without a toolchain or a corpus. The
// source of each fixture sits next to it as `<name>.source.js`.
#[test]
fn tracked_regression_fixtures_decompile() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut fixtures: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("tests/fixtures")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "hbc"))
        .collect();
    fixtures.sort();
    assert!(!fixtures.is_empty(), "no fixtures under {}", dir.display());
    let check_syntax = node_available();
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-fix-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let mut failures: Vec<String> = Vec::new();
    for hbc in &fixtures {
        let name = hbc.file_name().unwrap().to_string_lossy().into_owned();
        let out = tmp.join(format!("{name}.js"));
        match decompile(hbc, &out) {
            Err(e) => failures.push(format!("{name}: {e}")),
            Ok(()) => {
                let text = std::fs::read_to_string(&out).unwrap_or_default();
                if text.trim().is_empty() {
                    failures.push(format!("{name}: empty output"));
                } else if check_syntax {
                    if let Err(e) = parses_under_node(&out) {
                        failures.push(format!("{name}: output does not parse: {e}"));
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        failures.is_empty(),
        "fixtures failed:\n  {}",
        failures.join("\n  ")
    );
}

// A value assigned in both arms of an if/else and read after the join is one
// binding and must keep one name at every site. The `${...}` hole of a
// template literal was the one site the initializer-based rename skipped, so
// the read after the join named a binding nothing declared and the output
// threw `ReferenceError: tmp is not defined`. Source in branch_merge.source.js,
// compiled with hermesc -O -g0 (HBC v99). The check is on names only, so it
// holds whatever the opcode table makes of the comparisons; running the
// output is the round trip corpus's job (expressions/branch_merge.js).
#[test]
fn a_value_merged_across_branches_keeps_one_name() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-merge-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let out = tmp.join("branch_merge.js");
    decompile(&dir.join("branch_merge_v99.hbc"), &out).expect("decompile");
    let js = std::fs::read_to_string(&out).expect("output");

    // Every identifier read in a template hole is declared somewhere.
    let declared = |name: &str| {
        ["let ", "const ", "var "]
            .iter()
            .any(|kw| js.contains(&format!("{kw}{name};")) || js.contains(&format!("{kw}{name} =")))
            || js.contains(&format!("({name},"))
            || js.contains(&format!(", {name})"))
    };
    let mut undeclared = Vec::new();
    for hole in js.split("${").skip(1) {
        let name = hole.split('}').next().unwrap_or_default();
        if is_plain_ident(name) && !declared(name) {
            undeclared.push(name.to_string());
        }
    }
    assert!(
        undeclared.is_empty(),
        "template holes read undeclared names {undeclared:?}:\n{js}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

// A single-use value computed before an `if` and read inside it after the
// arm's first statement (or in the `else` arm) lost its definition: the
// inliner dropped `v = o.load()` to substitute it, the substitution never
// reached the read, and the output called `print(tmp)` with `tmp` assigned
// nowhere. 4.21.1 hit this behind every Hermes `typeof f === "function"`
// call guard. Source in nested_use.source.js, compiled with hermesc -O -g0
// (HBC v99); the round trip corpus runs it (expressions/nested_use.js).
#[test]
fn a_value_read_deep_in_a_branch_keeps_its_definition() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-nested-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let out = tmp.join("nested_use.js");
    decompile(&dir.join("nested_use_v99.hbc"), &out).expect("decompile");
    let js = std::fs::read_to_string(&out).expect("output");

    // `load` is called once in each of `pick` and `other`, never dropped.
    assert_eq!(
        js.matches(".load()").count(),
        2,
        "each o.load() call must survive:\n{js}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// A constant used once, as the key of a `delete` inside a generator's
// `while (true)` state loop, lost its definition and kept its name:
// `delete cfg[str2]` with no `str2` anywhere (a production RN bundle CborCodec dropped
// `"body"` this way). Source in delete_const_key.source.js (hermesc -O -g0, v99).
#[test]
fn a_constant_key_used_inside_a_loop_is_substituted() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-delkey-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let out = tmp.join("delete_const_key.js");
    decompile(&dir.join("delete_const_key_v99.hbc"), &out).expect("decompile");
    let js = std::fs::read_to_string(&out).expect("output");

    assert!(
        js.contains(r#"["body"]"#) && js.contains(r#"["content-type"]"#),
        "the deleted keys must be the literals:\n{js}"
    );
    assert!(
        !js.contains("[str"),
        "no undeclared strN key may remain:\n{js}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// for-of compiled with -O came out as `iter = xs[Symbol.iterator](); v =
// iter.next(); while (iter !== undefined) { ... }`: the step ran once, before the
// loop, so the loop never advanced (or never ended). A `return;` inside the loop
// body was dropped as if it ended the function, and HBC 84's `[k, v]` in the loop
// read a register the destructuring lost. Source in for_of.source.js, compiled
// with hermesc -O -g0; the round trip test runs both versions under node.
#[test]
fn for_of_loops_come_out_as_for_of() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-forof-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    for v in ["v99", "v84"] {
        let out = tmp.join(format!("for_of_{v}.js"));
        decompile(&dir.join(format!("for_of_{v}.hbc")), &out).expect("decompile");
        let js = std::fs::read_to_string(&out).expect("output");
        assert!(
            !js.contains("Symbol.iterator") && !js.contains(".next()") && !js.contains(".return()"),
            "{v}: iterator protocol left in the output:\n{js}"
        );
        // getCap, upTo, sumAll, findFirst, firstNeg, redact.
        assert_eq!(
            js.matches("for (const ").count(),
            6,
            "{v}: six for-of loops:\n{js}"
        );
        // firstNeg's early `return;` inside the loop must survive.
        let first_neg = js.split("function firstNeg").nth(1).expect("firstNeg");
        let first_neg = first_neg.split("function ").next().unwrap_or_default();
        assert!(
            first_neg.contains("return;"),
            "{v}: return in the loop dropped:\n{js}"
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

// Tracked fixtures with a `<name>.expected.txt` next to them (the stdout of
// `<name>.source.js`) must also round trip: the decompiled output, run under
// node, prints the same. This catches output that parses but means something
// else, such as a dropped `catch`. `print` is shimmed to `console.log`, and
// the top-level function the decompiler emits as `global` is called.
#[test]
fn tracked_regression_fixtures_round_trip() {
    if !node_available() {
        eprintln!("skipped: node not available");
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut cases: Vec<(PathBuf, PathBuf)> = std::fs::read_dir(&dir)
        .expect("tests/fixtures")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "hbc"))
        .filter_map(|hbc| {
            let stem = hbc.file_stem()?.to_string_lossy().into_owned();
            let name = stem.rsplit_once("_v").map_or(stem.as_str(), |(n, _)| n);
            let expected = dir.join(format!("{name}.expected.txt"));
            expected.exists().then_some((hbc, expected))
        })
        .collect();
    cases.sort();
    assert!(
        !cases.is_empty(),
        "no round-trip fixtures under {}",
        dir.display()
    );
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-rt-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let mut failures: Vec<String> = Vec::new();
    for (hbc, expected) in &cases {
        let name = hbc.file_name().unwrap().to_string_lossy().into_owned();
        let out = tmp.join(format!("{name}.js"));
        if let Err(e) = decompile(hbc, &out) {
            failures.push(format!("{name}: {e}"));
            continue;
        }
        let js = std::fs::read_to_string(&out).unwrap_or_default();
        let runner = tmp.join(format!("{name}.rt.js"));
        let script = format!(
            "globalThis.print = (...a) => console.log(a.join(\" \"));\n{js}\n\
             if (typeof global === \"function\") global(globalThis);\n"
        );
        std::fs::write(&runner, script).expect("write runner");
        let output = Command::new("node").arg(&runner).output().expect("node");
        let got = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        let want = std::fs::read_to_string(expected)
            .expect("expected output")
            .replace("\r\n", "\n");
        if !output.status.success() || got != want {
            let err = String::from_utf8_lossy(&output.stderr);
            failures.push(format!(
                "{name}: printed {got:?}, expected {want:?} {}",
                err.lines().take(3).collect::<Vec<_>>().join(" | ")
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        failures.is_empty(),
        "round trip failed:\n  {}",
        failures.join("\n  ")
    );
}

// An ES5 class inside an IIFE (TypeScript / Babel loose output, e.g. Amplify's
// Credentials) is rendered from the first inline pass. The fn-ref walk did not
// enter class methods, so the class was never re-rendered once its methods'
// callbacks were filled in and HBC 84 printed `/* body not rendered */` for
// every callback. Source in class_methods.source.js (hermesc v84 -O -g0); the
// round trip test runs it under node.
#[test]
fn callbacks_in_class_methods_inside_an_iife_are_rendered() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("hermes-e2e-clsm-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp dir");
    let out = tmp.join("class_methods_v84.js");
    decompile(&dir.join("class_methods_v84.hbc"), &out).expect("decompile");
    let js = std::fs::read_to_string(&out).expect("output");
    assert!(
        !js.contains("body not rendered"),
        "hole left in a class method:\n{js}"
    );
    assert!(js.contains("+ \"!\""), "map callback missing:\n{js}");
    assert!(
        js.contains(".configure("),
        "forEach callback missing:\n{js}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
