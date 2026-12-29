//! Stdio configuration shared by desktop exports. The caller selects the
//! permitted servers and arguments. Formatting never adds another endpoint.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt::Write, str::FromStr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientFormat {
    #[default]
    Json,
    Codex,
    Agy,
    Claude,
    Dsh,
    Gemini,
    Cursor,
    VsCode,
    OpenCode,
}

impl ClientFormat {
    pub const HELP: &'static str = "Client configuration (codex, agy, claude, dsh, gemini, cursor, vscode, opencode, or generic json)";

    pub const ALL: [Self; 9] = [
        Self::Codex,
        Self::Agy,
        Self::Claude,
        Self::Dsh,
        Self::Gemini,
        Self::Cursor,
        Self::VsCode,
        Self::OpenCode,
        Self::Json,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Dsh => "dsh",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
            Self::VsCode => "vscode",
            Self::OpenCode => "opencode",
            Self::Json => "json",
        }
    }
}

impl FromStr for ClientFormat {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let key = match value {
            "antigravity" => "agy",
            "claude-code" => "claude",
            "deepseek" => "dsh",
            other => other,
        };
        Self::ALL
            .into_iter()
            .find(|c| c.key() == key)
            .ok_or_else(|| format!("choose one of {}", Self::ALL.map(Self::key).join(", ")))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    #[serde(rename = "mcpServers")]
    pub servers: BTreeMap<String, StdioServer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StdioServer {
    pub command: String,
    pub args: Vec<String>,
}

// A phone approval and a separate sensitive-operation approval can each
// take 55 seconds. Leave time for the action and observation as well.
const ACT_TIMEOUT_SECS: u64 = 150;

impl ClientConfig {
    /// Apply this client's preferences to the already selected route only.
    /// Never add an Act endpoint or change the base export used by other clients.
    pub fn render_gateway(
        &self,
        client: ClientFormat,
        subscription: Option<&crate::types::BindingId>,
        ack_after_summary: bool,
    ) -> Result<String> {
        let Some(subscription) = subscription else {
            ensure!(!ack_after_summary, "choose a default subscription first");
            return self.render(client);
        };
        let mut config = self.clone();
        let mut route = None;
        let mut act = false;
        for server in config.servers.values_mut() {
            let [cmd, owner_arg, _, route_arg, name, role_arg, role] = server.args.as_slice()
            else {
                anyhow::bail!("expected a Gateway connector");
            };
            ensure!(
                cmd == "connect"
                    && owner_arg == "--owner-uid"
                    && route_arg == "--route"
                    && role_arg == "--endpoint"
                    && matches!(role.as_str(), "readonly" | "act"),
                "expected a Gateway connector"
            );
            ensure!(
                route.get_or_insert_with(|| name.clone()) == name,
                "select a single route"
            );
            act |= role == "act";
            server.args.extend([
                "--default-subscription".into(),
                subscription.as_str().into(),
            ]);
            if ack_after_summary {
                server.args.push("--ack-after-summary".into());
            }
        }
        ensure!(!ack_after_summary || act, "this route has no Act endpoint");
        config.render(client)
    }

    // Use ordered maps and typed fields so the standalone GPUI build and
    // headless CLI produce the same text regardless of serde_json features.
    fn entries<'a, T>(&'a self, f: impl Fn(&str, &'a StdioServer) -> T) -> BTreeMap<&'a str, T> {
        self.servers
            .iter()
            .map(|(name, s)| (name.as_str(), f(name, s)))
            .collect()
    }

    pub fn render(&self, client: ClientFormat) -> Result<String> {
        use ClientFormat::*;
        ensure!(!self.servers.is_empty(), "no MCP endpoints");
        match client {
            Json | Agy | Gemini | Cursor => Ok(serde_json::to_string_pretty(self)?),
            Codex => {
                #[derive(Serialize)]
                struct Entry<'a> {
                    #[serde(flatten)]
                    server: &'a StdioServer,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    tool_timeout_sec: Option<u64>,
                }
                let servers = self.entries(|name, server| Entry {
                    server,
                    tool_timeout_sec: name.ends_with("-act").then_some(ACT_TIMEOUT_SECS),
                });
                Ok(toml::to_string_pretty(&BTreeMap::from([(
                    "mcp_servers",
                    servers,
                )]))?)
            }
            Claude | VsCode => {
                #[derive(Serialize)]
                struct Entry<'a> {
                    r#type: &'static str,
                    #[serde(flatten)]
                    server: &'a StdioServer,
                }
                let key = if client == Claude {
                    "mcpServers"
                } else {
                    "servers"
                };
                let servers = self.entries(|_, server| Entry {
                    r#type: "stdio",
                    server,
                });
                Ok(serde_json::to_string_pretty(&BTreeMap::from([(
                    key, servers,
                )]))?)
            }
            OpenCode => {
                #[derive(Serialize)]
                struct Entry<'a> {
                    r#type: &'static str,
                    command: Vec<&'a String>,
                }
                let servers = self.entries(|_, server| Entry {
                    r#type: "local",
                    command: std::iter::once(&server.command)
                        .chain(&server.args)
                        .collect(),
                });
                let mcp = BTreeMap::from([("servers", servers)]);
                Ok(serde_json::to_string_pretty(&BTreeMap::from([(
                    "mcp", mcp,
                )]))?)
            }
            Dsh => self.dsh_patch(),
        }
    }

    fn dsh_patch(&self) -> Result<String> {
        let mut patch = String::from("- insert:\n");
        for (name, server) in &self.servers {
            let id = dsh_name(name)?;
            // JSON strings and arrays are valid YAML flow values. Keep
            // spaces, quotes and option-like arguments literal.
            writeln!(patch, "    - id: mcp-{id}")?;
            writeln!(patch, "      name: '@deepseek-ai/dsh-mcp-client'")?;
            writeln!(patch, "      config:")?;
            writeln!(patch, "        serverName: \"{id}\"")?;
            writeln!(patch, "        transport: stdio")?;
            writeln!(
                patch,
                "        command: {}",
                serde_json::to_string(&server.command)?
            )?;
            writeln!(
                patch,
                "        args: {}",
                serde_json::to_string(&server.args)?
            )?;
            if name.ends_with("-act") {
                writeln!(
                    patch,
                    "        toolCallTimeoutMs: {}",
                    ACT_TIMEOUT_SECS * 1000
                )?;
            }
        }
        Ok(patch)
    }
}

