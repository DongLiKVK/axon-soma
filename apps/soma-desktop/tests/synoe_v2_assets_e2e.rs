#![forbid(unsafe_code)]
#![cfg(feature = "embedded-bridge")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axon_budget::BudgetLimits;
use http::header::{CONTENT_TYPE, HOST};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use soma_core::{BridgeConfig, SessionBridge};
use soma_desktop::assets::{JS_ASSET_PATHS, app_icon_ico};
use soma_desktop::{
    DesktopBackend, DesktopServerConfig, DesktopServerHandle, DryRunTuiSpawner, TOKEN_HEADER_NAME,
    start_desktop_server,
};
use tempfile::TempDir;
use tokio::net::TcpStream;

const EXPECTED_ICON_ICO_SHA256: &str =
    "4652d99e887345ca6ee62be24ecd8a8dd825c7c15a563ce31a9eb2f52e4ca0ab";

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Pure-Rust FIPS 180-4 SHA-256 digest (lowercase hex) to avoid adding crate deps.
fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn open_temp_bridge(tmp: &TempDir) -> Arc<SessionBridge> {
    SessionBridge::open_without_env_discovery(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open temp bridge")
    .into_shared()
}

async fn start_embedded_server(tmp: &TempDir) -> DesktopServerHandle {
    let bridge = open_temp_bridge(tmp);
    start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop server")
}

async fn send_http(
    addr: SocketAddr,
    token: &str,
    method: Method,
    path: &str,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect server");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, addr.to_string())
        .header(TOKEN_HEADER_NAME, token)
        .body(Full::new(Bytes::new()))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    (status, headers, bytes)
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read ui dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_external_http_ref(url_rest: &str) -> bool {
    let host_part = url_rest
        .split(['/', '?', '#', '"', '\'', ')', ' ', '\t', '\r', '\n'])
        .next()
        .unwrap_or("");
    let host = host_part.split(':').next().unwrap_or("");
    !matches!(host, "" | "127.0.0.1" | "localhost" | "[::1]")
}

fn assert_no_external_asset_url(label: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    for needle in ["src=\"http", "src='http", "href=\"http", "href='http"] {
        let mut cursor = 0;
        while let Some(pos) = lower[cursor..].find(needle) {
            let abs = cursor + pos;
            let after_attr = &lower[abs + needle.len() - 4..];
            if let Some(rest) = after_attr
                .strip_prefix("https://")
                .or_else(|| after_attr.strip_prefix("http://"))
            {
                assert!(
                    !is_external_http_ref(rest),
                    "external CDN/asset URL found in {label}: {rest}"
                );
            }
            cursor = abs + needle.len();
        }
    }
    let mut cursor = 0;
    while let Some(pos) = lower[cursor..].find("url(") {
        let abs = cursor + pos;
        let inner = lower[abs + 4..]
            .trim_start()
            .trim_start_matches(['"', '\'']);
        if let Some(rest) = inner
            .strip_prefix("https://")
            .or_else(|| inner.strip_prefix("http://"))
        {
            assert!(
                !is_external_http_ref(rest),
                "external CSS url() found in {label}: {rest}"
            );
        }
        cursor = abs + 4;
    }
}

fn assert_no_unsafe_dom_sinks(label: &str, text: &str) {
    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(
            !text.contains(forbidden),
            "{label} must not contain {forbidden}"
        );
    }
}

fn assert_no_legacy_orange(label: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    for legacy in ["#e8521a", "#f06024"] {
        assert!(
            !lower.contains(legacy),
            "{label} must not contain legacy orange token {legacy}"
        );
    }
}

#[test]
fn sha256_known_vector_matches_fips_180_4() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn v2_app_icon_ico_matches_b2_shallow_sha256() {
    let ico_bytes = app_icon_ico();
    assert!(!ico_bytes.is_empty(), "app_icon_ico() must not be empty");
    let digest = sha256_hex(ico_bytes);
    assert_eq!(
        digest, EXPECTED_ICON_ICO_SHA256,
        "app_icon_ico() SHA-256 mismatch: expected B2 Shallow Synoe.ico"
    );
}

#[test]
fn v2_ui_directory_has_no_legacy_orange_unsafe_sinks_or_cdn_urls() {
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    collect_files(&ui_dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "expected files under apps/soma-desktop/ui"
    );

    for path in files {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "html" | "js" | "css" | "svg" | "json") {
            continue;
        }
        let rel = path
            .strip_prefix(&ui_dir)
            .expect("relative ui path")
            .to_string_lossy()
            .replace('\\', "/");
        let label = format!("ui/{rel}");
        let text = std::fs::read_to_string(&path).expect("read ui text file");
        assert_no_unsafe_dom_sinks(&label, &text);
        assert_no_external_asset_url(&label, &text);
        assert_no_legacy_orange(&label, &text);
    }
}

