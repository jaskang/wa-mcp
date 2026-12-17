use crate::db::WhatsAppStore;
use crate::mcp::server::WhatsAppMcpServer;
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::sync::Arc;
use subtle::ConstantTimeEq;

#[derive(Clone)]
struct AuthState {
    expected_token: Option<Arc<String>>,
}

pub async fn run_http(
    store: Arc<WhatsAppStore>,
    host: String,
    port: u16,
    auth_token: Option<String>,
    extra_allowed_hosts: Vec<String>,
) -> Result<()> {
    let mut http_cfg = StreamableHttpServerConfig::default();
    for h in extra_allowed_hosts {
        let trimmed = h.trim();
        if !trimmed.is_empty() && !http_cfg.allowed_hosts.iter().any(|x| x == trimmed) {
            http_cfg.allowed_hosts.push(trimmed.to_string());
        }
    }
    let cancel_token = http_cfg.cancellation_token.clone();

    let store_factory = Arc::clone(&store);
    let mcp_service = StreamableHttpService::new(
        move || Ok(WhatsAppMcpServer::new(Arc::clone(&store_factory))),
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let auth_state = AuthState {
        expected_token: auth_token.map(Arc::new),
    };

    if auth_state.expected_token.is_some() {
        tracing::info!("HTTP Bearer token authentication is ENABLED");
    } else {
        tracing::warn!(
            host = %host,
            "HTTP server running WITHOUT authentication (--allow-unauthenticated-local enabled on loopback)"
        );
    }

    let protected_mcp =
        Router::new()
            .nest_service("/mcp", mcp_service)
            .layer(middleware::from_fn_with_state(
                auth_state,
                bearer_auth_middleware,
            ));

    let app = Router::new()
        .route("/health", get(health_handler))
        .merge(protected_mcp);

    let bind_addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind HTTP listener on {bind_addr}"))?;

    tracing::info!(
        addr = %bind_addr,
        mcp_endpoint = format!("http://{bind_addr}/mcp"),
        data_dir = %store.data_dir.display(),
        "wa-mcp Streamable HTTP server listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("Shutdown signal received, closing wa-mcp HTTP server...");
            cancel_token.cancel();
        })
        .await
        .context("HTTP server exited with error")?;

    // Explicitly clean up any cached temp SQLite snapshot before returning
    store.clear_snapshot();
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

async fn health_handler() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "service": "wa-mcp",
        "version": env!("CARGO_PKG_VERSION"),
        "mode": "read_only"
    }))
}

async fn bearer_auth_middleware(
    State(state): State<AuthState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.expected_token.as_ref() else {
        return next.run(req).await;
    };

    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim);

    let authorized = match provided {
        Some(token) => constant_time_eq(token.as_bytes(), expected.as_bytes()),
        None => false,
    };

    if authorized {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer realm=\"wa-mcp\"")],
            Json(serde_json::json!({
                "error": "unauthorized",
                "message": "Valid Authorization: Bearer <token> header is required"
            })),
        )
            .into_response()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_token_comparison() {
        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}
