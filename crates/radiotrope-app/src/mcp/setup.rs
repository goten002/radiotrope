//! Ready-made texts that add Radiotrope to common agent apps, for the
//! Agents dialog: one for this computer (`radiotrope --mcp`) and one for
//! the network server, each with a short help text and the app's own page
//!
//! Apps with an "add MCP server" command get the command; the rest read a
//! settings file, so they get the JSON (or, for Codex with a token, the
//! TOML) to add to it. Claude Desktop's file only takes programs on this
//! computer, so it has no network text.
//!
//! The apps, their commands, files and pages were checked against each
//! app's own documentation on 2026-12-17. They change often (two apps were
//! renamed and one replaced within a year): check them again for every
//! release, and open each help link.

use serde_json::json;

/// An app the dialog knows how to set up
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentApp {
    ClaudeCode,
    /// `~/.copilot/mcp-config.json`, read by VS Code and Copilot CLI
    VsCode,
    /// Codex CLI, its IDE extension and the ChatGPT desktop app share
    /// `~/.codex/config.toml`
    Codex,
    /// `~/.cursor/mcp.json`; Grok Build is the same app renamed
    Cursor,
    /// `claude_desktop_config.json`: programs on this computer only
    ClaudeDesktop,
    /// AI Assistant and Junie: the common `mcpServers` JSON
    JetBrains,
    OpenCode,
    /// Google's agent; Gemini CLI's successor for most people
    Antigravity,
    /// Its own key, `context_servers`
    Zed,
    /// Any other app that reads the common `mcpServers` JSON
    Other,
}

/// What kind of text the dialog shows, which says what to do with it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    /// A command to run in a terminal
    Command,
    /// JSON to add to the app's settings file
    Json,
    /// TOML to add to Codex's settings file
    Toml,
}

impl TextKind {
    /// The text's name for screen readers, with the app's: "Command for
    /// Claude Code", "JSON for Cursor / Grok Build", "Settings for Codex"
    pub fn name(self, app: AgentApp) -> String {
        let kind = match self {
            TextKind::Command => "Command",
            TextKind::Json => "JSON",
            TextKind::Toml => "Settings",
        };
        format!("{kind} for {}", app.label())
    }
}

/// A text that adds Radiotrope to an app, with what to do with it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupText {
    pub text: String,
    pub kind: TextKind,
    /// One or two short sentences: where it goes
    pub help: &'static str,
}

/// For the apps that run the command themselves: they add it for every
/// project
const RUN_IT: &str = "Run it in a terminal. It is added for all your projects.";

impl AgentApp {
    /// In the order the dialog lists them: most used first (JetBrains
    /// Research's 2026 survey of agents used at work), Other last
    pub const ALL: [AgentApp; 10] = [
        AgentApp::ClaudeCode,
        AgentApp::VsCode,
        AgentApp::Codex,
        AgentApp::Cursor,
        AgentApp::ClaudeDesktop,
        AgentApp::JetBrains,
        AgentApp::OpenCode,
        AgentApp::Antigravity,
        AgentApp::Zed,
        AgentApp::Other,
    ];

    /// Saved in the settings. Never change one: saved settings would then
    /// pick another app (see `from_id` for the old ones)
    pub fn id(self) -> &'static str {
        match self {
            AgentApp::ClaudeCode => "claude-code",
            AgentApp::VsCode => "vscode",
            AgentApp::Codex => "codex",
            AgentApp::Cursor => "cursor",
            AgentApp::ClaudeDesktop => "claude-desktop",
            AgentApp::JetBrains => "jetbrains",
            AgentApp::OpenCode => "opencode",
            AgentApp::Antigravity => "antigravity",
            AgentApp::Zed => "zed",
            AgentApp::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AgentApp::ClaudeCode => "Claude Code",
            AgentApp::VsCode => "VS Code / Copilot",
            AgentApp::Codex => "Codex",
            AgentApp::Cursor => "Cursor / Grok Build",
            AgentApp::ClaudeDesktop => "Claude Desktop",
            AgentApp::JetBrains => "JetBrains",
            AgentApp::OpenCode => "opencode",
            AgentApp::Antigravity => "Antigravity",
            AgentApp::Zed => "Zed",
            AgentApp::Other => "Other (JSON)",
        }
    }

    /// Claude Code for an unknown or missing id
    pub fn from_id(id: Option<&str>) -> AgentApp {
        match id {
            // Cursor and Claude Desktop shared one "json" entry at first
            Some("json") => return AgentApp::Cursor,
            // Gemini CLI's free and Google AI plan users moved to
            // Antigravity CLI in June 2026; Gemini CLI left the list
            Some("gemini") => return AgentApp::Antigravity,
            _ => {}
        }
        Self::ALL
            .into_iter()
            .find(|app| Some(app.id()) == id)
            .unwrap_or(AgentApp::ClaudeCode)
    }

    /// The app's own page about adding MCP servers; none for Other
    pub fn docs_url(self) -> Option<&'static str> {
        Some(match self {
            AgentApp::ClaudeCode => "https://code.claude.com/docs/en/mcp",
            AgentApp::VsCode => {
                "https://code.visualstudio.com/docs/copilot/customization/mcp-servers"
            }
            AgentApp::Codex => "https://developers.openai.com/codex/mcp",
            AgentApp::Cursor => "https://cursor.com/docs/context/mcp",
            AgentApp::ClaudeDesktop => {
                "https://modelcontextprotocol.io/docs/develop/connect-local-servers"
            }
            AgentApp::JetBrains => "https://www.jetbrains.com/help/ai-assistant/mcp.html",
            AgentApp::OpenCode => "https://opencode.ai/docs/mcp-servers/",
            AgentApp::Antigravity => "https://antigravity.google/docs/mcp",
            AgentApp::Zed => "https://zed.dev/docs/ai/mcp",
            AgentApp::Other => return None,
        })
    }

    /// The kind of text for this computer
    fn local_kind(self) -> TextKind {
        match self {
            AgentApp::ClaudeCode | AgentApp::Codex | AgentApp::OpenCode | AgentApp::Antigravity => {
                TextKind::Command
            }
            AgentApp::VsCode
            | AgentApp::Cursor
            | AgentApp::ClaudeDesktop
            | AgentApp::JetBrains
            | AgentApp::Zed
            | AgentApp::Other => TextKind::Json,
        }
    }
}