#[tokio::test]
async fn v2_served_brand_assets_tokens_and_motion_contract() {
    let tmp = TempDir::new().expect("tempdir");
    let server = start_embedded_server(&tmp).await;
    let addr = server.addr();
    let token = server.auth_token();

    // /favicon.ico matches embedded B2 Shallow icon byte-for-byte and hash.
    let (st, _, ico_bytes) = send_http(addr, token, Method::GET, "/favicon.ico").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ico_bytes.as_ref(), app_icon_ico());
    assert_eq!(sha256_hex(&ico_bytes), EXPECTED_ICON_ICO_SHA256);

    // /favicon.svg uses Berry Red (#bc2354 / #ff849f) and drops legacy orange.
    let (st, headers, svg_bytes) = send_http(addr, token, Method::GET, "/favicon.svg").await;
    assert_eq!(st, StatusCode::OK);
    let svg_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(svg_ct.contains("svg"), "unexpected svg ct: {svg_ct}");
    let svg = String::from_utf8_lossy(&svg_bytes);
    let svg_lower = svg.to_ascii_lowercase();
    assert!(
        svg_lower.contains("#bc2354"),
        "/favicon.svg must contain light Berry Red #bc2354"
    );
    assert!(
        svg_lower.contains("#ff849f"),
        "/favicon.svg must contain dark Berry Red #ff849f"
    );
    assert_no_legacy_orange("/favicon.svg", &svg);
    assert_no_external_asset_url("/favicon.svg", &svg);

    // /styles.css contains Berry Red tokens and .btn-danger-estop, with no legacy orange.
    let (st, headers, css_bytes) = send_http(addr, token, Method::GET, "/styles.css").await;
    assert_eq!(st, StatusCode::OK);
    let css_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(css_ct.contains("text/css"), "unexpected css ct: {css_ct}");
    let css = String::from_utf8_lossy(&css_bytes);
    let css_lower = css.to_ascii_lowercase();
    assert!(
        css_lower.contains("#bc2354"),
        "/styles.css must contain light Berry Red token #bc2354"
    );
    assert!(
        css_lower.contains("#ff849f"),
        "/styles.css must contain dark Berry Red token #ff849f"
    );
    assert!(
        css.contains(".btn-danger-estop"),
        "/styles.css must define .btn-danger-estop"
    );
    assert_no_legacy_orange("/styles.css", &css);
    assert_no_external_asset_url("/styles.css", &css);

    // /synoe_brand_motion.js is registered in JS_ASSET_PATHS and clean.
    assert!(
        JS_ASSET_PATHS.contains(&"/synoe_brand_motion.js"),
        "JS_ASSET_PATHS must contain /synoe_brand_motion.js"
    );
    let (st, headers, motion_bytes) =
        send_http(addr, token, Method::GET, "/synoe_brand_motion.js").await;
    assert_eq!(st, StatusCode::OK);
    let motion_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        motion_ct.contains("javascript"),
        "unexpected motion JS ct: {motion_ct}"
    );
    let motion_js = String::from_utf8_lossy(&motion_bytes);
    assert_no_unsafe_dom_sinks("/synoe_brand_motion.js", &motion_js);
    assert_no_external_asset_url("/synoe_brand_motion.js", &motion_js);
    for symbol in [
        "syncBrandMotion",
        "BrandMotion",
        "setSizeMode",
        "setReducedMotion",
        "getState",
    ] {
        assert!(
            motion_js.contains(symbol),
            "/synoe_brand_motion.js must expose {symbol}"
        );
    }

    // /index.html includes required V2 hooks and no legacy orange.
    let (st, _, html_bytes) = send_http(addr, token, Method::GET, "/index.html").await;
    assert_eq!(st, StatusCode::OK);
    let html = String::from_utf8_lossy(&html_bytes);
    for marker in [
        "synoe-session-brand-badge",
        "sysmetrics-status-tag",
        "btn-toggle-reduce-motion",
        "menu-reduce-motion-hint",
        "/synoe_brand_motion.js",
    ] {
        assert!(html.contains(marker), "/index.html missing {marker}");
    }
    assert_no_legacy_orange("/index.html", &html);
    assert_no_external_asset_url("/index.html", &html);

    server.shutdown();
}
