//! Which agents are using the player right now, for the menu bar's agents chip
//!
//! A local agent (`radiotrope --mcp`) counts while its connection is open;
//! sessions started by one app (Claude Desktop opens one for its chat and
//! one for its agent mode) count as one agent.
//! A network agent counts while it holds its event stream open (today's
//! clients open one as they start and it drops when they quit), and
//! otherwise until [`AGENT_IDLE`] after its last request. One whose stream
//! closed is gone unless it comes back within [`STREAM_GRACE`]; one that
//! ends its session leaves at once. A session's agent that comes back
//! later (a laptop waking up) counts again, under its name, as its stream
//! opens. At most [`MAX_NETWORK_AGENTS`] network agents are kept: a new one
//! pushes out the one seen longest ago. A restart of the network server
//! ends every network session, so its agents leave the list then.
//! Names come from the agents themselves, once they send them. A
//! 2026-07-28 client has no session and sends its name with every request:
//! it is told apart by its address and that name, so two agents on one
//! computer are two entries.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use radiotrope_app::config::mcp::{AGENT_IDLE, MAX_NETWORK_AGENTS, SESSION_IDLE, STREAM_GRACE};

/// A network agent, as the server tells them apart
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NetworkId {
    /// An older client's session (its `Mcp-Session-Id`)
    Session(Arc<str>),
    /// A 2026-07-28 client has no session: known by the computer it calls
    /// from and the name it gives with every request
    Client(IpAddr, Arc<str>),
    /// A client with neither a session nor a name: known by the computer
    /// it calls from
    Address(IpAddr),
}

/// Where an agent reaches the player from
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Place {
    /// A `radiotrope --mcp` connection, by its number
    Local(u64),
    Network(NetworkId),
}

/// The network agent behind a request, handed to the tools with it
#[derive(Debug, Clone)]
pub struct NetworkAgent(pub NetworkId);

/// When an agent was last there
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// It holds a connection open: a local agent, or a network one with its
    /// event stream
    Connected,
    /// No open connection; its last request was this long ago
    Ago(Duration),
}

/// One agent using the player
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    /// The agent's own name, e.g. "claude-code"; `None` until it says
    pub name: Option<String>,
    /// The computer a network agent calls from; `None` for a local one
    pub address: Option<IpAddr>,
    pub seen: Seen,
}

impl AgentInfo {
    /// The agent's name, e.g. "claude-code"
    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("Agent")
    }

    /// Where it calls from: "This computer", or the address of the
    /// computer on the network (one on this computer reads as such)
    pub fn place_label(&self) -> String {
        match self.address {
            Some(ip) if !ip.is_loopback() => ip.to_string(),
            _ => "This computer".to_string(),
        }
    }

    pub fn is_network(&self) -> bool {
        self.address.is_some()
    }

    pub fn is_connected(&self) -> bool {
        self.seen == Seen::Connected
    }

    /// "Connected", "Used just now" or "Used 4 min ago", as the paired
    /// phones read
    pub fn seen_label(&self) -> String {
        match self.seen {
            Seen::Connected => "Connected".to_string(),
            Seen::Ago(ago) if ago.as_secs() < 60 => "Used just now".to_string(),
            Seen::Ago(ago) => format!("Used {} min ago", ago.as_secs() / 60),
        }
    }
}

/// The name to show for an agent's own name. Claude Desktop's agent mode
/// calls itself "local-agent-mode-<server>" beside its chat's "claude-ai";
/// it shows as the chat, so the app reads once.
fn app_name(name: &str) -> &str {
    if name.starts_with("local-agent-mode-") {
        "claude-ai"
    } else {
        name
    }
}

#[derive(Default)]
struct Inner {
    next_local: u64,
    /// Name, and the app that started the relay (its process id)
    local: BTreeMap<u64, (Option<String>, Option<u32>)>,
    network: HashMap<NetworkId, Remote>,
}

