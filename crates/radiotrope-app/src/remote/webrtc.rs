//! Listening on the phone over WebRTC: the playing station as Opus packets
//!
//! The phone sends its offer (`POST /v1/listen/webrtc`, with its token and
//! all its ICE candidates in the SDP) and gets the player's answer back in
//! the same request, so no other signalling is needed. The player is an
//! ICE-lite peer with one host candidate: a UDP port from
//! [`WEBRTC_PORTS`] on the address the phone reached the API on, so a
//! firewall rule can name them. Each call has its own thread and socket.
//! Why a call didn't connect goes to the log (stderr, or radiotrope.log on
//! Windows).
//!
//! A call runs until the phone hangs up (`DELETE /v1/listen/webrtc/<id>`,
//! or the connection goes quiet), is unpaired, or Remote Control is turned
//! off. It plays with a fraction of a second of delay: no player buffer,
//! just WebRTC's jitter buffer. This is the only way a phone listens.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio_util::sync::CancellationToken;

use radiotrope::audio::recording::{
    ListenError, ListenStream, LISTEN_ONE_COPY_FROM_KBPS, LISTEN_OPUS_FRAME,
};
use radiotrope_app::config::remote::{LISTEN_CHECK, WEBRTC_CONNECT_TIMEOUT, WEBRTC_PORTS};
use radiotrope_app::data::remote::random_hex;

use super::server::{error, json, no_content, read_json, Body, Shared};

/// How many packets back each redundant copy in a RED packet reaches: the
/// previous one, and the third before. Wi-Fi loses packets in runs; with
/// copies 1 and 2 back a run of three loses its first packet for good, while
/// with 1 and 3 back the two packets after the run hold all three, for the
/// same bytes. (Measured with bursty loss at 160 kbps: 0.6 % of the sound
/// made up with [1, 2], 0.2 % with [1, 3].)
///
/// Both copies go with packets under [`LISTEN_ONE_COPY_FROM_KBPS`]. High
/// quality packets (256 kbps, 640 bytes each) go with the nearest copy only:
/// two of them fit in [`MTU`], three don't, and str0m fills a packet nearest
/// copy first and leaves out what no longer fits (see [`Copies`], which
/// counts the same way, and the tests, which measure it on a real call).
/// This is decided packet by packet, not once per call, because str0m can't
/// change the distances of a call that is running. So when the station
/// changes in the middle of a call, the bitrate and the copies follow at
/// once: from 128 kbps with two copies to 256 kbps with one, or back.
const RED_DISTANCES: [u32; 2] = [1, 3];

/// Largest UDP packet sent, in bytes. str0m's default (1150) leaves room for
/// only one copy at 128 to 160 kbps (packets of about 400 bytes; three of
/// them and the headers come to about 1210), so the second copy was left out
/// of nearly every packet. 1400 fits both, and one copy at 256 kbps (two
/// packets of 640 bytes and the headers: about 1330). It still fits the
/// 1500 bytes of an Ethernet or Wi-Fi frame with the IP and UDP headers. A
/// phone that reaches the player through a VPN on the local network could
/// see such packets split; listening is meant for the home network.
const MTU: usize = 1400;

/// Bytes str0m lets a packet and its copies take in all, with the RED
/// headers (one byte for the packet, four for each copy): [`MTU`] less the
/// 16 bytes SRTP adds, rounded down to a multiple of 16
const RED_ROOM: usize = (MTU - 16) / 16 * 16;

/// Longest copy a RED header can describe, in bytes (a 10-bit length)
const RED_LONGEST_COPY: usize = 1023;

/// Payload type the player offers Opus on (the usual one; the phone's
/// offer decides the real one)
const OPUS_PT: u8 = 111;

/// Longest the call's thread sleeps between looks at the audio queue
const AUDIO_TICK: Duration = Duration::from_millis(5);

/// Largest UDP packet read
const MAX_DATAGRAM: usize = 2000;

/// A wait this long between two packets of sound is a pause in what the
/// phone gets (packets are 20 ms each)
const PAUSE: Duration = Duration::from_millis(150);

/// How often pauses in the sound are summed up in the log
const PAUSE_REPORT: Duration = Duration::from_secs(10);

/// A call in progress
pub struct Call {
    device_id: String,
    hang_up: Arc<AtomicBool>,
}

/// Calls by their id
pub type Calls = HashMap<String, Call>;

/// The phones with a call in progress
pub(super) fn listening(calls: &Calls) -> std::collections::HashSet<String> {
    calls.values().map(|c| c.device_id.clone()).collect()
}

#[derive(Deserialize)]
struct Offer {
    sdp: String,
}

#[derive(Serialize)]
struct Answer {
    /// The player's SDP answer
    sdp: String,
    /// Hang up with `DELETE /v1/listen/webrtc/<call>`
    call: String,
}

