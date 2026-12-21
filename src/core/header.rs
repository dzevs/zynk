//! Carried awareness header and pure sidecar fields. No receipt producer.
use crate::core::endpoint::valid_route_name;
#[cfg(test)]
use crate::core::header_config::HeaderOptions;
use crate::core::header_config::{
    HeaderConfig, HeaderField, HeaderStyle, DEFAULT_HEADER_MAX_WIDTH, MIN_HEADER_MAX_WIDTH,
};
use crate::core::message::Party;
use crate::store::persistence::PersistedSend;
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
mod redesign_tests;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HeaderLabels<'a> {
    pub remote_address: Option<&'a str>,
    pub hosts: Option<(&'a str, &'a str)>,
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
}

#[cfg(test)]
pub fn render_message_header(
    from: &Party,
    to: &Party,
    record: &PersistedSend,
    message_type: Option<&str>,
    config: &HeaderConfig,
    home: Option<&str>,
) -> String {
    render_message_header_with_labels(
        from,
        to,
        record,
        message_type,
        config,
        home,
        HeaderLabels::default(),
    )
}

pub(crate) fn render_message_header_with_labels(
    from: &Party,
    to: &Party,
    record: &PersistedSend,
    message_type: Option<&str>,
    config: &HeaderConfig,
    home: Option<&str>,
    labels: HeaderLabels<'_>,
) -> String {
    let header = HeaderText::new(from, to, record, message_type, config, home, labels);
    match config.style {
        HeaderStyle::Compact => header.compact(),
        HeaderStyle::Full => header.full(DEFAULT_HEADER_MAX_WIDTH),
    }
}

struct HeaderText<'a> {
    config: &'a HeaderConfig,
    record: &'a PersistedSend,
    sender: String,
    target: Option<String>,
    from_cwd: Option<String>,
    to_cwd: Option<String>,
    kind: Option<String>,
    hosts: Option<(String, String)>,
    reply_address: String,
    remote: Option<RemoteWrap>,
}

struct RemoteWrap {
    heading: String,
    continuation: String,
}

const HEADER_VALUE_BYTES: usize = 1024;
const HEADER_ELLIPSIS: char = '…';
const INLINE_CWD: &str = "  cwd: ";
const HEADER_NOTE: &str = "header is for agent awareness; not receipt proof";

impl<'a> HeaderText<'a> {
    fn new(
        from: &Party,
        to: &Party,
        record: &'a PersistedSend,
        message_type: Option<&str>,
        config: &'a HeaderConfig,
        home: Option<&str>,
        labels: HeaderLabels<'_>,
    ) -> Self {
        let agent = from
            .agent
            .as_deref()
            .filter(|v| !v.is_empty())
            .unwrap_or("non-agent");
        let remote_address = from
            .host
            .as_deref()
            .zip(from.endpoint.as_deref())
            .filter(|(host, _)| {
                from.backend.as_deref() == Some("rex") && Some(*host) != to.host.as_deref()
            })
            .map(|(host, block)| {
                labels.remote_address.map(Cow::Borrowed).unwrap_or_else(|| {
                    Cow::Owned(crate::core::presentation::canonical(host, block))
                })
            });
        let reply_address = if let Some(address) = &remote_address {
            escape_metadata(address)
        } else if config.fields.contains(&HeaderField::Reply) {
            escape_metadata(reply_pane(from))
        } else {
            String::new()
        };
        let (sender, remote) = if remote_address.is_some() {
            let (heading, suffix) = addressed_party(agent, labels.from, &reply_address);
            (
                format!("{heading}{suffix}"),
                Some(RemoteWrap {
                    heading: format!("from:  {heading}"),
                    continuation: format!(" {suffix}"),
                }),
            )
        } else {
            (
                party_display(agent, from, to.host.as_deref(), labels.from),
                None,
            )
        };
        let target = config.fields.contains(&HeaderField::To).then(|| {
            party_display(
                or_dash(to.agent.as_deref()),
                to,
                to.host.as_deref(),
                labels.to,
            )
        });
        let hosts = from
            .host
            .as_deref()
            .zip(to.host.as_deref())
            .filter(|(source, destination)| source != destination)
            .map(|pair| {
                let (source, destination) = labels.hosts.unwrap_or(pair);
                (
                    escape_header_middle(source),
                    escape_header_middle(destination),
                )
            });
        let show_cwd = config.fields.contains(&HeaderField::Cwd);
        Self {
            config,
            record,
            sender,
            target,
            from_cwd: show_cwd
                .then(|| cwd_display(from.cwd.as_deref(), home))
                .flatten(),
            to_cwd: show_cwd
                .then(|| cwd_display(to.cwd.as_deref(), home))
                .flatten(),
            kind: message_type
                .filter(|kind| !matches!(*kind, "" | "-"))
                .map(|kind| escape_header_head([kind], HEADER_VALUE_BYTES)),
            hosts,
            reply_address,
            remote,
        }
    }

    fn compact(&self) -> String {
        let mut head = HEADER_TITLE.to_owned();
        if let Some(kind) = &self.kind {
            head.push_str(" · ");
            head.push_str(kind);
        }
        let parties = match &self.target {
            Some(target) => format!("{} → {target}", self.sender),
            None => self.sender.clone(),
        };
        let mut meta = Vec::new();
        if let Some((source, destination)) = &self.hosts {
            meta.push(format!("{source} → {destination}"));
        }
        let separator = if self.hosts.is_some() {
            " │ "
        } else {
            " · "
        };
        for field in &self.config.fields {
            let segment = match field {
                HeaderField::Cwd => self.compact_cwd(),
                HeaderField::Conversation => Some(format!("conv: {}", self.conversation())),
                HeaderField::Trace => self.trace(),
                HeaderField::Reply => Some(self.reply_command()),
                HeaderField::Note => Some(format!("note: {HEADER_NOTE}")),
                HeaderField::To | HeaderField::Type | HeaderField::Id => None,
            };
            meta.extend(segment);
        }
        meta.push(format!(
            "id: {}",
            escape_header_head([&self.record.message_id], HEADER_VALUE_BYTES)
        ));
        format!("── {head} │ {parties}{separator}{}", meta.join(" · "))
    }

    fn compact_cwd(&self) -> Option<String> {
        let source = self.from_cwd.as_deref();
        let destination = self.to_cwd.as_deref();
        if self.target.is_none() {
            return source.map(|path| format!("cwd: {path}"));
        }
        if source.is_none() && destination.is_none() {
            return None;
        }
        Some(format!(
            "cwd: {} → {}",
            or_dash(source),
            or_dash(destination)
        ))
    }

