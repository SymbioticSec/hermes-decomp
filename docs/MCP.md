# MCP server

`hermes-mcp` exposes decompiler features as MCP tools for AI assistants
(Claude, Cursor, GPT, etc.).

## Build

```bash
cargo build --release -p hbc-decomp-mcp
# binary: target/release/hermes-mcp
```

## Config (stdio)

Template: [`mcp-config.example.json`](../mcp-config.example.json)

```json
{
  "mcpServers": {
    "hermes-decompiler": {
      "command": "/path/to/target/release/hermes-mcp"
    }
  }
}
```

## HTTP transport & security

```bash
hermes-mcp                                  # stdio (default)
hermes-mcp --transport http                 # 127.0.0.1:8744/mcp
hermes-mcp --transport http --host 0.0.0.0 --port 9000 --path /mcp \
  --auth-token "$SECRET" --allowed-host myhost.local --allow-write-dir /tmp/out
```

```json
{ "mcpServers": { "hermes-decompiler": { "url": "http://127.0.0.1:8744/mcp" } } }
```

Security flags:

- `--auth-token <TOKEN>` (or `HERMES_MCP_AUTH_TOKEN`): requires `Authorization: Bearer <TOKEN>` on HTTP requests. Required when binding to a non-loopback `--host` unless `--allow-unauthenticated` is explicitly passed.
- `--allowed-host <HOST>`: repeatable list of allowed `Host` headers for HTTP (in addition to loopback and the bound `--host`).
- `--allowed-origin <ORIGIN>`: repeatable list of allowed browser `Origin` headers.
- `--allow-write-dir <DIR>`: restrict all write tools (`patch_string`, `patch_function`, `inject_stub`, `create_hbc`, `frida_hooks`) to write only inside `<DIR>`.
- `--allow-overwrite`: allow write tools to overwrite existing files (default: refuse overwriting existing files, and never overwrite the currently loaded `.hbc`).
- `--session-ttl-secs <SECS>`: idle HTTP session timeout (default: `1800`, prevents memory leaks from abandoned sessions).

Each HTTP connection gets its own isolated session.

## Tools

| Tool | Description |
|------|-------------|
| `load_file` | Load a `.hbc` file (must be called first) |
| `file_info` | File header info (version, counts) |
| `decompile_function` | Decompile one function (fast) |
| `decompile_function_full` | Full pipeline (IPA, closures, ESM) |
| `decompile_all` | All functions, grouped by Metro module |
| `decompile_module` | One Metro module as ESM |
| `get_ir_json` | Structured JSON IR |
| `disassemble` | Raw bytecode disassembly |
| `xref_search` | Cross-references |
| `list_modules` | Metro modules (names + export counts) |
| `module_deps` | Module dependency tree |
| `module_exports` | Export names → function IDs |
| `callgraph` | Call graph (text or DOT) |
| `function_info` | Per-function metadata banner |
| `closures` | Closure slot mappings |
| `debug_info` | Variable names, scopes, callees |
| `dead_code` | Unreachable from Metro roots |
| `graphviz` | CFG of a function (DOT) |
| `dump` / `dump_table` | Strings, headers, structural tables |
| `secrets` | Scan the string table for secrets / credentials |
| `frida_hooks` | Generate Frida hooks (`before.js`, `after.js`, `agent.js`, `run.sh`) for a Metro module |
| `emit_hasm` | Emit HASM assembly for a single function |
| `patch_string` | Patch a string entry (same-length or resize) and write a new `.hbc` |
| `patch_function` | Assemble HASM into a function body and write a new `.hbc` |
| `inject_stub` | Inject a `nop` or `log` stub at function entry and write a new `.hbc` |
| `create_hbc` | Create a minimal valid `.hbc` (HBC 40–99) |
| `list_versions` | Supported HBC versions (40-99) |