/// `POST /v1/listen/webrtc`: answer the phone's offer and start sending
pub(super) async fn offer(
    shared: &Shared,
    device_id: &str,
    local: IpAddr,
    request: Request<Incoming>,
    cancel: CancellationToken,
) -> Response<Body> {
    let offer: Offer = match read_json(request).await {
        Ok(offer) => offer,
        Err(response) => return *response,
    };
    let offered = offer.sdp;
    let Ok(offer) = SdpOffer::from_sdp_string(&offered) else {
        return bad_offer();
    };
    let Some(name) = shared.device_name(device_id) else {
        return error(
            StatusCode::UNAUTHORIZED,
            "not_paired",
            "This phone isn't paired with the player",
        );
    };
    let Some(listen) = shared.control.snapshot().listen else {
        return no_audio();
    };

    let socket = match bind(local) {
        Ok(socket) => socket,
        Err(e) => return failed(&format!("Can't open a port for the sound: {e}")),
    };
    let Ok(local_addr) = socket.local_addr() else {
        return failed("Can't open a port for the sound");
    };
    let mut rtc = rtc_config().build(Instant::now());
    let Ok(candidate) = Candidate::host(local_addr, "udp") else {
        return failed("Can't open a port for the sound");
    };
    rtc.add_local_candidate(candidate);
    let answer = match rtc.sdp_api().accept_offer(offer) {
        Ok(answer) => answer,
        Err(_) => return bad_offer(),
    };

    let audio = match listen.subscribe(&name) {
        Ok(audio) => audio,
        Err(e) => return subscribe_error(e),
    };
    let Ok(id) = random_hex(8) else {
        return failed("Can't start listening");
    };
    let hang_up = Arc::new(AtomicBool::new(false));
    shared.calls().insert(
        id.clone(),
        Call {
            device_id: device_id.to_string(),
            hang_up: hang_up.clone(),
        },
    );
    shared.changed();

    let checks = shared.clone();
    let call_id = id.clone();
    let device = device_id.to_string();
    eprintln!("Listening: {name} calls; sound goes from UDP {local_addr}");
    let spawned = std::thread::Builder::new()
        .name("listen-webrtc".into())
        .spawn(move || {
            // Still wanted: not hung up, the phone is paired, and Remote
            // Control is on
            let wanted = || {
                !hang_up.load(Ordering::SeqCst)
                    && !cancel.is_cancelled()
                    && checks.device_name(&device).is_some()
            };
            run(rtc, socket, audio, wanted, &name);
            checks.calls().remove(&call_id);
            checks.changed();
        });
    if let Err(e) = spawned {
        shared.calls().remove(&id);
        return failed(&format!("Can't start listening: {e}"));
    }

    json(
        StatusCode::OK,
        &Answer {
            sdp: fill_refused(&answer.to_sdp_string(), &offered),
            call: id,
        },
    )
}

/// `answer` with each refused media line listing its offer's formats.
/// str0m refuses what it has no codec for (the video Android's WebRTC
/// offers by default) with an empty format list, and WebRTC refuses to
/// read such an answer; a refused line may list any format, so it gets
/// the offer's own
fn fill_refused(answer: &str, offer: &str) -> String {
    let mut offered = offer.lines().filter(|l| l.starts_with("m="));
    let lines = answer.split("\r\n").map(|line| {
        if !line.starts_with("m=") {
            return line.to_string();
        }
        let theirs = offered.next();
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 3 {
            return line.to_string();
        }
        let formats = theirs
            .map(|m| m.split_whitespace().skip(3).collect::<Vec<_>>().join(" "))
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "0".to_string());
        format!("{} {formats}", fields.join(" "))
    });
    lines.collect::<Vec<_>>().join("\r\n")
}

/// `DELETE /v1/listen/webrtc/<call>`: the phone hangs up
pub(super) fn hang_up(shared: &Shared, device_id: &str, call: &str) -> Response<Body> {
    let calls = shared.calls();
    match calls.get(call).filter(|c| c.device_id == device_id) {
        Some(call) => {
            call.hang_up.store(true, Ordering::SeqCst);
            no_content()
        }
        None => error(StatusCode::NOT_FOUND, "no_call", "This call has ended"),
    }
}

