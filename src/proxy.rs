//! The HTTP and SOCKS5 proxy. Every connection gets a link from the pool.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

use crate::links::{Lease, Pool};

const BUFFER: usize = 16 << 10;
const MAX_HEAD: usize = 256 << 10;
/// How long a connection may sit silent once one side is done.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(120);

const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";
const BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
const BAD_GATEWAY: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n";

pub async fn serve(listener: TcpListener, pool: Arc<Pool>) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let pool = pool.clone();
                // A failed connection only matters to the program that made it.
                tokio::spawn(async move { handle(client, &pool).await });
            }
            Err(_) => sleep(Duration::from_millis(50)).await, // out of sockets
        }
    }
}

async fn handle(mut client: TcpStream, pool: &Pool) -> io::Result<()> {
    client.set_nodelay(true)?;
    match client.read_u8().await? {
        5 => socks(client, pool).await,
        first => http(first, client, pool).await,
    }
}

// ── SOCKS5 ──────────────────────────────────────────────────────────────────

async fn socks(mut client: TcpStream, pool: &Pool) -> io::Result<()> {
    const OK: u8 = 0;
    const REFUSED: u8 = 5;
    const COMMAND_NOT_SUPPORTED: u8 = 7;
    const ADDRESS_NOT_SUPPORTED: u8 = 8;
    let reply = |code| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];

    let methods = client.read_u8().await?;
    client.read_exact(&mut vec![0; methods.into()]).await?;
    client.write_all(&[5, 0]).await?; // no authentication

    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    let [_, command, _, address_type] = request;
    if command != 1 {
        return client.write_all(&reply(COMMAND_NOT_SUPPORTED)).await;
    }
    let host = match address_type {
        1 => Ipv4Addr::from(client.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(client.read_u128().await?).to_string(),
        3 => {
            let mut name = vec![0; client.read_u8().await?.into()];
            client.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(io::Error::other)?
        }
        _ => return client.write_all(&reply(ADDRESS_NOT_SUPPORTED)).await,
    };
    let port = client.read_u16().await?;

    let Ok((server, lease)) = pool.dial(&host, port).await else {
        return client.write_all(&reply(REFUSED)).await;
    };
    client.write_all(&reply(OK)).await?;
    pipe(client, server, lease, HALF_CLOSED_IDLE).await
}

// ── HTTP ────────────────────────────────────────────────────────────────────

async fn http(first: u8, mut client: TcpStream, pool: &Pool) -> io::Result<()> {
    let (head, body) = read_head(first, &mut client).await?;
    let Some(request) = Request::parse(&head) else {
        return client.write_all(BAD_REQUEST).await;
    };
    let Ok((mut server, lease)) = pool.dial(&request.host, request.port).await else {
        return client.write_all(BAD_GATEWAY).await;
    };
    match request.forward {
        None => client.write_all(ESTABLISHED).await?,
        Some(head) => server.write_all(&head).await?,
    }
    server.write_all(&body).await?;
    pipe(client, server, lease, HALF_CLOSED_IDLE).await
}

/// The request head, and whatever the client already sent after it.
async fn read_head(first: u8, client: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    const END: &[u8] = b"\r\n\r\n";
    let mut data = vec![first];
    loop {
        if let Some(at) = data.windows(END.len()).position(|w| w == END) {
            let body = data.split_off(at + END.len());
            return Ok((data, body));
        }
        if data.len() > MAX_HEAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if client.read_buf(&mut data).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    host: String,
    port: u16,
    /// The head to send on, or None for a CONNECT tunnel.
    forward: Option<Vec<u8>>,
}

impl Request {
    fn parse(head: &[u8]) -> Option<Self> {
        // Latin-1, so any header byte survives the round trip.
        let text: String = head.iter().map(|&b| b as char).collect();
        let mut lines = text.trim_end_matches("\r\n").split("\r\n");
        let mut words = lines.next()?.splitn(3, ' ');
        let (method, target, version) = (words.next()?, words.next()?, words.next()?);

        if method == "CONNECT" {
            let (host, port) = split_host(target, 443)?;
            return Some(Self { host, port, forward: None });
        }

        let (scheme, rest) = target.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let rest = rest.split('#').next()?;
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (host, port) = split_host(authority, 80)?;
        let slash = if path.starts_with('/') { "" } else { "/" };

        // One request per server connection: the client's next request may be
        // for another host, so ask both ends to close after this one.
        let named = |line: &str, name: &str| {
            line.split_once(':').is_some_and(|(n, _)| n.trim().eq_ignore_ascii_case(name))
        };
        let headers: Vec<&str> = lines.collect();
        let upgrade = headers.iter().any(|h| named(h, "upgrade"));
        let mut forward = format!("{method} {slash}{path} {version}\r\n");
        for header in headers {
            let drop = ["proxy-connection", "proxy-authorization", "keep-alive"]
                .iter()
                .any(|name| named(header, name))
                || (!upgrade && named(header, "connection"));
            if !drop {
                forward.push_str(header);
                forward.push_str("\r\n");
            }
        }
        if !upgrade {
            forward.push_str("Connection: close\r\n");
        }
        forward.push_str("\r\n");
        Some(Self { host, port, forward: Some(forward.chars().map(|c| c as u8).collect()) })
    }
}

/// Splits "host", "host:port" or "[ipv6]:port".
fn split_host(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let address = authority.rsplit('@').next()?; // without any user name
    let (host, port) = match address.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?,
        None => address.split_at(address.find(':').unwrap_or(address.len())),
    };
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => default_port,
        Some("") => default_port,
        Some(number) => number.parse().ok()?,
        None => return None,
    };
    (!host.is_empty()).then(|| (host.to_owned(), port))
}

