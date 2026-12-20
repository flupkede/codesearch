use clap::Parser;
use codesearch_core::embed::{EmbedConfig, ModelType};
use codesearch_server::{router, Embedding, Store};
use std::net::SocketAddr;

#[derive(Parser)]
#[command(about = "Unauthenticated loopback PostgreSQL search foundation (#384 stage 2)")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:39726")]
    listen: SocketAddr,
    /// Allow a non-loopback listener. The service remains unauthenticated and
    /// TLS-less; every reachable caller can read and modify all repositories.
    #[arg(long, env = "CODESEARCH_ALLOW_LAN")]
    allow_lan: bool,
    #[arg(long, default_value = "minilm-l6-q")]
    model: String,
    #[command(flatten)]
    embedding: EmbedConfig,
}
fn validate_listen(listen: SocketAddr, allow_lan: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        allow_lan || listen.ip().is_loopback(),
        "the server is unauthenticated; only loopback listeners are supported \
         unless --allow-lan / CODESEARCH_ALLOW_LAN explicitly opts in"
    );
    Ok(())
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("codesearch_server=info")
        .init();
    let args = Args::parse();
    validate_listen(args.listen, args.allow_lan)?;
    let mut config = args.embedding;
    config.model = args.model.clone();
    let local = if config.remote() {
        ModelType::default()
    } else {
        ModelType::parse(&args.model).ok_or_else(|| {
            anyhow::anyhow!("unknown local model; use a supported core model short name")
        })?
    };
    let embedding = tokio::task::spawn_blocking(move || Embedding::new(config, local)).await??;
    let url = std::env::var("CODESEARCH_DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("set CODESEARCH_DATABASE_URL"))?;
    let store = Store::connect(&url, embedding).await?;
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!(
        "codesearch-server stage 2: unauthenticated, {} listener on {}",
        if args.allow_lan {
            "LAN-allowed (no auth, no TLS, rebinding guard disabled)"
        } else {
            "loopback-only"
        },
        listener.local_addr()?
    );
    axum::serve(listener, router(store, args.allow_lan))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_allowed_without_opt_in() {
        validate_listen("127.0.0.1:39726".parse().unwrap(), false).unwrap();
        validate_listen("[::1]:39726".parse().unwrap(), false).unwrap();
    }

    #[test]
    fn non_loopback_is_refused_without_opt_in() {
        assert!(validate_listen("192.168.1.10:39726".parse().unwrap(), false).is_err());
        assert!(validate_listen("0.0.0.0:39726".parse().unwrap(), false).is_err());
    }

    #[test]
    fn non_loopback_is_allowed_with_explicit_opt_in() {
        validate_listen("192.168.1.10:39726".parse().unwrap(), true).unwrap();
        validate_listen("0.0.0.0:39726".parse().unwrap(), true).unwrap();
    }
}
