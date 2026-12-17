use crate::db::WhatsAppStore;
use crate::mcp::server::WhatsAppMcpServer;
use anyhow::Result;
use rmcp::ServiceExt;
use std::sync::Arc;

pub async fn run_stdio(store: Arc<WhatsAppStore>) -> Result<()> {
    tracing::info!(
        data_dir = %store.data_dir.display(),
        "Starting wa-mcp over stdio transport"
    );

    let server = WhatsAppMcpServer::new(Arc::clone(&store));
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let term_fut = async {
        term.recv().await;
    };
    #[cfg(not(unix))]
    let term_fut = std::future::pending::<()>();

    // Also cover clients that open the pipe but never complete initialize.
    tokio::select! {
        res = async {
            let service = server.serve(rmcp::transport::stdio()).await?;
            service.waiting().await?;
            Ok(())
        } => res,
        () = term_fut => Ok(()),
        result = tokio::signal::ctrl_c() => Ok(result?),
    }
}
