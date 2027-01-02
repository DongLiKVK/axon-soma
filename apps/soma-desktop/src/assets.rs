const INDEX_HTML: &str = include_str!("../ui/index.html");
const STYLES_CSS: &str = concat!(
    include_str!("../ui/styles/01-tokens-shell.css"),
    "\n",
    include_str!("../ui/styles/02-stream-chat.css"),
    "\n",
    include_str!("../ui/styles/03-panels-controls.css"),
    "\n",
    include_str!("../ui/styles/04-timeline-review.css"),
    "\n",
    include_str!("../ui/styles/05-companion-polish.css"),
    "\n",
    include_str!("../ui/styles/05-companion-layout.css"),
    "\n",
    include_str!("../ui/styles/06-modals-onboarding-polish.css"),
    "\n",
    include_str!("../ui/styles/07-model-hub-preview.css"),
    "\n",
    include_str!("../ui/styles/task_cards.css"),
    "\n",
    include_str!("../ui/styles/09-synoe-compact.css"),
    "\n",
    include_str!("../ui/styles/10-synoe-brand-v2.css"),
);
const SYNOE_PHASE1_CSS: &str = include_str!("../ui/styles/08-synoe-phase1.css");
const API_JS: &str = include_str!("../ui/api.js");
const DOM_JS: &str = include_str!("../ui/dom.js");
const UI_UTILS_JS: &str = include_str!("../ui/ui_utils.js");
const MARKDOWN_TOKENS_JS: &str = include_str!("../ui/markdown_tokens.js");
const MARKDOWN_MERMAID_JS: &str = include_str!("../ui/markdown_mermaid.js");
const MARKDOWN_JS: &str = include_str!("../ui/markdown.js");
const TIMELINE_JS: &str = include_str!("../ui/timeline.js");
const REVIEW_WORKBENCH_JS: &str = include_str!("../ui/review_workbench.js");
const RENDER_THINKING_JS: &str = include_str!("../ui/render_thinking.js");
const RENDER_APPROVALS_JS: &str = include_str!("../ui/render_approvals.js");
const RENDER_CHAT_JS: &str = include_str!("../ui/render_chat.js");
const PANEL_DISPATCH_JS: &str = include_str!("../ui/panel_dispatch.js");
const PANEL_EXTENSIONS_JS: &str = include_str!("../ui/panel_extensions.js");
const PANEL_TOKENS_JS: &str = include_str!("../ui/panel_tokens.js");
const PANEL_HARNESS_JS: &str = include_str!("../ui/panel_harness.js");
const PANELS_JS: &str = include_str!("../ui/panels.js");
const POOL_V022_PANEL_JS: &str = include_str!("../ui/pool_v022_panel.js");
const GATEWAY_CATALOG_JS: &str = include_str!("../ui/gateway_catalog.js");
const GATEWAY_DRAWER_JS: &str = include_str!("../ui/gateway_drawer.js");
const EVENTS_JS: &str = include_str!("../ui/events.js");
const COMPOSER_UX_JS: &str = include_str!("../ui/composer_ux.js");
const COMPANION_WORKSPACE_JS: &str = include_str!("../ui/companion_workspace.js");
const COMPANION_TERMINAL_JS: &str = include_str!("../ui/companion_terminal.js");
const COMPANION_SIDEBAR_JS: &str = include_str!("../ui/companion_sidebar.js");
const COMMAND_PALETTE_JS: &str = include_str!("../ui/command_palette.js");
const INLINE_WIDGETS_JS: &str = include_str!("../ui/inline_widgets.js");
const PANEL_CONTEXT_METER_JS: &str = include_str!("../ui/panel_context_meter.js");
const PANEL_AUTOMATION_JS: &str = include_str!("../ui/panel_automation.js");
const PANEL_SYNOE_PHASE1_JS: &str = include_str!("../ui/panel_synoe_phase1.js");
const PANEL_SYNOE_MASTER_JS: &str = include_str!("../ui/panel_synoe_master.js");
const PANEL_SYSMETRICS_JS: &str = include_str!("../ui/panel_sysmetrics.js");
const ONBOARDING_JS: &str = include_str!("../ui/onboarding.js");
const EXTENSION_SLOTS_JS: &str = include_str!("../ui/extension_slots.js");
const WORKSPACE_SWITCHER_JS: &str = include_str!("../ui/workspace_switcher.js");
const SESSION_PERMISSIONS_JS: &str = include_str!("../ui/session_permissions.js");
const SESSION_CONTROLLER_JS: &str = include_str!("../ui/session_controller.js");
const SYNOE_BRAND_MOTION_JS: &str = include_str!("../ui/synoe_brand_motion.js");
const INTENT_JS: &str = include_str!("../ui/intent.js");
const APP_JS: &str = include_str!("../ui/app.js");
const BIND_JS: &str = include_str!("../ui/bind.js");
const FAVICON_SVG: &str = include_str!("../ui/favicon.svg");
const TITLEBAR_BLANK_SVG: &str =
    r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16"/>"#;
