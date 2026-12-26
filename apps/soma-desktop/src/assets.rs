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
        _ => None,
    }
}
