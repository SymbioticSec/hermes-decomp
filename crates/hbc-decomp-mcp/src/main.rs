use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::Request;
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use clap::Parser;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::ServiceExt;
use tokio::io::{stdin, stdout};
use tokio::sync::Mutex as AsyncMutex;

mod server;

use server::{HermesService, WritePolicy};

/// Hermes bytecode decompiler, MCP server.
///
/// By default it speaks the MCP protocol over stdio (for Claude Desktop/Code,
/// Cursor, …). Pass `--transport http` to instead serve over Streamable HTTP,
/// which lets multiple/remote clients connect to a single running instance.
#[derive(Parser, Debug)]
#[command(name = "hermes-mcp", version, about)]
struct Args {
    /// Transport to serve on: `stdio` (default) or `http` (Streamable HTTP).
    #[arg(long, default_value = "stdio")]
    transport: Transport,

    /// Host/interface to bind when `--transport http` (default: loopback only).
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// TCP port to bind when `--transport http`.
    #[arg(long, default_value_t = 8744)]
    port: u16,

    /// HTTP path the MCP endpoint is mounted at (only for `--transport http`).
    #[arg(long, default_value = "/mcp")]
    path: String,

    /// Bearer token required on HTTP requests (`Authorization: Bearer <token>`).
    /// Also read from HERMES_MCP_AUTH_TOKEN. Required when binding non-loopback
    /// unless `--allow-unauthenticated` is explicitly set.
    #[arg(long)]
    auth_token: Option<String>,

    /// Allow binding `--transport http` to a non-loopback host without `--auth-token`.
    #[arg(long)]
    allow_unauthenticated: bool,

    /// Additional allowed `Host` header values for `--transport http` (repeatable).
    #[arg(long)]
    allowed_host: Vec<String>,

    /// Allowed browser `Origin` headers for `--transport http` (repeatable).
    /// Defaults to loopback origins for the bound port.
    #[arg(long)]
    allowed_origin: Vec<String>,

    /// Restrict all write tools (`patch_*`, `inject_stub`, `create_hbc`, `frida_hooks`)
    /// to write only inside this directory.
    #[arg(long)]
    allow_write_dir: Option<PathBuf>,

    /// Allow write tools to overwrite existing files (never allows overwriting the
    /// currently loaded input `.hbc`).
    #[arg(long)]
    allow_overwrite: bool,

    /// Idle timeout (seconds) after which abandoned HTTP sessions are evicted (0 = disabled).
    #[arg(long, default_value_t = 1800)]
    session_ttl_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Clone)]
struct HttpGuardState {
    auth_token: Option<Arc<String>>,
    last_seen: Arc<AsyncMutex<HashMap<Arc<str>, Instant>>>,
}

