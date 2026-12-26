const INDEX_HTML: &str = include_str!("../ui/index.html");
const STYLES_CSS: &str = include_str!("../ui/styles.css");
const API_JS: &str = include_str!("../ui/api.js");
const DOM_JS: &str = include_str!("../ui/dom.js");
const TIMELINE_JS: &str = include_str!("../ui/timeline.js");
const REVIEW_WORKBENCH_JS: &str = include_str!("../ui/review_workbench.js");
const RENDER_CHAT_JS: &str = include_str!("../ui/render_chat.js");
const PANELS_JS: &str = include_str!("../ui/panels.js");
const GATEWAY_DRAWER_JS: &str = include_str!("../ui/gateway_drawer.js");
const EVENTS_JS: &str = include_str!("../ui/events.js");
const APP_JS: &str = include_str!("../ui/app.js");
const FAVICON_SVG: &str = include_str!("../ui/favicon.svg");
const FAVICON_ICO: &[u8] = include_bytes!("../../../packaging/tauri/icons/icon.ico");
const ICON_128_PNG: &[u8] = include_bytes!("../../../packaging/tauri/icons/128x128.png");
const ICON_256_PNG: &[u8] = include_bytes!("../../../packaging/tauri/icons/128x128@2x.png");
const MANIFEST_JSON: &str = r##"{
  "name": "Axon Soma",
  "short_name": "Axon Soma",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#f6f8fc",
  "theme_color": "#5b8ff2",
  "icons": [
    {
      "src": "/icon-128.png",
      "sizes": "128x128",
      "type": "image/png"
    },
    {
      "src": "/icon-256.png",
      "sizes": "256x256",
      "type": "image/png"
    }
  ]
}"##;

/// Returns the embedded multi-DPI Windows application icon (`icon.ico`).
#[must_use]
pub fn app_icon_ico() -> &'static [u8] {
    FAVICON_ICO
}

/// Ordered list of all embedded JavaScript static asset routes.
pub const JS_ASSET_PATHS: &[&str] = &[
    "/api.js",
    "/dom.js",
    "/timeline.js",
    "/review_workbench.js",
    "/render_chat.js",
    "/panels.js",
    "/gateway_drawer.js",
    "/events.js",
    "/app.js",
];

/// Resolves an embedded static UI asset by request path.
#[must_use]
pub fn lookup_asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/" | "/index.html" => Some(("text/html; charset=utf-8", INDEX_HTML.as_bytes())),
        "/styles.css" => Some(("text/css; charset=utf-8", STYLES_CSS.as_bytes())),
        "/api.js" => Some(("application/javascript; charset=utf-8", API_JS.as_bytes())),
        "/dom.js" => Some(("application/javascript; charset=utf-8", DOM_JS.as_bytes())),
        "/timeline.js" => Some((
            "application/javascript; charset=utf-8",
            TIMELINE_JS.as_bytes(),
        )),
        "/review_workbench.js" => Some((
            "application/javascript; charset=utf-8",
            REVIEW_WORKBENCH_JS.as_bytes(),
        )),
        "/render_chat.js" => Some((
            "application/javascript; charset=utf-8",
            RENDER_CHAT_JS.as_bytes(),
        )),
        "/panels.js" => Some((
            "application/javascript; charset=utf-8",
            PANELS_JS.as_bytes(),
        )),
        "/gateway_drawer.js" => Some((
            "application/javascript; charset=utf-8",
            GATEWAY_DRAWER_JS.as_bytes(),
        )),
        "/events.js" => Some((
            "application/javascript; charset=utf-8",
            EVENTS_JS.as_bytes(),
        )),
        "/app.js" => Some(("application/javascript; charset=utf-8", APP_JS.as_bytes())),
        "/favicon.svg" => Some(("image/svg+xml", FAVICON_SVG.as_bytes())),
        "/favicon.ico" => Some(("image/x-icon", FAVICON_ICO)),
        "/icon-128.png" => Some(("image/png", ICON_128_PNG)),
        "/icon-256.png" => Some(("image/png", ICON_256_PNG)),
        "/manifest.webmanifest" => Some((
            "application/manifest+json; charset=utf-8",
            MANIFEST_JSON.as_bytes(),
        )),
        _ => None,
    }
}