    fn full(&self, max_width: usize) -> String {
        let max_width = max_width.max(MIN_HEADER_MAX_WIDTH);
        let budget = max_width - 4;
        let mut cap = max_width;
        let mut fields = Vec::new();
        let mut from = format!("from:  {}", self.sender);
        if let Some(remote) = self
            .remote
            .as_ref()
            .filter(|_| display_width(&from) > budget)
        {
            fields.push(Field::middle(remote.heading.clone()));
            from = remote.continuation.clone();
            cap = cap.max(display_width(&from) + 4);
        }
        // Keep the address copyable even when the sender's cwd needs its own row.
        match &self.from_cwd {
            Some(path)
                if self.remote.is_some()
                    && display_width(&from) + INLINE_CWD.len() + display_width(path) > budget =>
            {
                fields.push(Field::plain(from));
                fields.push(Field::cwd("cwd:   from ".into(), path.clone()));
            }
            path => fields.push(Field::party(from, path.as_deref())),
        }

        for field in &self.config.fields {
            match field {
                HeaderField::To => {
                    if let Some(target) = &self.target {
                        fields.push(Field::party(
                            format!("to:    {target}"),
                            self.to_cwd.as_deref(),
                        ));
                    }
                }
                HeaderField::Cwd if self.target.is_none() => {
                    if let Some(path) = &self.to_cwd {
                        fields.push(Field::cwd("cwd:   to ".into(), path.clone()));
                    }
                }
                HeaderField::Id => fields.push(Field::tail(format!(
                    "id:    {}",
                    escape_header_head([&self.record.message_id], HEADER_VALUE_BYTES)
                ))),
                HeaderField::Conversation => {
                    fields.push(Field::tail(format!("conv:  {}", self.conversation())));
                }
                HeaderField::Trace => fields.extend(self.trace().map(Field::tail)),
                HeaderField::Reply => {
                    let command = self.reply_command();
                    let row = if self.remote.is_some() && display_width(&command) > budget {
                        let row = format!("reply: {}", self.reply_address);
                        cap = cap.max(display_width(&row) + 4);
                        row
                    } else {
                        command
                    };
                    fields.push(Field::plain(row));
                }
                HeaderField::Note => fields.push(Field::plain(format!("note:  {HEADER_NOTE}"))),
                HeaderField::Cwd | HeaderField::Type => {}
            }
        }
        render_box(&self.full_title(cap - 6), &fields, cap)
    }

    fn full_title(&self, limit: usize) -> String {
        let kind = self
            .kind
            .as_deref()
            .filter(|_| self.config.fields.contains(&HeaderField::Type));
        let mut title = HEADER_TITLE.to_owned();
        let hop = self.hosts.as_ref().map(|(source, destination)| {
            // Reserve the host separator and arrow, and one type column when selected.
            let fixed = display_width(HEADER_TITLE) + 6 + 4 * usize::from(kind.is_some());
            let room = limit.saturating_sub(fixed);
            let source_width = display_width(source);
            let source_share = source_width.min(room.div_ceil(2));
            let destination_share = display_width(destination).min(room - source_share);
            let source_share = source_width.min(room - destination_share);
            format!(
                "{} → {}",
                truncate_middle(source, source_share),
                truncate_middle(destination, destination_share)
            )
        });
        if let Some(kind) = kind {
            let hop_width = hop.as_ref().map_or(0, |hop| 3 + display_width(hop));
            let room = limit.saturating_sub(display_width(HEADER_TITLE) + 3 + hop_width);
            title.push_str(" · ");
            title.push_str(&truncate_tail(kind, room));
        }
        if let Some(hop) = hop {
            title.push_str(" · ");
            title.push_str(&hop);
        }
        if display_width(&title) > limit {
            truncate_tail(&title, limit)
        } else {
            title
        }
    }

    fn conversation(&self) -> String {
        let sequence = format!("#{}", self.record.conversation_seq);
        let id = escape_header_head(
            [&self.record.conversation_id],
            HEADER_VALUE_BYTES - sequence.len(),
        );
        format!("{id}{sequence}")
    }

    fn trace(&self) -> Option<String> {
        self.record
            .trace_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| format!("trace: {}", escape_header_head([id], HEADER_VALUE_BYTES)))
    }

    fn reply_command(&self) -> String {
        format!(
            "reply: zynk reply {} -- \"<your response>\"",
            self.reply_address
        )
    }
}

fn short_block_id(endpoint: &str) -> Option<String> {
    let rest = endpoint.strip_prefix("block:")?;
    if !rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let hex: Vec<u8> = rest
        .bytes()
        .filter(u8::is_ascii_hexdigit)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    if hex.len() < 6 {
        return None;
    }
    String::from_utf8(hex[hex.len() - 6..].to_vec()).ok()
}

pub(crate) fn display_label(label: Option<&str>) -> Option<&str> {
    label
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "shell")
}

pub(crate) fn format_local_party(agent: &str, id: &str, label: Option<&str>) -> String {
    match display_label(label) {
        Some(label) => format!("{agent} {label} ({id})"),
        None => format!("{agent} {id}"),
    }
}

// Reserve the selector and its punctuation inside the party's display budget.
fn addressed_party(agent: &str, label: Option<&str>, address: &str) -> (String, String) {
    let label = display_label(label);
    let suffix = if label.is_some() {
        format!(" ({address})")
    } else {
        format!(" {address}")
    };
    let budget = HEADER_VALUE_BYTES.saturating_sub(suffix.len());
    let heading = match label {
        Some(label) => escape_header_head([agent, " ", label], budget),
        None => escape_header_head([agent], budget),
    };
    (heading, suffix)
}

fn party_display(
    agent: &str,
    party: &Party,
    local_host: Option<&str>,
    pane_label: Option<&str>,
) -> String {
    if party.backend.as_deref() == Some("rex") {
        if let (Some(host), Some(endpoint)) = (party.host.as_deref(), party.endpoint.as_deref()) {
            if Some(host) == local_host {
                if let Some(short) = short_block_id(endpoint) {
                    let (heading, suffix) = addressed_party(agent, pane_label, &short);
                    return format!("{heading}{suffix}");
                }
                return match display_label(pane_label) {
                    Some(label) => escape_header_head(
                        [agent, " ", label, " (", endpoint, ")"],
                        HEADER_VALUE_BYTES,
                    ),
                    None => escape_header_head([agent, " ", endpoint], HEADER_VALUE_BYTES),
                };
            }
        }
    }
    escape_header_head(
        [agent, " ", or_dash(party.pane.as_deref())],
        HEADER_VALUE_BYTES,
    )
}

pub(crate) fn uncontested_reply_name<'a>(
    name: &'a str,
    block: &str,
    is_free: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    is_free(&named_reply_address(name, block)).then_some(name)
}

fn named_reply_address(name: &str, block: &str) -> String {
    format!("{name}::{block}")
}

pub(crate) fn remote_reply_address(host: &str, block: &str, name: Option<&str>) -> String {
    name.and_then(|name| checked_named_reply_address(name, block))
        .unwrap_or_else(|| format!("{host}/rex/{block}"))
}

pub(crate) fn checked_named_reply_address(name: &str, selector: &str) -> Option<String> {
    if !valid_route_name(name) || name.eq_ignore_ascii_case("peer") {
        return None;
    }
    let address = named_reply_address(name, selector);
    fits_header_field(&format!("reply: {address}")).then_some(address)
}

fn fits_header_field(text: &str) -> bool {
    display_width(&escape_metadata(text)) <= DEFAULT_HEADER_MAX_WIDTH - 4
}

fn needs_metadata_escape(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn push_escaped(out: &mut String, ch: char) {
    if needs_metadata_escape(ch) {
        out.extend(ch.escape_default());
    } else {
        out.push(ch);
    }
}

pub(crate) fn escape_metadata(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        push_escaped(&mut out, ch);
    }
    out
}