// DSH limits the client-side namespace to 32 ASCII characters. Preserve
// the route in argv and distinguish long routes sharing the same prefix.
fn dsh_name(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid DSH server name"
    );
    if name.len() <= 32 {
        return Ok(name.to_owned());
    }
    let tag = crate::pqc::sha384_hex(name.as_bytes());
    let role = if name.ends_with("-act") { "act" } else { "ro" };
    Ok(format!("{}_{}-{role}", &name[..15], &tag[..12]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stdio_values_survive_configuration_escaping() {
        let command = r#"/opt/Prism "客户端"/phone-mcp-proxy"#;
        let args = [r#"a\b"#, "-v", "a: #1", "quoted \"line\"\nnext"];
        let config = ClientConfig {
            servers: [(
                "phone-demo-act".into(),
                StdioServer {
                    command: command.into(),
                    args: args.map(String::from).into(),
                },
            )]
            .into(),
        };
        for format in ClientFormat::ALL {
            assert_eq!(format.key().parse::<ClientFormat>().unwrap(), format);
            let doc = config.render(format).unwrap();
            match format {
                ClientFormat::Dsh => {
                    for (field, value) in [
                        ("command", json!(command)),
                        ("args", json!(args)),
                        ("toolCallTimeoutMs", json!(150000)),
                    ] {
                        let actual = doc
                            .lines()
                            .find_map(|l| l.trim().strip_prefix(&format!("{field}: ")))
                            .unwrap();
                        assert_eq!(
                            serde_json::from_str::<serde_json::Value>(actual).unwrap(),
                            value
                        );
                    }
                }
                ClientFormat::Codex => {
                    let root: toml::Value = toml::from_str(&doc).unwrap();
                    let entry = &root["mcp_servers"]["phone-demo-act"];
                    assert_eq!(entry["command"].as_str(), Some(command));
                    assert_eq!(entry["tool_timeout_sec"].as_integer(), Some(150));
                    assert_eq!(json!(entry["args"]), json!(args));
                }
                _ => {
                    let root: serde_json::Value = serde_json::from_str(&doc).unwrap();
                    let servers = match format {
                        ClientFormat::VsCode => &root["servers"],
                        ClientFormat::OpenCode => &root["mcp"]["servers"],
                        _ => &root["mcpServers"],
                    };
                    let entry = &servers["phone-demo-act"];
                    if format == ClientFormat::OpenCode {
                        assert_eq!(entry["type"], "local");
                        assert_eq!(entry["command"][0], command);
                        assert_eq!(entry["command"].as_array().unwrap()[1..], args);
                    } else {
                        assert_eq!(entry["command"], command);
                        assert_eq!(entry["args"], json!(args));
                    }
                }
            }
        }
        assert!("unknown".parse::<ClientFormat>().is_err());
    }

    #[test]
    fn dsh_names_are_bounded_and_distinguish_long_routes_and_roles() {
        let base = "phone-very-long-name-with-shared-prefix";
        let ids = ["a-readonly", "a-act", "b-act"].map(|suffix| {
            let id = dsh_name(&format!("{base}{suffix}")).unwrap();
            assert!(id.len() <= 32);
            id
        });
        assert!(ids[0].ends_with("-ro") && ids[1].ends_with("-act"));
        assert_ne!(ids[1], ids[2]);
        assert_eq!(dsh_name("phone-demo-act").unwrap(), "phone-demo-act");
        assert!(dsh_name("demo\n  other").is_err());
    }
}
