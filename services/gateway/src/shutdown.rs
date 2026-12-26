//! Graceful shutdown: serve until a stop signal, then drain in-flight requests for a bounded time
//! so their budget holds are committed or released before the process exits.

use std::future::{Future, IntoFuture};
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Default bound on the drain, in seconds (`TORII_SHUTDOWN_DRAIN_SECS` overrides). Kept below the
/// platform's kill timeout (fly.toml `kill_timeout`) so the drain ends before a forced kill.
const DEFAULT_DRAIN_SECS: u64 = 20;

/// How long in-flight requests get to finish after a stop signal.
pub fn drain_timeout() -> Duration {
    let secs = std::env::var("TORII_SHUTDOWN_DRAIN_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_DRAIN_SECS);
    Duration::from_secs(secs)
}

/// Resolves on the first SIGTERM (what an orchestrator sends to stop a machine) or SIGINT.
pub async fn signal() {
    let interrupt = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("shutdown: cannot listen for SIGINT: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!("shutdown: cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown: stop signal received, draining in-flight requests");
}

/// Serve `app` until `shutdown` resolves, then stop accepting connections and let in-flight
/// requests finish — for at most `drain`, after which the server returns anyway.
pub async fn serve_until<S>(
    listener: TcpListener,
    app: Router,
    shutdown: S,
    drain: Duration,
) -> std::io::Result<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    let (stopping_tx, stopping_rx) = oneshot::channel::<()>();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = stopping_tx.send(());
        })
        .into_future();
    tokio::pin!(server);

    tokio::select! {
        res = &mut server => return res,
        _ = stopping_rx => {}
    }
    match tokio::time::timeout(drain, &mut server).await {
        Ok(res) => res,
        Err(_) => {
            // Requests still running are abandoned; their unsettled holds lapse at their expiry.
            tracing::warn!(
                "shutdown: drain did not finish within {}s, stopping anyway",
                drain.as_secs_f32()
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    async fn start(
        app: Router,
        drain: Duration,
    ) -> (
        String,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_until(
            listener,
            app,
            async move {
                let _ = rx.await;
            },
            drain,
        ));
        (format!("http://{addr}"), tx, server)
    }

    #[tokio::test]
    async fn a_stop_signal_lets_in_flight_requests_finish_then_returns() {
        let app = Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }),
        );
        let (base, stop, server) = start(app, Duration::from_secs(5)).await;
        let req = tokio::spawn(async move { reqwest::get(format!("{base}/slow")).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = stop.send(());

        let res = req.await.unwrap().expect("the in-flight request completes");
        assert_eq!(res.status(), 200);
        assert_eq!(res.text().await.unwrap(), "done");
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the server returns once drained")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn the_drain_after_a_stop_signal_is_bounded() {
        let app = Router::new().route("/hang", get(std::future::pending::<&'static str>));
        let (base, stop, server) = start(app, Duration::from_millis(200)).await;
        let _req = tokio::spawn(async move { reqwest::get(format!("{base}/hang")).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = stop.send(());

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the server returns when the drain times out")
            .unwrap()
            .unwrap();
    }
}