const FONT_IBM_PLEX_SANS: &[u8] = include_bytes!("../ui/fonts/ibm-plex-sans-latin.woff2");
const FONT_IBM_PLEX_MONO_400: &[u8] = include_bytes!("../ui/fonts/ibm-plex-mono-400-latin.woff2");
const FONT_IBM_PLEX_MONO_700: &[u8] = include_bytes!("../ui/fonts/ibm-plex-mono-700-latin.woff2");
const FAVICON_ICO: &[u8] = include_bytes!("../../../packaging/tauri/icons/icon.ico");
const ICON_128_PNG: &[u8] = include_bytes!("../../../packaging/tauri/icons/128x128.png");
const ICON_256_PNG: &[u8] = include_bytes!("../../../packaging/tauri/icons/128x128@2x.png");
const MANIFEST_JSON: &str = r##"{
  "name": "Soma",
  "short_name": "Soma",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#15171B",
  "theme_color": "#BC2354",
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

/// Generates a valid 16x16 32-bit transparent ICO for hiding the window titlebar small icon.
#[must_use]
pub fn blank_titlebar_ico() -> Vec<u8> {
    const XOR_BYTES: usize = 16 * 16 * 4;
    const AND_BYTES: usize = 16 * 4;
    const DIB_SIZE: u32 = 40 + (XOR_BYTES + AND_BYTES) as u32;
    let mut buf = Vec::with_capacity(6 + 16 + DIB_SIZE as usize);
    // ICONDIR
    buf.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    // ICONDIRENTRY
    buf.extend_from_slice(&[16, 16, 0, 0]);
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(&DIB_SIZE.to_le_bytes());
    buf.extend_from_slice(&22u32.to_le_bytes());
    // BITMAPINFOHEADER
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&16i32.to_le_bytes());
    buf.extend_from_slice(&32i32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&((XOR_BYTES + AND_BYTES) as u32).to_le_bytes());
    buf.extend_from_slice(&[0u8; 16]);
    // XOR mask (all transparent BGRA) + AND mask (all 0xFF)
    buf.resize(buf.len() + XOR_BYTES, 0x00);
    buf.resize(buf.len() + AND_BYTES, 0xFF);
    buf
}

/// Ordered list of all embedded CSS stylesheet slices composing `/styles.css`.
pub const CSS_SLICE_FILES: &[&str] = &[
    "styles/01-tokens-shell.css",
    "styles/02-stream-chat.css",
    "styles/03-panels-controls.css",
    "styles/04-timeline-review.css",
    "styles/05-companion-polish.css",
    "styles/05-companion-layout.css",
    "styles/06-modals-onboarding-polish.css",
    "styles/07-model-hub-preview.css",
    "styles/09-synoe-compact.css",
    "styles/10-synoe-brand-v2.css",
];

