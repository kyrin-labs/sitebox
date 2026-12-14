//! Optional screenshots.
//!
//! A browser is not a dependency of the engine. When one is present the agent
//! can look; when one is not, `sitebox_shot` says so and the turn continues with
//! checks only. "Verified visually" is never claimed without a file on disk.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

use super::{ensure_dir, new_id, StudioState};

pub fn browser() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CHROME") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
        "/usr/bin/chromium",
        "/usr/bin/google-chrome",
    ] {
        if let Ok(out) = std::process::Command::new("which").arg(name).output() {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
    }
    None
}

pub async fn capture(
    st: &StudioState,
    site_id: &str,
    port: u16,
    width: u32,
    height: u32,
    route: &str,
) -> Result<Value> {
    let Some(chrome) = browser() else {
        bail!("no Chromium/Chrome found on this host (set CHROME to a browser binary to enable screenshots)");
    };
    let width = width.clamp(320, 2560);
    let height = height.clamp(320, 2000);
    let route = if route.starts_with('/') {
        route.to_string()
    } else {
        format!("/{route}")
    };
    let dir = st.data.join("shots").join(site_id);
    ensure_dir(&dir)?;
    let file = dir.join(format!("{}-{width}.png", new_id("shot")));
    let url = format!("http://127.0.0.1:{port}{route}");

    let mut last_err = String::new();
    for headless in ["--headless=new", "--headless"] {
        let out = tokio::time::timeout(
            Duration::from_secs(40),
            tokio::process::Command::new(&chrome)
                .args([
                    headless,
                    "--disable-gpu",
                    "--no-sandbox",
                    "--hide-scrollbars",
                    "--disable-dev-shm-usage",
                    "--force-device-scale-factor=1",
                    &format!("--window-size={width},{height}"),
                    &format!("--screenshot={}", file.display()),
                    &url,
                ])
                .output(),
        )
        .await;
        match out {
            Ok(Ok(o)) if o.status.success() && file.is_file() => {
                return Ok(json!({
                    "ok": true,
                    "path": file,
                    "url": format!("/api/studio/shots/{site_id}/{}", file.file_name().unwrap_or_default().to_string_lossy()),
                    "width": width,
                    "height": height,
                    "chrome": chrome,
                }));
            }
            Ok(Ok(o)) => {
                last_err = format!(
                    "{headless} exit {}: {}",
                    o.status,
                    String::from_utf8_lossy(&o.stderr)
                        .chars()
                        .take(300)
                        .collect::<String>()
                );
            }
            Ok(Err(e)) => last_err = format!("spawn {}: {e}", chrome.display()),
            Err(_) => last_err = format!("{headless} timed out after 40s"),
        }
    }
    Err(anyhow::anyhow!("screenshot failed: {last_err}")).context("chromium did not produce a file")
}

/// Render a local probe URL in the same browser used for screenshots and
/// return the DOM after scripts have run. Static fetching sees an empty shell
/// on JS apps; this is what lets the agent read a modern site instead of
/// guessing from snippets.
///
/// External pages go through `dump_external_dom` instead: Chromium has its own
/// network stack and would otherwise follow a redirect to loopback directly.
pub async fn dump_dom_at(url: &str, width: u32, height: u32) -> Result<String> {
    let u = reqwest::Url::parse(url).with_context(|| format!("not a URL: {url}"))?;
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_matches(|c| c == '[' || c == ']');
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        bail!("dump_dom_at only renders local probe URLs; use dump_external_dom for the web");
    }
    run_dump_dom(None, url, width, height).await
}

/// Render an external URL through a filtering SOCKS5 proxy. Checking the URL
/// once before spawning Chromium is not enough: Chrome resolves DNS and follows
/// redirects itself. The proxy vets every connection target with
/// `resolve_vetted`, and `<-loopback>` removes Chrome's implicit bypass so a
/// redirect to 127.0.0.1 cannot slip around it.
pub async fn dump_external_dom(
    root: &std::path::Path,
    url: &str,
    width: u32,
    height: u32,
) -> Result<String> {
    let allow = super::tools::allow_entries(root);
    super::tools::vet_url(&allow, url)?;
    let proxy = PublicProxy::start(allow).await?;
    let result = run_dump_dom(Some(proxy.addr), url, width, height).await;
    proxy.task.abort();
    result
}

