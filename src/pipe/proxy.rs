use std::{
    future::Future,
    io,
    pin::Pin,
    str::FromStr,
    task::{Context, Poll},
};

use better_socks::tcp::Socks5Stream;
use bytes::Bytes;
use http::{
    StatusCode,
    uri::{InvalidUri, Scheme, Uri},
};
use http_body_util::{Empty, Full};
use hyper::{Request, Response, body::Incoming};
use hyper_tls::{HttpsConnector, native_tls::TlsConnector};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioIo,
};
use tokio::net::TcpStream;
use tower_service::Service;

use crate::common::PipeError;

enum FetchRequest {
    GetUri(Uri),
    RequestIncoming(Request<Incoming>),
}

#[derive(Debug, Clone)]
struct Socks5Connector {
    proxy_host: String,
    proxy_port: u16,
}

impl Socks5Connector {
    fn new(proxy: &str) -> Result<Self, PipeError> {
        let proxy_uri = Uri::from_str(proxy)?;
        let proxy_host = proxy_uri.host().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("SOCKS5 proxy does not contain a host: {proxy}"),
            )
        })?;
        let proxy_host = proxy_host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(proxy_host);
        Ok(Self {
            proxy_host: proxy_host.to_owned(),
            proxy_port: proxy_uri.port_u16().unwrap_or(1080),
        })
    }

    async fn connect_target(&self, target: &Uri) -> io::Result<TokioIo<TcpStream>> {
        let host = target
            .host()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target URI does not contain a host"))?;
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let port = target.port_u16().unwrap_or(if target.scheme() == Some(&Scheme::HTTPS) {
            443
        } else {
            80
        });

        let stream = Socks5Stream::connect((self.proxy_host.as_str(), self.proxy_port), (host, port))
            .await
            .map_err(io::Error::other)?;

        Ok(TokioIo::new(stream.into_inner()))
    }
}

impl Service<Uri> for Socks5Connector {
    type Response = TokioIo<TcpStream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Uri) -> Self::Future {
        let connector = self.clone();
        Box::pin(async move { connector.connect_target(&req).await })
    }
}

fn proxied_https_connector(proxy: &str) -> Result<HttpsConnector<Socks5Connector>, PipeError> {
    let tls = TlsConnector::new()?;
    Ok(HttpsConnector::from((Socks5Connector::new(proxy)?, tls.into())))
}

fn forward_uri<B>(forward_url: &str, req: &Request<B>) -> Result<Uri, InvalidUri> {
    let forward_uri = match req.uri().query() {
        Some(query) => &format!("{forward_url}?{query}"),
        None => forward_url,
    };

    Uri::from_str(forward_uri)
}

fn create_proxied_request<B>(forward_url: &str, mut request: Request<B>) -> Result<Request<B>, PipeError> {
    // todo: support gzip decompression later
    match request.headers_mut().entry("Accept-Encoding") {
        hyper::header::Entry::Vacant(entry) => {
            entry.insert("identity".parse()?);
        }
        hyper::header::Entry::Occupied(mut entry) => {
            entry.insert("identity".parse()?);
        }
    }
    // replace host
    let destination = forward_uri(forward_url, &request)?;
    if let Some(host) = destination.host() {
        match request.headers_mut().entry("Host") {
            hyper::header::Entry::Vacant(entry) => {
                entry.insert(host.parse()?);
            }
            hyper::header::Entry::Occupied(mut entry) => {
                entry.insert(host.parse()?);
            }
        }
    }
    *request.uri_mut() = destination;
    Ok(request)
}

async fn handle_response(
    response: Result<Response<Incoming>, hyper_util::client::legacy::Error>,
) -> Result<Response<Incoming>, PipeError> {
    match response {
        Ok(v) => Ok(v),
        Err(e) => Err(PipeError::HyperLegacyError(e)),
    }
}

async fn https_fetch(request: FetchRequest, proxy: &str) -> Result<Response<Incoming>, PipeError> {
    let builder = Client::builder(hyper_util::rt::TokioExecutor::new());
    let response = if proxy.is_empty() {
        match request {
            FetchRequest::RequestIncoming(request) => builder.build(HttpsConnector::new()).request(request).await,
            FetchRequest::GetUri(uri) => {
                let client = builder.build(HttpsConnector::new());
                let request = Request::builder().uri(uri).body(Empty::<Bytes>::new())?;
                client.request(request).await
            }
        }
    } else {
        match request {
            FetchRequest::RequestIncoming(request) => {
                builder.build(proxied_https_connector(proxy)?).request(request).await
            }
            FetchRequest::GetUri(uri) => {
                let client = builder.build(proxied_https_connector(proxy)?);
                let request = Request::builder().uri(uri).body(Empty::<Bytes>::new())?;
                client.request(request).await
            }
        }
    };
    handle_response(response).await
}

pub async fn http_https_get(uri: &str, proxy: &str) -> Result<Response<Incoming>, PipeError> {
    let uri_parsed = Uri::from_str(uri)?;
    if let Some(a) = uri_parsed.scheme() {
        if a == &Scheme::HTTPS {
            return https_fetch(FetchRequest::GetUri(uri_parsed), proxy).await;
        } else if a == &Scheme::HTTP {
            let builder = Client::builder(hyper_util::rt::TokioExecutor::new());
            let request = Request::builder().uri(uri).body(Empty::<Bytes>::new())?;
            let response = builder.build(HttpConnector::new()).request(request).await;
            return handle_response(response).await;
        };
    };
    Err(PipeError::UnsupportedSchemeError)
}

pub async fn https_call(
    forward_uri: &str,
    request: Request<Incoming>,
    proxy: &str,
) -> Result<Response<Incoming>, PipeError> {
    let proxied_request = create_proxied_request(forward_uri, request)?;
    https_fetch(FetchRequest::RequestIncoming(proxied_request), proxy).await
}

pub async fn http_call(forward_uri: &str, request: Request<Incoming>) -> Result<Response<Incoming>, PipeError> {
    let proxied_request = create_proxied_request(forward_uri, request)?;
    let response = Client::builder(hyper_util::rt::TokioExecutor::new())
        .build(HttpConnector::new())
        .request(proxied_request)
        .await;
    handle_response(response).await
}

pub fn handle_error(error: String) -> Result<Response<Full<Bytes>>, PipeError> {
    match Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(Full::from(error))
    {
        Ok(v) => Ok(v),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn socks5_connector_performs_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();

            let mut greeting = [0u8; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            stream.write_all(&[0x05, 0x00]).await.unwrap();

            let mut request = [0u8; 4];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..3], &[0x05, 0x01, 0x00]);
            assert_eq!(request[3], 0x03);

            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await.unwrap();
            let mut host = vec![0u8; length[0] as usize];
            stream.read_exact(&mut host).await.unwrap();
            assert_eq!(host.as_slice(), b"example.com");

            let mut port = [0u8; 2];
            stream.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 443);

            stream
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
        });

        let connector = Socks5Connector::new(&format!("socks5://{proxy_addr}")).unwrap();
        let stream = connector
            .connect_target(&Uri::from_static("https://example.com"))
            .await
            .unwrap();
        drop(stream);
        server.await.unwrap();
    }
}
