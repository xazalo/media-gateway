//! Si se responde sin haber leído todo el cuerpo (429, 413, 503...), hyper cierra
//! la conexión y quien sigue enviando ve un corte en vez del motivo. Aquí se lee
//! y se tira lo que falte, sin retrasar la respuesta.

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt;
use http_body::{Frame, SizeHint};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::oneshot;

/// Con la respuesta ya enviada, el cliente deja de subir casi al momento.
const MAX_DRAIN: Duration = Duration::from_secs(10);

/// El cuerpo de la petición, que al soltarse vuelve por `back`.
struct Returned {
    body: Body,
    back: Option<oneshot::Sender<Body>>,
}

impl HttpBody for Returned {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Returned {
    fn drop(&mut self) {
        if let Some(back) = self.back.take() {
            let _ = back.send(std::mem::take(&mut self.body));
        }
    }
}

/// Capa exterior a todo lo que pueda rechazar una petición.
pub async fn middleware(req: Request, next: Next) -> Response {
    if req.body().is_end_stream() {
        return next.run(req).await;
    }
    let (back, returned) = oneshot::channel();
    let req = req.map(|body| {
        Body::new(Returned {
            body,
            back: Some(back),
        })
    });
    let response = next.run(req).await;
    tokio::spawn(tokio::time::timeout(MAX_DRAIN, async {
        if let Ok(body) = returned.await {
            let mut rest = body.into_data_stream();
            while let Some(Ok(_)) = rest.next().await {}
        }
    }));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::post, Router};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn a_rejected_body_is_read_to_the_end() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .layer(axum::middleware::from_fn(middleware));
        let sent = Arc::new(AtomicUsize::new(0));
        let counter = sent.clone();
        let body = futures_util::stream::iter(0..50).map(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok::<_, std::io::Error>(Bytes::from_static(b"x"))
        });
        let req = Request::post("/").body(Body::from_stream(body)).unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(sent.load(Ordering::Relaxed), 50);
    }
}