impl Inner {
    /// The network agent `id`, added at `now` if it's new. A new one makes
    /// room first: the agents that are past coming back go, then, while the
    /// list is full, the one seen longest ago (one with its stream open
    /// last).
    fn network_entry(&mut self, id: NetworkId, ip: IpAddr, now: Instant) -> &mut Remote {
        if !self.network.contains_key(&id) {
            self.network.retain(|id, remote| remote.kept(id, now));
            if self.network.len() >= MAX_NETWORK_AGENTS {
                let oldest = self
                    .network
                    .iter()
                    .min_by_key(|(_, remote)| (remote.streams > 0, remote.last_request))
                    .map(|(id, _)| id.clone());
                if let Some(oldest) = oldest {
                    self.network.remove(&oldest);
                }
            }
        }
        self.network.entry(id).or_insert(Remote {
            ip,
            name: None,
            last_request: now,
            streams: 0,
            stream_closed: None,
        })
    }
}

/// A network agent's traces
struct Remote {
    ip: IpAddr,
    name: Option<String>,
    last_request: Instant,
    /// Event streams it holds open
    streams: u32,
    /// When its last stream closed
    stream_closed: Option<Instant>,
}

impl Remote {
    /// Still there at `now`
    fn present(&self, now: Instant) -> bool {
        if self.streams > 0 {
            return true;
        }
        match self.stream_closed {
            // It held a stream and has made no request since it closed:
            // gone, unless it reconnects
            Some(closed) if self.last_request <= closed => {
                now.saturating_duration_since(closed) < STREAM_GRACE
            }
            _ => now.saturating_duration_since(self.last_request) < AGENT_IDLE,
        }
    }

    /// Worth keeping at `now`: still there, or a session's agent that has
    /// gone but may come back while the server keeps its session
    fn kept(&self, id: &NetworkId, now: Instant) -> bool {
        if self.present(now) {
            return true;
        }
        let last = self
            .stream_closed
            .map_or(self.last_request, |closed| closed.max(self.last_request));
        matches!(id, NetworkId::Session(_)) && now.saturating_duration_since(last) < SESSION_IDLE
    }

    fn seen(&self, now: Instant) -> Seen {
        if self.streams > 0 {
            Seen::Connected
        } else {
            Seen::Ago(now.saturating_duration_since(self.last_request))
        }
    }
}

/// Shared by every session, local and network
#[derive(Clone, Default)]
pub struct Presence(Arc<Mutex<Inner>>);

/// Held while a local agent is connected; dropping it removes the agent
pub struct LocalGuard {
    presence: Presence,
    id: u64,
}

impl LocalGuard {
    pub fn place(&self) -> Place {
        Place::Local(self.id)
    }
}

impl Drop for LocalGuard {
    fn drop(&mut self) {
        self.presence.lock().local.remove(&self.id);
    }
}

/// Held while a network agent's event stream is open
pub struct StreamGuard {
    presence: Presence,
    id: NetworkId,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let mut inner = self.presence.lock();
        if let Some(remote) = inner.network.get_mut(&self.id) {
            remote.streams = remote.streams.saturating_sub(1);
            if remote.streams == 0 {
                remote.stream_closed = Some(Instant::now());
            }
        }
    }
}

