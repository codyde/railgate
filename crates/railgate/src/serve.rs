//! `railgate serve`: run the relay.
//!
//! The server is the `railgate-relay` library behind the `relay` cargo
//! feature (on by default). `--no-default-features` builds a client-only
//! binary where `serve` is an honest stub instead of a broken command.

#[cfg(not(feature = "relay"))]
pub async fn run() -> anyhow::Result<()> {
    println!("relay not yet linked");
    println!(
        "  (this build used --no-default-features; rebuild without it to enable `railgate serve`)"
    );
    Ok(())
}

#[cfg(feature = "relay")]
pub async fn run() -> anyhow::Result<()> {
    use anyhow::Context;
    use tokio::net::TcpListener;

    let port: u16 = match std::env::var("PORT") {
        Ok(value) if !value.trim().is_empty() => value
            .parse()
            .with_context(|| format!("PORT={value:?} is not a valid port"))?,
        _ => 3000,
    };
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("could not bind 0.0.0.0:{port}"))?;
    let config = railgate_relay::RelayConfig::from_env();
    println!(
        "railgate relay listening on 0.0.0.0:{port} (base domain {}, protocol {}, {})",
        config.base_domain,
        config.protocol,
        if config.token.is_some() {
            "token auth"
        } else {
            "open mode"
        }
    );
    railgate_relay::serve_with_shutdown(listener, config, shutdown_signal()).await
}

#[cfg(feature = "relay")]
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
