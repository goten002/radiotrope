//! The in-chat player card: an MCP Apps view
//!
//! A chat app that supports MCP Apps (the `io.modelcontextprotocol/ui`
//! extension, spec 2026-01-26) draws this page under the answer of a play
//! tool or of get_status. The page is one self-contained HTML file; its
//! buttons call the playback, volume and favorites tools through the chat
//! app. Clients without MCP Apps never read it and show the text answer.
//!
//! The settings rule (see `get_info` in server.rs) holds here too: the page
//! is the only resource, it is read-only, and it shows and changes nothing
//! the user set in the window.

use rmcp::model::{MetaObject, Resource, ResourceContents};
use serde_json::json;

/// The extension's name in the capabilities
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// The page's address, which the tools' `_meta.ui.resourceUri` names
pub const PLAYER_URI: &str = "ui://radiotrope/player.html";
/// The MIME type the spec gives an MCP Apps HTML page
pub const MIME_TYPE: &str = "text/html;profile=mcp-app";

const PLAYER_HTML: &str = include_str!("player_widget.html");

/// What the page may reach, for the chat app's sandbox: nothing. Every list
/// is empty, so the content security policy the app builds from it allows no
/// request, no outside script, style, font or image and no frame. The page
/// paints its own background and asks the app for the border around it.
fn page_meta() -> MetaObject {
    meta(json!({
        "ui": {
            "csp": {
                "connectDomains": [],
                "resourceDomains": [],
                "frameDomains": [],
                "baseUriDomains": []
            },
            "prefersBorder": true
        }
    }))
}

/// `_meta` for the tools whose answer the card is drawn under. The same for
/// every client, so the tool list stays cacheable; one without MCP Apps
/// passes over it.
pub fn tool_meta() -> MetaObject {
    meta(json!({"ui": {"resourceUri": PLAYER_URI}}))
}

fn meta(value: serde_json::Value) -> MetaObject {
    match value {
        serde_json::Value::Object(map) => MetaObject(map),
        _ => MetaObject::default(),
    }
}

/// The server's resources: the card and nothing else
pub fn resources() -> Vec<Resource> {
    vec![Resource::new(PLAYER_URI, "player")
        .with_title("Radiotrope player")
        .with_description(
            "A small player card: the station, the song, play, stop, previous and next \
             favorite, volume",
        )
        .with_mime_type(MIME_TYPE)
        .with_size(PLAYER_HTML.len() as u64)
        .with_meta(page_meta())]
}

/// The page at `uri`, if it is the card's
pub fn read(uri: &str) -> Option<ResourceContents> {
    (uri == PLAYER_URI).then(|| {
        ResourceContents::text(PLAYER_HTML, PLAYER_URI)
            .with_mime_type(MIME_TYPE)
            .with_meta(page_meta())
    })
}