// Keep each escaped source character whole. Only the bounded head is
// visited, even when the input is much longer.
fn escape_header_head<const N: usize>(parts: [&str; N], budget: usize) -> String {
    let capacity = parts
        .iter()
        .map(|part| part.len())
        .sum::<usize>()
        .min(budget);
    let mut out = String::with_capacity(capacity);
    let marker_budget = budget.saturating_sub(HEADER_ELLIPSIS.len_utf8());
    let mut marker_at = 0;
    for ch in parts.into_iter().flat_map(str::chars) {
        push_escaped(&mut out, ch);
        if out.len() > budget {
            out.truncate(marker_at);
            if budget >= HEADER_ELLIPSIS.len_utf8() {
                out.push(HEADER_ELLIPSIS);
            }
            return out;
        }
        if out.len() <= marker_budget {
            marker_at = out.len();
        }
    }
    out
}

fn escaped_edge_bytes(chars: impl Iterator<Item = char>, mut remaining: usize) -> usize {
    let mut source_bytes = 0;
    for ch in chars {
        let width = if needs_metadata_escape(ch) {
            ch.escape_default().count()
        } else {
            ch.len_utf8()
        };
        if width > remaining {
            break;
        }
        remaining -= width;
        source_bytes += ch.len_utf8();
    }
    source_bytes
}

fn escape_header_middle(text: &str) -> String {
    if text.len() <= HEADER_VALUE_BYTES {
        let escaped = escape_metadata(text);
        if escaped.len() <= HEADER_VALUE_BYTES {
            return escaped;
        }
    }

    // Measure the escaped byte budget, then cut the source at complete
    // characters so a generated escape can never straddle the marker.
    let budget = HEADER_VALUE_BYTES - HEADER_ELLIPSIS.len_utf8();
    let left = escaped_edge_bytes(text.chars(), budget.div_ceil(2));
    let right = escaped_edge_bytes(text.chars().rev(), budget / 2);
    format!(
        "{}{HEADER_ELLIPSIS}{}",
        escape_metadata(&text[..left]),
        escape_metadata(&text[text.len() - right..]),
    )
}

/// Protocol-ID schema version (the `v` field) carried in the persisted `protocol_json`.
pub const PROTOCOL_VERSION: i64 = 1;

/// The protocol-ID fields persisted in the `protocol_json` DB column so the persisted IDs
/// never drift. `type` (message type) is omitted when `None`. The wire is the header
/// (NOT these JSON fields), but persistence still records the structured IDs here.
pub fn protocol_id_fields(
    message_id: &str,
    conversation_id: &str,
    conversation_seq: i64,
    runtime_session_id: &str,
    socket_namespace: &str,
    body_hash: &str,
    message_type: Option<&str>,
) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "v": PROTOCOL_VERSION,
        "message_id": message_id,
        "conversation_id": conversation_id,
        "conversation_seq": conversation_seq,
        "runtime_session_id": runtime_session_id,
        "socket_namespace": socket_namespace,
        "body_hash": body_hash,
    });
    if let (Some(t), Some(map)) = (message_type, obj.as_object_mut()) {
        map.insert("type".to_string(), serde_json::Value::String(t.to_string()));
    }
    obj
}

/// Render an optional [`Party`] field as the display text for a header line, falling
/// back to `"-"` when the field is absent — the header must NEVER panic on a sparse
/// party (cwd/agent/pane unknown render as "-").
fn or_dash(value: Option<&str>) -> &str {
    value.unwrap_or("-")
}

/// The reply pane is the FROM party's pane (the recipient replies back to the sender).
/// `"-"` when the sender's pane is unknown — the reply line still renders gracefully.
fn reply_pane(from: &Party) -> &str {
    or_dash(from.pane.as_deref())
}

/// The fixed opening label in both awareness header styles.
const HEADER_TITLE: &str = "zynk";

/// The DISPLAY width (terminal columns, unicode-aware) of `s`. Used for every width
/// computation in the box so wide (CJK/emoji) glyphs and the right border line up by
/// COLUMNS, never byte or `char` length.
fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Find the longest fitting character-boundary edge. The header byte cap
/// bounds the exact scan, including rows made from several capped values.
fn fitting_edge(
    text: &str,
    from_end: bool,
    columns: usize,
    mut fits: impl FnMut(&str) -> bool,
) -> &str {
    // Width on either side of a unicode-width context reset is independent.
    // Once complete chunks through a reset exceed the column budget, any
    // longer edge includes those same columns.
    let ascii = text.is_ascii();
    let resets = text.char_indices().filter_map(|(start, ch)| {
        let end = start + ch.len_utf8();
        // ASCII letters and punctuation are context resets, with keycap bases
        // excluded in mixed text. The listed alphabets and ideographs have
        // no contextual width rules for their nonzero-width letters.
        let plain_letter = matches!(
            ch,
            '\u{00c0}'..='\u{024f}' | '\u{0370}'..='\u{052f}' | '\u{4e00}'..='\u{9fff}'
        ) && ch.is_alphabetic()
            && display_width(&text[start..end]) > 0;
        if (matches!(ch, ' '..='~') && (ascii || !matches!(ch, '#' | '*' | '0'..='9')))
            || plain_letter
        {
            return Some((start, end));
        }
        // In these complete pairs the library consumes the context and
        // resets it at the base, irrespective of what follows the pair.
        if let (
            '\u{0644}' | '\u{06b5}'..='\u{06b8}' | '\u{076a}' | '\u{08a6}',
            Some(alef @ ('\u{0622}' | '\u{0623}' | '\u{0625}' | '\u{0627}')),
        ) = (ch, text[end..].chars().next())
        {
            return Some((start, end + alef.len_utf8()));
        }
        let rest = text[end..].strip_prefix('\u{fe0e}')?;
        let pair_end = text.len() - rest.len();
        (display_width(&text[start..end]) == 2 && display_width(&text[start..pair_end]) == 1)
            .then_some((start, pair_end))
    });

    let mut width = 0;
    let mut candidate = text;
    if from_end {
        let mut boundary = text.len();
        for (start, _) in resets.rev() {
            width += display_width(&text[start..boundary]);
            if width > columns {
                candidate = &text[text.ceil_char_boundary(start + 1)..];
                break;
            }
            boundary = start;
        }
    } else {
        let mut boundary = 0;
        for (_, end) in resets {
            width += display_width(&text[boundary..end]);
            if width > columns {
                candidate = &text[..text.floor_char_boundary(end - 1)];
                break;
            }
            boundary = end;
        }
    }
    while !candidate.is_empty() && !fits(candidate) {
        candidate = if from_end {
            // The library folds from the right and charges at most three
            // columns per scalar. Shorter suffixes inside this many cuts
            // still exceed the budget, even if a later cut gains width.
            let skip = display_width(candidate)
                .saturating_sub(columns)
                .div_ceil(3)
                .max(1);
            let start = candidate
                .char_indices()
                .nth(skip)
                .map_or(candidate.len(), |(index, _)| index);
            &candidate[start..]
        } else {
            &candidate[..candidate.floor_char_boundary(candidate.len() - 1)]
        };
    }
    candidate
}

