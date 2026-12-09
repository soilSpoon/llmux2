//! Streaming character filter: removes CJK ideographs, kana and Cyrillic
//! from the ordinary prose of a response, for one model or one client key,
//! while quotes, code, tool arguments and structured output pass untouched.
//!
//! Nothing is buffered except a prefix of an allowed name (at most
//! [`llmux_config::CHAR_FILTER_NAME_MAX_CHARS`] characters) that cannot be
//! judged until the next character or the end of the stream.

use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use crate::policy::glob_match;
use llmux_config::{CharFilterRule, CHAR_FILTER_NAME_MAX_CHARS};
use llmux_types::SseEvent;
use serde_json::Value;

/// The allowed names that apply to one request, or `None` when the filter is
/// off for that model and key.
pub fn select<'a>(
    rules: &'a [CharFilterRule],
    model: &str,
    key_index: usize,
) -> Option<Vec<&'a str>> {
    let mut names = Vec::new();
    let mut any = false;
    for rule in rules {
        let model_matches =
            rule.models.is_empty() || rule.models.iter().any(|p| glob_match(p, model));
        let key_matches = rule.keys.is_empty() || rule.keys.contains(&key_index);
        if model_matches && key_matches {
            any = true;
            names.extend(rule.names.iter().map(String::as_str));
        }
    }
    any.then_some(names)
}

/// Whether the filter removes `c` from prose. Korean hangul, digits,
/// punctuation, emoji and Latin letters are kept.
fn is_banned(c: char) -> bool {
    if c == '\u{30FB}' {
        // Katakana middle dot is punctuation, not a kana letter.
        return false;
    }
    matches!(
        c as u32,
        0x0400..=0x052F            // Cyrillic and its supplement
            | 0x3040..=0x30FF       // Hiragana, Katakana
            | 0x31F0..=0x31FF       // Katakana phonetic extensions
            | 0xFF66..=0xFF9D       // Halfwidth Katakana
            | 0x3400..=0x4DBF       // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF       // CJK Unified Ideographs
            | 0xF900..=0xFAFF       // CJK Compatibility Ideographs
            | 0x20000..=0x2FA1F     // Extensions B..F and compatibility supplement
            | 0x30000..=0x323AF     // Extensions G..H
    )
}

#[derive(Debug, Default)]
pub struct Counts {
    /// Requests from which at least one character was removed.
    pub violating_requests: AtomicU64,
    /// Characters removed, counted once per delivered character: the
    /// cumulative events that repeat text already sent as deltas are not
    /// counted.
    pub removed_chars: AtomicU64,
}

/// The counters of one `(model, key fingerprint)` pair.
type Row = Arc<Counts>;
type Rows = BTreeMap<(Arc<str>, Arc<str>), Row>;

/// Per `(model, key fingerprint)` counters. The key is a fingerprint, never
/// the key value. Bounded: a row exists only for a configured model or key.
#[derive(Debug, Default)]
pub struct Metrics {
    rows: Mutex<Rows>,
}

impl Metrics {
    pub fn row(&self, model: &Arc<str>, key: &Arc<str>) -> Arc<Counts> {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            rows.entry((Arc::clone(model), Arc::clone(key)))
                .or_default(),
        )
    }

    /// Sorted rows, for `/admin/status`. No response text and no key value.
    pub fn snapshot(&self) -> Vec<Value> {
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|((model, key), counts)| {
                serde_json::json!({
                    "model": model.as_ref(),
                    "key": key.as_ref(),
                    "violating_requests": counts.violating_requests.load(Ordering::Relaxed),
                    "removed_chars": counts.removed_chars.load(Ordering::Relaxed),
                })
            })
            .collect()
    }
}

/// One request's filter. Holds a text state per content path so choices
/// and output items never share quote or code state.
pub struct CharFilter {
    names: Vec<String>,
    states: BTreeMap<String, ProseFilter>,
    counts: Arc<Counts>,
    removed: u64,
    finished: bool,
}

impl CharFilter {
    pub fn new(names: &[&str], counts: Arc<Counts>) -> Self {
        Self {
            names: names.iter().map(|name| name.to_string()).collect(),
            states: BTreeMap::new(),
            counts,
            removed: 0,
            finished: false,
        }
    }

    /// Rewrites one stream event's `data` when it carries prose; `None`
    /// leaves it byte-identical.
    pub fn filter_event(&mut self, data: &str) -> Option<String> {
        self.apply(data, false)
    }

    /// Rewrites a complete (non-streamed) response body. Every string in it
    /// is delivered text, so every removal is counted.
    pub fn filter_complete(&mut self, data: &str) -> Option<String> {
        self.apply(data, true)
    }

    /// Rewrites one stream event, or returns it unchanged.
    pub fn apply_event(&mut self, event: SseEvent) -> SseEvent {
        match self.filter_event(&event.data) {
            Some(data) => SseEvent {
                event: event.event,
                data,
            },
            None => event,
        }
    }

