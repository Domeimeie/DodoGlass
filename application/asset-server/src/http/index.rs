//! The start page at `/`: a small HTML page listing the API's endpoints, so opening the server's
//! address in a browser shows something useful instead of a 404. Only the endpoints without
//! parameters are links; the others are listed with their parameters.

use axum::response::Html;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::ApiState;

/// (path, what it returns). A path without `{…}` becomes a link.
const READ: &[(&str, &str)] = &[
    (
        "/movies",
        "Movies with their Media files, description, imdbID, poster and Rating",
    ),
    ("/movies/{id}", "one Movie"),
    ("/shows", "Shows (their files belong to Episodes)"),
    ("/shows/{id}/seasons", "the Seasons of a Show"),
    (
        "/shows/{id}/seasons/{n}/episodes",
        "the Episodes of a Season, with their Media files",
    ),
    (
        "/images/{image}",
        "a poster or still; {image} is an entry's image field",
    ),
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
    ("/admin/media-files/{id}", "one Media file's state"),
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
    ("/admin/jobs/{id}", "one Transcode job"),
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
</style>
</head>
<body>
<h1>DodoGlass asset server</h1>
<p class="muted">The catalogue of Movies and Shows. All endpoints answer JSON.
Documentation: <code>docs/architecture/asset-server.md</code> (served by <code>go-task dev</code> on port 8001).</p>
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
            if path.contains('{') {
                format!("  <li><code>{path_html}</code>: {what}</li>\n")
            } else {
                format!("  <li><a href=\"{path_html}\"><code>{path_html}</code></a>: {what}</li>\n")
            }
        })
        .collect()
}