/// Ordered list of all embedded JavaScript static asset routes.
pub const JS_ASSET_PATHS: &[&str] = &[
    "/api.js",
    "/dom.js",
    "/ui_utils.js",
    "/markdown_tokens.js",
    "/markdown_mermaid.js",
    "/markdown.js",
    "/timeline.js",
    "/review_workbench.js",
    "/render_thinking.js",
    "/render_approvals.js",
    "/render_chat.js",
    "/panel_dispatch.js",
    "/panel_extensions.js",
    "/panel_tokens.js",
    "/panel_harness.js",
    "/panels.js",
    "/pool_v022_panel.js",
    "/gateway_catalog.js",
    "/gateway_drawer.js",
    "/events.js",
    "/composer_ux.js",
    "/companion_workspace.js",
    "/companion_terminal.js",
    "/companion_sidebar.js",
    "/command_palette.js",
    "/inline_widgets.js",
    "/panel_context_meter.js",
    "/panel_automation.js",
    "/panel_synoe_phase1.js",
    "/panel_synoe_master.js",
    "/panel_sysmetrics.js",
    "/onboarding.js",
    "/extension_slots.js",
    "/workspace_switcher.js",
    "/session_permissions.js",
    "/session_controller.js",
    "/synoe_brand_motion.js",
    "/intent.js",
    "/app.js",
    "/bind.js",
];

/// Resolves an embedded static UI asset by request path.
#[must_use]
pub fn lookup_asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/" | "/index.html" => Some(("text/html; charset=utf-8", INDEX_HTML.as_bytes())),
        "/styles.css" => Some(("text/css; charset=utf-8", STYLES_CSS.as_bytes())),
        "/styles/08-synoe-phase1.css" => {
            Some(("text/css; charset=utf-8", SYNOE_PHASE1_CSS.as_bytes()))
        }
        "/api.js" => Some(("application/javascript; charset=utf-8", API_JS.as_bytes())),
        "/dom.js" => Some(("application/javascript; charset=utf-8", DOM_JS.as_bytes())),
        "/ui_utils.js" => Some((
            "application/javascript; charset=utf-8",
            UI_UTILS_JS.as_bytes(),
        )),
        "/markdown_tokens.js" => Some((
            "application/javascript; charset=utf-8",
            MARKDOWN_TOKENS_JS.as_bytes(),
        )),
        "/markdown_mermaid.js" => Some((
            "application/javascript; charset=utf-8",
            MARKDOWN_MERMAID_JS.as_bytes(),
        )),
        "/markdown.js" => Some((
            "application/javascript; charset=utf-8",
            MARKDOWN_JS.as_bytes(),
        )),
        "/timeline.js" => Some((
            "application/javascript; charset=utf-8",
            TIMELINE_JS.as_bytes(),
        )),
        "/review_workbench.js" => Some((
            "application/javascript; charset=utf-8",
            REVIEW_WORKBENCH_JS.as_bytes(),
        )),
        "/render_thinking.js" => Some((
            "application/javascript; charset=utf-8",
            RENDER_THINKING_JS.as_bytes(),
        )),
        "/render_approvals.js" => Some((
            "application/javascript; charset=utf-8",
            RENDER_APPROVALS_JS.as_bytes(),
        )),
        "/render_chat.js" => Some((
            "application/javascript; charset=utf-8",
            RENDER_CHAT_JS.as_bytes(),
        )),
        "/panel_dispatch.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_DISPATCH_JS.as_bytes(),
        )),
        "/panel_extensions.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_EXTENSIONS_JS.as_bytes(),
        )),
        "/panel_tokens.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_TOKENS_JS.as_bytes(),
        )),
        "/panel_harness.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_HARNESS_JS.as_bytes(),
        )),
        "/panels.js" => Some((
            "application/javascript; charset=utf-8",
            PANELS_JS.as_bytes(),
        )),
        "/pool_v022_panel.js" => Some((
            "application/javascript; charset=utf-8",
            POOL_V022_PANEL_JS.as_bytes(),
        )),
        "/gateway_catalog.js" => Some((
            "application/javascript; charset=utf-8",
            GATEWAY_CATALOG_JS.as_bytes(),
        )),
        "/gateway_drawer.js" => Some((
            "application/javascript; charset=utf-8",
            GATEWAY_DRAWER_JS.as_bytes(),
        )),
        _ => asset_tail(path),
    }
}

