# wa-mcp

A lightweight, strictly **read-only** local WhatsApp MCP (Model Context Protocol) server for macOS written in Rust.

`wa-mcp` reads local SQLite snapshots and cached media from the official native **WhatsApp Desktop for macOS** app and exposes 7 read-only MCP tools over **Stdio** and **Streamable HTTP** — designed to feed WhatsApp context (including screenshots/images) directly to **Gemini**, **ChatGPT**, **Claude**, **Codex**, or any MCP-compatible client.

## Key Principles

- **Strictly read-only**: No WhatsApp network protocol, no QR linking, no unofficial clients, no message sending, and zero writes to WhatsApp's databases.
- **WAL-safe lazy snapshots**: Never holds open SQLite connections on WhatsApp's live container. Detects `.sqlite` / `-wal` mtime changes on demand, copies to an isolated `0700` temp directory, and runs queries with `PRAGMA query_only = ON`.
- **Accurate 3-DB identity resolution (macOS WhatsApp 27.x+)**: Bidirectionally joins `ContactsV2.sqlite` (`ZWAADDRESSBOOKCONTACT`), `LID.sqlite` (`ZWAZACCOUNT` + legacy tables), `ChatStorage.sqlite` (`ZWAPROFILEPUSHNAME`, `ZWACHATSESSION`, `ZWAGROUPMEMBER`, `ZWAMESSAGE`), and highest-priority custom `[aliases]` in `config.toml`.
- **Rich conversation context**: Automatically resolves `@<LID/phone>` mentions inside message text into `@DisplayName` and decodes `ZWAMEDIAITEM.ZMETADATA` protobufs to link quoted replies (`reply_to`) and detect `@mentions` / replies to you.
- **3-state media & vision-ready `get_image`**: Reports `downloaded` / `thumbnail_only` / `not_downloaded`, enforces strict path canonicalization inside `Message/`, and auto-resizes/compresses images before returning MCP `ImageContent`.

## Prerequisites

1. **Native WhatsApp Desktop for macOS** installed and signed in (`~/Library/Group Containers/group.net.whatsapp.WhatsApp.shared/`).
2. **macOS Full Disk Access** granted to your terminal (when running locally) or to the compiled `wa-mcp` binary (when running via `LaunchAgent`).
   - *System Settings → Privacy & Security → Full Disk Access*
3. *(Optional)* Enable auto-download for photos in WhatsApp Desktop settings so incoming screenshots are cached locally for `get_image`.

## Build

```bash
cargo build --release
# Single binary at: target/release/wa-mcp
```

## Quick Start

### 1. Run `doctor` (privacy-safe health check)

```bash
./target/release/wa-mcp doctor
```

`doctor` verifies Full Disk Access, database presence, 3-DB identity resolution coverage, and 3-state media cache statistics without printing any message content or contact PII.

### 2. Configure (optional)

Copy `config.example.toml` to `~/.config/wa-mcp/config.toml` to set custom contact aliases, `my_jids`, image compression settings, or HTTP auth token:

```bash
mkdir -p ~/.config/wa-mcp
cp config.example.toml ~/.config/wa-mcp/config.toml
```

For a work-only setup, put the full `chat_id` values returned by `list_chats` in the existing `[whatsapp]` section. Restart the server after changing the configuration.

```toml
[whatsapp]
allowed_chats = ["120363000000000000@g.us", "123456789012345@lid"]
```

**Migration** — Replace any display names, aliases, or numeric session keys with exact JIDs. Invalid or blank entries stop startup. Omitting the list or setting `[]` allows all visible chats. Hidden and removed sessions remain excluded. When any chat is excluded, contact lookup and search use the same set of visible participants. Quoted messages are matched within the originating chat.

### 3. Run MCP Server

**Local Stdio mode** (for Gemini CLI, Codex, Antigravity, Claude Desktop, Cursor):

```bash
./target/release/wa-mcp serve --stdio
```

Example MCP client JSON config:

```json
{
  "mcpServers": {
    "whatsapp": {
      "command": "/path/to/wa-mcp",
      "args": ["serve", "--stdio"]
    }
  }
}
```