async fn http_guard_middleware(
    axum::extract::State(state): axum::extract::State<HttpGuardState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(expected) = &state.auth_token {
        let ok = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                let (scheme, tok) = s.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then_some(tok.trim())
            })
            .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes()));
        if !ok {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
    }

    let req_sid = req
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(Arc::<str>::from);
    if let Some(sid) = &req_sid {
        state
            .last_seen
            .lock()
            .await
            .insert(Arc::clone(sid), Instant::now());
    }

    let resp = next.run(req).await;

    if let Some(resp_sid) = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(Arc::<str>::from)
    {
        state
            .last_seen
            .lock()
            .await
            .insert(resp_sid, Instant::now());
    }

    resp
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    // Rayon workers need a large stack for deep recursion in the pipeline.
    // The tool bodies themselves run on large-stack threads (see server/mod.rs).
    hbc_decomp::configure_thread_pool();

    let write_policy = WritePolicy {
        allow_write_dir: args.allow_write_dir.clone(),
        allow_overwrite: args.allow_overwrite,
    };

    match args.transport {
        Transport::Stdio => {
            // One session bound to this process's stdin/stdout.
            let service = HermesService::with_policy(write_policy);
            let server = service.serve((stdin(), stdout())).await?;
            server.waiting().await?;
        }
        Transport::Http => {
            let auth_token = args.auth_token.clone().or_else(|| {
                std::env::var("HERMES_MCP_AUTH_TOKEN")
                    .ok()
                    .filter(|s| !s.is_empty())
            });
            if !is_loopback_host(&args.host) && auth_token.is_none() && !args.allow_unauthenticated
            {
                return Err(format!(
                    "refusing to bind HTTP transport on non-loopback host '{}' without --auth-token \
                     (set HERMES_MCP_AUTH_TOKEN, pass --auth-token, or pass --allow-unauthenticated)",
                    args.host
                )
                .into());
            }

            let session_manager = Arc::new(LocalSessionManager::default());
            let last_seen: Arc<AsyncMutex<HashMap<Arc<str>, Instant>>> =
                Arc::new(AsyncMutex::new(HashMap::new()));

            // Evict idle HTTP sessions so abandoned clients do not leak loaded bundles forever.
            if args.session_ttl_secs > 0 {
                let ttl = Duration::from_secs(args.session_ttl_secs);
                let mgr = Arc::clone(&session_manager);
                let tracker = Arc::clone(&last_seen);
                tokio::spawn(async move {
                    let check_every = Duration::from_secs(60).min(ttl.max(Duration::from_secs(1)));
                    let mut interval = tokio::time::interval(check_every);
                    loop {
                        interval.tick().await;
                        let now = Instant::now();
                        let expired: Vec<Arc<str>> = {
                            let mut map = tracker.lock().await;
                            let exp: Vec<Arc<str>> = map
                                .iter()
                                .filter(|(_, &ts)| now.duration_since(ts) > ttl)
                                .map(|(k, _)| Arc::clone(k))
                                .collect();
                            for k in &exp {
                                map.remove(k);
                            }
                            exp
                        };
                        if !expired.is_empty() {
                            let mut sessions = mgr.sessions.write().await;
                            for sid in expired {
                                sessions.remove(&sid);
                            }
                        }
                    }
                });
            }

            let mut config = StreamableHttpServerConfig::default();
            // Configure Host validation: loopback by default; when binding a non-loopback
            // interface, honor `--allowed-host` (or allow all hosts on wildcard binds if
            // no explicit `--allowed-host` list was provided so LAN clients don't get 403).
            if !args.allowed_host.is_empty() {
                config.allowed_hosts.extend(args.allowed_host.clone());
                if !is_loopback_host(&args.host) && args.host != "0.0.0.0" && args.host != "::" {
                    config.allowed_hosts.push(args.host.clone());
                }
            } else if args.host == "0.0.0.0" || args.host == "::" {
                config.allowed_hosts.clear();
            } else if !is_loopback_host(&args.host) {
                config.allowed_hosts.push(args.host.clone());
            }

            // Validate browser Origin headers to block cross-site requests.
            if !args.allowed_origin.is_empty() {
                config.allowed_origins = args.allowed_origin.clone();
            } else {
                let port = args.port;
                config.allowed_origins = vec![
                    format!("http://localhost:{port}"),
                    format!("http://127.0.0.1:{port}"),
                    format!("http://[::1]:{port}"),
                    "http://localhost".into(),
                    "http://127.0.0.1".into(),
                ];
            }

            let policy_for_factory = write_policy.clone();
            let service = StreamableHttpService::new(
                move || Ok(HermesService::with_policy(policy_for_factory.clone())),
                session_manager,
                config,
            );

            let guard_state = HttpGuardState {
                auth_token: auth_token.map(Arc::new),
                last_seen,
            };
            let router = axum::Router::new().nest_service(&args.path, service).layer(
                middleware::from_fn_with_state(guard_state, http_guard_middleware),
            );

            let addr = format!("{}:{}", args.host, args.port);
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            // Log to stderr so it never pollutes an MCP stdout channel.
            eprintln!("hermes-mcp: Streamable HTTP on http://{addr}{}", args.path);
            axum::serve(listener, router).await?;
        }
    }

    Ok(())
}
