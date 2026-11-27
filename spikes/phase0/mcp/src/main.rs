//! Phase 0 spike: a minimal rmcp server over stdio and Streamable HTTP.
//!
//!   spike-mcp stdio
//!   spike-mcp http <addr:port>
//!
//! The HTTP server runs without sessions and answers with a single JSON body, as the design requires.
//! With SPIKE_LOG=<file>, the HTTP server appends one line per request: status, protocol headers, body.

use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CacheScope, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ResultType, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SearchArgs {
    /// Text to look for.
    query: String,
    /// Maximum number of results.
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Clone)]
struct Spike {
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Spike {
    #[tool(description = "Return a canned search result for the query")]
    fn search(&self, Parameters(SearchArgs { query, limit }): Parameters<SearchArgs>) -> String {
        format!(
            "query={query} limit={} hit=주간회의 일정",
            limit.unwrap_or(10)
        )
    }

    #[tool(description = "List the configured sources")]
    fn sources(&self) -> String {
        "demo-chat".to_string()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Spike {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("msgarc-spike", "0.0.0"))
    }

    // The macro's default is ttlMs 0 and cacheScope public; the design asks for one hour and private.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let hints = context
            .protocol_version()
            .is_some_and(|v| v >= ProtocolVersion::V_2026_07_28);
        let mut result = ListToolsResult::with_all_items(self.tool_router.list_all());
        result.result_type = Some(ResultType::COMPLETE);
        if hints {
            result = result
                .with_ttl_ms(3_600_000)
                .with_cache_scope(CacheScope::Private);
        }
        Ok(result)
    }
}

impl Spike {
    fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }
}

async fn log_request(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Ok(path) = std::env::var("SPIKE_LOG") else {
        return next.run(request).await;
    };
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
            .to_string()
    };
    let line = format!(
        "{} version={} method={} session={} auth={} ua={} body={}",
        parts.method,
        header("mcp-protocol-version"),
        header("mcp-method"),
        header("mcp-session-id"),
        header("authorization"),
        header("user-agent"),
        String::from_utf8_lossy(&bytes[..bytes.len().min(400)]),
    );
    let response = next
        .run(axum::extract::Request::from_parts(
            parts,
            axum::body::Body::from(bytes),
        ))
        .await;
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{} {line}", response.status().as_u16());
    }
    response
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("stdio") => {
            Spike::new().serve(stdio()).await?.waiting().await?;
        }
        Some("http") => {
            let addr = args.get(1).ok_or("usage: spike-mcp http <addr:port>")?;
            let config = StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_sse_keep_alive(None)
                .with_allowed_origins(["http://localhost:*", "http://127.0.0.1:*"]);
            let service: StreamableHttpService<Spike, LocalSessionManager> =
                StreamableHttpService::new(|| Ok(Spike::new()), Default::default(), config);
            let router = axum::Router::new()
                .nest_service("/mcp", service)
                .layer(axum::middleware::from_fn(log_request));
            let listener = tokio::net::TcpListener::bind(addr).await?;
            eprintln!("listening on http://{}/mcp", listener.local_addr()?);
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        _ => return Err("usage: spike-mcp stdio | http <addr:port>".into()),
    }
    Ok(())
}
