//! The command line: output formats and exit codes

mod support;

use std::io::Write;
use std::process::{Command, Output, Stdio};

use support::{status, Live, Server};

fn probe(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_radiotrope-probe"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn help_and_version_exit_0() {
    let help = probe(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("Exit status: 0 up, 1 degraded, 2 down"));
    assert_eq!(probe(&["--version"]).status.code(), Some(0));
}

#[test]
fn usage_errors_exit_3_not_2() {
    // 2 would read as "down" to a scheduler
    assert_eq!(probe(&[]).status.code(), Some(3));
    assert_eq!(
        probe(&["--no-such-flag", "http://x"]).status.code(),
        Some(3)
    );
    assert_eq!(probe(&["--listen", "0", "http://x"]).status.code(), Some(3));
    assert_eq!(
        probe(&["--json", "--quiet", "http://x"]).status.code(),
        Some(3)
    );
    assert_eq!(
        probe(&["--input", "/no/such/list.txt"]).status.code(),
        Some(3)
    );
}

#[test]
fn a_bad_aac_decoder_is_refused_with_the_list() {
    let output = probe(&["--aac-decoder=ffmpeg", "http://x/"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("audiotoolbox, mediafoundation, fdk, built-in"),
        "{err}"
    );
}

#[test]
fn a_bad_log_level_is_refused_with_the_list() {
    let output = probe(&["--log-level=loud", "http://x/"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("error, warn, info, debug, trace"), "{err}");
}

#[test]
fn a_bad_log_level_variable_only_warns() {
    let output = Command::new(env!("CARGO_BIN_EXE_radiotrope-probe"))
        .args(["--input", "/no/such/list.txt"])
        .env("NO_COLOR", "1")
        .env("RADIOTROPE_LOG_LEVEL", "loud")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("RADIOTROPE_LOG_LEVEL=loud: not error, warn, info, debug or trace"),
        "{err}"
    );
}

#[test]
fn the_aac_decoder_takes_any_case_and_the_short_names() {
    // A good value gets past the command line: the list is then unreadable
    for name in ["built-in", "BUILTIN", "Fdk", "mf"] {
        let arg = format!("--aac-decoder={name}");
        let output = probe(&[&arg, "--input", "/no/such/list.txt"]);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!err.contains("invalid value"), "{name}: {err}");
    }
}

#[test]
fn a_listen_longer_than_the_timeout_is_refused() {
    for (listen, timeout) in [("10", "3"), ("5", "5")] {
        let output = probe(&["--listen", listen, "--timeout", timeout, "http://x/"]);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            err.contains(
                "--timeout must be longer than --listen (the timeout covers the whole check)"
            ),
            "{err}"
        );
        assert!(output.stdout.is_empty());
    }
    // The default timeout is 30 s
    assert_eq!(
        probe(&["--listen", "30", "http://x/"]).status.code(),
        Some(3)
    );
}

#[test]
fn a_missing_scheme_says_how_to_fix_it() {
    let output = probe(&["--quiet", "radio.example/live.pls"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stdout(&output),
        "DOWN     radio.example/live.pls: Not a web address. Start it with http:// or https://\n"
    );
}

#[test]
fn a_list_of_one_still_makes_an_array() {
    let dir = std::env::temp_dir().join(format!("radiotrope-probe-one-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let list = dir.join("one-line.txt");
    std::fs::write(&list, "ftp://a/\n").unwrap();
    let output = probe(&["--json", "--input", list.to_str().unwrap()]);
    let _ = std::fs::remove_dir_all(&dir);
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json.as_array().map(Vec::len), Some(1), "{json}");
    // One address on the command line stays one object
    let output = probe(&["--json", "ftp://a/"]);
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(json.is_object(), "{json}");
}

#[test]
fn several_stations_end_with_totals() {
    let server = Server::start();
    let live = server.route("/live", Live::tone().handler());
    let gone = server.route("/gone", status(404, "Not Found"));
    let output = probe(&["-l", "1", &live, &gone, "ftp://x/"]);
    let text = stdout(&output);
    assert!(
        text.ends_with("\n\n3 checked: 1 up, 2 down (1 not a web address)\n"),
        "{text}"
    );

    // In one-line mode the totals go to stderr: one stdout line per station
    let output = probe(&["--quiet", "ftp://a/", "ftp://b/"]);
    let text = stdout(&output);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(
        text.lines().all(|l| l.starts_with("DOWN     ftp://")),
        "{text}"
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.ends_with("2 checked: 2 down (2 not a web address)\n"),
        "{err}"
    );

    // One station needs no totals
    let output = probe(&["ftp://a/"]);
    assert!(!stdout(&output).contains(" checked: "), "{output:?}");
}

#[test]
fn a_down_station_exits_2_with_json() {
    let output = probe(&["--json", "ftp://radio.example/live"]);
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json["status"], "down");
    assert_eq!(json["error"]["code"], "invalid_url");
}

#[test]
fn several_stations_make_an_array_in_the_order_given() {
    let server = Server::start();
    let live = server.route("/live", Live::tone().handler());
    let gone = server.route("/gone", status(404, "Not Found"));
    let output = probe(&["--json", "-l", "1", &live, &gone, "ftp://x/"]);
    // The worst station decides
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let list = json.as_array().unwrap();
    let urls: Vec<&str> = list.iter().map(|r| r["url"].as_str().unwrap()).collect();
    assert_eq!(urls, [live.as_str(), gone.as_str(), "ftp://x/"]);
    let statuses: Vec<&str> = list.iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["up", "down", "down"]);
    assert_eq!(list[1]["error"]["http_status"], 404);
}