async fn run_dump_dom(
    proxy: Option<std::net::SocketAddr>,
    url: &str,
    width: u32,
    height: u32,
) -> Result<String> {
    let Some(chrome) = browser() else {
        bail!("no Chromium/Chrome found on this host (set CHROME to enable rendering)");
    };
    // Headless Chrome refuses to go narrower than 500 CSS pixels; asking for
    // 375 silently gives 500. The probe reports the viewport it actually got so
    // nobody draws conclusions from a width the browser never rendered.
    let size = format!("--window-size={},{height}", width.max(500));
    let mut last_err = String::new();
    for headless in ["--headless=new", "--headless"] {
        let mut cmd = tokio::process::Command::new(&chrome);
        cmd.arg(headless).args([
            "--disable-gpu",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--virtual-time-budget=6000",
            size.as_str(),
            "--dump-dom",
        ]);
        if let Some(addr) = proxy {
            let proxy_arg = format!("--proxy-server=socks5://{addr}");
            cmd.args([
                "--disable-quic",
                "--disable-background-networking",
                proxy_arg.as_str(),
                "--proxy-bypass-list=<-loopback>",
            ]);
        }
        cmd.arg(url);
        let out = tokio::time::timeout(Duration::from_secs(30), cmd.output()).await;
        match out {
            Ok(Ok(o)) if o.status.success() => {
                let dom = String::from_utf8_lossy(&o.stdout).to_string();
                if dom.len() > 200 {
                    return Ok(dom);
                }
                last_err = format!("{headless} produced {} bytes", dom.len());
            }
            Ok(Ok(o)) => {
                last_err = format!(
                    "{headless} exit {}: {}",
                    o.status,
                    String::from_utf8_lossy(&o.stderr)
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            }
            Ok(Err(e)) => last_err = format!("spawn {}: {e}", chrome.display()),
            Err(_) => last_err = format!("{headless} timed out after 30s"),
        }
    }
    bail!("render failed for {url}: {last_err}")
}

struct PublicProxy {
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl PublicProxy {
    async fn start(allow: Vec<(String, Option<u16>)>) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("binding the external render proxy")?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let allow = allow.clone();
                tokio::spawn(async move {
                    let _ = socks_serve(stream, allow).await;
                });
            }
        });
        Ok(Self { addr, task })
    }
}

/// Minimal SOCKS5 CONNECT proxy: it resolves the destination, refuses anything
/// non-public (unless allowlisted), then connects to the vetted address.
async fn socks_serve(
    mut client: tokio::net::TcpStream,
    allow: Vec<(String, Option<u16>)>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut hello = [0u8; 2];
    client.read_exact(&mut hello).await?;
    if hello[0] != 5 {
        return Ok(());
    }
    let mut methods = vec![0u8; hello[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        client.write_all(&[5, 0xff]).await?;
        return Ok(());
    }
    client.write_all(&[5, 0]).await?;
    let mut head = [0u8; 4];
    client.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Ok(());
    }
    let host = match head[3] {
        1 => {
            let mut a = [0u8; 4];
            client.read_exact(&mut a).await?;
            std::net::IpAddr::from(a).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut h = vec![0u8; len[0] as usize];
            client.read_exact(&mut h).await?;
            String::from_utf8_lossy(&h).into_owned()
        }
        4 => {
            let mut a = [0u8; 16];
            client.read_exact(&mut a).await?;
            std::net::IpAddr::from(a).to_string()
        }
        _ => {
            socks_reply(&mut client, 8).await?;
            return Ok(());
        }
    };
    let mut p = [0u8; 2];
    client.read_exact(&mut p).await?;
    let port = u16::from_be_bytes(p);
    if head[1] != 1 {
        socks_reply(&mut client, 7).await?;
        return Ok(());
    }
    let allowed = super::tools::host_port_allowed(&allow, &host, port);
    let addrs = match super::tools::resolve_vetted(if allowed { &allow } else { &[] }, &host).await {
        Ok(a) => a,
        Err(_) => {
            socks_reply(&mut client, 2).await?;
            return Ok(());
        }
    };
    let mut upstream = None;
    for a in addrs {
        let target = std::net::SocketAddr::new(a.ip(), port);
        if let Ok(s) = tokio::net::TcpStream::connect(target).await {
            upstream = Some(s);
            break;
        }
    }
    let Some(mut upstream) = upstream else {
        socks_reply(&mut client, 5).await?;
        return Ok(());
    };
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn socks_reply(client: &mut tokio::net::TcpStream, code: u8) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::PublicProxy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn the_render_proxy_refuses_loopback_targets() {
        let proxy = PublicProxy::start(Vec::new()).await.expect("proxy");
        let mut s = tokio::net::TcpStream::connect(proxy.addr)
            .await
            .expect("connect");
        s.write_all(&[5, 1, 0]).await.unwrap();
        let mut hello = [0u8; 2];
        s.read_exact(&mut hello).await.unwrap();
        assert_eq!(hello, [5, 0]);
        // CONNECT 127.0.0.1:80
        s.write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let mut reply = [0u8; 2];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[0], 5);
        assert_eq!(reply[1], 2, "loopback must be refused");
        proxy.task.abort();
    }
}
