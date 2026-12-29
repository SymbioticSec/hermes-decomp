use hbc_decomp::{BytecodeFile, BytecodeFormat};
use std::error::Error;
use std::path::PathBuf;

// Emit the control-flow graph of one function as Graphviz DOT.
pub fn run_graphviz(
    file: &BytecodeFile,
    format: &BytecodeFormat,
    function: u32,
    output: Option<PathBuf>,
    open: bool,
) -> Result<(), Box<dyn Error>> {
    let builder_options = hbc_decomp::IRBuilderOptions {
        resolve_strings: true,
        include_offsets: true,
        absolute_offsets: false,
    };
    let mut builder = hbc_decomp::IRBuilder::new(file, format, builder_options);
    let mut cfg = builder.build_function(function)?;

    hbc_decomp::propagate(&mut cfg, &hbc_decomp::PropagationConfig::default());

    let name = file
        .string_at(file.function_headers[function as usize].function_name())
        .map(|e| e.value.as_str())
        .unwrap_or("");
    let label = if name.is_empty() {
        format!("f{function}")
    } else {
        name.to_string()
    };

    let dot_content = hbc_decomp::ir::generate_dot(&cfg, &label);

    if let Some(path) = output {
        std::fs::write(&path, &dot_content)?;
        if open {
            open_graph_file(&path)?;
        }
    } else if open {
        let mut tmp = std::env::temp_dir();
        tmp.push(format!(
            "hermes-decomp-cfg-f{function}-{}.dot",
            std::process::id()
        ));
        std::fs::write(&tmp, &dot_content)?;
        open_graph_file(&tmp)?;
    } else {
        println!("{dot_content}");
    }
    Ok(())
}

fn open_graph_file(path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    let candidates = ["xdot", "open"];
    #[cfg(target_os = "windows")]
    let candidates = ["xdot", "cmd"];
    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates = ["xdot", "xdg-open"];

    for cmd in candidates {
        let mut command = std::process::Command::new(cmd);
        #[cfg(target_os = "windows")]
        if cmd == "cmd" {
            command.args(["/C", "start", ""]).arg(path);
        } else {
            command.arg(path);
        }
        #[cfg(not(target_os = "windows"))]
        command.arg(path);

        match command.status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(format!(
        "could not open {}: none of {} found",
        path.display(),
        candidates.join(", ")
    )
    .into())
}
