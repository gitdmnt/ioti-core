//! Public addresses only: the guard a `chat` place's `web_fetch` runs under (design-multi-speaker 5.3), so
//! whoever talks there cannot make the bot read the home LAN, the machine itself or a cloud metadata address.
//!
//! Inside `public_only`, `http::client()` is a client of its own that connects to public addresses only: its
//! resolver drops every internal address a host name resolves to, it follows a redirect only to a public
//! http(s) URL, and it takes no system proxy (a proxy would resolve the name instead of the resolver).
//! A URL whose host is an IP address skips the resolver, so `load_page` and `fetch_binary` check theirs
//! (`check_url`); the requests of the scrapers and remote readers go to fixed public hosts or to the host of
//! the URL already checked. The reader CLIs (trafilatura, lynx) fetch on their own and are skipped.
//! Outside the guard nothing changes.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::LazyLock;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

tokio::task_local! {
    static PUBLIC_ONLY: bool;
}

/// Runs `fut` with the guard on: its requests reach public addresses only.
pub async fn public_only<F: Future>(fut: F) -> F::Output {
    PUBLIC_ONLY.scope(true, fut).await
}

/// Whether the running task is inside `public_only`.
pub fn active() -> bool {
    PUBLIC_ONLY.try_with(|on| *on).unwrap_or(false)
}

/// `tokio::spawn` that keeps the guard of the spawning task (a task-local does not cross a spawn).
pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let on = active();
    tokio::spawn(PUBLIC_ONLY.scope(on, fut))
}

/// The guarded client (`http::client` inside `public_only`).
pub(super) static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            match check_url(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(e),
            }
        }))
        .dns_resolver(std::sync::Arc::new(PublicDns))
        .no_proxy()
        .build()
        .expect("reqwest client")
});

/// Resolves a host name to its public addresses; a name with none fails.
struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let public = public_addrs(&host).await?;
            if public.is_empty() {
                return Err(Refused(format!("{host} resolves to internal addresses only")).into());
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

async fn public_addrs(host: &str) -> std::io::Result<Vec<SocketAddr>> {
    Ok(tokio::net::lookup_host((host, 0))
        .await?
        .filter(|a| is_public(a.ip()))
        .collect())
}

/// Why the guard refused a URL.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refused: {} (only public addresses can be read here)",
            self.0
        )
    }
}

impl std::error::Error for Refused {}

/// An http(s) URL whose host, when it is an IP address, is public. Host names are left to the resolver.
pub fn check_url(url: &Url) -> Result<(), Refused> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Refused(format!("{} is not an http(s) URL", url.scheme())));
    }
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(Host::Domain(_)) => return Ok(()),
        None => return Err(Refused(format!("{url} has no host"))),
    };
    match is_public(ip) {
        true => Ok(()),
        false => Err(Refused(format!("{ip} is an internal address"))),
    }
}

/// `check_url` on a URL string; one that does not parse is left to the request (it fails there).
pub fn check_str(url: &str) -> Result<(), Refused> {
    match Url::parse(url) {
        Ok(u) => check_url(&u),
        Err(_) => Ok(()),
    }
}

/// `check_url`, and a host name must resolve to a public address, so the tool can say why it refuses before
/// any request. The resolver of the guarded client checks again on every connection.
pub async fn check(url: &str) -> Result<(), Refused> {
    let u = Url::parse(url).map_err(|e| Refused(format!("{url}: {e}")))?;
    check_url(&u)?;
    if let Some(Host::Domain(host)) = u.host()
        && let Ok(all) = tokio::net::lookup_host((host, 0)).await
    {
        // A name that does not resolve fails at the request, as anywhere else.
        let all: Vec<SocketAddr> = all.collect();
        if !all.is_empty() && !all.iter().any(|a| is_public(a.ip())) {
            return Err(Refused(format!(
                "{host} resolves to internal addresses only"
            )));
        }
    }
    Ok(())
}