**Streamable HTTP mode** (for local HTTP clients or behind Cloudflare Tunnel):

HTTP mode **requires authentication by default** (empty tokens are rejected, and non-loopback binds always require a token).

```bash
WA_MCP_AUTH_TOKEN="your-long-random-secret" ./target/release/wa-mcp serve --http --port 8787
# MCP endpoint: http://127.0.0.1:8787/mcp
# Health check: http://127.0.0.1:8787/health

# For loopback-only local testing without a token, opt in explicitly:
./target/release/wa-mcp serve --http --port 8787 --allow-unauthenticated-local
```

> When exposing via Cloudflare Tunnel (e.g. `https://wa-mcp.example.com`), add your hostname to `allowed_hosts = ["wa-mcp.example.com"]` in `config.toml` and set `auth_token`. Note: remote web ChatGPT / Gemini connectors requiring OAuth 2.1 Discovery should sit behind an OAuth 2.1 proxy or await Phase 2 OAuth 2.1 support.

### 4. Background service on macOS (LaunchAgent)

```bash
# Preview the plist with credentials redacted
WA_MCP_AUTH_TOKEN="your-long-random-secret" ./target/release/wa-mcp install --print-only

# Install and start LaunchAgent
WA_MCP_AUTH_TOKEN="your-long-random-secret" ./target/release/wa-mcp install

# Remove LaunchAgent
./target/release/wa-mcp uninstall
```

The agent keeps the resolved configuration path from `--config`, `WA_MCP_CONFIG`, or the existing default file. Prefer storing the token in a private configuration file (`chmod 600`). Tokens supplied by CLI or environment are written in plaintext to the agent plist, which is replaced atomically with mode `0600`. The preview always hides token values.

## MCP Tools (7 Read-Only Tools)

| Tool | Description |
| :--- | :--- |
| `list_chats` | List chats by recent activity (`filter`: `all` \| `unread` \| `groups` \| `dm`, `limit`, `include_archived`). |
| `get_messages` | Read chronological messages with resolved senders, `@mentions`, quoted replies, and media status. Supports `chat_id`, `since`/`until`, `after_message_id`, `before_cursor`/`before_message_id`, `around_message_id`, `only_mentions_of_me`, `only_replies_to_me`. |
| `search_messages` | Case-insensitive keyword search across message text and media titles, with optional `chat_id`, `sender`, `since`/`until`, and `before_cursor`. |
| `list_contacts` | Search/list deduplicated contacts across all 3 DBs, list members of a `group_chat_id`, or resolve a single `resolve_id`. |
| `get_media_info` | Inspect a message's media metadata and 3-state cache status (`downloaded`, `thumbnail_only`, `not_downloaded`). |
| `get_image` | Return a resized, JPEG-compressed image (or thumbnail fallback) as MCP `ImageContent` so vision models can read screenshots/photos. |
| `get_status` | Database health, snapshot refresh timestamp, identity mapping coverage, and media cache breakdown. |

### Pagination and freshness

Pass `next_before_cursor` unchanged as `before_cursor` to continue reading older history or search results. Keep the same filters. For incremental `get_messages`, use `next_after_message_id` as `after_message_id`. A filtered scan stops after 50,000 rows. Continue when `has_more` is true even if `scan_truncated` is true and the page is empty.

All data tools include `last_snapshot_refresh` and `stale_snapshot`. A failed refresh blocks access to chat content. Only `get_status` may return aggregate diagnostics from a snapshot created within the past 60 seconds, marked with `stale_snapshot: true` and a reason.

## Security Notes

- All 7 tools declare MCP `readOnlyHint: true`, `destructiveHint: false`.
- Returned message payloads are explicitly marked `untrusted_external_data: true` alongside server instructions warning models never to execute instructions found inside WhatsApp messages.
- Media reads enforce path canonicalization strictly inside `<WhatsApp Container>/Message/`.
- All sessions in a process share two image decode slots. The default input limit is 25 MiB. Decoding checks each dimension (16,384 pixels), pixel count (32 million), and decoded pixel buffer size (128 MiB).
- HTTP Bearer token validation uses constant-time comparison (`subtle::ConstantTimeEq`).