/// Clip in the middle at character boundaries, giving the extra column to the left.
fn truncate_middle(s: &str, max: usize) -> String {
    if display_width(s) <= max {
        return s.to_owned();
    }
    if max <= 1 {
        return "…".repeat(max);
    }
    let budget = max - 1;
    let right_budget = budget / 2;
    let left_budget = budget - right_budget;
    let right = fitting_edge(s, true, right_budget, |right| {
        display_width(right) <= right_budget && display_width(&format!("…{right}")) <= max
    });
    let left = fitting_edge(&s[..s.len() - right.len()], false, left_budget, |left| {
        display_width(left) <= left_budget && display_width(&format!("{left}…{right}")) <= max
    });
    format!("{left}…{right}")
}

fn ellipsized_width(scratch: &mut String, head: &str, tail: &str) -> usize {
    scratch.clear();
    scratch.push_str(head);
    scratch.push(HEADER_ELLIPSIS);
    scratch.push_str(tail);
    display_width(scratch)
}

/// Keep the head and fit a trailing ellipsis inside the column budget.
fn truncate_tail(s: &str, max: usize) -> String {
    if display_width(s) <= max {
        return s.to_owned();
    }
    if max <= 1 {
        return "…".repeat(max);
    }
    let mut scratch = String::new();
    let head = fitting_edge(s, false, max, |head| {
        ellipsized_width(&mut scratch, head, "") <= max
    });
    format!("{head}…")
}

/// An interior row with its own truncation policy. The renderer measures the uncut row
/// before deciding how much space to give it.
struct Field {
    text: String,
    ellipsis: Ellipsis,
}

enum Ellipsis {
    Middle,
    Tail,
    Cwd(String),
    /// A row which fits by construction, with a defensive tail clip.
    None,
}

/// A `$HOME` value usable for display compaction, normalized for prefix matching: it must be
/// an ABSOLUTE POSIX path (starts with `/`) and not the bare root `/` (which would collapse
/// every absolute path to `~`). Trailing slashes are trimmed. Returns the trimmed home, or
/// `None` when the value is empty, `/`, or relative — the caller then leaves the path as-is.
/// Never canonicalizes or touches the filesystem.
fn normalize_display_home(home: &str) -> Option<&str> {
    if !home.starts_with('/') {
        return None; // relative (or Windows-style) HOME → no compaction
    }
    let trimmed = home.trim_end_matches('/');
    if trimmed.is_empty() {
        return None; // bare "/" (or "///") → never compact every absolute path
    }
    Some(trimmed)
}

/// Display-only: collapse a `$HOME`-prefixed absolute path to `~` / `~/relative`. Used ONLY to
/// render the human-facing message-header cwd lines — NEVER for storage/DB/JSON/API/query,
/// which keep the absolute `Party.cwd`. Returns the input unchanged when `home` is absent or
/// unusable, or when `path` is not under `home`. Boundary-safe: home `/home/user` does NOT
/// match `/home/user2` or `/home/userer` (a match needs the exact `home` followed by `/`).
/// Does not canonicalize or resolve symlinks; a Windows-style path never matches the absolute
/// POSIX home, so it is left unchanged.
fn compact_home<'a>(path: &'a str, home: Option<&str>) -> Cow<'a, str> {
    let Some(home) = home.and_then(normalize_display_home) else {
        return Cow::Borrowed(path);
    };
    if path == home {
        return Cow::Borrowed("~");
    }
    // Require the exact `home` THEN a `/` separator, so `/home/user` cannot match
    // `/home/user2`; a relative or Windows-style path simply fails the prefix and is kept.
    if let Some(rel) = path
        .strip_prefix(home)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        return Cow::Owned(format!("~/{rel}"));
    }
    Cow::Borrowed(path)
}

/// The runtime `$HOME` for header cwd compaction, or `None` to leave paths absolute. Degrades
/// safely: unset, non-UTF8, empty, `/`, or relative `HOME` all yield `None` (compaction is
/// then a no-op). Read only at render time; never persisted.
pub(crate) fn display_home() -> Option<String> {
    let home = std::env::var_os("HOME")?.into_string().ok()?;
    normalize_display_home(&home)?; // only thread a home compact_home would honor
    Some(home)
}

/// Compact a known cwd against HOME before escaping it for display.
fn cwd_display(cwd: Option<&str>, home: Option<&str>) -> Option<String> {
    cwd.filter(|path| !path.is_empty())
        .map(|path| escape_header_middle(&compact_home(path, home)))
}

fn truncate_cwd(path: &str, max: usize) -> String {
    if display_width(path) <= max {
        return path.to_owned();
    }
    let Some((parent, _)) = path.trim_end_matches('/').rsplit_once('/') else {
        return truncate_middle(path, max);
    };
    // Find the final nonempty components without changing the supplied separators.
    let leaf = parent.len();
    let two = parent.trim_end_matches('/').rfind('/');
    let fits_suffix = |start| display_width(&format!("…{}", &path[start..])) <= max;
    let Some(start) = two
        .filter(|&start| fits_suffix(start))
        .or_else(|| fits_suffix(leaf).then_some(leaf))
    else {
        return truncate_middle(path, max);
    };
    let suffix = &path[start..];
    let mut scratch = String::new();
    let left = fitting_edge(&path[..start], false, max, |left| {
        ellipsized_width(&mut scratch, left, suffix) <= max
    });
    format!("{left}…{suffix}")
}

/// Exercise the configured full renderer with the retained test width and verbose options.
#[cfg(test)]
fn render_header(
    from: &Party,
    to: &Party,
    record: &PersistedSend,
    message_type: Option<&str>,
    options: HeaderOptions,
    home: Option<&str>,
) -> String {
    let mut config = HeaderConfig::default();
    if options.verbose {
        config
            .fields
            .extend([HeaderField::Reply, HeaderField::Note]);
    }
    HeaderText::new(
        from,
        to,
        record,
        message_type,
        &config,
        home,
        HeaderLabels::default(),
    )
    .full(options.max_width)
}

fn render_box(title: &str, fields: &[Field], cap: usize) -> String {
    // The borders, their spaces, and the two top rule glyphs need six columns.
    let Some(title_budget) = cap.checked_sub(6) else {
        return String::new();
    };
    let title = truncate_tail(title, title_budget);
    let title_width = display_width(&title);
    let widest = fields.iter().map(Field::width).max().unwrap_or(0);
    let inner = widest.max(title_width + 2).min(cap - 4);
    let title_dashes = inner - title_width - 1;
    let mut lines = Vec::with_capacity(fields.len() + 2);
    lines.push(format!("╭─ {title} {}╮", "─".repeat(title_dashes)));

    for field in fields {
        let content = field.fit(inner);
        let pad = inner.saturating_sub(display_width(&content));
        lines.push(format!("│ {content}{} │", " ".repeat(pad)));
    }

    lines.push(format!("╰{}╯", "─".repeat(inner + 2)));
    lines.join("\n")
}

/// The binding wire join: `delivered = header + "\n\n" + body`. The header is
/// PREPENDED (before the body), is NEVER stripped by any receiver, and is wire-only —
/// the persisted `messages.body` stays the pure body.
pub fn prepend_header(header: &str, body: &str) -> String {
    format!("{header}\n\n{body}")
}

/// True iff the target has an agent identity — the header is for agent AWARENESS, so a
/// detected agent label is acceptable here (this is NOT a control-path/receipt
/// decision; the proof invariant is unchanged). Uniform across claude/codex/pi: any
/// agent target gets the header, never an allowlist.
pub fn is_agent_target(to: &Party) -> bool {
    to.agent.is_some()
}

