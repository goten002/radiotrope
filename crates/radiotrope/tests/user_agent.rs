//! `set_user_agent`, which the radiotrope-api probe uses. It counts once per
//! process, so this file has the one test.

mod support;

use radiotrope::config::network::{set_user_agent, USER_AGENT};
use radiotrope::stream::{StreamCancel, StreamResolver};
use support::{gzipped_hls, status, Live, Server};

/// Every request the engine makes for a direct stream, a playlist and an
/// HLS station (its playlists and segments) carries `agent`. A server of its
/// own each time: a stream just stopped may still have a request on its way.
fn assert_agent(agent: &str) {
    let server = Server::start();
    for url in [
        server.route("/live", Live::tone().handler()),
        server.route("/gone.pls", status(404, "Not Found")),
        gzipped_hls(&server),
    ] {
        let cancel = StreamCancel::new();
        let _ = StreamResolver::resolve_cancellable(&url, &cancel);
        cancel.cancel();
    }
    let requests = server.requests();
    for path in ["/live", "/gone.pls", "/hls/playlist.m3u8", "/hls/seg"] {
        assert!(
            requests.iter().any(|r| r.path.starts_with(path)),
            "no request for {path}: {requests:?}"
        );
    }
    for request in requests {
        assert_eq!(request.user_agent.as_deref(), Some(agent), "{request:?}");
    }
}

#[test]
fn every_request_carries_the_user_agent_set() {
    const OWN: &str = "RadiotropeDirectory/1.0 (+https://example.com)";
    assert!(USER_AGENT.starts_with("Radiotrope/"), "{USER_AGENT}");
    assert_agent(USER_AGENT);

    assert!(!set_user_agent("two\r\nlines"), "not a header value");
    assert!(set_user_agent(OWN));
    assert_agent(OWN);

    assert!(!set_user_agent("Another/1.0"), "only the first counts");
    assert_agent(OWN);
}