// ── Relaying ────────────────────────────────────────────────────────────────

/// Relays both ways until both sides finish or either one fails.
async fn pipe(
    mut client: TcpStream,
    mut server: TcpStream,
    lease: Option<Lease>,
    half_closed_idle: Duration,
) -> io::Result<()> {
    server.set_nodelay(true)?;
    let moved = AtomicU64::new(0);
    let (client_read, client_write) = client.split();
    let (server_read, server_write) = server.split();
    let mut up = pin!(relay(client_read, server_write, |bytes| {
        moved.fetch_add(bytes as u64, Relaxed);
        if let Some(link) = &lease {
            link.add_sent(bytes);
        }
    }));
    let mut down = pin!(relay(server_read, client_write, |bytes| {
        moved.fetch_add(bytes as u64, Relaxed);
        if let Some(link) = &lease {
            link.add_received(bytes);
        }
    }));
    tokio::select! {
        done = &mut up => { done?; finish(down, &moved, half_closed_idle).await }
        done = &mut down => { done?; finish(up, &moved, half_closed_idle).await }
    }
}

async fn relay(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    count: impl Fn(usize),
) -> io::Result<()> {
    let mut buffer = vec![0; BUFFER];
    loop {
        let bytes = from.read(&mut buffer).await?;
        if bytes == 0 {
            return to.shutdown().await;
        }
        count(bytes);
        to.write_all(&buffer[..bytes]).await?;
    }
}

