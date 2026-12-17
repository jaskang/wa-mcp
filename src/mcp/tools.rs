use rmcp::schemars;
use serde::Deserialize;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListChatsArgs {
    /// Filter chats: "all" (default), "unread", "groups", or "dm".
    #[schemars(description = "Filter chats: 'all' (default), 'unread', 'groups', or 'dm'")]
    pub filter: Option<String>,
    /// Maximum number of chats to return (1-100, default 30).
    #[schemars(description = "Maximum number of chats to return (1-100, default 30)")]
    pub limit: Option<usize>,
    /// Include archived chats (default false).
    #[schemars(description = "Whether to include archived chats (default false)")]
    pub include_archived: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetMessagesArgs {
    /// Target chat ID (JID from list_chats, numeric session_pk, or unique chat name). Omit to query across all chats.
    #[schemars(
        description = "Target chat_id (exact JID from list_chats, session_pk, or unique chat name). Omit to query across all chats."
    )]
    pub chat_id: Option<String>,
    /// Only messages at or after this UTC timestamp (RFC3339 e.g. '2026-12-17T00:00:00Z' or 'YYYY-MM-DD').
    #[schemars(
        description = "Return messages at or after this UTC timestamp (RFC3339 or YYYY-MM-DD)"
    )]
    pub since: Option<String>,
    /// Only messages at or before this UTC timestamp (RFC3339 or 'YYYY-MM-DD').
    #[schemars(
        description = "Return messages at or before this UTC timestamp (RFC3339 or YYYY-MM-DD)"
    )]
    pub until: Option<String>,
    /// Incremental sync cursor: return messages with message_id > after_message_id ordered by message_id ASC.
    #[schemars(
        description = "Incremental sync cursor: return messages with message_id > after_message_id (use next_after_message_id from prior response)"
    )]
    pub after_message_id: Option<i64>,
    /// Backward history pagination cursor: pass next_before_cursor from prior response.
    #[schemars(
        description = "Backward history cursor ('<timestamp>:<message_id>') from next_before_cursor in prior response"
    )]
    pub before_cursor: Option<String>,
    /// Backward history pagination by message_id (alternative to before_cursor).
    #[schemars(
        description = "Backward history pagination: return messages older than this message_id"
    )]
    pub before_message_id: Option<i64>,
    /// Context mode: fetch messages surrounding this specific message_id in its chat (if chat_id is also set, validates membership).
    #[schemars(
        description = "Fetch surrounding context messages before and after this message_id in its chat (if chat_id is set, verifies membership)"
    )]
    pub around_message_id: Option<i64>,
    /// Only return messages that @mention the local user.
    #[schemars(description = "If true, only return messages that @mention the local user")]
    pub only_mentions_of_me: Option<bool>,
    /// Only return messages that directly quote/reply to a message sent by the local user.
    #[schemars(
        description = "If true, only return messages that quote/reply to a message sent by the local user"
    )]
    pub only_replies_to_me: Option<bool>,
    /// Include WhatsApp system/group-event messages (default false).
    #[schemars(description = "Include WhatsApp system/group-event messages (default false)")]
    pub include_system: Option<bool>,
    /// Maximum number of messages to return (1-100, default 30).
    #[schemars(description = "Maximum number of messages to return (1-100, default 30)")]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchMessagesArgs {
    /// Substring search query (case-insensitive) matched against message text and media titles.
    #[schemars(description = "Case-insensitive search keyword or phrase")]
    pub query: String,
    /// Optional chat_id to restrict search to a single chat.
    #[schemars(description = "Optional chat_id to restrict search to a single conversation")]
    pub chat_id: Option<String>,
    /// Optional sender name, JID, or 'me' to filter matching messages.
    #[schemars(description = "Optional sender display name, JID, or 'me' to filter results")]
    pub sender: Option<String>,
    /// Optional start timestamp (RFC3339 or YYYY-MM-DD).
    #[schemars(description = "Optional start UTC timestamp (RFC3339 or YYYY-MM-DD)")]
    pub since: Option<String>,
    /// Optional end timestamp (RFC3339 or YYYY-MM-DD).
    #[schemars(description = "Optional end UTC timestamp (RFC3339 or YYYY-MM-DD)")]
    pub until: Option<String>,
    /// Use next_before_cursor from the previous page with the same search filters.
    #[schemars(
        description = "Continue an older search page using next_before_cursor, even after scan_truncated"
    )]
    pub before_cursor: Option<String>,
    /// Maximum number of matching messages (1-100, default 25).
    #[schemars(description = "Maximum number of results to return (1-100, default 25)")]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListContactsArgs {
    /// Optional substring to search contacts/members by display name, JID, LID, or phone number.
    #[schemars(description = "Optional substring query for name, JID, LID, or phone number")]
    pub query: Option<String>,
    /// If set, list members of this specific group chat instead of global contacts.
    #[schemars(description = "Optional group chat_id to list members of that specific group")]
    pub group_chat_id: Option<String>,
    /// If set, directly resolve a single JID / LID / phone number into full identity details.
    #[schemars(
        description = "Optional single JID, LID, or phone number to resolve directly into canonical identity details"
    )]
    pub resolve_id: Option<String>,
    /// Maximum number of contacts to return (1-200, default 50).
    #[schemars(description = "Maximum number of contacts to return (1-200, default 50)")]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetMediaInfoArgs {
    /// The numeric `message_id` returned by `get_messages` or `search_messages`.
    #[schemars(description = "Numeric message_id from get_messages or search_messages")]
    pub message_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetImageArgs {
    /// The numeric `message_id` of an image/sticker/visual message.
    #[schemars(description = "Numeric message_id of an image/sticker/visual message")]
    pub message_id: i64,
    /// If the full-resolution image is not cached locally, fall back to its cached thumbnail (default true).
    #[schemars(
        description = "Fall back to cached thumbnail if the full image is not downloaded locally yet (default true)"
    )]
    pub allow_thumbnail_fallback: Option<bool>,
    /// Optional maximum width/height in pixels (160-2048, default from server config 1280).
    #[schemars(
        description = "Optional maximum width or height in pixels (160-2048, default 1280)"
    )]
    pub max_dimension: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetStatusArgs {}