fn asset_tail(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/events.js" => Some((
            "application/javascript; charset=utf-8",
            EVENTS_JS.as_bytes(),
        )),
        "/composer_ux.js" => Some((
            "application/javascript; charset=utf-8",
            COMPOSER_UX_JS.as_bytes(),
        )),
        "/companion_workspace.js" => Some((
            "application/javascript; charset=utf-8",
            COMPANION_WORKSPACE_JS.as_bytes(),
        )),
        "/companion_terminal.js" => Some((
            "application/javascript; charset=utf-8",
            COMPANION_TERMINAL_JS.as_bytes(),
        )),
        "/companion_sidebar.js" => Some((
            "application/javascript; charset=utf-8",
            COMPANION_SIDEBAR_JS.as_bytes(),
        )),
        "/command_palette.js" => Some((
            "application/javascript; charset=utf-8",
            COMMAND_PALETTE_JS.as_bytes(),
        )),
        "/inline_widgets.js" => Some((
            "application/javascript; charset=utf-8",
            INLINE_WIDGETS_JS.as_bytes(),
        )),
        "/panel_context_meter.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_CONTEXT_METER_JS.as_bytes(),
        )),
        "/panel_automation.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_AUTOMATION_JS.as_bytes(),
        )),
        "/panel_synoe_phase1.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_SYNOE_PHASE1_JS.as_bytes(),
        )),
        "/panel_synoe_master.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_SYNOE_MASTER_JS.as_bytes(),
        )),
        "/panel_sysmetrics.js" => Some((
            "application/javascript; charset=utf-8",
            PANEL_SYSMETRICS_JS.as_bytes(),
        )),
        "/onboarding.js" => Some((
            "application/javascript; charset=utf-8",
            ONBOARDING_JS.as_bytes(),
        )),
        "/extension_slots.js" => Some((
            "application/javascript; charset=utf-8",
            EXTENSION_SLOTS_JS.as_bytes(),
        )),
        "/workspace_switcher.js" => Some((
            "application/javascript; charset=utf-8",
            WORKSPACE_SWITCHER_JS.as_bytes(),
        )),
        "/session_permissions.js" => Some((
            "application/javascript; charset=utf-8",
            SESSION_PERMISSIONS_JS.as_bytes(),
        )),
        "/session_controller.js" => Some((
            "application/javascript; charset=utf-8",
            SESSION_CONTROLLER_JS.as_bytes(),
        )),
        "/synoe_brand_motion.js" => Some((
            "application/javascript; charset=utf-8",
            SYNOE_BRAND_MOTION_JS.as_bytes(),
        )),
        "/intent.js" => Some((
            "application/javascript; charset=utf-8",
            INTENT_JS.as_bytes(),
        )),
        "/app.js" => Some(("application/javascript; charset=utf-8", APP_JS.as_bytes())),
        "/bind.js" => Some(("application/javascript; charset=utf-8", BIND_JS.as_bytes())),
        "/favicon.svg" => Some(("image/svg+xml", FAVICON_SVG.as_bytes())),
        "/titlebar-blank.svg" => Some(("image/svg+xml", TITLEBAR_BLANK_SVG.as_bytes())),
        "/fonts/ibm-plex-sans-latin.woff2" => Some(("font/woff2", FONT_IBM_PLEX_SANS)),
        "/fonts/ibm-plex-mono-400-latin.woff2" => Some(("font/woff2", FONT_IBM_PLEX_MONO_400)),
        "/fonts/ibm-plex-mono-700-latin.woff2" => Some(("font/woff2", FONT_IBM_PLEX_MONO_700)),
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
