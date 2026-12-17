use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_WHATSAPP_REL_DIR: &str =
    "Library/Group Containers/group.net.whatsapp.WhatsApp.shared";
pub const DEFAULT_CONFIG_REL_PATH: &str = ".config/wa-mcp/config.toml";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub whatsapp: WhatsappConfig,
    pub server: ServerConfig,
    pub media: MediaConfig,
    /// Custom contact / chat aliases (highest resolution priority).
    /// Keys can be full JIDs (`...@lid`, `...@s.whatsapp.net`, `...@g.us`) or bare phone/LID digits.
    pub aliases: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WhatsappConfig {
    /// Path to macOS WhatsApp App Group container.
    pub data_dir: Option<String>,
    /// Optional explicit JIDs / LIDs / phone digits belonging to the local user.
    pub my_jids: Vec<String>,
    /// Optional allowlist of exact WhatsApp chat JIDs that AI clients are allowed to read.
    /// When non-empty, all other chats, their messages, media, and quotes are hidden across all tools.
    pub allowed_chats: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub auth_token: Option<String>,
    /// Explicit opt-in to run HTTP mode without Bearer authentication on loopback hosts only.
    pub allow_unauthenticated_local: bool,
    /// Extra allowed `Host` header values (e.g. your Cloudflare Tunnel hostname).
    /// Loopback hosts (`127.0.0.1`, `localhost`, `[::1]`) are always allowed.
    pub allowed_hosts: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8787,
            auth_token: None,
            allow_unauthenticated_local: false,
            allowed_hosts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub max_image_dimension: u32,
    pub jpeg_quality: u8,
    pub max_image_bytes: usize,
    pub max_raw_image_bytes: usize,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            max_image_dimension: 1280,
            jpeg_quality: 82,
            max_image_bytes: 1_572_864,      // 1.5 MiB encoded cap
            max_raw_image_bytes: 26_214_400, // 25 MiB raw input file cap
        }
    }
}

/// Never interpret a name, alias, session PK or an empty string as an access grant.
pub(crate) fn validated_chat_ids(entries: &[String]) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    for (i, raw) in entries.iter().enumerate() {
        let jid = raw.trim().to_ascii_lowercase();
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
        let valid = match jid.split_once('@') {
            Some((id, "lid" | "s.whatsapp.net")) => digits(id),
            Some((id, "g.us")) => {
                digits(id)
                    || id
                        .split_once('-')
                        .is_some_and(|(a, b)| digits(a) && digits(b))
            }
            _ => false,
        };
        if !valid {
            bail!(
                "whatsapp.allowed_chats[{}] must be an exact chat JID from list_chats (not a display name or session number)",
                i
            );
        }
        ids.insert(jid);
    }
    Ok(ids)
}

impl AppConfig {
    pub fn load(explicit_path: Option<&Path>) -> Result<Self> {
        Ok(Self::load_with_path(explicit_path)?.0)
    }

    /// Keep the path alongside the loaded settings so launchd can use the same file.
    pub fn load_with_path(explicit_path: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let path = if let Some(path) = explicit_path {
            Some(expand_tilde(path))
        } else if let Some(env_path) = std::env::var_os("WA_MCP_CONFIG") {
            let trimmed = env_path
                .to_str()
                .context("WA_MCP_CONFIG must be UTF-8")?
                .trim();
            if trimmed.is_empty() {
                bail!("WA_MCP_CONFIG is set but empty; unset it or provide a valid file path");
            }
            Some(expand_tilde(Path::new(trimmed)))
        } else {
            let default = home_dir()?.join(DEFAULT_CONFIG_REL_PATH);
            default.try_exists()?.then_some(default)
        };
        let path = path.map(std::path::absolute).transpose()?;
        let mut cfg = if let Some(file) = &path {
            let raw = std::fs::read_to_string(file)
                .with_context(|| format!("Failed to read config file: {}", file.display()))?;
            toml::from_str::<AppConfig>(&raw)
                .with_context(|| format!("Failed to parse TOML config: {}", file.display()))?
        } else {
            Self::default()
        };
        validated_chat_ids(&cfg.whatsapp.allowed_chats)?;

        // Validate auth_token from config file if present (never silently allow empty token)
        if let Some(ref raw_token) = cfg.server.auth_token {
            let trimmed = raw_token.trim();
            if trimmed.is_empty() {
                bail!(
                    "server.auth_token in config file is empty; remove the key or set a non-empty secret"
                );
            }
            cfg.server.auth_token = Some(trimmed.to_string());
        }

        // Environment variable overrides (single source of truth)
        if let Ok(data_dir) = std::env::var("WA_MCP_DATA_DIR") {
            let trimmed = data_dir.trim();
            if trimmed.is_empty() {
                bail!("WA_MCP_DATA_DIR is set but empty; unset it or provide a valid directory");
            }
            cfg.whatsapp.data_dir = Some(trimmed.to_string());
        }

        if let Ok(token) = std::env::var("WA_MCP_AUTH_TOKEN") {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                bail!(
                    "WA_MCP_AUTH_TOKEN is set but empty; refusing to disable authentication. Unset it or provide a non-empty token."
                );
            }
            cfg.server.auth_token = Some(trimmed.to_string());
        }

