//! The start page at `/`: what a browser shows when someone opens the API's address.

mod common;

use common::TestApp;

#[tokio::test]
async fn the_root_is_a_page_that_links_the_api_reference_and_the_lists() {
    let app = TestApp::start().await;

    let (status, content_type, body) = app.get_bytes("/").await;
    let page = String::from_utf8(body).unwrap();

    assert_eq!(status, 200);
    assert!(
        content_type.unwrap().starts_with("text/html"),
        "a page, not JSON"
    );
    for link in [
        "/api-docs",
        "/openapi.json",
        "/movies",
        "/shows",
        "/admin/needs-review",
        "/admin/unassigned-media-files",
        "/admin/media-files?state=missing",
        "/admin/hidden",
    ] {
        assert!(page.contains(&format!("href=\"{link}\"")), "links {link}");
    }
}

#[tokio::test]
async fn every_link_on_the_root_page_answers() {
    let app = TestApp::start().await;

    let (_, _, body) = app.get_bytes("/").await;
    let page = String::from_utf8(body).unwrap();

    let links: Vec<&str> = page
        .split("href=\"")
        .skip(1)
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .filter(|href| href.starts_with('/'))
        .collect();
    assert!(!links.is_empty());
    for link in links {
        let (status, _, _) = app.get_bytes(&link.replace("&amp;", "&")).await;
        assert_eq!(status, 200, "GET {link}");
    }
}