/// How the line is quoted, and the form of paths in the help: for a Unix
/// shell (sh, bash, zsh), or for PowerShell, the terminal Windows opens
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    Unix,
    PowerShell,
}

const SHELL: Shell = if cfg!(windows) {
    Shell::PowerShell
} else {
    Shell::Unix
};

/// What to do with the text, with paths as this system writes them
fn help(app: AgentApp, kind: TextKind, shell: Shell) -> &'static str {
    let windows = shell == Shell::PowerShell;
    match (app, kind) {
        (AgentApp::ClaudeCode | AgentApp::OpenCode | AgentApp::Antigravity, _) => RUN_IT,
        (AgentApp::Codex, TextKind::Toml) if windows => {
            "Add it to %USERPROFILE%\\.codex\\config.toml. If [mcp_servers.radiotrope] is already there, replace it. Codex CLI, its IDE extension and the ChatGPT desktop app share that file."
        }
        (AgentApp::Codex, TextKind::Toml) => {
            "Add it to ~/.codex/config.toml. If [mcp_servers.radiotrope] is already there, replace it. Codex CLI, its IDE extension and the ChatGPT desktop app share that file."
        }
        (AgentApp::Codex, _) => {
            "Run it in a terminal. Codex CLI, its IDE extension and the ChatGPT desktop app all get it."
        }
        (AgentApp::VsCode, _) if windows => {
            "Add the radiotrope part to %USERPROFILE%\\.copilot\\mcp-config.json. VS Code and Copilot CLI both read it."
        }
        (AgentApp::VsCode, _) => {
            "Add the radiotrope part to ~/.copilot/mcp-config.json. VS Code and Copilot CLI both read it."
        }
        (AgentApp::Cursor, _) if windows => {
            "Add the radiotrope part to %USERPROFILE%\\.cursor\\mcp.json (all projects) or .cursor\\mcp.json (one project)."
        }
        (AgentApp::Cursor, _) => {
            "Add the radiotrope part to ~/.cursor/mcp.json (all projects) or .cursor/mcp.json (one project)."
        }
        (AgentApp::ClaudeDesktop, _) => {
            "In Claude Desktop: Settings > Developer > Edit Config. Add the radiotrope part, save, then quit and open it again."
        }
        (AgentApp::JetBrains, _) if windows => {
            "In the IDE: Settings > Tools > AI Assistant > Model Context Protocol (MCP) > Add, then paste. Or add it to %USERPROFILE%\\.jetbrains\\mcp\\mcp.json."
        }
        (AgentApp::JetBrains, _) => {
            "In the IDE: Settings > Tools > AI Assistant > Model Context Protocol (MCP) > Add, then paste. Or add it to ~/.jetbrains/mcp/mcp.json."
        }
        (AgentApp::Zed, _) => {
            // Zed's page shows this text only as what ends up in the
            // settings file, not as what its Add Server form takes
            "Add the radiotrope part under context_servers in Zed's settings file (zed: open settings file). Or use Settings > AI > MCP Servers > Add Server."
        }
        (AgentApp::Other, _) => {
            "For apps that read an mcpServers file: LM Studio, Warp, Kiro, Devin Desktop and others. Add the radiotrope part to it."
        }
    }
}

/// This program's path, which local agents run with `--mcp`
pub fn this_program() -> String {
    // A snap's program is inside one revision; /snap/bin/radiotrope stays.
    // An AppImage runs from a temporary mount; the file itself stays put.
    radiotrope_app::snap::current()
        .map(|snap| snap.command)
        .or_else(|| std::env::var_os("APPIMAGE").map(std::path::PathBuf::from))
        .or_else(|| std::env::current_exe().ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "radiotrope".into())
}

/// The text that adds Radiotrope on this computer. A player with a data
/// folder of its own (`data_dir`) puts `--data-dir` in it, so that the
/// agent reaches this player and not the usual one.
pub fn local_setup(app: AgentApp, exe: &str, data_dir: Option<&std::path::Path>) -> SetupText {
    local_setup_with(app, exe, &data_dir_args(data_dir), SHELL)
}

/// The text that adds Radiotrope over the network; `token` is `None` when
/// the player wants none, and may be empty until one is made. `None` for an
/// app that can't use the network.
pub fn network_setup(app: AgentApp, url: &str, token: Option<&str>) -> Option<SetupText> {
    network_setup_for(app, url, token, SHELL)
}

/// Shown in place of the network text when the app has none
pub fn no_network_text(app: AgentApp) -> Option<&'static str> {
    (app == AgentApp::ClaudeDesktop).then_some(
        "Claude Desktop reaches other computers only through its own cloud. Use it on this computer.",
    )
}