/// A global unicast address: not loopback, private, link-local (the cloud metadata address), shared (CGNAT),
/// documentation, benchmarking, multicast, reserved or unspecified. An IPv6 address that carries an IPv4 one
/// (mapped, compatible, NAT64, 6to4) is judged by the IPv4 one.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (18..20).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4() {
        // `::ffff:a.b.c.d` and the old `::a.b.c.d`; `::` and `::1` are not IPv4 ones.
        if !ip.is_unspecified() && !ip.is_loopback() {
            return public_v4(v4);
        }
    }
    let s = ip.segments();
    if s[0] == 0x64 && s[1] == 0xff9b {
        // NAT64 `64:ff9b::/96` and the local `64:ff9b:1::/48`.
        return s[2] == 0 && public_v4(Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32));
    }
    if s[0] == 0x2002 {
        // 6to4 carries the IPv4 address in its second and third segments.
        return public_v4(Ipv4Addr::from(((s[1] as u32) << 16) | s[2] as u32));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || (s[0] & 0xfe00) == 0xfc00 // unique local
        || (s[0] & 0xffc0) == 0xfe80 // link-local
        || (s[0] & 0xffc0) == 0xfec0 // site-local
        || (s[0] & 0xff00) == 0xff00 // multicast
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x2001 && s[1] < 0x0200) // Teredo, benchmarking, ORCHID and other IETF ranges
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)) // discard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "127.255.0.9",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.100.100.200",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "2002:c0a8:101::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn urls_with_internal_ip_hosts_are_refused() {
        for url in [
            "http://127.0.0.1:8080/admin",
            "http://[::1]:80/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:10.0.0.1]/",
            "file:///etc/hosts",
            "ftp://example.com/",
        ] {
            assert!(check_str(url).is_err(), "{url}");
        }
        assert!(check_str("https://example.com/a").is_ok());
        assert!(check_str("http://8.8.8.8/").is_ok());
    }

    #[tokio::test]
    async fn names_of_the_machine_itself_are_refused() {
        assert!(check("http://localhost:3000/").await.is_err());
        assert!(check("http://127.0.0.1/").await.is_err());
    }

    /// The guarded client neither connects to an internal address nor follows a redirect to one, and the guard
    /// crosses `spawn`.
    #[tokio::test]
    async fn the_guarded_client_reaches_no_internal_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });
        let by_name = format!("http://localhost:{port}/");
        let open = super::super::http::client().get(&by_name).send().await;
        assert_eq!(open.unwrap().text().await.unwrap(), "secret");
        let guarded = public_only(async {
            assert!(active());
            super::super::http::client().get(&by_name).send().await
        })
        .await;
        assert!(guarded.is_err(), "{guarded:?}");
        let spawned = public_only(async { spawn(async { active() }).await.unwrap() }).await;
        assert!(spawned);
        assert!(!active());
    }

    /// A server on 127.0.0.1 answering every request with `answer`; its port.
    async fn serve(answer: String) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(answer.as_bytes()).await;
            }
        });
        port
    }

    /// A redirect to an internal address is not followed, by IP address (the policy) or by name (the resolver).
    /// The first request goes to 127.0.0.1 by IP address, which only the client's callers check (`check_url`).
    #[tokio::test]
    async fn the_guarded_client_follows_no_redirect_inward() {
        let secret =
            serve("HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\nsecret".into())
                .await;
        for to in [
            format!("http://127.0.0.1:{secret}/"),
            format!("http://localhost:{secret}/"),
        ] {
            let hop = serve(format!(
                "HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            ))
            .await;
            let start = format!("http://127.0.0.1:{hop}/");
            let open = super::super::http::client()
                .get(&start)
                .send()
                .await
                .unwrap();
            assert_eq!(open.text().await.unwrap(), "secret", "{to}");
            let guarded = CLIENT.get(&start).send().await;
            assert!(guarded.is_err(), "{to}: {guarded:?}");
        }
    }
}