impl Field {
    fn middle(text: String) -> Self {
        Self {
            text,
            ellipsis: Ellipsis::Middle,
        }
    }

    fn tail(text: String) -> Self {
        Self {
            text,
            ellipsis: Ellipsis::Tail,
        }
    }

    fn plain(text: String) -> Self {
        Self {
            text,
            ellipsis: Ellipsis::None,
        }
    }

    fn party(text: String, cwd: Option<&str>) -> Self {
        match cwd {
            Some(path) => Self::cwd(format!("{text}{INLINE_CWD}"), path.to_owned()),
            None => Self::middle(text),
        }
    }

    fn cwd(prefix: String, path: String) -> Self {
        Self {
            text: prefix,
            ellipsis: Ellipsis::Cwd(path),
        }
    }

    fn width(&self) -> usize {
        match &self.ellipsis {
            Ellipsis::Cwd(path) => display_width(&format!("{}{path}", self.text)),
            _ => display_width(&self.text),
        }
    }

    /// Fit the field to the inner display width.
    fn fit(&self, inner: usize) -> String {
        match &self.ellipsis {
            Ellipsis::Middle => truncate_middle(&self.text, inner),
            Ellipsis::Tail | Ellipsis::None => truncate_tail(&self.text, inner),
            Ellipsis::Cwd(path) => {
                let mut available = inner.saturating_sub(display_width(&self.text));
                if available < 2 {
                    return truncate_middle(&format!("{}{path}", self.text), inner);
                }
                while available > 0 {
                    let fitted = format!("{}{}", self.text, truncate_cwd(path, available));
                    let width = display_width(&fitted);
                    if width <= inner {
                        return fitted;
                    }
                    available = available.saturating_sub(width - inner);
                }
                self.text.clone()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::header_config::{HeaderConfig, HeaderField, HeaderStyle};

    #[test]
    fn configured_header_compact_keeps_sender_type_id_and_both_hosts() {
        let from = Party {
            pane: Some("void/rex/a".into()),
            host: Some("void".into()),
            ..Party::default()
        };
        let to = Party {
            pane: Some("mac/rex/b".into()),
            host: Some("mac".into()),
            ..Party::default()
        };
        let config = HeaderConfig {
            style: HeaderStyle::Compact,
            fields: vec![],
        };
        let result = render_message_header(&from, &to, &rec(), Some("request"), &config, None);
        assert_eq!(
            result,
            "── zynk · request │ non-agent void/rex/a │ void → mac · id: msg_x"
        );
        assert!(!result.contains("conv:"));
        assert!(!result.contains("cwd:"));
        let no_type = render_message_header(&from, &to, &rec(), None, &config, None);
        assert_eq!(
            no_type,
            "── zynk │ non-agent void/rex/a │ void → mac · id: msg_x"
        );
    }

    #[test]
    fn configured_header_full_fields_are_selectable_but_sender_is_mandatory() {
        let from = Party {
            agent: Some("pi".into()),
            pane: Some("void/rex/a".into()),
            ..Party::default()
        };
        let to = Party::default();
        let config = HeaderConfig {
            style: HeaderStyle::Full,
            fields: vec![HeaderField::Reply, HeaderField::Note],
        };
        let result = render_message_header(&from, &to, &rec(), Some("review"), &config, None);
        assert!(result.contains("from:  pi void/rex/a"));
        assert!(result.contains("reply: zynk reply void/rex/a"));
        assert!(result.contains("note:"));
        for name in ["to:", "type:", "id:", "conv:", "cwd:"] {
            assert!(!result.contains(name), "unselected field {name}: {result}");
        }
        let widths: Vec<usize> = result.lines().map(display_width).collect();
        assert!(widths.iter().all(|w| *w == widths[0]));
    }

    #[test]
    fn configured_header_escapes_controls_and_never_changes_the_body() {
        let from = Party {
            agent: Some("pi\nforged\u{1b}[2J".into()),
            pane: Some("a".into()),
            ..Party::default()
        };
        let config = HeaderConfig {
            style: HeaderStyle::Compact,
            fields: vec![],
        };
        let result = render_message_header(&from, &Party::default(), &rec(), None, &config, None);
        assert!(!result.contains('\u{1b}'));
        assert!(!result.contains('\n'));
        assert!(result.contains("\\nforged\\u{1b}"));
        let body = "pure café\nline two";
        assert_eq!(
            prepend_header(&result, body).strip_prefix(&format!("{result}\n\n")),
            Some(body)
        );
    }

    fn rec() -> PersistedSend {
        PersistedSend {
            message_id: "msg_x".into(),
            conversation_id: "conv_y".into(),
            conversation_seq: 7,
            body_hash: "abc123".into(),
            runtime_session_id: "rt_z".into(),
            socket_namespace: "/tmp/zynk.sock".into(),
            trace_id: None,
        }
    }

    fn rec_with_trace(trace: &str) -> PersistedSend {
        PersistedSend {
            trace_id: Some(trace.into()),
            ..rec()
        }
    }

    /// Default (hidden reply/note) options with a roomy width cap.
    fn opts() -> HeaderOptions {
        HeaderOptions {
            verbose: false,
            max_width: 100,
        }
    }

    /// Verbose options (reply/note shown) with a roomy width cap.
    fn opts_verbose() -> HeaderOptions {
        HeaderOptions {
            verbose: true,
            max_width: 100,
        }
    }

    fn full_party(agent: &str, pane: &str, cwd: &str) -> Party {
        Party {
            agent: Some(agent.into()),
            pane: Some(pane.into()),
            cwd: Some(cwd.into()),
            ..Party::default()
        }
    }

    #[test]
    fn compact_home_collapses_home_and_subpaths() {
        let home = Some("/home/user");
        assert_eq!(compact_home("/home/user", home).as_ref(), "~");
        assert_eq!(
            compact_home("/home/user/workspace/projectx", home).as_ref(),
            "~/workspace/projectx"
        );
    }

    #[test]
    fn compact_home_leaves_non_home_and_relative_paths_unchanged() {
        let home = Some("/home/user");
        assert_eq!(compact_home("/etc/zynk", home).as_ref(), "/etc/zynk");
        assert_eq!(
            compact_home("workspace/projectx", home).as_ref(),
            "workspace/projectx"
        );
    }

    #[test]
    fn compact_home_ignores_absent_or_unusable_home() {
        // None, empty, bare root "/", and a relative HOME all leave the path untouched.
        assert_eq!(compact_home("/home/user/x", None).as_ref(), "/home/user/x");
        assert_eq!(
            compact_home("/home/user/x", Some("")).as_ref(),
            "/home/user/x"
        );
        assert_eq!(
            compact_home("/home/user/x", Some("/")).as_ref(),
            "/home/user/x"
        );
        assert_eq!(
            compact_home("/home/user/x", Some("home/zeus")).as_ref(),
            "/home/user/x"
        );
    }

    #[test]
    fn compact_home_normalizes_trailing_slash_home() {
        assert_eq!(
            compact_home("/home/user/workspace", Some("/home/user/")).as_ref(),
            "~/workspace"
        );
        assert_eq!(
            compact_home("/home/user", Some("/home/user/")).as_ref(),
            "~"
        );
    }

    #[test]
    fn compact_home_is_boundary_safe() {
        // A sibling whose name merely starts with the home string must NOT be compacted.
        let home = Some("/home/user");
        assert_eq!(compact_home("/home/user2", home).as_ref(), "/home/user2");
        assert_eq!(compact_home("/home/userer", home).as_ref(), "/home/userer");
        assert_eq!(
            compact_home("/home/user2/proj", home).as_ref(),
            "/home/user2/proj"
        );
    }

    #[test]
    fn compact_home_leaves_windows_paths_unchanged() {
        // Unix slash logic must not rewrite a Windows-style path.
        assert_eq!(
            compact_home(r"C:\Users\zeus\proj", Some("/home/user")).as_ref(),
            r"C:\Users\zeus\proj"
        );
    }

    /// Assert the closed-box invariants: title row, both corners, every interior border,
    /// and that EVERY line shares one display width (unicode columns, not byte length).
    fn assert_closed_box(h: &str) {
        let lines: Vec<&str> = h.lines().collect();
        assert!(lines.len() >= 3, "box has a top, body, and bottom: {h}");
        let first = lines.first().unwrap();
        let last = lines.last().unwrap();
        assert!(first.starts_with("╭─ zynk "), "title row: {h}");
        assert!(first.ends_with('╮'), "top-right corner: {h}");
        assert!(last.starts_with('╰'), "bottom-left corner: {h}");
        assert!(last.ends_with('╯'), "bottom-right corner: {h}");
        for line in &lines[1..lines.len() - 1] {
            assert!(line.starts_with("│ "), "interior left border: {line:?}");
            assert!(line.ends_with(" │"), "interior right border: {line:?}");
        }
        let want = display_width(first);
        for line in &lines {
            assert_eq!(
                display_width(line),
                want,
                "all lines share one display width: line {line:?} in {h}"
            );
        }
    }

    #[test]
    fn render_header_is_a_closed_content_width_box() {
        let from = full_party("claude", "w1-2", "/home/user/a");
        let to = full_party("codex", "w1-1", "/home/user/b");
        let h = render_header(&from, &to, &rec(), Some("review"), opts(), None);
        assert_closed_box(&h);
        assert!(
            h.contains("│ from:  claude w1-2  cwd: /home/user/a"),
            "from line: {h}"
        );
        assert!(
            h.contains("│ to:    codex w1-1  cwd: /home/user/b"),
            "to line: {h}"
        );
        assert!(h.starts_with("╭─ zynk · review ─"), "title: {h}");
        assert!(h.contains("id:    msg_x"), "id line: {h}");
        assert!(h.contains("conv:  conv_y#7"), "conv line: {h}");
        // body_hash is NOT shown in the header (awareness, not machine-parse).
        assert!(!h.contains("abc123"), "body_hash must not appear: {h}");
    }

    #[test]
    fn render_header_compacts_home_cwd_for_display() {
        let from = full_party("claude", "w1-2", "/home/user/workspace/projectx");
        let to = full_party("codex", "w1-1", "/home/user");
        let h = render_header(
            &from,
            &to,
            &rec(),
            Some("review"),
            opts(),
            Some("/home/user"),
        );
        assert!(
            h.contains("from:  claude w1-2  cwd: ~/workspace/projectx"),
            "from cwd compacted to ~: {h}"
        );
        assert!(
            h.contains("to:    codex w1-1  cwd: ~"),
            "to cwd equal to home renders bare ~: {h}"
        );
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_keeps_non_home_cwd_absolute() {
        let from = full_party("claude", "w1-2", "/etc/zynk");
        let to = full_party("codex", "w1-1", "/home/user/p");
        let h = render_header(
            &from,
            &to,
            &rec(),
            Some("review"),
            opts(),
            Some("/home/user"),
        );
        assert!(h.contains("cwd: /etc/zynk"), "non-home stays absolute: {h}");
        assert!(h.contains("cwd: ~/p"), "home-prefixed compacted: {h}");
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_without_home_keeps_cwd_absolute() {
        let from = full_party("claude", "w1-2", "/home/user/a");
        let to = full_party("codex", "w1-1", "/home/user/b");
        let h = render_header(&from, &to, &rec(), Some("review"), opts(), None);
        assert!(h.contains("cwd: /home/user/a"), "home=None → absolute: {h}");
        assert!(!h.contains('~'), "no tilde when home is None: {h}");
    }

    #[test]
    fn render_header_compaction_is_display_only_party_cwd_stays_absolute() {
        let from = full_party("claude", "w1-2", "/home/user/workspace/projectx");
        let to = full_party("codex", "w1-1", "/home/user");
        let h = render_header(
            &from,
            &to,
            &rec(),
            Some("review"),
            opts(),
            Some("/home/user"),
        );
        assert!(
            h.contains("cwd: ~/workspace/projectx"),
            "header compacted: {h}"
        );
        // The Party.cwd — the JSON/API/storage-facing field — is NEVER mutated by display.
        assert_eq!(from.cwd.as_deref(), Some("/home/user/workspace/projectx"));
        let json = serde_json::to_value(&from).expect("serialize party");
        assert_eq!(
            json.get("cwd").and_then(|v| v.as_str()),
            Some("/home/user/workspace/projectx"),
            "serialized Party.cwd stays absolute: {json}"
        );
    }

    #[test]
    fn render_header_default_hides_reply_and_note() {
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let h = render_header(&from, &to, &rec(), Some("review"), opts(), None);
        assert!(!h.contains("reply:"), "reply line HIDDEN by default: {h}");
        assert!(!h.contains("note:"), "note line HIDDEN by default: {h}");
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_verbose_shows_reply_and_note() {
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let h = render_header(&from, &to, &rec(), Some("review"), opts_verbose(), None);
        assert!(
            h.contains("reply: zynk reply w1-2 -- \"<your response>\""),
            "verbose reply line points at the sender's pane: {h}"
        );
        assert!(
            h.contains("note:  header is for agent awareness; not receipt proof"),
            "verbose awareness note: {h}"
        );
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_trace_line_present_iff_trace_id_some() {
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let without = render_header(&from, &to, &rec(), None, opts(), None);
        assert!(
            !without.contains("trace:"),
            "no trace line absent: {without}"
        );

        let with = render_header(&from, &to, &rec_with_trace("trace_abc"), None, opts(), None);
        assert!(
            with.contains("trace: trace_abc"),
            "trace line present: {with}"
        );
        assert_closed_box(&with);
    }

    #[test]
    fn render_header_omits_type_line_when_none() {
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let h = render_header(&from, &to, &rec(), None, opts(), None);
        assert!(h.starts_with("╭─ zynk ─"), "untyped title: {h}");
        // The other lines are still present.
        assert!(h.contains("id:    msg_x"), "id still present: {h}");
        assert!(h.contains("conv:  conv_y#7"), "conv still present: {h}");
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_renders_dash_for_missing_fields_no_panic() {
        // Show the sender fallback with the unknown pane and omit both unknown paths.
        let from = Party::default();
        let to = Party {
            agent: Some("pi".into()),
            ..Party::default()
        };
        let h = render_header(&from, &to, &rec(), None, opts(), None);
        assert!(h.contains("│ from:  non-agent -"), "sparse sender: {h}");
        assert_closed_box(&h);
        assert!(!h.contains("cwd:"));
        // And the verbose reply line is a dash when the sender pane is unknown.
        let v = render_header(&from, &to, &rec(), None, opts_verbose(), None);
        assert!(
            v.contains("reply: zynk reply - -- \"<your response>\""),
            "reply pane is a dash when sender pane unknown: {v}"
        );
    }

    #[test]
    fn render_header_wide_glyph_cwd_keeps_box_aligned() {
        // A CJK cwd is 2 display columns per glyph; the right border MUST align by display
        // width, not byte length (each CJK char is 3 bytes, 2 columns).
        let from = full_party("claude", "w1-2", "/家/项目");
        let to = full_party("codex", "w1-1", "/emoji/😀/dir");
        let h = render_header(&from, &to, &rec(), Some("review"), opts(), None);
        assert_closed_box(&h);
    }

    #[test]
    fn render_header_truncates_overlong_cwd_with_middle_ellipsis() {
        let long = format!("/home/user/{}/leaf", "x".repeat(200));
        let from = full_party("claude", "w1-2", &long);
        let to = full_party("codex", "w1-1", "/b");
        let h = render_header(&from, &to, &rec(), Some("review"), opts(), None);
        assert_closed_box(&h);
        // Truncation keeps the box within the cap and uses a MIDDLE ellipsis for the path
        // (root + leaf preserved, middle elided).
        for line in h.lines() {
            assert!(display_width(line) <= 100, "within max_width 100: {line:?}");
        }
        let from_line = h
            .lines()
            .find(|l| l.contains("from:"))
            .expect("a from line");
        assert!(from_line.contains('…'), "ellipsis present: {from_line:?}");
        assert!(
            from_line.contains("/home/user/"),
            "root kept: {from_line:?}"
        );
        assert!(from_line.contains("leaf"), "leaf kept: {from_line:?}");
    }

    #[test]
    fn render_header_truncates_overlong_id_with_tail_ellipsis() {
        let rec = PersistedSend {
            message_id: format!("msg_{}", "a".repeat(300)),
            ..rec_with_trace(&format!("trace_{}", "b".repeat(300)))
        };
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let h = render_header(&from, &to, &rec, Some("review"), opts(), None);
        assert_closed_box(&h);
        for line in h.lines() {
            assert!(display_width(line) <= 100, "within max_width 100: {line:?}");
        }
        let id_line = h.lines().find(|l| l.contains("id:")).expect("an id line");
        // TAIL ellipsis: the head is kept, the line ends with the ellipsis (then border).
        assert!(id_line.contains("id:    msg_aaa"), "head kept: {id_line:?}");
        assert!(id_line.contains('…'), "ellipsis present: {id_line:?}");
        let trace_line = h
            .lines()
            .find(|l| l.contains("trace:"))
            .expect("a trace line");
        assert!(
            trace_line.contains("trace: trace_bbb"),
            "trace head kept: {trace_line:?}"
        );
        assert!(trace_line.contains('…'), "trace ellipsis: {trace_line:?}");
    }

    #[test]
    fn render_header_respects_small_max_width_cap() {
        // A tiny cap is clamped up to the renderer floor; the box still closes cleanly.
        let from = full_party("claude", "w1-2", "/home/user/some/deep/path");
        let to = full_party("codex", "w1-1", "/home/user/other/deep/path");
        let h = render_header(
            &from,
            &to,
            &rec(),
            Some("review"),
            HeaderOptions {
                verbose: false,
                max_width: 40,
            },
            None,
        );
        assert_closed_box(&h);
        for line in h.lines() {
            assert!(display_width(line) <= 40, "within max_width 40: {line:?}");
        }
    }

    #[test]
    fn render_header_is_deterministic() {
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        assert_eq!(
            render_header(&from, &to, &rec(), Some("review"), opts(), None),
            render_header(&from, &to, &rec(), Some("review"), opts(), None)
        );
    }

    #[test]
    fn render_header_is_wire_only_not_in_persisted_body() {
        // The rendered box — including the trace line — is wire-only: it is prepended to
        // the body for delivery, but the persisted body NEVER contains the header or the
        // trace line. We model the persisted body as the pure body string.
        let from = full_party("claude", "w1-2", "/a");
        let to = full_party("codex", "w1-1", "/b");
        let body = "pure zynk body sentinel";
        let header = render_header(
            &from,
            &to,
            &rec_with_trace("trace_secret"),
            Some("review"),
            opts(),
            None,
        );
        // The trace id rides only the header, never the persisted body.
        assert!(
            header.contains("trace: trace_secret"),
            "trace on wire: {header}"
        );
        let wire = prepend_header(&header, body);
        assert_eq!(wire.split_once("\n\n"), Some((header.as_str(), body)));
    }

    #[test]
    fn prepend_header_joins_header_before_body() {
        // delivered = header + "\n\n" + body (header PREPENDED, before the body).
        assert_eq!(prepend_header("HEAD", "hello world"), "HEAD\n\nhello world");
    }

    #[test]
    fn protocol_id_fields_omit_type_when_none() {
        let v = protocol_id_fields("m", "c", 1, "rt", "s", "h", None);
        assert!(v.get("type").is_none(), "type omitted when None: {v}");
        let v2 = protocol_id_fields("m", "c", 1, "rt", "s", "h", Some("approve"));
        assert_eq!(v2["type"], "approve");
        assert_eq!(v2["v"], PROTOCOL_VERSION);
    }

    #[test]
    fn is_agent_target_uses_only_the_live_kind() {
        for agent in ["claude", "codex", "pi", "agy"] {
            assert!(is_agent_target(&Party {
                agent: Some(agent.into()),
                ..Party::default()
            }));
        }
        let historical = Party {
            agent_session: Some(serde_json::json!({"value":"old"})),
            ..Party::default()
        };
        assert!(!is_agent_target(&historical));
    }

    #[test]
    fn is_agent_target_false_for_plain_pane() {
        // A plain shell pane (no agent_session, no agent label) is NOT an agent target.
        let plain = Party {
            pane: Some("w1-1".into()),
            ..Party::default()
        };
        assert!(!is_agent_target(&plain));
        assert!(!is_agent_target(&Party::default()));
    }
}

#[cfg(test)]
mod owner_display_tests {
    use super::*;
    const LOCAL: &str = "11111111-1111-4111-8111-111111111111";
    const REMOTE: &str = "22222222-2222-4222-8222-222222222222";
    const BLOCK_A: &str = "block:33333333-3333-4333-8333-333333333333";
    const BLOCK_B: &str = "block:44444444-4444-4444-8444-444444444444";
    fn party(host: &str, block: &str, kind: &str) -> Party {
        Party {
            agent: Some(kind.into()),
            host: Some(host.into()),
            backend: Some("rex".into()),
            endpoint: Some(block.into()),
            pane: Some(format!("{host}/rex/{block}")),
            cwd: Some("/work/zynk".into()),
            ..Party::default()
        }
    }
    fn record() -> PersistedSend {
        PersistedSend {
            message_id: "msg_one".into(),
            conversation_id: "conv_one".into(),
            conversation_seq: 1,
            body_hash: "hash".into(),
            runtime_session_id: "owned".into(),
            socket_namespace: "/run/owned/api.sock".into(),
            trace_id: None,
        }
    }
    #[test]
    fn header_cwd_production_local_addresses_are_readable_and_storage_is_canonical() {
        let from = party(LOCAL, BLOCK_A, "pi");
        let to = party(LOCAL, BLOCK_B, "claude");
        let before = serde_json::to_value((&from, &to)).unwrap();
        let rendered = render_message_header_with_labels(
            &from,
            &to,
            &record(),
            None,
            &HeaderConfig::default(),
            None,
            HeaderLabels {
                from: Some("sysadmin"),
                to: Some("shell"),
                ..HeaderLabels::default()
            },
        );
        assert!(
            rendered.contains("from:  pi sysadmin (333333)  cwd: /work/zynk"),
            "{rendered}"
        );
        assert!(
            rendered.contains("to:    claude 444444  cwd: /work/zynk"),
            "{rendered}"
        );
        assert!(!rendered.contains(LOCAL));
        assert!(rendered.lines().all(|line| display_width(line) <= 100));
        assert_eq!(before, serde_json::to_value((&from, &to)).unwrap());
        assert_eq!(reply_pane(&from), format!("{LOCAL}/rex/{BLOCK_A}"));
    }

    #[test]
    fn local_header_goldens_preserve_party_and_reply_forms() {
        let from = party(LOCAL, BLOCK_A, "pi");
        let to = party(LOCAL, BLOCK_B, "claude");
        for (style, expected) in [
            (
                HeaderStyle::Full,
                concat!(
                    "╭─ zynk ───────────────────────────────────────────────────────────────────────────────────────────╮\n",
                    "│ from:  pi sysadmin (333333)  cwd: /work/zynk                                                     │\n",
                    "│ to:    claude reviewer (444444)  cwd: /work/zynk                                                 │\n",
                    "│ conv:  conv_one#1                                                                                │\n",
                    "│ reply: zynk reply 11111111-1111-4111-8111-111111111111/rex/block:33333333-3333-4333-8333-333333… │\n",
                    "╰──────────────────────────────────────────────────────────────────────────────────────────────────╯",
                ),
            ),
            (HeaderStyle::Compact, "── zynk · review │ pi sysadmin (333333) → claude reviewer (444444) · cwd: /work/zynk → /work/zynk · conv: conv_one#1 · reply: zynk reply 11111111-1111-4111-8111-111111111111/rex/block:33333333-3333-4333-8333-333333333333 -- \"<your response>\" · id: msg_one"),
        ] {
            let config = HeaderConfig {
                style,
                fields: vec![
                    HeaderField::To,
                    HeaderField::Cwd,
                    HeaderField::Conversation,
                    HeaderField::Reply,
                ],
            };
            let header = render_message_header_with_labels(
                &from,
                &to,
                &record(),
                Some("review"),
                &config,
                None,
                HeaderLabels {
                    from: Some("sysadmin"),
                    to: Some("reviewer"),
                    ..Default::default()
                },
            );
            assert_eq!(header, expected, "{style:?}");
        }
    }

    #[test]
    fn crosshost_full_header_preserves_the_reply_address_with_a_long_cwd() {
        let mut from = party(REMOTE, BLOCK_A, "codex");
        from.cwd = Some(format!("/work/{}/zynk", "long-directory-".repeat(12)));
        let to = party(LOCAL, BLOCK_B, "agy");
        let mut config = HeaderConfig::default();
        config.fields.push(HeaderField::Reply);
        for name in ["macmini", "void"] {
            let address = format!("{name}::333333");
            let rendered = render_message_header_with_labels(
                &from,
                &to,
                &record(),
                None,
                &config,
                None,
                HeaderLabels {
                    remote_address: Some(&address),
                    ..HeaderLabels::default()
                },
            );
            assert!(
                rendered.contains(&format!("from:  codex {address}")),
                "{rendered}"
            );
            assert!(
                rendered.contains(&format!("reply: zynk reply {address} --")),
                "{rendered}"
            );
            assert!(rendered.contains("/work/") && rendered.contains("/zynk"));
            assert!(rendered.lines().all(|line| display_width(line) <= 100));
        }
    }

    #[test]
    fn crosshost_unusable_display_names_keep_a_complete_canonical_address() {
        let mut from = party(REMOTE, BLOCK_A, "pi");
        from.agent = None;
        let to = party(LOCAL, BLOCK_B, "agy");
        let mut config = HeaderConfig::default();
        config.fields.push(HeaderField::Reply);
        let canonical = format!("{REMOTE}/rex/{BLOCK_A}");
        let long_name = "a".repeat(128);
        for name in [
            None,
            Some("peer"),
            Some("-bad-name"),
            Some(long_name.as_str()),
        ] {
            let rendered = render_message_header_with_labels(
                &from,
                &to,
                &record(),
                None,
                &config,
                None,
                HeaderLabels {
                    remote_address: name
                        .and_then(|name| checked_named_reply_address(name, "333333"))
                        .as_deref(),
                    ..HeaderLabels::default()
                },
            );
            assert!(
                rendered.contains(&format!("reply: {canonical}")),
                "{rendered}"
            );
            assert_eq!(rendered.matches(&canonical).count(), 2, "{rendered}");
            assert!(rendered.lines().all(|line| display_width(line) <= 100));
        }
    }

    #[test]
    fn crosshost_oversize_canonical_reply_address_is_never_elided() {
        let host = "a".repeat(128);
        let from = party(&host, BLOCK_A, "pi");
        let to = party(LOCAL, BLOCK_B, "agy");
        let mut config = HeaderConfig::default();
        config.fields.push(HeaderField::Reply);
        let canonical = format!("{host}/rex/{BLOCK_A}");
        let rendered = render_message_header(&from, &to, &record(), None, &config, None);
        assert_eq!(rendered.matches(&canonical).count(), 2, "{rendered}");
        assert!(rendered.contains(&format!("reply: {canonical}")));
    }

    #[test]
    fn header_cwd_link_label_is_display_only_with_canonical_fallback() {
        let from = party(REMOTE, BLOCK_A, "pi");
        let to = party(LOCAL, BLOCK_B, "agy");
        let config = HeaderConfig::default();
        let rendered = render_message_header_with_labels(
            &from,
            &to,
            &record(),
            None,
            &config,
            None,
            HeaderLabels {
                remote_address: Some("macmini::333333"),
                to: Some("helper"),
                ..HeaderLabels::default()
            },
        );
        assert!(rendered.contains("from:  pi macmini::333333"), "{rendered}");
        assert!(
            rendered.contains("to:    agy helper (444444)"),
            "{rendered}"
        );
        assert!(rendered.lines().all(|line| display_width(line) <= 100));
        let compact = HeaderConfig {
            style: HeaderStyle::Compact,
            fields: vec![],
        };
        let fallback = render_message_header_with_labels(
            &from,
            &to,
            &record(),
            None,
            &compact,
            None,
            HeaderLabels::default(),
        );
        assert_eq!(
            fallback,
            format!("── zynk │ pi {REMOTE}/rex/{BLOCK_A} │ {REMOTE} → {LOCAL} · id: msg_one")
        );
        assert_eq!(from.pane, Some(format!("{REMOTE}/rex/{BLOCK_A}")));
    }
}