/// Waits for the second direction, but not for ever if it has gone silent.
async fn finish(
    rest: impl Future<Output = io::Result<()>>,
    moved: &AtomicU64,
    idle: Duration,
) -> io::Result<()> {
    let mut rest = pin!(rest);
    loop {
        let before = moved.load(Relaxed);
        match timeout(idle, &mut rest).await {
            Ok(done) => return done,
            Err(_) if moved.load(Relaxed) == before => return Ok(()),
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    const LIMIT: Duration = Duration::from_secs(5);

    #[test]
    fn splits_hosts_and_ports() {
        let split = |s| split_host(s, 443);
        assert_eq!(split("example.com:8443"), Some(("example.com".into(), 8443)));
        assert_eq!(split("example.com"), Some(("example.com".into(), 443)));
        assert_eq!(split("example.com:"), Some(("example.com".into(), 443)));
        assert_eq!(split("192.0.2.7:80"), Some(("192.0.2.7".into(), 80)));
        assert_eq!(split("[2606:4700::1]:80"), Some(("2606:4700::1".into(), 80)));
        assert_eq!(split("[::1]"), Some(("::1".into(), 443)));
        assert_eq!(split("user:pass@example.com:1"), Some(("example.com".into(), 1)));
        for bad in ["", ":443", "example.com:x", "example.com:65536", "[::1", "[::1]x"] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    fn forwarded(request: &str) -> String {
        let request = Request::parse(request.as_bytes()).unwrap();
        String::from_utf8(request.forward.unwrap()).unwrap()
    }

    #[test]
    fn rewrites_a_plain_request_for_the_server() {
        let head = forwarded(
            "GET http://example.com:81/a?b=1#c HTTP/1.1\r\nHost: example.com\r\n\
             Proxy-Connection: keep-alive\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\n",
        );
        assert_eq!(
            head,
            "GET /a?b=1 HTTP/1.1\r\nHost: example.com\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        assert!(forwarded("GET http://a HTTP/1.1\r\n\r\n").starts_with("GET / HTTP/1.1\r\n"));
        assert!(forwarded("GET http://a?q HTTP/1.1\r\n\r\n").starts_with("GET /?q HTTP/1.1\r\n"));
    }

    #[test]
    fn keeps_the_connection_header_of_an_upgrade() {
        let head = forwarded(
            "GET http://a/ HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        );
        assert!(head.contains("Connection: Upgrade\r\n") && !head.contains("close"));
    }

    #[test]
    fn keeps_header_bytes_that_are_not_utf8() {
        let request = Request::parse(b"GET http://a/ HTTP/1.1\r\nX: \xe9\xff\r\n\r\n").unwrap();
        let head = request.forward.unwrap();
        assert!(head.windows(5).any(|w| w == b"X: \xe9\xff"));
    }

    #[test]
    fn refuses_requests_it_cannot_send_on() {
        for bad in [
            "GET / HTTP/1.1\r\n\r\n",
            "GET https://example.com/ HTTP/1.1\r\n\r\n",
            "GET http:///path HTTP/1.1\r\n\r\n",
            "CONNECT :443 HTTP/1.1\r\n\r\n",
            "nonsense\r\n\r\n",
            "\r\n\r\n",
        ] {
            assert_eq!(Request::parse(bad.as_bytes()), None, "{bad:?}");
        }
    }

    // End to end through the proxy to a local server. Local destinations use
    // normal routing, so these need no network.

    async fn start_proxy() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Arc::new(Pool::default())));
        address
    }

    async fn start_echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    tokio::io::copy(&mut read, &mut write).await
                });
            }
        });
        address
    }

    async fn expect(stream: &mut TcpStream, wanted: &[u8]) {
        let mut got = vec![0; wanted.len()];
        timeout(LIMIT, stream.read_exact(&mut got)).await.unwrap().unwrap();
        assert_eq!(got, wanted);
    }

    #[tokio::test]
    async fn http_connect_tunnel() {
        let (echo, proxy) = (start_echo().await, start_proxy().await);
        let mut client = TcpStream::connect(proxy).await.unwrap();
        // The client may send data before it has the answer.
        let hello = format!("CONNECT {echo} HTTP/1.1\r\nHost: x\r\n\r\nearly");
        client.write_all(hello.as_bytes()).await.unwrap();
        expect(&mut client, ESTABLISHED).await;
        expect(&mut client, b"early").await;
        client.write_all(b"ping").await.unwrap();
        expect(&mut client, b"ping").await;
    }

    #[tokio::test]
    async fn socks5_by_name() {
        let (echo, proxy) = (start_echo().await, start_proxy().await);
        let mut client = TcpStream::connect(proxy).await.unwrap();
        client.write_all(&[5, 1, 0]).await.unwrap();
        expect(&mut client, &[5, 0]).await;
        let mut request = vec![5, 1, 0, 3, 9];
        request.extend_from_slice(b"localhost");
        request.extend_from_slice(&echo.port().to_be_bytes());
        client.write_all(&request).await.unwrap();
        expect(&mut client, &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        client.write_all(b"pong").await.unwrap();
        expect(&mut client, b"pong").await;
    }

    #[tokio::test]
    async fn an_unreachable_server_is_reported() {
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let mut client = TcpStream::connect(start_proxy().await).await.unwrap();
        let request = format!("CONNECT {closed} HTTP/1.1\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        expect(&mut client, BAD_GATEWAY).await;
    }

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(near, listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    #[tokio::test]
    async fn an_answer_still_arrives_after_the_client_stops_sending() {
        let ((mut client, client_far), (server_far, mut server)) = (pair().await, pair().await);
        let piping = tokio::spawn(pipe(client_far, server_far, None, LIMIT));
        client.write_all(b"ask").await.unwrap();
        client.shutdown().await.unwrap();
        let mut asked = String::new();
        server.read_to_string(&mut asked).await.unwrap();
        assert_eq!(asked, "ask");
        server.write_all(b"answer").await.unwrap();
        drop(server);
        let mut answer = String::new();
        timeout(LIMIT, client.read_to_string(&mut answer)).await.unwrap().unwrap();
        assert_eq!(answer, "answer");
        piping.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_silent_server_is_dropped_after_the_client_leaves() {
        let ((mut client, client_far), (server_far, _server)) = (pair().await, pair().await);
        let piping = tokio::spawn(pipe(client_far, server_far, None, Duration::from_millis(50)));
        client.shutdown().await.unwrap();
        timeout(LIMIT, piping).await.unwrap().unwrap().unwrap();
    }
}
