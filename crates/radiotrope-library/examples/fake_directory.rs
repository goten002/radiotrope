//! A station directory on a local port, for trying Search Stations' full-size
//! list by hand against a directory that can be changed (a new snapshot
//! mid-list, no `offset`, slow answers). Development only: made-up
//! stations, no logos, streams that don't play. The player takes
//! `RADIOTROPE_DEV_API_URL` only for an address on this machine, and says
//! on stderr when it does.
//!
//! ```sh
//! cargo run -p radiotrope-library --example fake_directory -- [options]
//! RADIOTROPE_DEV_API_URL=http://127.0.0.1:8099/v1 radiotrope
//! ```
//!
//! Options:
//! - `--port N` (8099)
//! - `--stations N` (12216): the default list's length; a name searched
//!   finds the stations whose name has it
//! - `--delay-ms N` (40): how long each answer takes
//! - `--no-offset`: answer as the directory did before it knew `offset`
//!   (ignored, not said back): the app falls back to its list that grows
//! - `--new-snapshot-every N` (0, never): a new snapshot every N seconds,
//!   in which the list's order moves by one station (to see pages asked
//!   about with their ETag and changed in place)
//!
//! Each request is printed, with its answer's status.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

struct Options {
    port: u16,
    stations: usize,
    delay: Duration,
    by_offset: bool,
    snapshot_every: Option<Duration>,
}

fn options() -> Options {
    let mut o = Options {
        port: 8099,
        stations: 12216,
        delay: Duration::from_millis(40),
        by_offset: true,
        snapshot_every: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = || -> u64 {
            args.next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{arg} needs a number"))
        };
        match arg.as_str() {
            "--port" => o.port = number() as u16,
            "--stations" => o.stations = number() as usize,
            "--delay-ms" => o.delay = Duration::from_millis(number()),
            "--no-offset" => o.by_offset = false,
            "--new-snapshot-every" => {
                o.snapshot_every = Some(Duration::from_secs(number())).filter(|d| !d.is_zero())
            }
            other => panic!("unknown option {other}"),
        }
    }
    o
}

const COUNTRIES: [&str; 8] = ["GB", "DE", "FR", "US", "GR", "IT", "ES", "NL"];
const GENRES: [(&str, &str); 6] = [
    ("jazz", "Jazz"),
    ("rock", "Rock"),
    ("pop", "Pop"),
    ("news", "News"),
    ("classical", "Classical"),
    ("dance", "Dance"),
];
const WORDS: [&str; 10] = [
    "Radio", "FM", "Jazz", "Rock", "Classic", "Hits", "Wave", "City", "Coast", "Soul",
];

/// Station `i`'s name: "Station 42 Jazz Wave"
fn name(i: usize) -> String {
    format!(
        "Station {} {} {}",
        i + 1,
        WORDS[i % WORDS.len()],
        WORDS[(i / 7) % WORDS.len()]
    )
}

fn station_json(i: usize) -> String {
    let (slug, genre) = GENRES[i % GENRES.len()];
    format!(
        r#"{{"id":"st_{i:013}","name":"{}","country":"{}","languages":["eng"],"genres":[{{"slug":"{slug}","name":"{genre}"}}],"streams":[{{"url":"http://127.0.0.1:1/fake/{i}.mp3","codec":"mp3","bitrate_kbps":128}}]}}"#,
        name(i),
        COUNTRIES[i % COUNTRIES.len()],
    )
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// (status, extra headers, body) for a request target
fn answer(
    o: &Options,
    target: &str,
    snapshot: u64,
    if_none_match: Option<&str>,
) -> (u16, String, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let get = |key: &str| {
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.replace('+', " ").replace("%20", " "))
    };
    let number = |key: &str| get(key).and_then(|v| v.parse::<usize>().ok());
    match path {
        "/v1/stations" => {
            let q = get("q").unwrap_or_default().to_lowercase();
            // The order moves by one station with each snapshot
            let shift = snapshot as usize;
            let all: Vec<usize> = (0..o.stations)
                .map(|i| (i + shift) % o.stations)
                .filter(|i| q.is_empty() || name(*i).to_lowercase().contains(&q))
                .collect();
            let total = all.len();
            let limit = number("limit").unwrap_or(50).clamp(1, 200);
            let offset = number("offset").filter(|_| o.by_offset);
            let start = offset.or(number("cursor")).unwrap_or(0).min(total);
            let end = (start + limit).min(total);
            let rows: Vec<String> = all[start..end].iter().map(|i| station_json(*i)).collect();
            let next = if end < total {
                format!("\"{end}\"")
            } else {
                "null".into()
            };
            let echo = offset
                .map(|o| format!(r#","offset":{o}"#))
                .unwrap_or_default();
            let content = format!(
                r#""stations":[{}],"total":{total},"next_cursor":{next}{echo}"#,
                rows.join(",")
            );
            let tag = format!("W/\"{:016x}\"", fnv1a(content.as_bytes()));
            let headers = format!("ETag: {tag}\r\nRadiotrope-Snapshot: {snapshot}\r\n");
            if if_none_match == Some(tag.as_str()) {
                return (304, headers, String::new());
            }
            (
                200,
                headers,
                format!(r#"{{{content},"snapshot":{snapshot}}}"#),
            )
        }
        "/v1/genres" => {
            let items: Vec<String> = GENRES
                .iter()
                .map(|(slug, name)| {
                    format!(r#"{{"slug":"{slug}","name":"{name}","stations":100}}"#)
                })
                .collect();
            (
                200,
                String::new(),
                format!(r#"{{"items":[{}]}}"#, items.join(",")),
            )
        }
        "/v1/countries" => {
            let items: Vec<String> = COUNTRIES
                .iter()
                .map(|code| format!(r#"{{"code":"{code}","stations":100}}"#))
                .collect();
            (
                200,
                String::new(),
                format!(r#"{{"items":[{}]}}"#, items.join(",")),
            )
        }
        "/v1/languages" => (
            200,
            String::new(),
            r#"{"items":[{"code":"eng","stations":100}]}"#.into(),
        ),
        "/v1/categories" => (200, String::new(), r#"{"items":[]}"#.into()),
        _ => (404, String::new(), "{}".into()),
    }
}

fn serve(o: &Options, started: Instant, mut stream: TcpStream) {
    let Ok(read) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut if_none_match = None;
    let mut header = String::new();
    while reader.read_line(&mut header).unwrap_or(0) > 2 {
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(value.trim().to_string());
            }
        }
        header.clear();
    }
    let target = line.split(' ').nth(1).unwrap_or("").to_string();
    std::thread::sleep(o.delay);
    let snapshot = 1 + o
        .snapshot_every
        .map_or(0, |every| started.elapsed().as_secs() / every.as_secs());
    let (status, headers, body) = answer(o, &target, snapshot, if_none_match.as_deref());
    println!("{status} {target}");
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{headers}\
         Cache-Control: public, max-age=60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn main() {
    let o: &'static Options = Box::leak(Box::new(options()));
    let listener = TcpListener::bind(("127.0.0.1", o.port)).expect("the port is free");
    println!(
        "A fake directory of {} stations{} at http://127.0.0.1:{}/v1",
        o.stations,
        if o.by_offset { "" } else { ", without offset" },
        o.port
    );
    println!(
        "Start the player with RADIOTROPE_DEV_API_URL=http://127.0.0.1:{}/v1",
        o.port
    );
    let started = Instant::now();
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || serve(o, started, stream));
    }
}