fn data_dir_args(data_dir: Option<&std::path::Path>) -> Vec<String> {
    data_dir
        .map(|dir| format!("--data-dir={}", dir.display()))
        .into_iter()
        .collect()
}

/// The text that runs `exe --mcp` with `extra` arguments after it
fn local_setup_with(app: AgentApp, exe: &str, extra: &[String], shell: Shell) -> SetupText {
    let path = quote(exe, shell);
    let mut args = String::from("--mcp");
    for arg in extra {
        args.push(' ');
        args.push_str(&quote(arg, shell));
    }
    let json_args: Vec<&str> = std::iter::once("--mcp")
        .chain(extra.iter().map(String::as_str))
        .collect();
    let program = json!({ "command": exe, "args": json_args });
    let text = match app {
        AgentApp::ClaudeCode => {
            format!("claude mcp add --scope user radiotrope -- {path} {args}")
        }
        AgentApp::Codex => format!("codex mcp add radiotrope -- {path} {args}"),
        AgentApp::OpenCode => format!("opencode mcp add radiotrope --global -- {path} {args}"),
        AgentApp::Antigravity => format!("agy mcp add radiotrope -- {path} {args}"),
        AgentApp::VsCode => {
            let mut server = program;
            server["type"] = json!("stdio");
            server["tools"] = json!(["*"]);
            servers_json("mcpServers", server)
        }
        AgentApp::Zed => servers_json("context_servers", program),
        AgentApp::Cursor | AgentApp::ClaudeDesktop | AgentApp::JetBrains | AgentApp::Other => {
            servers_json("mcpServers", program)
        }
    };
    let kind = app.local_kind();
    SetupText {
        text,
        kind,
        help: help(app, kind, shell),
    }
}

fn network_setup_for(
    app: AgentApp,
    url: &str,
    token: Option<&str>,
    shell: Shell,
) -> Option<SetupText> {
    let bearer = token.map(|t| format!("Bearer {}", if t.is_empty() { "<token>" } else { t }));
    // The JSON and TOML take it as it is
    let plain_url = url;
    let url = quote(url, shell);
    let header = |line: &mut String, flag: &str| {
        if let Some(bearer) = &bearer {
            *line += &format!(" {flag} \"Authorization: {bearer}\"");
        }
    };
    let json_server = |extra: serde_json::Value| {
        let mut server = json!({ "url": plain_url });
        if let Some(bearer) = &bearer {
            server["headers"] = json!({ "Authorization": bearer });
        }
        if let (Some(server), Some(extra)) = (server.as_object_mut(), extra.as_object()) {
            server.extend(extra.clone());
        }
        server
    };
    let (text, kind) = match app {
        AgentApp::ClaudeCode => {
            let mut line = format!("claude mcp add --scope user --transport http radiotrope {url}");
            header(&mut line, "--header");
            (line, TextKind::Command)
        }
        // Codex's command takes a token only from an environment variable,
        // which the ChatGPT desktop app may not see: with a token it gets
        // its settings instead
        AgentApp::Codex => match &bearer {
            None => (
                format!("codex mcp add radiotrope --url {url}"),
                TextKind::Command,
            ),
            Some(bearer) => (
                format!(
                    "[mcp_servers.radiotrope]\nurl = {}\nhttp_headers = {{ \"Authorization\" = {} }}",
                    toml_string(plain_url),
                    toml_string(bearer)
                ),
                TextKind::Toml,
            ),
        },
        AgentApp::OpenCode => {
            let mut line = format!("opencode mcp add radiotrope --global --url {url}");
            if let Some(bearer) = &bearer {
                // One NAME=VALUE word
                line += &format!(" --header {}", quote(&format!("Authorization={bearer}"), shell));
            }
            (line, TextKind::Command)
        }
        AgentApp::Antigravity => {
            let mut line = "agy mcp add --type http".to_string();
            header(&mut line, "-H");
            (line + &format!(" radiotrope {url}"), TextKind::Command)
        }
        AgentApp::VsCode => (
            servers_json(
                "mcpServers",
                json_server(json!({ "type": "http", "tools": ["*"] })),
            ),
            TextKind::Json,
        ),
        AgentApp::Zed => (
            servers_json("context_servers", json_server(json!({}))),
            TextKind::Json,
        ),
        AgentApp::Cursor | AgentApp::JetBrains | AgentApp::Other => (
            servers_json("mcpServers", json_server(json!({}))),
            TextKind::Json,
        ),
        // Its settings file takes programs only; remote servers are added
        // as connectors, which connect from Anthropic's cloud
        AgentApp::ClaudeDesktop => return None,
    };
    Some(SetupText {
        text,
        kind,
        help: help(app, kind, shell),
    })
}

/// `{"<key>":{"radiotrope":<server>}}`, compact, keys in order
fn servers_json(key: &str, server: serde_json::Value) -> String {
    let mut servers = serde_json::Map::new();
    servers.insert("radiotrope".into(), server);
    let mut top = serde_json::Map::new();
    top.insert(key.into(), servers.into());
    serde_json::Value::Object(top).to_string()
}

