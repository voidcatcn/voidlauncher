use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use futures_util::AsyncReadExt as _;
use futures_util::future::BoxFuture;
use gpui_kit::http_client::{
    AsyncBody, HttpClient, RedirectPolicy, Request, RequestTimeout, Response, StatusCode, Url, http,
};
use tokio::runtime::Handle as TokioHandle;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 10;

/// Minimal GPUI HTTP bridge backed by the launcher's existing Tokio runtime.
/// Remote assets stay off the UI thread while sharing the workspace HTTP stack.
pub fn new_client(runtime: TokioHandle) -> Result<Arc<dyn HttpClient>> {
    let follow = build_client(reqwest::redirect::Policy::limited(MAX_REDIRECTS))?;
    let no_follow = build_client(reqwest::redirect::Policy::none())?;
    Ok(Arc::new(ReqwestHttpClient {
        runtime,
        follow,
        no_follow,
    }))
}

fn build_client(redirect: reqwest::redirect::Policy) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("VoidLauncher/", env!("CARGO_PKG_VERSION")))
        .redirect(redirect)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("failed to build remote HTTP client")
}

struct ReqwestHttpClient {
    runtime: TokioHandle,
    follow: reqwest::Client,
    no_follow: reqwest::Client,
}

impl HttpClient for ReqwestHttpClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(&self, request: Request<AsyncBody>) -> BoxFuture<'static, Result<Response<AsyncBody>>> {
        let client = if matches!(
            request.extensions().get::<RedirectPolicy>(),
            Some(RedirectPolicy::NoFollow)
        ) {
            self.no_follow.clone()
        } else {
            self.follow.clone()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.runtime.spawn(async move {
            let result = send_request(&client, request).await;
            if let Err(error) = &result {
                tracing::warn!(%error, "remote HTTP request failed");
            }
            let _ = tx.send(result);
        });
        Box::pin(async move {
            rx.await
                .map_err(|_| anyhow!("remote HTTP worker stopped before returning a response"))?
        })
    }
}

async fn send_request(
    client: &reqwest::Client,
    request: Request<AsyncBody>,
) -> Result<Response<AsyncBody>> {
    let (parts, mut body) = request.into_parts();
    let mut body_bytes = Vec::new();
    body.read_to_end(&mut body_bytes).await?;

    let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())?;
    let url = reqwest::Url::parse(&parts.uri.to_string())?;
    let mut builder = client.request(method, url);
    for (name, value) in &parts.headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes())?;
        let value = reqwest::header::HeaderValue::from_bytes(value.as_bytes())?;
        builder = builder.header(name, value);
    }
    if let Some(RequestTimeout(timeout)) = parts.extensions.get::<RequestTimeout>() {
        builder = builder.timeout(*timeout);
    }
    if !body_bytes.is_empty() {
        builder = builder.body(body_bytes);
    }

    let response = builder.send().await?;
    let status = StatusCode::from_u16(response.status().as_u16())?;
    let mut output = Response::builder().status(status);
    for (name, value) in response.headers() {
        let name = http::HeaderName::from_bytes(name.as_str().as_bytes())?;
        let value = http::HeaderValue::from_bytes(value.as_bytes())?;
        output = output.header(name, value);
    }
    let bytes = response.bytes().await?;
    output
        .body(AsyncBody::from(bytes.to_vec()))
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn bridges_remote_response_headers_status_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local server");
        let address = listener.local_addr().expect("local address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await.expect("read request");
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!",
                )
                .await
                .expect("write response");
        });

        let client = new_client(TokioHandle::current()).expect("remote client");
        let mut response = client
            .get(
                &format!("http://{address}/icon.png"),
                AsyncBody::empty(),
                true,
            )
            .await
            .expect("request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .await
            .expect("read body");
        assert_eq!(body, b"PNG!");
        server.await.expect("server task");
    }
}
