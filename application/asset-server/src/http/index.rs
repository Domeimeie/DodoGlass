//! The start page at `/`: a small HTML page that points to the API reference (`/api-docs`) and
//! links the lists, so opening the server's address in a browser shows where to go. Every
//! endpoint, with its parameters, is in the reference, not here.

use axum::response::Html;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::ApiState;

/// (link, what it returns).
const READ: &[(&str, &str)] = &[
    (
        "/movies",
        "Movies with their Media files, description, imdbID, poster and Rating",
    ),
    ("/shows", "Shows (their files belong to Episodes)"),
];

const ADMIN: &[(&str, &str)] = &[
    (
        "/admin/needs-review",
        "Movies and Shows without a certain Match, with candidates",
    ),
    (
        "/admin/unassigned-media-files",
        "uploads whose path did not fit the layout",
    ),
    (
        "/admin/media-files?state=missing",
        "Ready Media files whose output is gone",
    ),
    (
        "/admin/hidden",
        "Hidden Movies, Shows, Seasons and Episodes, with the ids deleting them takes",
    ),
    (
        "/admin/jobs",
        "Transcode jobs, the most recently changed first",
    ),
    (
        "/admin/jobs?state=failed",
        "jobs whose three attempts failed, waiting for an admin",
    ),
];

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new().routes(routes!(index))
}

/// The start page: what to open in a browser.
#[utoipa::path(get, path = "/", tag = "start", responses(
    (status = 200, description = "An HTML page", content_type = "text/html", body = String),
))]
async fn index() -> Html<String> {
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>DodoGlass asset server</title>
<style>
  body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 48rem; margin: 2rem auto; padding: 0 1rem; }}
  code {{ font-size: 0.95em; }}
  li {{ margin: 0.25rem 0; }}
  .muted {{ color: #666; }}
  .reference {{ font-size: 1.25rem; padding: 0.75rem 1rem; border: 1px solid #ccc; border-radius: 0.5rem; }}
</style>
</head>
<body>
<h1>DodoGlass asset server</h1>
<p class="reference"><a href="/api-docs"><strong>API reference</strong></a>: every endpoint, its
parameters, bodies and answers; try them out. As OpenAPI: <a href="/openapi.json"><code>/openapi.json</code></a>.</p>
<p class="muted">The catalogue of Movies and Shows. All endpoints answer JSON.
Design: <code>docs/architecture/asset-server.md</code> (served by <code>go-task dev</code> on port 8001).</p>
<h2>Read API</h2>
<ul>
{read}</ul>
<h2>Admin API</h2>
<ul>
{admin}</ul>
</body>
</html>
"#,
        read = list(READ),
        admin = list(ADMIN),
    ))
}

fn list(endpoints: &[(&str, &str)]) -> String {
    endpoints
        .iter()
        .map(|(path, what)| {
            let path_html = path.replace('&', "&amp;");
            format!("  <li><a href=\"{path_html}\"><code>{path_html}</code></a>: {what}</li>\n")
        })
        .collect()
}
