//! Only the built client is public. Never serve arbitrary files under a target directory.
use super::browser::BrowserTickets;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

pub(super) fn lookup(path: &str) -> Option<(&str, &'static str)> {
    let name = path.strip_prefix('/')?;
    let mime = match name {
        "" | "index.html" => return Some(("index.html", "text/html; charset=utf-8")),
        "boot.js" | "harness.mjs" | "terminal.mjs" | "voice.mjs" | "pkg/jcode_desktop_web.js" => {
            "text/javascript"
        }
        "pkg/jcode_desktop_web_bg.wasm" => "application/wasm",
        "pkg/IBMPlexSans-Regular.ttf" | "pkg/Lilex-Regular.ttf" => "font/ttf",
        "pkg/license.txt" | "pkg/OFL.txt" => "text/plain; charset=utf-8",
        _ => return None,
    };
    Some((name, mime))
}

fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    let sibling = bin.join("web");
    if sibling.join("index.html").is_file() {
        return Some(sibling);
    }
    #[cfg(target_os = "macos")]
    {
        let bundled = bin.parent()?.join("Resources/web");
        if bin.ends_with("MacOS") && bundled.join("index.html").is_file() {
            return Some(bundled);
        }
        if jcode_env::var_os("JCODE_TEST_SESSION").is_none() {
            return Some(PathBuf::from(
                "/Applications/Jcode.app/Contents/Resources/web",
            ));
        }
    }
    None
}

async fn open(
    browser: Option<&BrowserTickets>,
    asset: &str,
) -> Option<(String, tokio::fs::File, u64)> {
    let origin = browser?.origin();
    let root = bundle()?;
    let path = root.join(asset);
    let meta = tokio::fs::symlink_metadata(&path).await.ok()?;
    if !meta.is_file()
        || meta.len() > 160 * 1024 * 1024
        || tokio::fs::canonicalize(&path).await.ok()?
            != tokio::fs::canonicalize(&root).await.ok()?.join(asset)
    {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    Some((origin.to_owned(), file, meta.len()))
}

pub(super) async fn serve(
    stream: &mut TcpStream,
    browser: Option<&BrowserTickets>,
    asset: &str,
    mime: &str,
) -> std::io::Result<()> {
    let Some((origin, mut file, length)) = open(browser, asset).await else {
        return stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    };
    let socket = origin.replacen("http", "ws", 1);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {length}\r\n\
         X-Jcode-Web: 1\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob:; connect-src 'self' {socket}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    tokio::io::copy(&mut file, stream).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_asset_paths_on_the_configured_authority() {
        for path in [
            "/pkg/",
            "/pkg/../devices.json",
            "/boot.js/",
            "/%2e%2e",
            "/pkg/jcode_desktop_web.d.ts",
            "//index.html",
        ] {
            assert!(lookup(path).is_none(), "{path}");
        }
        let origin =
            BrowserTickets::new("http://127.0.0.1:7890", "127.0.0.1:7890".parse().unwrap())
                .unwrap();
        for (host, allowed) in [
            ("127.0.0.1:7890", true),
            ("example.com", false),
            ("127.0.0.1:7890\r\nHost: 127.0.0.1:7890", false),
        ] {
            let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert_eq!(origin.accepts_asset(req.as_bytes()), allowed);
        }
    }
}