/// A UDP socket on `local` with the first free port of [`WEBRTC_PORTS`],
/// or any port when all are taken (a firewall may then block it)
fn bind(local: IpAddr) -> std::io::Result<UdpSocket> {
    for port in WEBRTC_PORTS {
        match UdpSocket::bind(SocketAddr::new(local, port)) {
            Ok(socket) => return Ok(socket),
            Err(e) if e.kind() == ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
    eprintln!(
        "Listening: UDP ports {}-{} are all in use; using any free port",
        WEBRTC_PORTS.start(),
        WEBRTC_PORTS.end()
    );
    UdpSocket::bind(SocketAddr::new(local, 0))
}

/// How a call is set up. Opus with RED (RFC 2198): each packet also
/// carries copies of earlier ones (see [`RED_DISTANCES`]), so a phone whose
/// Wi-Fi drops a packet here and there rebuilds the sound without asking for
/// it again or waiting. Two or three times the audio bytes (about
/// 390 kbit/s at 128 kbps, 512 kbit/s at 256 kbps), nothing on a local
/// network. A phone that doesn't offer RED gets plain Opus. The decoder is
/// stereo either way (opus/48000/2).
fn rtc_config() -> RtcConfig {
    RtcConfig::new()
        .set_ice_lite(true)
        .clear_codecs()
        .enable_opus(true, true)
        .set_red_distances(&RED_DISTANCES)
        .set_mtu(MTU..=MTU)
}

/// How many copies go with packets of `kbps`
fn copies_at(kbps: u32) -> usize {
    if kbps >= LISTEN_ONE_COPY_FROM_KBPS {
        1
    } else {
        RED_DISTANCES.len()
    }
}

/// How the sound goes to the phone, for the log: when a call starts to
/// play, and when the bitrate changes with the station
fn redundancy(name: &str, red: bool, kbps: u32) -> String {
    if !red {
        return format!(
            "{name} gets plain Opus at {kbps} kbps: the phone didn't offer RED (redundancy)"
        );
    }
    let copies = copies_at(kbps);
    let what = if copies == 1 {
        "a copy of the packet before it".to_string()
    } else {
        format!(
            "copies of the packets {} before it",
            RED_DISTANCES.map(|d| d.to_string()).join(" and ")
        )
    };
    format!(
        "{name} gets Opus at {kbps} kbps with RED: each packet also carries {what} (about {} \
         kbit/s in all)",
        kbps * (copies as u32 + 1)
    )
}

/// Counts the copies that go with each packet of a call, the way str0m
/// packs them (`RedSender::wrap`): nearest copy first, until one doesn't
/// fit in [`RED_ROOM`]. str0m leaves a copy out without a word; this is
/// what lets the log say so.
#[derive(Default)]
struct Copies {
    /// Sizes of the last packets, newest last
    sizes: VecDeque<usize>,
}

impl Copies {
    /// A packet of `len` bytes goes out: how many copies go with it, and
    /// how many were meant to (one for a high quality packet, else two;
    /// fewer for a call's first packets, which have nothing before them)
    fn sent(&mut self, len: usize) -> (usize, usize) {
        let earlier = |d: u32| {
            self.sizes
                .len()
                .checked_sub(d as usize)
                .map(|i| self.sizes[i])
        };
        let mut room = RED_ROOM.saturating_sub(len + 1);
        let mut with = 0;
        for copy in RED_DISTANCES.iter().filter_map(|&d| earlier(d)) {
            if copy > RED_LONGEST_COPY {
                continue;
            }
            if copy + 4 > room {
                break;
            }
            room -= copy + 4;
            with += 1;
        }
        let high = len >= opus_bytes(LISTEN_ONE_COPY_FROM_KBPS);
        let meant = RED_DISTANCES
            .iter()
            .filter(|&&d| earlier(d).is_some())
            .count()
            .min(if high { 1 } else { RED_DISTANCES.len() });
        self.sizes.push_back(len);
        while self.sizes.len() > RED_DISTANCES[RED_DISTANCES.len() - 1] as usize {
            self.sizes.pop_front();
        }
        (with, meant)
    }
}

/// Bytes in a 20 ms packet of `kbps`
const fn opus_bytes(kbps: u32) -> usize {
    kbps as usize * 1000 / 8 / 50
}

/// What happened on a call's socket, for the log
#[derive(Default)]
struct Trace {
    /// Packets that came in, and the first one's sender
    received: u64,
    from: Option<SocketAddr>,
    /// Packets sent back
    sent: u64,
    /// The last ICE state reached
    ice: Option<IceConnectionState>,
}

/// Pauses in the sound sent on a connected call, for the log: the player
/// should send a packet every 20 ms, so a long wait, or a packet the
/// computer refused to send, means the phone's sound stutters because of
/// this side, not the network
#[derive(Default)]
struct Pauses {
    last_packet: Option<Instant>,
    packets: u64,
    count: u64,
    longest: Duration,
    /// Packets the socket refused, and the last reason
    unsent: u64,
    send_error: Option<String>,
    /// Packets that went with fewer copies of earlier ones than meant
    fewer_copies: u64,
}

impl Pauses {
    fn sent(&mut self, now: Instant) {
        if let Some(last) = self.last_packet {
            let wait = now.duration_since(last);
            if wait >= PAUSE {
                self.count += 1;
                self.longest = self.longest.max(wait);
            }
        }
        self.last_packet = Some(now);
        self.packets += 1;
    }

    /// A packet went with `with` copies of earlier ones, of `meant`
    fn copies(&mut self, (with, meant): (usize, usize)) {
        if with < meant {
            self.fewer_copies += 1;
        }
    }

    fn unsent(&mut self, error: &std::io::Error) {
        self.unsent += 1;
        self.send_error = Some(error.to_string());
    }

    /// The log line for the last report period, if the sound paused,
    /// packets weren't sent, or copies didn't fit; starts a new period
    fn report(&mut self, name: &str) -> Option<String> {
        let mut parts = Vec::new();
        if self.count > 0 {
            parts.push(format!(
                "sound paused {} times in the last {} s (longest {} ms); \
                 {} packets went (about {} expected)",
                self.count,
                PAUSE_REPORT.as_secs(),
                self.longest.as_millis(),
                self.packets,
                PAUSE_REPORT.as_millis() / 20
            ));
        }
        if self.unsent > 0 {
            parts.push(format!(
                "{} packets of sound couldn't be sent in the last {} s ({})",
                self.unsent,
                PAUSE_REPORT.as_secs(),
                self.send_error.as_deref().unwrap_or("?")
            ));
        }
        if self.fewer_copies > 0 {
            parts.push(format!(
                "{} packets went with fewer copies of earlier ones than meant in the last {} s \
                 (they didn't fit)",
                self.fewer_copies,
                PAUSE_REPORT.as_secs()
            ));
        }
        let line = (!parts.is_empty()).then(|| format!("{name}: {}", parts.join("; ")));
        *self = Self {
            last_packet: self.last_packet,
            ..Self::default()
        };
        line
    }
}

/// Why a call that never connected didn't, for the log
fn not_connected(name: &str, local_addr: SocketAddr, trace: &Trace, secs: u64) -> String {
    if trace.received == 0 {
        format!(
            "{name}'s call ended after {secs} s without connecting: nothing from the phone \
             reached UDP {local_addr}. A firewall on this computer (or Wi-Fi client \
             isolation) is blocking it; allow UDP ports {}-{} for Radiotrope.",
            WEBRTC_PORTS.start(),
            WEBRTC_PORTS.end()
        )
    } else {
        let from = trace
            .from
            .map_or_else(|| "?".to_string(), |a| a.to_string());
        let ice = trace
            .ice
            .map_or_else(|| "never started".to_string(), |s| format!("{s:?}"));
        format!(
            "{name}'s call ended after {secs} s without connecting: {} packets came to UDP \
             {local_addr} from {from}, {} went back; ICE {ice}",
            trace.received, trace.sent
        )
    }
}

/// Send the audio until the call ends: drive `rtc` with the socket's
/// packets and the clock, and write each Opus packet as it comes
fn run(
    mut rtc: Rtc,
    socket: UdpSocket,
    audio: ListenStream,
    wanted: impl Fn() -> bool,
    name: &str,
) {
    let Ok(local_addr) = socket.local_addr() else {
        return;
    };
    // What got through, both ways: nothing in means something blocks UDP
    let mut trace = Trace::default();
    let started = Instant::now();
    let mut buf = vec![0; MAX_DATAGRAM];
    let mut mid: Option<Mid> = None;
    let mut pt: Option<Pt> = None;
    // Whether the phone took RED, the copies its packets go with, and the
    // bitrate the log last named
    let mut red = false;
    let mut copies = Copies::default();
    let mut said_kbps = 0;
    let mut connected = false;
    let mut media_time: u64 = 0;
    let mut last_check = Instant::now();
    let mut pauses = Pauses::default();
    let mut last_report = Instant::now();
    // Why a connected call ended, and when the phone was last heard, for
    // the log
    let mut why = "it stopped";
    let mut heard = Instant::now();

    'call: loop {
        // Drain everything the last change produced
        let timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => break t,
                Ok(Output::Transmit(t)) => match socket.send_to(&t.contents, t.destination) {
                    Ok(_) => trace.sent += 1,
                    Err(e) if trace.sent == 0 => {
                        eprintln!("Listening: can't send to {}: {e}", t.destination)
                    }
                    Err(e) => pauses.unsent(&e),
                },
                Ok(Output::Event(event)) => match event {
                    Event::Connected => {
                        connected = true;
                        eprintln!("Listening: {name}'s call connected");
                    }
                    Event::IceConnectionStateChange(state) => {
                        if !connected {
                            eprintln!("Listening: {name}'s call: ICE {state:?}");
                        }
                        trace.ice = Some(state);
                        if state == IceConnectionState::Disconnected {
                            why = "nothing came from the phone for 15 s";
                            break 'call;
                        }
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Audio => mid = Some(m.mid),
                    _ => {}
                },
                Err(e) => {
                    eprintln!("Listening: {e}");
                    why = "an error (above)";
                    break 'call;
                }
            }
        };
        if !rtc.is_alive() {
            why = "the phone closed it";
            break;
        }

        let now = Instant::now();
        if now.duration_since(last_check) >= LISTEN_CHECK {
            last_check = now;
            if !wanted() {
                why = "the phone hung up, or Remote Control went off";
                break;
            }
            if !connected && now.duration_since(started) > WEBRTC_CONNECT_TIMEOUT {
                break;
            }
            // The station changed to one of another bitrate
            let kbps = audio.opus_kbps();
            if pt.is_some() && kbps != said_kbps {
                said_kbps = kbps;
                eprintln!("Listening: now {}", redundancy(name, red, kbps));
            }
            if connected && now.duration_since(last_report) >= PAUSE_REPORT {
                last_report = now;
                if let Some(line) = pauses.report(name) {
                    eprintln!("Listening: {line}");
                }
            }
        }

        // One packet of audio per change
        match audio.try_recv() {
            Ok(packet) => {
                if let (true, Some(mid)) = (connected, mid) {
                    if let Some(writer) = rtc.writer(mid) {
                        let pt = *pt.get_or_insert_with(|| {
                            let opus = writer
                                .payload_params()
                                .find(|p| p.spec().codec == Codec::Opus);
                            red = opus.is_some_and(|p| p.red().is_some());
                            said_kbps = audio.opus_kbps();
                            eprintln!("Listening: {}", redundancy(name, red, said_kbps));
                            opus.map(|p| p.pt()).unwrap_or(Pt::new_with_value(OPUS_PT))
                        });
                        let at = MediaTime::new(media_time, Frequency::FORTY_EIGHT_KHZ);
                        media_time += LISTEN_OPUS_FRAME as u64;
                        let now = Instant::now();
                        let len = packet.len();
                        if let Err(e) = writer.write(pt, now, at, packet) {
                            eprintln!("Listening: {e}");
                            why = "an error (above)";
                            break;
                        }
                        pauses.sent(now);
                        if red {
                            pauses.copies(copies.sent(len));
                        }
                        continue;
                    }
                }
                // Not connected yet: the packet goes (no use sending it late)
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            // Fell behind, or listening stopped
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                why = "the player's sound stopped coming to it";
                break;
            }
        }

        let wait = timeout
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), AUDIO_TICK);
        if socket.set_read_timeout(Some(wait)).is_err() {
            break;
        }
        buf.resize(MAX_DATAGRAM, 0);
        let input = match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                trace.received += 1;
                heard = Instant::now();
                trace.from.get_or_insert(source);
                buf.truncate(n);
                let Ok(contents) = buf.as_slice().try_into() else {
                    continue;
                };
                Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local_addr,
                        contents,
                    },
                )
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Input::Timeout(Instant::now())
            }
            // Windows reports a phone's closed port on the next read
            Err(e) if e.kind() == ErrorKind::ConnectionReset => Input::Timeout(Instant::now()),
            Err(e) => {
                eprintln!("Listening: {e}");
                why = "an error (above)";
                break;
            }
        };
        if let Err(e) = rtc.handle_input(input) {
            eprintln!("Listening: {e}");
            why = "an error (above)";
            break;
        }
    }
    if connected {
        eprintln!(
            "Listening: {name}'s call ended after {} s: {why} (last packet from the phone {} s \
             before)",
            started.elapsed().as_secs(),
            heard.elapsed().as_secs()
        );
    } else {
        let secs = started.elapsed().as_secs();
        eprintln!(
            "Listening: {}",
            not_connected(name, local_addr, &trace, secs)
        );
    }
    rtc.disconnect();
    // Say goodbye if anything is still queued
    while let Ok(Output::Transmit(t)) = rtc.poll_output() {
        let _ = socket.send_to(&t.contents, t.destination);
    }
}

