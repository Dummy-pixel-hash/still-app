//! Serve the bundled client at its own origin, separately from the optional local host.
use std::{fs, path::PathBuf};
use tauri::{
    Manager,
    http::{Method, Response, StatusCode, header},
};

fn relative_asset(path: &str) -> Option<&str> {
    let path = path.strip_prefix('/')?;
    if path.is_empty() {
        return Some("index.html");
    }
    path.split('/')
        .all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_+.@".contains(&c))
        })
        .then_some(path)
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("html") => "text/html; charset=utf-8",
        Some("json" | "webmanifest") => "application/json",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("svg") => "image/svg+xml",
        Some("mp3") => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

fn empty(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder().status(status).body(Vec::new()).unwrap()
}

fn serve(root: PathBuf, path: &str) -> Response<Vec<u8>> {
    let Some(asset) = relative_asset(path) else {
        return empty(StatusCode::NOT_FOUND);
    };
    let Ok(bytes) = fs::read(root.join(asset)) else {
        return empty(StatusCode::NOT_FOUND);
    };
    Response::builder()
        .header(header::CONTENT_TYPE, mime(asset))
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .header(header::CACHE_CONTROL, if asset.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" })
        // Inline boot code is extracted into local files at packaging time. The panel is a web
        // client, not a native bridge; pairing requests go directly to the selected T3 server.
        .header("Content-Security-Policy", "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; connect-src 'self' https: http: wss: ws: blob:; img-src 'self' blob: data: https: http:; font-src 'self' data: blob:; media-src 'self' blob: https: http:; worker-src 'self' blob:; frame-src 'self' blob: data: https: http:; object-src 'none'; base-uri 'none'; form-action 'none'")
        .body(bytes).unwrap()
}

pub fn register(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    builder.register_asynchronous_uri_scheme_protocol("still-agents", |ctx, request, responder| {
        if ctx.app_handle().config().identifier != "dev.still.workspace.preview"
            || ctx.webview_label() != "main" || request.method() != Method::GET {
            responder.respond(empty(StatusCode::FORBIDDEN));
            return;
        }
        let Ok(resources) = ctx.app_handle().path().resource_dir() else {
            responder.respond(empty(StatusCode::NOT_FOUND));
            return;
        };
        tauri::async_runtime::spawn_blocking(move || {
            responder.respond(serve(resources.join("still-agents"), request.uri().path()));
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn serves_only_panel_assets() {
        assert_eq!(relative_asset("/"), Some("index.html"));
        assert_eq!(
            relative_asset("/assets/chunk-A9.js"),
            Some("assets/chunk-A9.js")
        );
        for path in [
            "/../settings.json",
            "/%2e%2e/x",
            "//etc/passwd",
            "/C:/secret",
            "/foo\\bar",
            "/.env",
        ] {
            assert_eq!(relative_asset(path), None);
        }
    }
}