/// A TOML basic string: in double quotes, with `"` and `\` escaped
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out += &format!("\\u{:04X}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One word for the shell: as it is when nothing in it is special there,
/// otherwise quoted. A Unix shell gets single quotes, inside which only a
/// single quote needs care (`'\''`: end, an escaped quote, start again), so
/// `$`, backticks and spaces stay as they are. PowerShell's single quotes
/// work the same way, with a single quote doubled inside them.
fn quote(word: &str, shell: Shell) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:".contains(c);
    match shell {
        Shell::Unix
            if !word.is_empty() && word.chars().all(|c| plain(c) || "+,=@%".contains(c)) =>
        {
            word.to_string()
        }
        Shell::Unix => format!("'{}'", word.replace('\'', r"'\''")),
        Shell::PowerShell if !word.is_empty() && word.chars().all(|c| plain(c) || c == '\\') => {
            word.to_string()
        }
        Shell::PowerShell => format!("'{}'", word.replace('\'', "''")),
    }
}

/// Every help text the dialog can show, on both systems, for the test
/// that each fits its two lines
#[cfg(test)]
pub(crate) fn every_help_text() -> Vec<&'static str> {
    let mut texts = Vec::new();
    for app in AgentApp::ALL {
        for shell in [Shell::Unix, Shell::PowerShell] {
            texts.push(local_setup_with(app, "radiotrope", &[], shell).help);
            for token in [Some("t"), None] {
                texts.extend(network_setup_for(app, "http://h/mcp", token, shell).map(|s| s.help));
            }
        }
    }
    texts.sort_unstable();
    texts.dedup();
    texts
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://192.168.1.20:8765/mcp";
    const UNIX_EXE: &str = "/usr/bin/radiotrope";
    const WIN_EXE: &str = r"C:\Program Files\Radiotrope\radiotrope.exe";

    fn local(app: AgentApp, shell: Shell) -> String {
        let exe = if shell == Shell::Unix {
            UNIX_EXE
        } else {
            WIN_EXE
        };
        local_setup_with(app, exe, &[], shell).text
    }

    fn network(app: AgentApp, token: Option<&str>, shell: Shell) -> Option<String> {
        network_setup_for(app, URL, token, shell).map(|s| s.text)
    }

    /// (app, local sh, local PowerShell, network with a token, without)
    type Golden = (
        AgentApp,
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    );

    /// Every app's every text, in both shells: local, network with a token
    /// and without. One table, so no app can be added without its texts.
    #[test]
    fn golden_texts() {
        use AgentApp::*;
        // (app, local sh, local PowerShell, network with TOKEN, network
        // without; the network texts are the same in both shells)
        let mcp_json =
            r#"{"mcpServers":{"radiotrope":{"args":["--mcp"],"command":"/usr/bin/radiotrope"}}}"#;
        let mcp_json_win = r#"{"mcpServers":{"radiotrope":{"args":["--mcp"],"command":"C:\\Program Files\\Radiotrope\\radiotrope.exe"}}}"#;
        let mcp_net = r#"{"mcpServers":{"radiotrope":{"headers":{"Authorization":"Bearer TOKEN"},"url":"http://192.168.1.20:8765/mcp"}}}"#;
        let mcp_net_open =
            r#"{"mcpServers":{"radiotrope":{"url":"http://192.168.1.20:8765/mcp"}}}"#;
        let table: [Golden; 10] = [
            (
                ClaudeCode,
                "claude mcp add --scope user radiotrope -- /usr/bin/radiotrope --mcp",
                r"claude mcp add --scope user radiotrope -- 'C:\Program Files\Radiotrope\radiotrope.exe' --mcp",
                Some(r#"claude mcp add --scope user --transport http radiotrope http://192.168.1.20:8765/mcp --header "Authorization: Bearer TOKEN""#),
                Some("claude mcp add --scope user --transport http radiotrope http://192.168.1.20:8765/mcp"),
            ),
            (
                VsCode,
                r#"{"mcpServers":{"radiotrope":{"args":["--mcp"],"command":"/usr/bin/radiotrope","tools":["*"],"type":"stdio"}}}"#,
                r#"{"mcpServers":{"radiotrope":{"args":["--mcp"],"command":"C:\\Program Files\\Radiotrope\\radiotrope.exe","tools":["*"],"type":"stdio"}}}"#,
                Some(r#"{"mcpServers":{"radiotrope":{"headers":{"Authorization":"Bearer TOKEN"},"tools":["*"],"type":"http","url":"http://192.168.1.20:8765/mcp"}}}"#),
                Some(r#"{"mcpServers":{"radiotrope":{"tools":["*"],"type":"http","url":"http://192.168.1.20:8765/mcp"}}}"#),
            ),
            (
                Codex,
                "codex mcp add radiotrope -- /usr/bin/radiotrope --mcp",
                r"codex mcp add radiotrope -- 'C:\Program Files\Radiotrope\radiotrope.exe' --mcp",
                Some("[mcp_servers.radiotrope]\nurl = \"http://192.168.1.20:8765/mcp\"\nhttp_headers = { \"Authorization\" = \"Bearer TOKEN\" }"),
                Some("codex mcp add radiotrope --url http://192.168.1.20:8765/mcp"),
            ),
            (Cursor, mcp_json, mcp_json_win, Some(mcp_net), Some(mcp_net_open)),
            (ClaudeDesktop, mcp_json, mcp_json_win, None, None),
            (JetBrains, mcp_json, mcp_json_win, Some(mcp_net), Some(mcp_net_open)),
            (
                OpenCode,
                "opencode mcp add radiotrope --global -- /usr/bin/radiotrope --mcp",
                r"opencode mcp add radiotrope --global -- 'C:\Program Files\Radiotrope\radiotrope.exe' --mcp",
                Some("opencode mcp add radiotrope --global --url http://192.168.1.20:8765/mcp --header 'Authorization=Bearer TOKEN'"),
                Some("opencode mcp add radiotrope --global --url http://192.168.1.20:8765/mcp"),
            ),
            (
                Antigravity,
                "agy mcp add radiotrope -- /usr/bin/radiotrope --mcp",
                r"agy mcp add radiotrope -- 'C:\Program Files\Radiotrope\radiotrope.exe' --mcp",
                Some(r#"agy mcp add --type http -H "Authorization: Bearer TOKEN" radiotrope http://192.168.1.20:8765/mcp"#),
                Some("agy mcp add --type http radiotrope http://192.168.1.20:8765/mcp"),
            ),
            (
                Zed,
                r#"{"context_servers":{"radiotrope":{"args":["--mcp"],"command":"/usr/bin/radiotrope"}}}"#,
                r#"{"context_servers":{"radiotrope":{"args":["--mcp"],"command":"C:\\Program Files\\Radiotrope\\radiotrope.exe"}}}"#,
                Some(r#"{"context_servers":{"radiotrope":{"headers":{"Authorization":"Bearer TOKEN"},"url":"http://192.168.1.20:8765/mcp"}}}"#),
                Some(r#"{"context_servers":{"radiotrope":{"url":"http://192.168.1.20:8765/mcp"}}}"#),
            ),
            (Other, mcp_json, mcp_json_win, Some(mcp_net), Some(mcp_net_open)),
        ];
        let listed: Vec<AgentApp> = table.iter().map(|row| row.0).collect();
        assert_eq!(listed, AgentApp::ALL);
        for (app, unix, windows, with_token, without) in table {
            assert_eq!(local(app, Shell::Unix), unix, "{app:?} local sh");
            assert_eq!(
                local(app, Shell::PowerShell),
                windows,
                "{app:?} local PowerShell"
            );
            for shell in [Shell::Unix, Shell::PowerShell] {
                assert_eq!(
                    network(app, Some("TOKEN"), shell).as_deref(),
                    with_token,
                    "{app:?} network {shell:?}"
                );
                assert_eq!(
                    network(app, None, shell).as_deref(),
                    without,
                    "{app:?} network without a token, {shell:?}"
                );
            }
        }
    }

    /// The saved ids never change: renaming one makes saved settings pick
    /// another app, so it needs a line in `from_id`
    #[test]
    fn ids_are_frozen_and_old_ones_still_load() {
        let ids: Vec<&str> = AgentApp::ALL.iter().map(|app| app.id()).collect();
        assert_eq!(
            ids,
            [
                "claude-code",
                "vscode",
                "codex",
                "cursor",
                "claude-desktop",
                "jetbrains",
                "opencode",
                "antigravity",
                "zed",
                "other"
            ]
        );
        for app in AgentApp::ALL {
            assert_eq!(AgentApp::from_id(Some(app.id())), app);
        }
        // Every id the earlier versions saved
        for (old, app) in [
            ("claude-code", AgentApp::ClaudeCode),
            ("claude-desktop", AgentApp::ClaudeDesktop),
            ("codex", AgentApp::Codex),
            ("gemini", AgentApp::Antigravity),
            ("vscode", AgentApp::VsCode),
            ("cursor", AgentApp::Cursor),
            ("json", AgentApp::Cursor),
        ] {
            assert_eq!(AgentApp::from_id(Some(old)), app, "{old}");
        }
        assert_eq!(AgentApp::from_id(Some("nope")), AgentApp::ClaudeCode);
        assert_eq!(AgentApp::from_id(None), AgentApp::ClaudeCode);
    }

    #[test]
    fn labels_follow_the_list() {
        let labels: Vec<&str> = AgentApp::ALL.iter().map(|app| app.label()).collect();
        assert_eq!(
            labels,
            [
                "Claude Code",
                "VS Code / Copilot",
                "Codex",
                "Cursor / Grok Build",
                "Claude Desktop",
                "JetBrains",
                "opencode",
                "Antigravity",
                "Zed",
                "Other (JSON)"
            ]
        );
    }

    #[test]
    fn a_token_still_to_be_made_shows_as_a_placeholder() {
        assert_eq!(
            network(AgentApp::ClaudeCode, Some(""), Shell::Unix).unwrap(),
            format!(
                "claude mcp add --scope user --transport http radiotrope {URL} --header \"Authorization: Bearer <token>\""
            )
        );
        assert_eq!(
            network(AgentApp::OpenCode, Some(""), Shell::PowerShell).unwrap(),
            format!("opencode mcp add radiotrope --global --url {URL} --header 'Authorization=Bearer <token>'")
        );
    }

    #[test]
    fn a_player_with_a_data_folder_puts_it_in_every_text() {
        let dir = std::path::Path::new("/home/anna/Radio Test");
        let extra = data_dir_args(Some(dir));
        for app in AgentApp::ALL {
            for shell in [Shell::Unix, Shell::PowerShell] {
                let text = local_setup_with(app, UNIX_EXE, &extra, shell).text;
                match app.local_kind() {
                    TextKind::Command => assert!(
                        text.ends_with(" --mcp '--data-dir=/home/anna/Radio Test'"),
                        "{app:?} {shell:?}: {text}"
                    ),
                    _ => {
                        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let servers = json
                            .get("mcpServers")
                            .or_else(|| json.get("context_servers"))
                            .unwrap();
                        assert_eq!(
                            servers["radiotrope"]["args"],
                            json!(["--mcp", "--data-dir=/home/anna/Radio Test"]),
                            "{app:?}"
                        );
                    }
                }
            }
        }
        // Without one, the text is as it always was
        assert_eq!(
            local_setup(AgentApp::Codex, UNIX_EXE, None),
            local_setup_with(AgentApp::Codex, UNIX_EXE, &[], SHELL)
        );
    }

    /// Every JSON text parses, with the keys its app reads
    #[test]
    fn the_json_texts_are_valid_json() {
        let hard = r#"C:\Users\O'Neil "Tools"\radiotrope.exe"#;
        for app in AgentApp::ALL {
            let mut texts = vec![local_setup_with(app, hard, &[], Shell::PowerShell)];
            texts.extend(network_setup_for(app, URL, Some("abc"), Shell::Unix));
            for setup in texts.into_iter().filter(|s| s.kind == TextKind::Json) {
                let json: serde_json::Value = serde_json::from_str(&setup.text)
                    .unwrap_or_else(|e| panic!("{app:?}: {e}: {}", setup.text));
                let key = if app == AgentApp::Zed {
                    "context_servers"
                } else {
                    "mcpServers"
                };
                let server = &json[key]["radiotrope"];
                assert!(server.is_object(), "{app:?}: {}", setup.text);
                if let Some(command) = server.get("command") {
                    assert_eq!(command, hard);
                } else {
                    assert_eq!(server["url"], URL);
                    assert_eq!(server["headers"]["Authorization"], "Bearer abc");
                }
                if app == AgentApp::VsCode {
                    assert_eq!(server["tools"], json!(["*"]));
                    let kind = if server.get("command").is_some() {
                        "stdio"
                    } else {
                        "http"
                    };
                    assert_eq!(server["type"], kind);
                }
            }
        }
    }

    /// Codex's TOML is read back by a TOML parser as the right table
    #[test]
    fn codex_settings_are_valid_toml() {
        let setup = network_setup_for(AgentApp::Codex, URL, Some("abc"), Shell::Unix).unwrap();
        assert_eq!(setup.kind, TextKind::Toml);
        let toml: toml::Table = setup.text.parse().unwrap();
        let server = &toml["mcp_servers"]["radiotrope"];
        assert_eq!(server["url"].as_str(), Some(URL));
        assert_eq!(
            server["http_headers"]["Authorization"].as_str(),
            Some("Bearer abc")
        );
        // A quote or a backslash would need escaping: they come escaped
        let odd = network_setup_for(
            AgentApp::Codex,
            r#"http://a"b\c/mcp"#,
            Some("t"),
            Shell::Unix,
        )
        .unwrap();
        let toml: toml::Table = odd.text.parse().unwrap();
        assert_eq!(
            toml["mcp_servers"]["radiotrope"]["url"].as_str(),
            Some(r#"http://a"b\c/mcp"#)
        );
    }

    /// The real token and address hold nothing a shell or TOML would read
    /// as special: a token is 64 hex characters, an address an IP and a
    /// port. If that ever changes, the texts above need another look.
    #[test]
    fn real_tokens_and_addresses_need_no_escaping() {
        let token = "0123456789abcdef".repeat(4);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        for url in [URL, "http://[fe80::1]:8765/mcp"] {
            for c in ['"', '\\', '\'', '$', '`'] {
                assert!(!url.contains(c) && !token.contains(c));
            }
            let toml = network_setup_for(AgentApp::Codex, url, Some(&token), Shell::Unix)
                .unwrap()
                .text;
            assert!(!toml.contains('\\'), "{toml}");
        }
    }

    #[test]
    fn without_a_token_the_texts_carry_none() {
        for app in AgentApp::ALL {
            if let Some(setup) = network_setup_for(app, URL, None, Shell::Unix) {
                assert!(setup.text.contains(URL), "{}", setup.text);
                assert!(!setup.text.contains("Bearer"), "{}", setup.text);
                assert_ne!(setup.kind, TextKind::Toml);
            }
        }
    }

    #[test]
    fn claude_desktop_explains_instead() {
        assert_eq!(
            network(AgentApp::ClaudeDesktop, Some("t"), Shell::Unix),
            None
        );
        assert!(no_network_text(AgentApp::ClaudeDesktop).is_some());
        for app in AgentApp::ALL {
            assert_eq!(
                no_network_text(app).is_some(),
                network(app, None, Shell::Unix).is_none(),
                "{app:?}"
            );
        }
    }

    /// Every text says what to do with it, in that system's paths; every
    /// app but Other links to its own page
    #[test]
    fn help_and_links() {
        for app in AgentApp::ALL {
            for shell in [Shell::Unix, Shell::PowerShell] {
                let mut setups = vec![local_setup_with(app, UNIX_EXE, &[], shell)];
                setups.extend(network_setup_for(app, URL, Some("t"), shell));
                setups.extend(network_setup_for(app, URL, None, shell));
                for setup in setups {
                    assert!(!setup.help.is_empty(), "{app:?}");
                    assert!(setup.help.ends_with('.'), "{}", setup.help);
                    let windows_path = setup.help.contains("%USERPROFILE%");
                    let unix_path = setup.help.contains("~/");
                    if shell == Shell::PowerShell {
                        assert!(!unix_path, "{}", setup.help);
                    } else {
                        assert!(!windows_path, "{}", setup.help);
                    }
                    // JSON goes into a file that has other servers in it
                    if setup.kind == TextKind::Json {
                        assert!(!setup.help.contains("Put it"), "{}", setup.help);
                    }
                }
            }
            match app.docs_url() {
                Some(url) => assert!(url.starts_with("https://"), "{url}"),
                None => assert_eq!(app, AgentApp::Other),
            }
        }
        // The Codex TOML says to replace an earlier table: two would
        // break the whole file
        let toml = network_setup_for(AgentApp::Codex, URL, Some("t"), Shell::Unix).unwrap();
        assert!(toml.help.contains("replace it"), "{}", toml.help);
        assert_eq!(
            help(AgentApp::Cursor, TextKind::Json, Shell::PowerShell),
            r"Add the radiotrope part to %USERPROFILE%\.cursor\mcp.json (all projects) or .cursor\mcp.json (one project)."
        );
    }

    #[test]
    fn screen_readers_hear_the_kind_of_text() {
        assert_eq!(
            TextKind::Command.name(AgentApp::ClaudeCode),
            "Command for Claude Code"
        );
        assert_eq!(
            TextKind::Json.name(AgentApp::Cursor),
            "JSON for Cursor / Grok Build"
        );
        assert_eq!(TextKind::Toml.name(AgentApp::Codex), "Settings for Codex");
    }

    #[test]
    fn paths_are_quoted_for_the_shell() {
        let line = |exe: &str, shell| local_setup_with(AgentApp::ClaudeCode, exe, &[], shell).text;
        let prefix = "claude mcp add --scope user radiotrope --";
        assert_eq!(
            line("/opt/My Apps/radiotrope", Shell::Unix),
            format!("{prefix} '/opt/My Apps/radiotrope' --mcp")
        );
        // Neither $ nor a backtick is read by the shell inside single quotes
        assert_eq!(
            line("/home/a$b/`x`/radiotrope", Shell::Unix),
            format!("{prefix} '/home/a$b/`x`/radiotrope' --mcp")
        );
        // A single quote ends the quoting, comes escaped, and it goes on
        assert_eq!(
            line("/home/o'neil/radiotrope", Shell::Unix),
            format!(r"{prefix} '/home/o'\''neil/radiotrope' --mcp")
        );
        assert_eq!(
            line(r"C:\Tools&More\radiotrope.exe", Shell::PowerShell),
            format!(r"{prefix} 'C:\Tools&More\radiotrope.exe' --mcp")
        );
        assert_eq!(
            line(r"C:\Users\O'Neil\radiotrope.exe", Shell::PowerShell),
            format!(r"{prefix} 'C:\Users\O''Neil\radiotrope.exe' --mcp")
        );
        assert_eq!(
            line(r"C:\radiotrope\radiotrope.exe", Shell::PowerShell),
            format!(r"{prefix} C:\radiotrope\radiotrope.exe --mcp")
        );
        // A folder ending in a backslash inside single quotes stays as it is
        assert_eq!(
            line(r"C:\My Tools\", Shell::PowerShell),
            format!(r"{prefix} 'C:\My Tools\' --mcp")
        );
    }

    /// The commands run in a real `sh`: each app is a shell function that
    /// prints the words it got, one per line. The path has everything a
    /// shell reads as special.
    #[cfg(unix)]
    #[test]
    fn sh_hands_the_commands_their_words_whole() {
        use std::process::Command;
        let exe = "/opt/My Apps/o'neil $HOME `id` \"x\" & ; * ~/radiotrope";
        let extra = data_dir_args(Some(std::path::Path::new("/srv/Radio Test's $1")));
        let url = "http://[fe80::1]:8765/mcp";
        let token = "0123456789abcdef".repeat(4);
        let bearer = format!("Bearer {token}");
        let words = |list: &[&str]| -> Vec<String> { list.iter().map(|w| w.to_string()).collect() };
        let local_tail = [exe, "--mcp", "--data-dir=/srv/Radio Test's $1"];
        let mut cases: Vec<(String, Vec<String>)> = Vec::new();
        for (app, head) in [
            (
                AgentApp::ClaudeCode,
                &["mcp", "add", "--scope", "user", "radiotrope", "--"][..],
            ),
            (AgentApp::Codex, &["mcp", "add", "radiotrope", "--"][..]),
            (
                AgentApp::OpenCode,
                &["mcp", "add", "radiotrope", "--global", "--"][..],
            ),
            (
                AgentApp::Antigravity,
                &["mcp", "add", "radiotrope", "--"][..],
            ),
        ] {
            let mut expected = words(head);
            expected.extend(words(&local_tail));
            cases.push((
                local_setup_with(app, exe, &extra, Shell::Unix).text,
                expected,
            ));
        }
        let network = |app, token: Option<&str>| {
            network_setup_for(app, url, token, Shell::Unix)
                .unwrap()
                .text
        };
        cases.push((
            network(AgentApp::ClaudeCode, Some(&token)),
            words(&[
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "http",
                "radiotrope",
                url,
                "--header",
                &format!("Authorization: {bearer}"),
            ]),
        ));
        cases.push((
            network(AgentApp::ClaudeCode, None),
            words(&[
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "http",
                "radiotrope",
                url,
            ]),
        ));
        cases.push((
            network(AgentApp::Antigravity, Some(&token)),
            words(&[
                "mcp",
                "add",
                "--type",
                "http",
                "-H",
                &format!("Authorization: {bearer}"),
                "radiotrope",
                url,
            ]),
        ));
        cases.push((
            network(AgentApp::OpenCode, Some(&token)),
            words(&[
                "mcp",
                "add",
                "radiotrope",
                "--global",
                "--url",
                url,
                "--header",
                &format!("Authorization={bearer}"),
            ]),
        ));
        cases.push((
            network(AgentApp::Codex, None),
            words(&["mcp", "add", "radiotrope", "--url", url]),
        ));
        for (line, expected) in cases {
            let program = line.split(' ').next().unwrap();
            // Words can't hold a newline here, so one per line reads back whole
            let script = format!("{program}() {{ printf '%s\\n' \"$@\"; }}\n{line}\n");
            let out = Command::new("sh").arg("-c").arg(&script).output().unwrap();
            assert!(
                out.status.success(),
                "{line}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let got: Vec<String> = String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(got, expected, "{line}");
        }
    }

    /// Prints every text, for trying them in the real apps:
    /// `cargo test -p radiotrope-app print_setup_texts -- --ignored --nocapture`
    #[test]
    #[ignore = "prints the texts; nothing to check"]
    fn print_setup_texts() {
        let exe = this_program();
        let url = "http://127.0.0.1:8765/mcp";
        for app in AgentApp::ALL {
            println!("== {}", app.label());
            let local = local_setup(app, &exe, None);
            println!(
                "-- this computer ({:?}): {}\n{}\n",
                local.kind, local.help, local.text
            );
            for token in [Some("TOKEN"), None] {
                match network_setup(app, url, token) {
                    Some(net) => println!(
                        "-- network, token {:?} ({:?}): {}\n{}\n",
                        token, net.kind, net.help, net.text
                    ),
                    None => println!("-- network: {}\n", no_network_text(app).unwrap_or("")),
                }
            }
        }
    }

    /// The commands run in real PowerShell (Windows PowerShell 5.1 and
    /// PowerShell 7). Each app here is a `.cmd` like the npm shims the real
    /// ones are (`claude.cmd`, `agy.cmd`, `opencode.cmd`, `codex.cmd`),
    /// which hands its command line to Python: it reads it back the way a
    /// program does and prints the words it got.
    #[cfg(windows)]
    #[test]
    fn powershell_hands_the_commands_their_words_whole() {
        use std::process::Command;
        let has_python = Command::new("python").arg("--version").output();
        if !has_python.is_ok_and(|out| out.status.success()) {
            // The CI runner has it; a developer's PC may not
            assert!(std::env::var_os("CI").is_none(), "Python is not on PATH");
            eprintln!("Python is not on PATH: the PowerShell lines go untried");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rt-agents-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for program in ["claude", "agy", "opencode", "codex"] {
            std::fs::write(
                dir.join(format!("{program}.cmd")),
                "@echo off\r\npython -c \"import sys, json; sys.stdout.write(json.dumps(sys.argv[1:]))\" %*\r\n",
            )
            .unwrap();
        }
        let path = format!("{};{}", dir.display(), std::env::var("PATH").unwrap());

        let words = |line: &str| -> Vec<String> { line.split(' ').map(str::to_string).collect() };
        let exe = r"C:\Users\O'Neil\My Apps\radiotrope.exe";
        let local = |app| {
            let mut expected = vec![];
            let line = local_setup_with(app, exe, &[], Shell::PowerShell).text;
            let head = line.split(" -- ").next().unwrap();
            expected.extend(words(head).into_iter().skip(1));
            expected.extend(["--".into(), exe.into(), "--mcp".into()]);
            (line, expected)
        };
        let cases: Vec<(String, Vec<String>)> = vec![
            local(AgentApp::ClaudeCode),
            local(AgentApp::Antigravity),
            local(AgentApp::OpenCode),
            local(AgentApp::Codex),
            (
                network(AgentApp::ClaudeCode, Some("abc123"), Shell::PowerShell).unwrap(),
                [
                    "mcp",
                    "add",
                    "--scope",
                    "user",
                    "--transport",
                    "http",
                    "radiotrope",
                    URL,
                    "--header",
                    "Authorization: Bearer abc123",
                ]
                .map(String::from)
                .to_vec(),
            ),
            (
                network(AgentApp::Antigravity, Some("abc123"), Shell::PowerShell).unwrap(),
                [
                    "mcp",
                    "add",
                    "--type",
                    "http",
                    "-H",
                    "Authorization: Bearer abc123",
                    "radiotrope",
                    URL,
                ]
                .map(String::from)
                .to_vec(),
            ),
            (
                network(AgentApp::OpenCode, Some("abc123"), Shell::PowerShell).unwrap(),
                [
                    "mcp",
                    "add",
                    "radiotrope",
                    "--global",
                    "--url",
                    URL,
                    "--header",
                    "Authorization=Bearer abc123",
                ]
                .map(String::from)
                .to_vec(),
            ),
            (
                network(AgentApp::Codex, None, Shell::PowerShell).unwrap(),
                ["mcp", "add", "radiotrope", "--url", URL]
                    .map(String::from)
                    .to_vec(),
            ),
        ];
        let script = dir.join("line.ps1");
        let mut failed = Vec::new();
        for shell in ["powershell", "pwsh"] {
            for (line, expected) in &cases {
                std::fs::write(&script, line).unwrap();
                let out = Command::new(shell)
                    .args(["-NoProfile", "-NonInteractive"])
                    .args(["-ExecutionPolicy", "Bypass", "-File"])
                    .arg(&script)
                    .env("PATH", &path)
                    .output()
                    .unwrap();
                let got = String::from_utf8_lossy(&out.stdout);
                if serde_json::from_str::<Vec<String>>(&got).ok().as_ref() != Some(expected) {
                    failed.push(format!("{shell}: {line} gave {got}"));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(failed.is_empty(), "{failed:#?}");
    }
}
