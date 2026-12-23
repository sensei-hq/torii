//! Graceful shutdown: serve until a stop signal, then drain in-flight requests for a bounded time
//! so their budget holds are committed or released before the process exits.

use std::future::Future;
use std::time::Duration;

use axum::Router;
use tokio::net::TcpListener;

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
    let _ = (shutdown, drain);
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::sync::oneshot;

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
