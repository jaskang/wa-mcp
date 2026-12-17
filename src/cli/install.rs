use crate::config::{home_dir, resolve_http_auth};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::Command;

pub const LAUNCH_AGENT_LABEL: &str = "com.wa-mcp.server";

pub struct InstallOptions<'a> {
    pub config_path: Option<&'a Path>,
    pub data_dir: Option<&'a Path>,
    pub host: &'a str,
    pub port: u16,
    pub auth_token: Option<String>,
    pub embed_token: bool,
    pub allow_unauthenticated_local: bool,
    pub print_only: bool,
}

pub fn run_install(opts: &InstallOptions<'_>) -> Result<()> {
    // Validate HTTP auth policy upfront so LaunchAgent never fails to boot at login.
    let resolved_token = resolve_http_auth(
        opts.auth_token.clone(),
        None,
        opts.host,
        opts.allow_unauthenticated_local,
    )?;

    // Tokens already stored in a config file need not be duplicated.
    let env_token_for_plist = resolved_token
        .as_deref()
        .filter(|_| opts.embed_token)
        .map(|t| if opts.print_only { "[REDACTED]" } else { t });

    let binary_path =
        std::env::current_exe().context("Failed to locate current wa-mcp executable path")?;
    let home = home_dir()?;
    let logs_dir = home.join("Library/Logs");
    let plist_dir = home.join("Library/LaunchAgents");
    let plist_path = plist_dir.join(format!("{LAUNCH_AGENT_LABEL}.plist"));

    let plist = render_plist(
        &binary_path,
        opts.config_path,
        opts.data_dir,
        opts.host,
        opts.port,
        env_token_for_plist,
        resolved_token.is_none(),
        &logs_dir,
    );

    if opts.print_only {
        println!("{plist}");
        return Ok(());
    }

    std::fs::create_dir_all(&plist_dir)
        .with_context(|| format!("Failed to create {}", plist_dir.display()))?;
    std::fs::create_dir_all(&logs_dir)
        .with_context(|| format!("Failed to create {}", logs_dir.display()))?;
    write_private_plist(&plist_path, &plist)?;

    // Unload existing instance if already loaded, then load
    let _ = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist_path)
        .status();

    let status = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist_path)
        .status()
        .context("Failed to execute launchctl load")?;

    if !status.success() {
        bail!(
            "launchctl load failed with exit code {:?} for {}. Inspect the plist or run:\n  launchctl load -w {}",
            status.code(),
            plist_path.display(),
            plist_path.display()
        );
    }

    println!("Installed macOS LaunchAgent: {}", plist_path.display());
    println!("Binary   : {}", binary_path.display());
    println!("Endpoint : http://{}:{}/mcp", opts.host, opts.port);
    println!("Logs     : {}/wa-mcp.log", logs_dir.display());
    println!(
        "\nIMPORTANT: Grant macOS Full Disk Access to '{}' in System Settings -> Privacy & Security -> Full Disk Access so the background service can read WhatsApp's local container.",
        binary_path.display()
    );

    Ok(())
}

fn write_private_plist(path: &Path, plist: &str) -> Result<()> {
    // Create in the destination directory so persist() can atomically replace the old file.
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing plist directory")?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(plist.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("Failed to replace {}", path.display()))?;
    Ok(())
}

pub fn run_uninstall() -> Result<()> {
    let home = home_dir()?;
    let plist_path = home
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"));

    if !plist_path.exists() {
        println!("LaunchAgent plist not found at {}", plist_path.display());
        return Ok(());
    }

    let _ = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist_path)
        .status();
    std::fs::remove_file(&plist_path)
        .with_context(|| format!("Failed to remove {}", plist_path.display()))?;
    println!("Uninstalled LaunchAgent: {}", plist_path.display());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn render_plist(
    binary_path: &Path,
    config_path: Option<&Path>,
    data_dir: Option<&Path>,
    host: &str,
    port: u16,
    env_auth_token: Option<&str>,
    allow_unauthenticated_local: bool,
    logs_dir: &Path,
) -> String {
    let mut args = vec![xml_escape(&binary_path.display().to_string())];
    if let Some(cfg) = config_path {
        args.push("--config".to_string());
        args.push(xml_escape(&cfg.display().to_string()));
    }
    if let Some(dir) = data_dir {
        args.push("--data-dir".to_string());
        args.push(xml_escape(&dir.display().to_string()));
    }
    args.push("serve".to_string());
    args.push("--http".to_string());
    args.push("--host".to_string());
    args.push(xml_escape(host));
    args.push("--port".to_string());
    args.push(port.to_string());
    if allow_unauthenticated_local {
        args.push("--allow-unauthenticated-local".to_string());
    }

    let args_xml = args
        .into_iter()
        .map(|a| format!("        <string>{a}</string>"))
        .collect::<Vec<_>>()
        .join("\n");

    let env_xml = if let Some(token) = env_auth_token {
        format!(
            "    <key>EnvironmentVariables</key>\n    <dict>\n        <key>WA_MCP_AUTH_TOKEN</key>\n        <string>{}</string>\n    </dict>\n",
            xml_escape(token)
        )
    } else {
        String::new()
    };

    let out_log = xml_escape(&logs_dir.join("wa-mcp.log").display().to_string());
    let err_log = xml_escape(&logs_dir.join("wa-mcp.err.log").display().to_string());

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}
    </array>
{env_xml}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{out_log}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(all(test, unix))]
#[test]
fn replaces_plist_privately_without_modifying_old_inode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("agent.plist");
    let old = dir.path().join("old");
    std::fs::write(&dest, "old").unwrap();
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::hard_link(&dest, &old).unwrap();
    write_private_plist(&dest, "private").unwrap();
    assert_eq!(std::fs::read_to_string(old).unwrap(), "old");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "private");
    assert_eq!(
        std::fs::metadata(dest).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