    fn apply(&mut self, data: &str, complete: bool) -> Option<String> {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return None;
        };
        let targets = content_paths(&value);
        if targets.is_empty() {
            return None;
        }
        let mut removed = 0;
        let out = rewrite(data, &targets, &mut |target, text| {
            let cumulative = target.cumulative && !complete;
            let (kept, dropped) = if cumulative {
                // A cumulative event carries the whole accumulated string, so
                // it is filtered from a fresh state and never counted again.
                // That string is complete for its part: settle a name held at
                // its end instead of dropping the fresh state with text inside.
                let mut filter = ProseFilter::new(self.names.clone());
                let (mut kept, dropped) = filter.push(text);
                let (tail, end_dropped) = filter.finish_text();
                kept.push_str(&tail);
                (kept, dropped + end_dropped)
            } else {
                let state = self
                    .states
                    .entry(target.state.clone())
                    .or_insert_with(|| ProseFilter::new(self.names.clone()));
                let (mut kept, mut dropped) = state.push(text);
                if complete {
                    // A non-streamed string is complete too: its end decides
                    // any held name before the body is serialized.
                    let (tail, end_dropped) = state.finish_text();
                    kept.push_str(&tail);
                    dropped += end_dropped;
                }
                (kept, dropped)
            };
            if !cumulative {
                removed += dropped;
            }
            (kept != text).then_some(kept)
        });
        self.removed += removed;
        out
    }

    /// End of stream: a name prefix still held was never completed, so it
    /// is removed and counted. Idempotent.
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        for state in self.states.values_mut() {
            self.removed += state.finish();
        }
        if self.removed > 0 {
            self.counts
                .removed_chars
                .fetch_add(self.removed, Ordering::Relaxed);
            self.counts
                .violating_requests
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The request is over when the filter is dropped, whether the stream ran
/// to its end or the client disconnected.
impl Drop for CharFilter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// One segment of a path into an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seg {
    Key(&'static str),
    Idx(usize),
}

/// Paths of the prose strings in `value`, each with whether it repeats text
/// already delivered (cumulative). Only strings holding a banned character
/// are listed: the others need no rewrite. Tool names, tool arguments,
/// `partial_json` and structured output never match.
fn content_paths(value: &Value) -> Vec<Target> {
    let mut out = Vec::new();
    go(value, &mut Vec::new(), &mut out, &StateCtx::default());
    out
}

/// One prose literal: where it sits in this JSON event, which stream part
/// owns its state, and whether it repeats text already delivered.
struct Target {
    path: String,
    state: String,
    cumulative: bool,
}

/// Protocol identity gathered while descending into one event.
#[derive(Clone, Default)]
struct StateCtx {
    choice: Option<String>,
    block: Option<String>,
}

/// Keys the walker descends into; any other key's subtree is not prose.
const KEYS: &[&str] = &[
    "choices", "delta", "message", "content", "text", "refusal", "output", "response", "part",
    "item",
];

fn go(value: &Value, path: &mut Vec<Seg>, out: &mut Vec<Target>, ctx: &StateCtx) {
    match value {
        Value::Object(map) => {
            let mut ctx = ctx.clone();
            if let Some(position) = choice_position(path) {
                let index = map
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                ctx.choice = Some(index.to_string());
            }
            if map.get("type").and_then(Value::as_str) == Some("content_block_delta") {
                if let Some(index) = map.get("index").and_then(Value::as_u64) {
                    ctx.block = Some(index.to_string());
                }
            }
            let kind = map.get("type").and_then(Value::as_str);
            // OpenAI Responses: the event `type` names its prose string.
            let named = match kind {
                Some("response.output_text.delta" | "response.refusal.delta") => {
                    Some(("delta", false))
                }
                Some("response.output_text.done") => Some(("text", true)),
                Some("response.refusal.done") => Some(("refusal", true)),
                _ => None,
            };
            if let Some((key, cumulative)) = named {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    if !text.is_empty() {
                        let mut p = path.clone();
                        p.push(Seg::Key(key));
                        out.push(Target {
                            path: encode(&p),
                            state: responses_state(map, key),
                            cumulative,
                        });
                    }
                }
            }
            for (key, child) in map {
                let Some(&name) = KEYS.iter().find(|k| **k == key.as_str()) else {
                    continue;
                };
                if prose_child(path, name, map) {
                    if let Value::String(text) = child {
                        // Every prose event feeds the state, banned or not:
                        // a quote, a fence or a held name prefix can begin in
                        // one event and be decided by a later one.
                        if !text.is_empty() {
                            let mut p = path.clone();
                            p.push(Seg::Key(name));
                            out.push(Target {
                                path: encode(&p),
                                state: state_key(path, name, &ctx),
                                cumulative: is_cumulative(&p),
                            });
                        }
                    }
                } else {
                    path.push(Seg::Key(name));
                    go(child, path, out, &ctx);
                    path.pop();
                }
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                path.push(Seg::Idx(index));
                go(child, path, out, ctx);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Position of an object inside the `choices` array, used only when the
/// protocol index is absent.
fn choice_position(path: &[Seg]) -> Option<usize> {
    let len = path.len();
    if len < 2 || path[len - 2] != Seg::Key("choices") {
        return None;
    }
    match path[len - 1] {
        Seg::Idx(index) => Some(index),
        _ => None,
    }
}

/// State identity of a Responses incremental string. `item_id` is stable;
/// the two indices keep refusal and text parts apart when an id is absent.
fn responses_state(map: &serde_json::Map<String, Value>, key: &str) -> String {
    let scalar = |name: &str| {
        map.get(name)
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| value.as_u64().map(|n| n.to_string()))
                    .unwrap_or_else(|| "-".to_string())
            })
            .unwrap_or_else(|| "-".to_string())
    };
    format!(
        "responses/{}/{}/{}/{key}",
        scalar("item_id"),
        scalar("output_index"),
        scalar("content_index")
    )
}

/// State identity of a prose string. Rewrite paths use this event's array
/// positions; state keys use the protocol's own choice or block identity.
fn state_key(path: &[Seg], name: &str, ctx: &StateCtx) -> String {
    if matches!(path.last(), Some(Seg::Key("delta"))) {
        if matches!(name, "content" | "refusal") {
            let choice = ctx.choice.as_deref().unwrap_or("-");
            return format!("chat/{choice}/{name}");
        }
        if name == "text" {
            let block = ctx.block.as_deref().unwrap_or("-");
            return format!("anthropic/{block}/text");
        }
    }
    format!("path/{}/{}", encode(path), name)
}

/// Whether `path` + `name` is a prose string rather than a container.
fn prose_child(path: &[Seg], name: &str, map: &serde_json::Map<String, Value>) -> bool {
    let second = path.len().checked_sub(2).and_then(|i| path.get(i));
    match (path.last(), name) {
        // A root string named `content` is prose; an Anthropic content array
        // is a container and must be descended into.
        (None, "content") => map.get("content").is_some_and(Value::is_string),
        (Some(Seg::Key("delta")), "text") => {
            map.get("type").and_then(Value::as_str) == Some("text_delta")
        }
        (Some(Seg::Key("delta")), "content" | "refusal") => true,
        (Some(Seg::Key("message")), "content" | "refusal") => true,
        (Some(Seg::Key("part")), "text" | "refusal") => true,
        (Some(Seg::Idx(_)), "text" | "refusal") => {
            matches!(second, Some(Seg::Key("content")))
        }
        _ => false,
    }
}

fn is_cumulative(path: &[Seg]) -> bool {
    path.iter().any(|s| {
        matches!(
            s,
            Seg::Key("response") | Seg::Key("part") | Seg::Key("item")
        )
    })
}

fn encode(path: &[Seg]) -> String {
    path.iter()
        .map(|s| match s {
            Seg::Key(k) => k.to_string(),
            Seg::Idx(i) => i.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Replaces the string literals at `targets` in `data`. Only a changed
/// literal is re-encoded, so every other byte of the event, including key
/// order, is preserved.
fn rewrite(
    data: &str,
    targets: &[Target],
    f: &mut dyn FnMut(&Target, &str) -> Option<String>,
) -> Option<String> {
    let mut out = String::with_capacity(data.len());
    let mut copied = 0;
    let mut changed = false;
    let mut visit = |start: usize, end: usize, path: &str| {
        let Some(target) = targets.iter().find(|target| target.path == path) else {
            return;
        };
        let Ok(text) = serde_json::from_str::<String>(&data[start..end]) else {
            return;
        };
        if let Some(new) = f(target, &text) {
            out.push_str(&data[copied..start]);
            out.push_str(&serde_json::to_string(&new).unwrap_or_default());
            copied = end;
            changed = true;
        }
    };
    let bytes = data.as_bytes();
    let mut i = skip_ws(bytes, 0);
    value(data, bytes, &mut i, &mut Vec::new(), &mut visit);
    if !changed {
        return None;
    }
    out.push_str(&data[copied..]);
    Some(out)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// Walks one JSON value, reporting each string literal's byte range and path.
fn value(
    data: &str,
    bytes: &[u8],
    i: &mut usize,
    path: &mut Vec<Seg>,
    literal: &mut dyn FnMut(usize, usize, &str),
) {
    match bytes.get(*i) {
        Some(b'{') => {
            *i = skip_ws(bytes, *i + 1);
            if bytes.get(*i) == Some(&b'}') {
                *i += 1;
                return;
            }
            loop {
                let start = *i;
                string(bytes, i);
                let Ok(key) = serde_json::from_str::<String>(&data[start..*i]) else {
                    return;
                };
                *i = skip_ws(bytes, *i);
                *i = skip_ws(bytes, *i + 1); // ':'
                match KEYS.iter().find(|k| **k == key) {
                    Some(&name) => {
                        path.push(Seg::Key(name));
                        value(data, bytes, i, path, literal);
                        path.pop();
                    }
                    None => skip_value(bytes, i),
                }
                *i = skip_ws(bytes, *i);
                match bytes.get(*i) {
                    Some(b',') => *i = skip_ws(bytes, *i + 1),
                    _ => {
                        *i += 1; // '}'
                        return;
                    }
                }
            }
        }
        Some(b'[') => {
            *i = skip_ws(bytes, *i + 1);
            if bytes.get(*i) == Some(&b']') {
                *i += 1;
                return;
            }
            for index in 0.. {
                path.push(Seg::Idx(index));
                value(data, bytes, i, path, literal);
                path.pop();
                *i = skip_ws(bytes, *i);
                match bytes.get(*i) {
                    Some(b',') => *i = skip_ws(bytes, *i + 1),
                    _ => {
                        *i += 1; // ']'
                        return;
                    }
                }
            }
        }
        Some(b'"') => {
            let start = *i;
            string(bytes, i);
            literal(start, *i, &encode(path));
        }
        _ => skip_value(bytes, i),
    }
}

/// Advances past any value under a key that is not prose: a nested object
/// or array is walked so that its own commas and brackets do not end it.
fn skip_value(bytes: &[u8], i: &mut usize) {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    while let Some(&b) = bytes.get(*i) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => return,
                _ => {}
            }
        }
        *i += 1;
    }
}

/// Advances past a string literal, honouring escapes.
fn string(bytes: &[u8], i: &mut usize) {
    *i += 1; // opening quote
    while let Some(&b) = bytes.get(*i) {
        *i += 1;
        if b == b'\\' {
            *i += 1;
        } else if b == b'"' {
            break;
        }
    }
}

/// `text` without its first character, which is a banned multi-byte one.
fn skip_first_char(text: &str) -> &str {
    &text[text.chars().next().map_or(0, |c| c.len_utf8())..]
}

/// Prose state for one content path.
struct ProseFilter {
    names: Vec<String>,
    mode: Mode,
    /// Banned characters held back because they may start an allowed name.
    pending: String,
    /// Spaces since the latest line start; `usize::MAX` means not a line
    /// prefix. CommonMark allows up to three spaces before a fence.
    line_indent: usize,
    /// Length of the mark run being counted (`` ` `` or `~`).
    run: usize,
    /// Whether the run being counted started at a line start, where three
    /// or more marks open a fence instead of an inline span.
    at_line_start: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Prose,
    /// Inside `"`/`“”`/`‘’`/`「」`/`『』`: nothing is removed or held.
    Quote {
        close: char,
    },
    /// A run of `ch` is growing; whether it opens code is decided when it ends.
    MarkRun {
        ch: char,
    },
    /// Inside an inline code span; a run of exactly `len` marks closes it.
    CodeSpan {
        len: usize,
    },
    /// Inside a fenced block; a line starting with `len` or more `ch` closes it.
    Fence {
        ch: char,
        len: usize,
    },
}

const OPEN_QUOTES: &[char] = &['"', '“', '‘', '「', '『'];
const FENCE_MIN: usize = 3;

fn matching_close_quote(open: char) -> char {
    match open {
        '“' => '”',
        '‘' => '’',
        '「' => '」',
        '『' => '』',
        _ => '"',
    }
}

impl ProseFilter {
    fn new(names: Vec<String>) -> Self {
        Self {
            names,
            mode: Mode::Prose,
            pending: String::new(),
            line_indent: 0,
            run: 0,
            at_line_start: false,
        }
    }

    /// Feeds `text`; returns what is delivered now and how many characters
    /// were removed.
    fn push(&mut self, text: &str) -> (String, u64) {
        let mut out = String::with_capacity(text.len());
        let mut dropped = 0;
        for c in text.chars() {
            let kept = if self.mode == Mode::Prose {
                self.prose(c)
            } else if self.forwarded(c) {
                // Inside a quote or code: delivered as it is.
                (c.to_string(), 0)
            } else {
                // The mark run that seemed to open code did not: this
                // character is prose.
                self.prose(c)
            };
            out.push_str(&kept.0);
            dropped += kept.1;
            self.line_indent = if c == '\n' {
                0
            } else if c == ' ' && self.line_indent < usize::MAX {
                self.line_indent.saturating_add(1)
            } else {
                usize::MAX
            };
        }
        (out, dropped)
    }

    /// Updates quote, span and fence state for a character that arrives
    /// while a quote or code is open. Returns whether the character belongs
    /// to that quote or code; `false` means the state closed before it.
    fn forwarded(&mut self, c: char) -> bool {
        match self.mode {
            Mode::Prose => false,
            Mode::Quote { close } => {
                if c == close {
                    self.mode = Mode::Prose;
                }
                true
            }
            Mode::MarkRun { ch } => {
                if c == ch {
                    self.run += 1;
                    return true;
                }
                let (run, at_line_start) = (self.run, self.at_line_start);
                self.open_code(ch, run, at_line_start);
                // The character that ended the run opens no code of its
                // own: it is inside the code only when the run opened one.
                self.mode != Mode::Prose
            }
            Mode::CodeSpan { len } => {
                if c == '`' {
                    self.run += 1;
                    if self.run == len {
                        self.mode = Mode::Prose;
                    }
                } else {
                    self.run = 0;
                }
                true
            }
            Mode::Fence { ch, len } => {
                if c == ch && (self.line_indent <= 3 || self.run > 0) {
                    self.run += 1;
                    if self.run >= len {
                        self.mode = Mode::Prose;
                        self.run = 0;
                    }
                } else {
                    self.run = 0;
                }
                true
            }
        }
    }

    /// A run of `run` marks ended: three or more at a line start open a
    /// fence, any other run opens an inline span.
    fn open_code(&mut self, ch: char, run: usize, at_line_start: bool) {
        self.run = 0;
        if run >= FENCE_MIN && at_line_start {
            self.mode = Mode::Fence { ch, len: run };
        } else if ch == '`' {
            self.mode = Mode::CodeSpan { len: run };
        } else {
            self.mode = Mode::Prose;
        }
    }

    /// Processes one character of prose.
    fn prose(&mut self, c: char) -> (String, u64) {
        if c == '`' || c == '~' {
            let (kept, removed) = self.settle_all();
            self.mode = Mode::MarkRun { ch: c };
            self.run = 1;
            self.at_line_start = self.line_indent <= 3;
            return (kept + &c.to_string(), removed);
        }
        if OPEN_QUOTES.contains(&c) {
            let (kept, removed) = self.settle_all();
            self.mode = Mode::Quote {
                close: matching_close_quote(c),
            };
            return (kept + &c.to_string(), removed);
        }
        // While a name candidate is open, an alphanumeric character may
        // still belong to a mixed-script name (for example `東京AI`). Try
        // that extension before treating the character as ordinary prose.
        if !self.pending.is_empty() && c.is_alphanumeric() {
            let candidate = format!("{}{c}", self.pending);
            if self.names.iter().any(|n| n.starts_with(&candidate)) {
                return self.hold_candidate(candidate);
            }
            if self.names.iter().any(|n| n == &self.pending) {
                // A shorter listed name was held only because it also
                // prefixes a longer one. Now that the longer name missed,
                // deliver the shorter name before processing this character.
                let pending = std::mem::take(&mut self.pending);
                let (kept, removed) = self.prose(c);
                return (pending + &kept, removed);
            }
        }
        if !is_banned(c) {
            let (kept, removed) = self.settle_all();
            return (kept + &c.to_string(), removed);
        }
        // Banned: hold it only while it can begin an allowed name.
        let candidate = format!("{}{c}", self.pending);
        if !self.names.iter().any(|n| n.starts_with(&candidate)) {
            if self.pending.is_empty() {
                return (String::new(), 1);
            }
            // Mismatch: remove the first held character, then process the
            // rest by the same rule so no new run of banned characters stalls.
            self.pending.clear();
            let (kept, removed) = self.push_prose(skip_first_char(&candidate));
            return (kept, removed + 1);
        }
        self.hold_candidate(candidate)
    }

    /// Holds a candidate that still prefixes a listed name, or delivers it
    /// when it is complete and cannot grow into a longer listed name.
    fn hold_candidate(&mut self, candidate: String) -> (String, u64) {
        let complete = self.names.iter().any(|n| n == &candidate);
        let longer = self
            .names
            .iter()
            .any(|n| n.starts_with(&candidate) && n.chars().count() > candidate.chars().count());
        if complete && !longer {
            self.pending.clear();
            return (candidate, 0);
        }
        if candidate.chars().count() >= CHAR_FILTER_NAME_MAX_CHARS {
            // The name limit was reached without a match: the first held
            // character cannot belong to a name.
            self.pending = skip_first_char(&candidate).to_string();
            return (String::new(), 1);
        }
        self.pending = candidate;
        (String::new(), 0)
    }

    /// Feeds prose characters that are already known to be banned.
    fn push_prose(&mut self, text: &str) -> (String, u64) {
        let mut out = String::new();
        let mut dropped = 0;
        for c in text.chars() {
            let (kept, removed) = self.prose(c);
            out.push_str(&kept);
            dropped += removed;
        }
        (out, dropped)
    }

    /// A character that cannot continue a name arrives: a held prefix is
    /// kept when it is exactly a name, otherwise its first character is
    /// removed and the rest is processed by the same rule.
    fn settle(&mut self) -> (String, u64) {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return (pending, 0);
        }
        if self.names.iter().any(|n| n == &pending) {
            return (pending, 0);
        }
        let (kept, removed) = self.push_prose(skip_first_char(&pending));
        (kept, removed + 1)
    }

    /// Settles a held run with the arriving non-banned character. Re-checking
    /// the rest of a mismatch can itself leave a name prefix; that prefix is
    /// decided by the same arriving character, so no banned character is
    /// reordered behind it.
    fn settle_all(&mut self) -> (String, u64) {
        let mut out = String::new();
        let mut removed = 0;
        loop {
            let (kept, dropped) = self.settle();
            out.push_str(&kept);
            removed += dropped;
            if self.pending.is_empty() {
                return (out, removed);
            }
        }
    }

    /// End of a complete string: settle what is held. An exact name is
    /// returned so a complete body or cumulative copy can deliver it; an
    /// incomplete run is re-checked by the usual mismatch rule.
    fn finish_text(&mut self) -> (String, u64) {
        self.settle_all()
    }

    /// End of stream: a name prefix still held was never completed, so it
    /// is removed. Any exact text this settles cannot be emitted here because
    /// stream finalization has no event of its own.
    fn finish(&mut self) -> u64 {
        self.finish_text().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(part: &str) -> String {
        serde_json::json!({"choices":[{"index":0,"delta":{"content":part}}]}).to_string()
    }

    fn text(data: &str) -> String {
        serde_json::from_str::<Value>(data).unwrap()["choices"][0]["delta"]["content"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Streams `parts` as chat deltas and joins the delivered content.
    fn stream(names: &[&str], parts: &[&str]) -> String {
        let mut f = CharFilter::new(names, Arc::default());
        let mut out = String::new();
        for part in parts {
            out.push_str(&text(
                &f.filter_event(&event(part)).unwrap_or_else(|| event(part)),
            ));
        }
        f.finish();
        out
    }

    #[test]
    fn a_rule_applies_to_its_models_or_its_key_and_off_otherwise() {
        let rule = |models: &[&str], keys: &[usize]| CharFilterRule {
            models: models.iter().map(|s| s.to_string()).collect(),
            keys: keys.iter().copied().collect(),
            names: vec!["闲鱼".into()].into(),
        };
        let rules = vec![rule(&["glm-*"], &[]), rule(&[], &[7])];
        assert_eq!(select(&rules, "glm-4", 0), Some(vec!["闲鱼"]));
        assert_eq!(select(&rules, "other", 7), Some(vec!["闲鱼"]));
        assert!(select(&rules, "other", 0).is_none());
        assert!(select(&[], "glm-4", 7).is_none());
    }

    #[test]
    fn banned_ranges_cover_ideographs_kana_cyrillic_only() {
        for c in [
            '中',
            '漢',
            '魚',
            '闲',
            'あ',
            'カ',
            'ｱ',
            'а',
            'Я',
            '\u{20000}',
        ] {
            assert!(is_banned(c), "{c}");
        }
        for c in ['한', '글', 'ㅏ', '1', '.', '。', '😀', 'a', 'Z', '「', '”'] {
            assert!(!is_banned(c), "{c}");
        }
    }

    #[test]
    fn prose_loses_banned_characters_and_keeps_the_rest() {
        assert_eq!(
            stream(&[], &["안녕하세요 中문자 こんにちは Привет 😀 ok"]),
            "안녕하세요 문자   😀 ok"
        );
    }

    #[test]
    fn quotes_and_inline_code_pass_untouched() {
        let out = stream(
            &[],
            &["앞 \"중문 뒤\" 그리고 `코드 한자` 그리고 “原文” 끝 中"],
        );
        assert_eq!(out, "앞 \"중문 뒤\" 그리고 `코드 한자` 그리고 “原文” 끝 ");
    }

    #[test]
    fn a_fence_split_across_events_passes_and_closes() {
        let out = stream(&[], &["설명\n``", "`rust\n중문 코드\n``", "`\n뒤 中"]);
        assert_eq!(out, "설명\n```rust\n중문 코드\n```\n뒤 ");
    }

    #[test]
    fn an_allowed_name_is_kept_whole_across_events() {
        assert_eq!(
            stream(&["闲鱼"], &["가격은 闲", "鱼 입니다"]),
            "가격은 闲鱼 입니다"
        );
        assert_eq!(stream(&["闲鱼"], &["闲鱼 입니다"]), "闲鱼 입니다");
    }

    #[test]
    fn a_similar_name_not_listed_is_removed_without_stalling() {
        assert_eq!(stream(&["闲鱼"], &["闲", "好 中人"]), " ");
        assert_eq!(stream(&["闲鱼"], &["闲闲闲闲鱼"]), "闲鱼");
    }

    #[test]
    fn an_overlapping_name_prefix_survives_a_failed_longer_match() {
        assert_eq!(stream(&["北京", "北京市"], &["北京好"]), "北京");
    }

    #[test]
    fn a_mixed_script_allowed_name_is_kept_whole() {
        assert_eq!(stream(&["東京AI"], &["東京AI"]), "東京AI");
        assert_eq!(stream(&["東京AI"], &["東", "京A", "I"]), "東京AI");
        assert_eq!(stream(&["東京AI"], &["東京AX"]), "AX");
    }

    /// 불일치하면 첫 금지 글자만 제거하고 남은 글자는 같은 규칙으로 다시
    /// 검사해 즉시 처리한다. 목록 대조에 실패한 뒤 이어지는 다음 금지
    /// 글자도 일반 문장으로 전송되지 않아야 한다.
    #[test]
    fn after_a_failed_look_ahead_no_following_banned_character_leaks_and_the_korean_text_behind_it_is_complete(
    ) {
        assert_eq!(stream(&["闲鱼"], &["闲好中", "한글"]), "한글");
        assert_eq!(
            stream(&["闲中鱼", "中", "中文"], &["闲", "中", "한글"]),
            "中한글"
        );
    }

    #[test]
    fn a_name_prefix_is_decided_at_punctuation_space_and_stream_end() {
        assert_eq!(stream(&["闲鱼"], &["闲"]), "");
        assert_eq!(stream(&["闲鱼"], &["闲,"]), ",");
        assert_eq!(stream(&["闲鱼"], &["闲 "]), " ");
        assert_eq!(stream(&["闲鱼"], &["闲`x`"]), "`x`");
        assert_eq!(stream(&["闲鱼"], &["闲\"x\""]), "\"x\"");
    }

    #[test]
    fn eight_character_boundary() {
        let name = "一二三四五六七八";
        assert_eq!(stream(&[name], &[name]), name);
        // A ninth banned character starts no name and is removed at once.
        assert_eq!(stream(&[name], &["一二三四五六七八九"]), name);
        // What follows a complete name is judged on its own.
        assert_eq!(stream(&["一二三"], &["一二三四五六七八"]), "一二三");
    }

    #[test]
    fn a_banned_character_that_starts_no_name_is_removed_at_once() {
        assert_eq!(stream(&["闲鱼"], &["中"]), "");
        assert_eq!(stream(&[], &["中"]), "");
    }

    #[test]
    fn json_transport_quotes_are_not_content_quotes() {
        // The quotes that wrap the JSON string are transport, not content:
        // the prose they carry is filtered as ordinary prose.
        let data = r#"{"choices":[{"index":0,"delta":{"content":"He said 中 ok"}}]}"#;
        let mut f = CharFilter::new(&[], Arc::default());
        let out = f.filter_event(data).unwrap();
        assert_eq!(text(&out), "He said  ok");
        // A quote that survives decoding is content and protects its text.
        let mut f = CharFilter::new(&[], Arc::default());
        let data = r#"{"choices":[{"index":0,"delta":{"content":"He said \"中\" ok"}}]}"#;
        assert!(f.filter_event(data).is_none(), "quoted text is not changed");
    }

    #[test]
    fn escapes_are_decoded_and_the_rest_of_the_event_is_untouched() {
        let data = r#"{"id":"x","choices":[{"index":0,"delta":{"content":"a \u4e2d b","role":null},"z":1}]}"#;
        let mut f = CharFilter::new(&[], Arc::default());
        let out = f.filter_event(data).unwrap();
        assert_eq!(text(&out), "a  b");
        assert!(
            out.starts_with(
                r#"{"id":"x","choices":[{"index":0,"delta":{"content":"a  b","role":null},"z":1}]}"#
            ),
            "{out}"
        );
    }

    #[test]
    fn tool_arguments_names_and_structured_output_are_untouched() {
        let mut f = CharFilter::new(&[], Arc::default());
        for data in [
            serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"중문","arguments":"{\"a\":\"中\"}"}}]}}]}).to_string(),
            serde_json::json!({"type":"response.function_call_arguments.delta","delta":"中"}).to_string(),
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"中\":1}"}}).to_string(),
            serde_json::json!({"choices":[{"index":0,"delta":{"structured": {"a":"中"}}}]}).to_string(),
        ] {
            assert!(f.filter_event(&data).is_none(), "{data}");
        }
    }

    #[test]
    fn anthropic_text_delta_is_prose() {
        let mut f = CharFilter::new(&[], Arc::default());
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"안 中"}}"#;
        let out = f.filter_event(data).unwrap();
        assert_eq!(
            out,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"안 "}}"#
        );
    }

    #[test]
    fn cumulative_events_are_filtered_but_not_counted() {
        let counts = Arc::default();
        let mut f = CharFilter::new(&[], Arc::clone(&counts));
        f.filter_event(r#"{"type":"response.output_text.delta","delta":"中"}"#);
        let done = r#"{"type":"response.output_text.done","text":"中"}"#;
        assert_eq!(
            f.filter_event(done).unwrap(),
            r#"{"type":"response.output_text.done","text":""}"#
        );
        let complete = r#"{"type":"response.completed","response":{"id":"r","output":[{"type":"message","content":[{"type":"output_text","text":"中!"}]}]}}"#;
        assert_eq!(
            f.filter_event(complete).unwrap(),
            r#"{"type":"response.completed","response":{"id":"r","output":[{"type":"message","content":[{"type":"output_text","text":"!"}]}]}}"#
        );
        f.finish();
        assert_eq!(counts.removed_chars.load(Ordering::Relaxed), 1);
        assert_eq!(counts.violating_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cumulative_and_complete_copies_deliver_an_exact_overlapping_name_at_their_end() {
        let mut cumulative_filter = CharFilter::new(&["北京", "北京市"], Arc::default());
        let cumulative = serde_json::json!({"type":"response.output_text.done","item_id":"i","output_index":0,"content_index":0,"text":"北京"})
            .to_string();
        let out = cumulative_filter
            .filter_event(&cumulative)
            .unwrap_or(cumulative);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["text"],
            Value::String("北京".into())
        );

        let mut complete_filter = CharFilter::new(&["北京", "北京市"], Arc::default());
        let body = serde_json::json!({"choices":[{"index":0,"message":{"role":"assistant","content":"北京"}}]})
            .to_string();
        let out = complete_filter.filter_complete(&body).unwrap_or(body);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["choices"][0]["message"]["content"],
            Value::String("北京".into())
        );
    }

    #[test]
    fn a_complete_body_is_filtered_and_counted_once() {
        let counts = Arc::default();
        let mut f = CharFilter::new(&[], Arc::clone(&counts));
        let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"안 中中"},"finish_reason":"stop"}]}"#;
        assert_eq!(
            f.filter_complete(body).unwrap(),
            r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"안 "},"finish_reason":"stop"}]}"#
        );
        f.finish();
        assert_eq!(counts.removed_chars.load(Ordering::Relaxed), 2);
        assert_eq!(counts.violating_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn finish_is_idempotent_and_counts_a_request_once() {
        let counts = Arc::default();
        let mut f = CharFilter::new(&[], Arc::clone(&counts));
        f.filter_event(&event("中中"));
        f.finish();
        f.finish();
        assert_eq!(counts.removed_chars.load(Ordering::Relaxed), 2);
        assert_eq!(counts.violating_requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_event_without_prose_or_without_banned_characters_is_untouched() {
        let mut f = CharFilter::new(&[], Arc::default());
        assert!(f
            .filter_event(r#"{"choices":[{"index":0,"delta":{"content":"한글"}}]}"#)
            .is_none());
        assert!(f.filter_event("[DONE]").is_none());
        assert!(f
            .filter_event(r#"{"choices":[],"usage":{"total_tokens":1}}"#)
            .is_none());
    }

    #[test]
    fn choices_keep_separate_state() {
        let mut f = CharFilter::new(&[], Arc::default());
        let data = r#"{"choices":[{"index":0,"delta":{"content":"\"中"}},{"index":1,"delta":{"content":"中\""}}]}"#;
        let out = f.filter_event(data).unwrap();
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["choices"][0]["delta"]["content"], "\"中");
        assert_eq!(value["choices"][1]["delta"]["content"], "\"");
    }

    #[test]
    fn anthropic_complete_content_array_is_prose() {
        let mut f = CharFilter::new(&[], Arc::default());
        let body = r#"{"type":"message","content":[{"type":"text","text":"안 中"}]}"#;
        assert_eq!(
            f.filter_complete(body).unwrap(),
            r#"{"type":"message","content":[{"type":"text","text":"안 "}]}"#
        );
    }

    #[test]
    fn responses_completion_part_and_item_copies_are_filtered_but_not_counted() {
        let counts = Arc::default();
        let mut f = CharFilter::new(&[], Arc::clone(&counts));
        f.filter_event(r#"{"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"中"}"#);
        let part = r#"{"type":"response.content_part.done","item_id":"m","output_index":0,"content_index":0,"part":{"type":"output_text","text":"中!"}}"#;
        assert_eq!(
            f.filter_event(part).unwrap(),
            r#"{"type":"response.content_part.done","item_id":"m","output_index":0,"content_index":0,"part":{"type":"output_text","text":"!"}}"#
        );
        let item = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"中!"}]}}"#;
        assert_eq!(
            f.filter_event(item).unwrap(),
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"!"}]}}"#
        );
        f.finish();
        assert_eq!(counts.removed_chars.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn responses_items_keep_separate_state() {
        let mut f = CharFilter::new(&[], Arc::default());
        f.filter_event(
            r#"{"type":"response.output_text.delta","item_id":"a","output_index":0,"content_index":0,"delta":"\""}"#,
        );
        let second = r#"{"type":"response.output_text.delta","item_id":"b","output_index":1,"content_index":0,"delta":"中"}"#;
        assert_eq!(
            f.filter_event(second).unwrap(),
            r#"{"type":"response.output_text.delta","item_id":"b","output_index":1,"content_index":0,"delta":""}"#
        );
    }

    #[test]
    fn anthropic_blocks_keep_separate_state() {
        let mut f = CharFilter::new(&[], Arc::default());
        f.filter_event(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"\""}}"#,
        );
        let second =
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"中"}}"#;
        assert_eq!(
            f.filter_event(second).unwrap(),
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":""}}"#
        );
    }

    #[test]
    fn chat_choices_use_the_protocol_index_not_the_array_position() {
        let mut f = CharFilter::new(&[], Arc::default());
        f.filter_event(r#"{"choices":[{"index":1,"delta":{"content":"\""}}]}"#);
        let second = r#"{"choices":[{"index":2,"delta":{"content":"中"}}]}"#;
        assert_eq!(
            f.filter_event(second).unwrap(),
            r#"{"choices":[{"index":2,"delta":{"content":""}}]}"#
        );
    }

    #[test]
    fn katakana_middle_dot_is_punctuation_and_is_kept() {
        assert_eq!(stream(&[], &["가・中"]), "가・");
    }

    #[test]
    fn only_the_matching_quote_closes_a_quote() {
        assert_eq!(
            stream(&[], &["「앞 “인용” 중 문」 뒤 中"]),
            "「앞 “인용” 중 문」 뒤 "
        );
    }

    #[test]
    fn an_indented_closing_fence_still_closes_the_code_block() {
        assert_eq!(
            stream(&[], &["```\n중\n  ```\n뒤 中"]),
            "```\n중\n  ```\n뒤 "
        );
    }

    #[test]
    fn metrics_snapshot_holds_fingerprints_not_keys() {
        let metrics = Metrics::default();
        let model: Arc<str> = Arc::from("glm-4");
        let key: Arc<str> = Arc::from("key_abc");
        metrics.row(&model, &key);
        assert_eq!(
            metrics.snapshot(),
            vec![
                serde_json::json!({"model":"glm-4","key":"key_abc","violating_requests":0,"removed_chars":0})
            ]
        );
    }
}