#[test]
fn ndjson_prints_one_object_per_line() {
    let output = probe(&["--ndjson", "ftp://a/", "ftp://b/", "ftp://c/"]);
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    for line in lines {
        let json: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(json["status"], "down");
    }
}

#[test]
fn an_up_station_exits_0_with_one_line() {
    let server = Server::start();
    let url = server.route(
        "/live",
        Live {
            metaint: Some(4000),
            title: "Artist - Song",
            ..Live::tone()
        }
        .handler(),
    );
    let output = probe(&["--quiet", "-l", "2", &url]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.starts_with("UP       Test FM: MP3 128 kbps, 44.1 kHz stereo, -"),
        "{text}"
    );
    assert!(text.ends_with(", \"Artist - Song\"\n"), "{text}");
}

#[test]
fn the_full_text_names_the_station() {
    let server = Server::start();
    let url = server.route("/live", Live::silence().handler());
    let output = probe(&["-l", "2", &url]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = stdout(&output);
    assert!(text.starts_with("DEGRADED  Test FM\n"), "{text}");
    assert!(text.contains(&format!("  URL      {url}\n")), "{text}");
    assert!(
        text.contains("  Format   MP3 128 kbps, 44.1 kHz stereo"),
        "{text}"
    );
    assert!(
        text.contains("  Problem  No sound above -50 dBFS"),
        "{text}"
    );
    assert!(text.contains("  Now      No song info\n"), "{text}");
}

#[test]
fn a_list_skips_comments_and_blank_lines() {
    let dir = std::env::temp_dir().join(format!("radiotrope-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let list = dir.join("stations.txt");
    // As a Windows editor might save it: BOM and CRLF
    std::fs::write(
        &list,
        "\u{feff}# my stations\r\nftp://a/\r\n\r\n  ftp://b/  \r\n",
    )
    .unwrap();
    let output = probe(&["--ndjson", "-i", list.to_str().unwrap()]);
    let _ = std::fs::remove_dir_all(&dir);
    let text = stdout(&output);
    let urls: Vec<String> = text
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["url"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let mut sorted = urls.clone();
    sorted.sort();
    assert_eq!(sorted, ["ftp://a/", "ftp://b/"]);
}

#[test]
fn a_list_comes_from_standard_input() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_radiotrope-probe"))
        .args(["--json", "-i", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"ftp://a/\nftp://b/\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 2);
}

#[test]
fn user_agent_is_sent_as_given() {
    use std::io::{BufRead, BufReader};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/live", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut agent = None;
        for line in BufReader::new(stream.try_clone().unwrap()).lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("user-agent") {
                    agent = Some(value.trim().to_string());
                }
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        agent
    });
    let output = probe(&[
        "--user-agent",
        "MyMonitor/1.0 (+https://example.com)",
        "--listen",
        "2",
        "--timeout",
        "6",
        &url,
    ]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(
        server.join().unwrap().as_deref(),
        Some("MyMonitor/1.0 (+https://example.com)")
    );
}

#[test]
fn a_user_agent_with_a_line_break_is_refused() {
    let output = probe(&["--user-agent", "A\r\nX-Evil: 1", "http://x/"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("--user-agent must be"), "{err}");
}