impl Presence {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A local agent connected, from `app` (the relay's parent process)
    /// where known
    pub fn local_connected(&self, app: Option<u32>) -> LocalGuard {
        let mut inner = self.lock();
        let id = inner.next_local;
        inner.next_local += 1;
        inner.local.insert(id, (None, app));
        LocalGuard {
            presence: self.clone(),
            id,
        }
    }

    /// A network agent made a request, from `ip`
    pub fn network_seen(&self, id: NetworkId, ip: IpAddr) {
        self.network_seen_at(id, ip, Instant::now());
    }

    fn network_seen_at(&self, id: NetworkId, ip: IpAddr, at: Instant) {
        let mut inner = self.lock();
        let remote = inner.network_entry(id, ip, at);
        remote.ip = ip;
        remote.last_request = at;
    }

    /// A client without a session made a request from `ip`, as `name`.
    /// Two names from one address are two agents.
    pub fn client_seen(&self, ip: IpAddr, name: &str) {
        self.client_seen_at(ip, name, Instant::now());
    }

    fn client_seen_at(&self, ip: IpAddr, name: &str, at: Instant) {
        if name.is_empty() {
            return self.network_seen_at(NetworkId::Address(ip), ip, at);
        }
        let name = app_name(name);
        let mut inner = self.lock();
        let remote = inner.network_entry(NetworkId::Client(ip, name.into()), ip, at);
        remote.name = Some(name.to_string());
        remote.last_request = at;
    }

    /// A network agent opened its event stream, from `ip`; it counts as
    /// connected until the guard drops. One that had gone from the list
    /// (asleep past [`STREAM_GRACE`]) is back on it.
    pub fn stream_opened(&self, id: &NetworkId, ip: IpAddr) -> StreamGuard {
        let mut inner = self.lock();
        let remote = inner.network_entry(id.clone(), ip, Instant::now());
        remote.ip = ip;
        remote.streams += 1;
        StreamGuard {
            presence: self.clone(),
            id: id.clone(),
        }
    }

    /// A network agent ended its session
    pub fn network_left(&self, id: &NetworkId) {
        self.lock().network.remove(id);
    }

    /// The network server stopped: its sessions, and so its agents, are
    /// gone. Local agents stay.
    pub fn network_stopped(&self) {
        self.lock().network.clear();
    }

    /// An agent said its name
    pub fn set_name(&self, place: &Place, name: &str) {
        if name.is_empty() {
            return;
        }
        let name = Some(app_name(name).to_string());
        let mut inner = self.lock();
        match place {
            Place::Local(id) => {
                if let Some(slot) = inner.local.get_mut(id) {
                    slot.0 = name;
                }
            }
            Place::Network(id) => {
                if let Some(remote) = inner.network.get_mut(id) {
                    remote.name = name;
                }
            }
        }
    }

    /// The agents using the player now: local ones first, then network
    /// ones by address
    pub fn agents(&self) -> Vec<AgentInfo> {
        self.agents_at(Instant::now())
    }

    fn agents_at(&self, now: Instant) -> Vec<AgentInfo> {
        let mut inner = self.lock();
        inner.network.retain(|id, remote| remote.kept(id, now));
        let mut network: Vec<AgentInfo> = inner
            .network
            .values()
            .filter(|remote| remote.present(now))
            .map(|remote| AgentInfo {
                name: remote.name.clone(),
                address: Some(remote.ip),
                seen: remote.seen(now),
            })
            .collect();
        network.sort_by(|a, b| (a.address, &a.name).cmp(&(b.address, &b.name)));
        // One entry per app, in the order they connected, with the names of
        // all its sessions
        let mut local: Vec<(Option<u32>, AgentInfo)> = Vec::new();
        for (name, app) in inner.local.values() {
            let same_app = app.and_then(|app| {
                local
                    .iter_mut()
                    .find(|(other, _)| *other == Some(app))
                    .map(|(_, agent)| agent)
            });
            match same_app {
                Some(agent) => {
                    if let Some(name) = name {
                        match &mut agent.name {
                            Some(names) if names.split(" + ").all(|n| n != name) => {
                                names.push_str(" + ");
                                names.push_str(name);
                            }
                            Some(_) => {}
                            None => agent.name = Some(name.clone()),
                        }
                    }
                }
                None => local.push((
                    *app,
                    AgentInfo {
                        name: name.clone(),
                        address: None,
                        seen: Seen::Connected,
                    },
                )),
            }
        }
        local
            .into_iter()
            .map(|(_, agent)| agent)
            .chain(network)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl AgentInfo {
        fn describe(&self) -> String {
            format!("{}, {}", self.name(), self.place_label())
        }
    }

    #[test]
    fn local_agents_count_while_connected() {
        let presence = Presence::default();
        let first = presence.local_connected(None);
        let second = presence.local_connected(None);
        presence.set_name(&first.place(), "claude-code");
        assert_eq!(
            presence
                .agents()
                .iter()
                .map(AgentInfo::describe)
                .collect::<Vec<_>>(),
            ["claude-code, This computer", "Agent, This computer"]
        );
        drop(first);
        drop(second);
        assert!(presence.agents().is_empty());
    }

    #[test]
    fn the_sessions_of_one_app_count_once() {
        let presence = Presence::default();
        let chat = presence.local_connected(Some(100));
        let agent_mode = presence.local_connected(Some(100));
        let other = presence.local_connected(Some(200));
        presence.set_name(&chat.place(), "claude-ai");
        presence.set_name(&agent_mode.place(), "local-agent-mode-radiotrope");
        presence.set_name(&other.place(), "claude-code");
        // Names we don't know pass as they are
        let codex = presence.local_connected(Some(300));
        presence.set_name(&codex.place(), "codex-mcp-client");
        let describe = |p: &Presence| {
            p.agents()
                .iter()
                .map(AgentInfo::describe)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            describe(&presence),
            [
                "claude-ai, This computer",
                "claude-code, This computer",
                "codex-mcp-client, This computer"
            ]
        );
        // Still there while one of its sessions is
        drop(chat);
        assert_eq!(
            describe(&presence),
            [
                "claude-ai, This computer",
                "claude-code, This computer",
                "codex-mcp-client, This computer"
            ]
        );
        drop(agent_mode);
        drop(other);
        drop(codex);
        assert!(presence.agents().is_empty());
    }

    fn session(id: &str) -> NetworkId {
        NetworkId::Session(id.into())
    }

    const LAN: &str = "192.168.1.20";

    #[test]
    fn network_agents_without_a_stream_drop_off_when_idle() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        let start = Instant::now();
        presence.network_seen_at(session("a"), ip, start);
        presence.set_name(&Place::Network(session("a")), "claude-code");
        let agents = presence.agents_at(start + Duration::from_secs(150));
        assert_eq!(agents[0].describe(), "claude-code, 192.168.1.20");
        assert_eq!(agents[0].seen_label(), "Used 2 min ago");
        assert!(!agents[0].is_connected());
        assert!(presence.agents_at(start + AGENT_IDLE).is_empty());
    }

    #[test]
    fn a_network_agent_with_its_stream_open_stays_connected() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        let start = Instant::now();
        presence.network_seen_at(session("a"), ip, start);
        let stream = presence.stream_opened(&session("a"), ip);
        let agents = presence.agents_at(start + AGENT_IDLE * 3);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].seen_label(), "Connected");
        // Quit: gone once the grace for a reconnect is over
        drop(stream);
        assert_eq!(presence.agents().len(), 1);
        let later = Instant::now() + STREAM_GRACE;
        assert!(presence.agents_at(later).is_empty());
    }

    #[test]
    fn a_network_agent_that_reconnects_its_stream_stays() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        presence.network_seen(session("a"), ip);
        drop(presence.stream_opened(&session("a"), ip));
        let _again = presence.stream_opened(&session("a"), ip);
        let agents = presence.agents_at(Instant::now() + STREAM_GRACE * 2);
        assert_eq!(agents.len(), 1);
        assert!(agents[0].is_connected());
    }

    #[test]
    fn an_agent_that_wakes_up_after_the_grace_is_back_with_its_name() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        presence.network_seen(session("a"), ip);
        presence.set_name(&Place::Network(session("a")), "claude-code");
        drop(presence.stream_opened(&session("a"), ip));
        // Asleep: gone from the list once the grace is over
        let later = Instant::now() + STREAM_GRACE * 2;
        assert!(presence.agents_at(later).is_empty());
        // Awake again: its stream opens before any request
        let _stream = presence.stream_opened(&session("a"), ip);
        let agents = presence.agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].describe(), "claude-code, 192.168.1.20");
        assert!(agents[0].is_connected());
        // A stream of a session never seen counts too
        let _other = presence.stream_opened(&session("b"), ip);
        assert_eq!(presence.agents().len(), 2);
    }

    #[test]
    fn a_stopped_server_takes_its_agents_off_the_list() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        let _local = presence.local_connected(None);
        presence.network_seen(session("a"), ip);
        presence.network_seen(NetworkId::Address(ip), ip);
        let stream = presence.stream_opened(&session("b"), ip);
        assert_eq!(presence.agents().len(), 4);
        presence.network_stopped();
        assert_eq!(presence.agents().len(), 1);
        // The old server's stream closing later changes nothing
        drop(stream);
        assert_eq!(presence.agents().len(), 1);
        assert!(!presence.agents()[0].is_network());
    }

    #[test]
    fn a_network_agent_that_ends_its_session_leaves_at_once() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        presence.network_seen(session("a"), ip);
        let _stream = presence.stream_opened(&session("a"), ip);
        presence.network_left(&session("a"));
        assert!(presence.agents().is_empty());
    }

    #[test]
    fn two_network_agents_on_one_computer_get_a_row_each() {
        let presence = Presence::default();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        presence.network_seen(session("a"), ip);
        presence.network_seen(session("b"), ip);
        presence.set_name(&Place::Network(session("a")), "codex-mcp-client");
        presence.set_name(&Place::Network(session("b")), "claude-code");
        let rows: Vec<_> = presence.agents().iter().map(AgentInfo::describe).collect();
        assert_eq!(
            rows,
            [
                "claude-code, This computer",
                "codex-mcp-client, This computer"
            ]
        );
    }

    #[test]
    fn a_client_without_a_session_is_known_by_its_address_and_name() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        presence.client_seen(ip, "new-agent");
        presence.client_seen(ip, "new-agent");
        let agents = presence.agents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].describe(), "new-agent, 192.168.1.20");
        assert_eq!(agents[0].seen_label(), "Used just now");
    }

    #[test]
    fn two_clients_without_sessions_on_one_computer_get_a_row_each() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        let other: IpAddr = "192.168.1.21".parse().unwrap();
        let start = Instant::now();
        presence.client_seen_at(ip, "codex-mcp-client", start);
        presence.client_seen_at(ip, "claude-code", start);
        // The same name from another computer is another agent
        presence.client_seen_at(other, "claude-code", start);
        // Claude Desktop's two names are one app, as for local agents
        presence.client_seen_at(other, "claude-ai", start);
        presence.client_seen_at(other, "local-agent-mode-radiotrope", start);
        // One that gives no name is known by its address alone
        presence.client_seen_at(ip, "", start);
        let rows = |at: Instant| -> Vec<String> {
            presence
                .agents_at(at)
                .iter()
                .map(AgentInfo::describe)
                .collect()
        };
        assert_eq!(
            rows(start),
            [
                "Agent, 192.168.1.20",
                "claude-code, 192.168.1.20",
                "codex-mcp-client, 192.168.1.20",
                "claude-ai, 192.168.1.21",
                "claude-code, 192.168.1.21",
            ]
        );
        // Each leaves on its own: one keeps calling, the others go quiet
        let later = start + AGENT_IDLE - Duration::from_secs(1);
        presence.client_seen_at(ip, "claude-code", later);
        assert_eq!(
            rows(start + AGENT_IDLE + Duration::from_secs(1)),
            ["claude-code, 192.168.1.20"]
        );
    }

    #[test]
    fn a_full_list_lets_go_of_the_agent_seen_longest_ago() {
        let presence = Presence::default();
        let ip: IpAddr = LAN.parse().unwrap();
        let start = Instant::now();
        let at = |i: usize| start + Duration::from_secs(i as u64);
        // The first one holds its stream open, so it stays
        presence.network_seen_at(session("0"), ip, at(0));
        let _stream = presence.stream_opened(&session("0"), ip);
        for i in 1..MAX_NETWORK_AGENTS {
            presence.network_seen_at(session(&i.to_string()), ip, at(i));
        }
        let now = at(MAX_NETWORK_AGENTS);
        assert_eq!(presence.agents_at(now).len(), MAX_NETWORK_AGENTS);

        presence.network_seen_at(session("new"), ip, now);
        let inner = presence.lock();
        assert_eq!(inner.network.len(), MAX_NETWORK_AGENTS);
        assert!(inner.network.contains_key(&session("0")));
        assert!(!inner.network.contains_key(&session("1")));
        assert!(inner.network.contains_key(&session("new")));
    }

    #[test]
    fn a_name_for_an_agent_that_left_is_ignored() {
        let presence = Presence::default();
        let place = presence.local_connected(None).place();
        presence.set_name(&place, "late");
        presence.set_name(&Place::Network(session("gone")), "late");
        assert!(presence.agents().is_empty());
    }
}