fn bad_offer() -> Response<Body> {
    error(
        StatusCode::BAD_REQUEST,
        "bad_offer",
        "The phone's WebRTC offer can't be used",
    )
}

fn failed(message: &str) -> Response<Body> {
    error(StatusCode::SERVICE_UNAVAILABLE, "failed", message)
}

/// Why a phone couldn't join the listeners, as a response
fn subscribe_error(e: ListenError) -> Response<Body> {
    match e {
        ListenError::TooMany => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "too_many_listeners",
            &ListenError::TooMany.to_string(),
        ),
        e => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "failed",
            &format!("Can't start listening: {e}"),
        ),
    }
}

fn no_audio() -> Response<Body> {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no_audio",
        "The player has no audio output to listen to",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_says_whether_the_phone_got_through() {
        let addr: SocketAddr = "192.168.1.20:8767".parse().unwrap();
        let blocked = not_connected("Pixel", addr, &Trace::default(), 8);
        assert!(blocked.contains("after 8 s"), "{blocked}");
        assert!(blocked.contains("nothing from the phone reached UDP 192.168.1.20:8767"));
        assert!(blocked.contains("allow UDP ports 8767-8770"));
        let trace = Trace {
            received: 12,
            from: Some("192.168.1.50:40000".parse().unwrap()),
            sent: 3,
            ice: Some(IceConnectionState::Checking),
        };
        let half = not_connected("Pixel", addr, &trace, 8);
        assert!(
            half.contains("12 packets came to UDP 192.168.1.20:8767 from 192.168.1.50:40000"),
            "{half}"
        );
        assert!(half.contains("3 went back; ICE Checking"), "{half}");
    }

    #[test]
    fn pauses_in_the_sound_are_summed_up() {
        let mut pauses = Pauses::default();
        let start = Instant::now();
        for i in 0..10 {
            pauses.sent(start + Duration::from_millis(20 * i));
        }
        // Steady packets: nothing to say
        assert_eq!(pauses.report("Pixel"), None);
        pauses.sent(start + Duration::from_millis(180));
        pauses.sent(start + Duration::from_millis(700));
        pauses.sent(start + Duration::from_millis(720));
        let line = pauses.report("Pixel").unwrap();
        assert!(
            line.contains("Pixel: sound paused 1 times in the last 10 s (longest 520 ms)"),
            "{line}"
        );
        assert!(
            line.contains("3 packets went (about 500 expected)"),
            "{line}"
        );
        // A new period starts from the last packet
        pauses.sent(start + Duration::from_millis(740));
        assert_eq!(pauses.report("Pixel"), None);
        // Packets the computer refused to send are counted too
        let refused = std::io::Error::other("No buffer space available");
        pauses.unsent(&refused);
        pauses.unsent(&refused);
        assert_eq!(
            pauses.report("Pixel").unwrap(),
            "Pixel: 2 packets of sound couldn't be sent in the last 10 s \
             (No buffer space available)"
        );
    }

    #[test]
    fn a_refused_video_line_lists_the_offer_s_formats() {
        let offer = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=mid:0\r\n\
                     m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\na=mid:1\r\n";
        let answer = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n\
                      m=video 0 UDP/TLS/RTP/SAVPF \r\na=mid:1\r\n";
        assert_eq!(
            fill_refused(answer, offer),
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n\
             m=video 0 UDP/TLS/RTP/SAVPF 96 97\r\na=mid:1\r\n"
        );
        // An answer with nothing refused stays as it is
        let plain = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\n";
        assert_eq!(fill_refused(plain, offer), plain);
    }

    #[test]
    fn calls_send_copies_in_packets_big_enough_for_them() {
        let mut config = rtc_config();
        assert_eq!(config.mtu(), 1400);
        assert_eq!(config.mtu_warn(), 1400);
        assert_eq!(config.codec_config().red_distances(), [1, 3]);
        assert_eq!(RED_ROOM, 1376);
    }

    #[test]
    fn high_quality_goes_with_one_copy_and_the_rest_with_two() {
        use radiotrope::audio::recording::{listen_opus_kbps, LISTEN_HIGH_KBPS};
        // By bitrate, as the log says it
        assert_eq!(copies_at(128), 2);
        assert_eq!(copies_at(160), 2);
        assert_eq!(copies_at(192), 1);
        assert_eq!(copies_at(256), 1);
        // The two bitrates stations get
        assert_eq!(copies_at(listen_opus_kbps(Some(128))), 2);
        assert_eq!(copies_at(listen_opus_kbps(Some(320))), 1);
        assert_eq!(copies_at(listen_opus_kbps(None)), 1);
        assert_eq!(
            redundancy("Pixel", true, 256),
            "Pixel gets Opus at 256 kbps with RED: each packet also carries a copy of the \
             packet before it (about 512 kbit/s in all)"
        );
        assert_eq!(
            redundancy("Pixel", true, 128),
            "Pixel gets Opus at 128 kbps with RED: each packet also carries copies of the \
             packets 1 and 3 before it (about 384 kbit/s in all)"
        );
        assert_eq!(
            redundancy("Pixel", false, 256),
            "Pixel gets plain Opus at 256 kbps: the phone didn't offer RED (redundancy)"
        );

        // By packet, as str0m packs them. High quality packets are all
        // 640 bytes: one copy with every one of them, as meant
        assert_eq!(opus_bytes(LISTEN_HIGH_KBPS), 640);
        let mut copies = Copies::default();
        assert_eq!(copies.sent(640), (0, 0), "nothing before the first");
        for _ in 0..500 {
            assert_eq!(copies.sent(640), (1, 1));
        }
        // 128 kbps: two copies, also with the largest packets it makes
        // (measured: up to 501 bytes) every time
        let mut copies = Copies::default();
        assert_eq!(copies.sent(320), (0, 0));
        assert_eq!(copies.sent(320), (1, 1));
        assert_eq!(copies.sent(320), (1, 1), "nothing 3 back yet");
        for len in [320, 280, 400, 320, 360, 300, 430, 430, 430, 430] {
            assert_eq!(copies.sent(len), (2, 2), "{len} bytes");
        }
    }

    #[test]
    fn the_copies_follow_a_station_change_in_the_middle_of_a_call() {
        let mut copies = Copies::default();
        for _ in 0..5 {
            copies.sent(320);
        }
        // 128 -> 256 kbps: the first large packets still fit both small
        // copies, then one copy each
        assert_eq!(copies.sent(640), (2, 1));
        assert_eq!(copies.sent(640), (1, 1));
        assert_eq!(copies.sent(640), (1, 1));
        assert_eq!(copies.sent(640), (1, 1));
        // 256 -> 128 kbps: one packet can't take both large copies, and
        // that is all that goes missing
        let mut pauses = Pauses::default();
        for _ in 0..50 {
            pauses.copies(copies.sent(320));
        }
        assert_eq!(pauses.fewer_copies, 1);
        assert_eq!(
            pauses.report("Pixel").unwrap(),
            "Pixel: 1 packets went with fewer copies of earlier ones than meant in the last \
             10 s (they didn't fit)"
        );
        // A pause: the first packet of silence is 640 bytes, the next are
        // tiny, then the station is back
        for _ in 0..5 {
            pauses.copies(copies.sent(640));
        }
        for _ in 0..50 {
            pauses.copies(copies.sent(3));
        }
        for _ in 0..50 {
            pauses.copies(copies.sent(640));
        }
        assert_eq!(pauses.report("Pixel"), None);
    }

    #[test]
    fn a_packet_too_big_for_its_copy_is_counted() {
        // What a variable bitrate would do at 256 kbps (packets of up to
        // 990 bytes): the copy is left out, and the log says so
        let mut copies = Copies::default();
        let mut pauses = Pauses::default();
        for len in [640, 640, 640, 800, 640, 990, 640] {
            pauses.copies(copies.sent(len));
        }
        // 800 + 640, 640 + 800 (the copy), 990 + 640 and 640 + 990
        assert_eq!(pauses.fewer_copies, 4);
        // A copy over 1023 bytes can't go at all
        let mut copies = Copies::default();
        copies.sent(1100);
        assert_eq!(copies.sent(100), (0, 1));
    }

    /// A phone and the player, both str0m, connected over a pretend
    /// network: the datagrams the player sends, and what the phone gets
    struct Loop {
        player: Rtc,
        phone: Rtc,
        now: Instant,
        mid: Mid,
        /// Sizes of the datagrams of sound (RTP) the player sent
        sent: Vec<usize>,
        /// Sizes of the Opus packets the phone got
        got: Vec<usize>,
        connected: bool,
    }

    impl Loop {
        const PLAYER: &'static str = "192.168.1.20:8767";
        const PHONE: &'static str = "192.168.1.50:40000";

        fn new() -> Self {
            let now = Instant::now();
            let mut player = rtc_config().build(now);
            let mut phone = RtcConfig::new()
                .clear_codecs()
                .enable_opus(true, true)
                .build(now);
            let host = |addr: &str| Candidate::host(addr.parse().unwrap(), "udp").unwrap();
            player.add_local_candidate(host(Self::PLAYER));
            phone.add_local_candidate(host(Self::PHONE));
            let mut change = phone.sdp_api();
            let mid = change.add_media(
                MediaKind::Audio,
                str0m::media::Direction::RecvOnly,
                None,
                None,
                None,
            );
            let (offer, pending) = change.apply().unwrap();
            let answer = player.sdp_api().accept_offer(offer).unwrap();
            phone.sdp_api().accept_answer(pending, answer).unwrap();
            let mut call = Self {
                player,
                phone,
                now,
                mid,
                sent: Vec::new(),
                got: Vec::new(),
                connected: false,
            };
            for _ in 0..5000 {
                if call.connected {
                    break;
                }
                call.step();
            }
            assert!(call.connected, "the call didn't connect");
            call.sent.clear();
            call
        }

        /// A millisecond passes: everything either side has to send
        /// reaches the other
        fn step(&mut self) {
            self.now += Duration::from_millis(1);
            for player_sends in [true, false] {
                let (from, to, source, destination) = if player_sends {
                    (&mut self.player, &mut self.phone, Self::PLAYER, Self::PHONE)
                } else {
                    (&mut self.phone, &mut self.player, Self::PHONE, Self::PLAYER)
                };
                from.handle_input(Input::Timeout(self.now)).unwrap();
                loop {
                    match from.poll_output().unwrap() {
                        Output::Timeout(_) => break,
                        Output::Transmit(t) => {
                            // RTP, not RTCP (packet types 192 to 223), ICE or
                            // DTLS
                            let rtp = (128..192).contains(&t.contents[0])
                                && !(192..224).contains(&t.contents[1]);
                            if player_sends && rtp {
                                self.sent.push(t.contents.len());
                            }
                            let receive = Receive {
                                proto: Protocol::Udp,
                                source: source.parse().unwrap(),
                                destination: destination.parse().unwrap(),
                                contents: (&t.contents[..]).try_into().unwrap(),
                            };
                            to.handle_input(Input::Receive(self.now, receive)).unwrap();
                        }
                        Output::Event(Event::Connected) if player_sends => self.connected = true,
                        Output::Event(Event::MediaData(data)) if !player_sends => {
                            self.got.push(data.data.len())
                        }
                        Output::Event(_) => {}
                    }
                }
            }
        }

        /// The player sends Opus packets of these sizes, one every 20 ms;
        /// gives the sizes of the datagrams they went in
        fn play(&mut self, sizes: &[usize]) -> Vec<usize> {
            let from = self.sent.len();
            let mut media_time = 0;
            for &len in sizes {
                let writer = self.player.writer(self.mid).unwrap();
                let pt = writer
                    .payload_params()
                    .find(|p| p.spec().codec == Codec::Opus)
                    .unwrap();
                assert!(pt.red().is_some(), "RED was agreed");
                let pt = pt.pt();
                let at = MediaTime::new(media_time, Frequency::FORTY_EIGHT_KHZ);
                media_time += LISTEN_OPUS_FRAME as u64;
                // A CELT 20 ms stereo packet, as far as its first byte goes
                let mut packet = vec![0x55; len];
                packet[0] = 0xFC;
                writer.write(pt, self.now, at, packet).unwrap();
                for _ in 0..20 {
                    self.step();
                }
            }
            self.sent[from..].to_vec()
        }
    }

    /// Measured on a real call, not worked out: every 256 kbps packet goes
    /// in a datagram that holds it and the one before it, and is within
    /// 1400 bytes; the phone gets every packet
    #[test]
    fn on_a_real_call_every_256_kbps_packet_carries_its_copy_and_fits() {
        let mut call = Loop::new();
        let sizes = vec![640; 150];
        let datagrams = call.play(&sizes);
        assert_eq!(datagrams.len(), 150, "{datagrams:?}");
        // The first has nothing before it
        assert!(datagrams[0] < 2 * 640, "{}", datagrams[0]);
        for &n in &datagrams[1..] {
            // Two packets, a 4-byte and a 1-byte RED header, the RTP header
            assert!(n >= 2 * 640 + 5 + 12, "{n} bytes: no copy");
            assert!(n < 3 * 640, "{n} bytes: two copies?");
            assert!(n <= MTU, "{n} bytes: over the MTU");
        }
        assert_eq!(call.got, sizes, "the phone got every packet");
        // What Copies counts is what went
        let mut copies = Copies::default();
        for (i, &n) in datagrams.iter().enumerate() {
            let (with, meant) = copies.sent(640);
            assert_eq!(with, meant);
            assert_eq!(with, usize::from(i > 0));
            assert!(n >= 640 * (with + 1) && n < 640 * (with + 2));
        }
    }

    /// The same for 128 kbps packets (two copies), packets of the sizes a
    /// variable bitrate makes, and station changes in the middle: what
    /// [`Copies`] says went with each packet is what the datagram holds
    #[test]
    fn on_a_real_call_the_copies_counted_are_the_copies_sent() {
        let mut call = Loop::new();
        let mut sizes = vec![320; 20];
        sizes.extend([300, 501, 280, 450, 330, 501, 501, 501, 501, 290]);
        sizes.extend([640; 20]);
        sizes.extend([320; 20]);
        // Silence in a high quality stream, and what a variable 256 kbps
        // would make
        sizes.extend([640, 640, 3, 3, 3, 3, 640, 640, 990, 640, 640, 800, 640]);
        let datagrams = call.play(&sizes);
        assert_eq!(datagrams.len(), sizes.len());
        let mut copies = Copies::default();
        let mut history: Vec<usize> = Vec::new();
        for (i, (&len, &datagram)) in sizes.iter().zip(&datagrams).enumerate() {
            let (with, _) = copies.sent(len);
            // The copies that went, nearest first
            let earlier: usize = RED_DISTANCES
                .iter()
                .filter_map(|&d| history.len().checked_sub(d as usize))
                .map(|at| history[at])
                .take(with)
                .sum();
            let payload = len + 1 + earlier + 4 * with;
            assert!(payload <= RED_ROOM, "packet {i}: {payload} bytes");
            assert!(
                datagram <= MTU,
                "packet {i}: a datagram of {datagram} bytes"
            );
            // RTP header (12 bytes and its extensions) and SRTP tag: under
            // 70 bytes; a copy more or less would be at least 7 off (the
            // smallest packet here and its header)
            let around = datagram - payload;
            assert!(
                (12..70).contains(&around),
                "packet {i} ({len} bytes, {with} copies): datagram {datagram}, payload {payload}"
            );
            history.push(len);
        }
        assert_eq!(call.got, sizes, "the phone got every packet");
    }

    #[test]
    fn calls_take_the_firewall_friendly_ports_first() {
        let socket = bind(IpAddr::from([127, 0, 0, 1])).unwrap();
        let port = socket.local_addr().unwrap().port();
        // Other tests may hold some of them; never a port below the range
        assert!(port >= *WEBRTC_PORTS.start(), "{port}");
    }
}