        // Clamp sensible media bounds
        cfg.media.max_image_dimension = cfg.media.max_image_dimension.clamp(128, 4096);
        cfg.media.jpeg_quality = cfg.media.jpeg_quality.clamp(35, 98);
        cfg.media.max_image_bytes = cfg.media.max_image_bytes.clamp(16 * 1024, 10 * 1024 * 1024);
        cfg.media.max_raw_image_bytes = cfg
            .media
            .max_raw_image_bytes
            .clamp(256 * 1024, 100 * 1024 * 1024);

        Ok((cfg, path))
    }

    pub fn whatsapp_data_dir(&self) -> Result<PathBuf> {
        if let Some(ref custom) = self.whatsapp.data_dir {
            Ok(expand_tilde(Path::new(custom)))
        } else {
            Ok(home_dir()?.join(DEFAULT_WHATSAPP_REL_DIR))
        }
    }
}

/// Resolve and enforce HTTP authentication policy.
///
/// Rules:
/// - Explicit empty CLI or config token -> error.
/// - Non-loopback bind without a valid token -> error (always).
/// - Loopback bind without a valid token -> error unless `allow_unauthenticated_local` is true.
pub fn resolve_http_auth(
    cli_token: Option<String>,
    config_token: Option<String>,
    host: &str,
    allow_unauthenticated_local: bool,
) -> Result<Option<String>> {
    let token = match cli_token {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("--auth-token cannot be empty");
            }
            Some(trimmed.to_string())
        }
        None => match config_token {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("server.auth_token cannot be empty");
                }
                Some(trimmed.to_string())
            }
            None => None,
        },
    };

    if token.is_some() {
        return Ok(token);
    }

    if !is_loopback_host(host) {
        bail!(
            "Refusing to start HTTP server on non-loopback host '{host}' without authentication. Configure server.auth_token, WA_MCP_AUTH_TOKEN, or --auth-token."
        );
    }

    if allow_unauthenticated_local {
        Ok(None)
    } else {
        bail!(
            "HTTP mode requires authentication by default. Set server.auth_token in config.toml, pass --auth-token / WA_MCP_AUTH_TOKEN, or pass --allow-unauthenticated-local for loopback-only local testing."
        );
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "::1" | "[::1]" | "localhost"
    )
}

pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME environment variable is not set")
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        if let Ok(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = s.strip_prefix("~/")
        && let Ok(home) = home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_http_auth_enforces_security_defaults() {
        // Default without token fails even on loopback
        assert!(resolve_http_auth(None, None, "127.0.0.1", false).is_err());

        // Explicit opt-in allowed on loopback
        assert_eq!(
            resolve_http_auth(None, None, "127.0.0.1", true).unwrap(),
            None
        );

        // Explicit opt-in STILL rejected on non-loopback
        assert!(resolve_http_auth(None, None, "0.0.0.0", true).is_err());

        // Empty CLI token NEVER disables a valid config token
        assert!(
            resolve_http_auth(Some("".into()), Some("valid".into()), "127.0.0.1", true).is_err()
        );
        assert!(
            resolve_http_auth(Some("   ".into()), Some("valid".into()), "127.0.0.1", false)
                .is_err()
        );

        // Valid token works on any host
        assert_eq!(
            resolve_http_auth(None, Some("secret".into()), "0.0.0.0", false).unwrap(),
            Some("secret".to_string())
        );
    }
}
