//! ModelHub native Responses compatibility for Codex browser completion markers.
//!
//! Codex's Browser plugin emits a standalone `::browser-complete{...}` directive
//! as assistant commentary. ModelHub may return that assistant message without
//! the `phase` field (or with a non-commentary phase). Codex then treats the
//! visible assistant text as the final answer, which ends the turn after the
//! browser work has only been marked complete.
//!
//! This adapter splits valid marker lines out of ModelHub assistant messages as
//! `commentary` while preserving the rest of the message. It rebuilds the
//! streaming item lifecycle for rewritten messages so item IDs, deltas, and the
//! final `response.completed.output` remain consistent for the Codex client and
//! for ModelHub checkpoint hashing.

use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Map, Value};

use crate::app_config::AppType;
use crate::provider::Provider;
use crate::proxy::handler_context::RequestContext;
use crate::proxy::sse::{append_utf8_safe, strip_sse_field, take_sse_block};

use super::codex_responses_sse::sse_event;

const BROWSER_COMPLETE_PREFIX: &str = "::browser-complete{";
const MODELHUB_MESSAGE_ID_SUFFIX: &str = "__mh";

/// Whether a request targets a ModelHub native Responses output.
pub(crate) fn should_normalize_modelhub_response(ctx: &RequestContext) -> bool {
    should_normalize_modelhub_codex_responses(&ctx.app_type, &ctx.request_endpoint, &ctx.provider)
}

fn should_normalize_modelhub_codex_responses(
    app_type: &AppType,
    endpoint: &str,
    provider: &Provider,
) -> bool {
    let path = endpoint
        .split_once('?')
        .map(|(path, _)| path)
        .unwrap_or(endpoint);

    !path.ends_with("/compact")
        && crate::proxy::forwarder::is_modelhub_codex_responses_route(app_type, endpoint, provider)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextSegment {
    text: String,
    marker: bool,
}

#[derive(Debug, Default)]
struct MarkerTextDecoder {
    pending: String,
    ordinary: bool,
    fence: Option<String>,
}

fn push_segment(segments: &mut Vec<TextSegment>, text: String, marker: bool) {
    if text.is_empty() {
        return;
    }

    if !marker {
        if let Some(last) = segments.last_mut() {
            if !last.marker {
                last.text.push_str(&text);
                return;
            }
        }
    }

    segments.push(TextSegment { text, marker });
}

impl MarkerTextDecoder {
    fn feed(&mut self, mut text: &str) -> Vec<TextSegment> {
        let mut segments = Vec::new();

        while !text.is_empty() {
            let (chunk, rest, has_newline) = match text.find('\n') {
                Some(index) => (&text[..=index], &text[index + 1..], true),
                None => (text, "", false),
            };

            if self.ordinary {
                push_segment(&mut segments, chunk.to_string(), false);
            } else {
                self.pending.push_str(chunk);

                let adjacent_end = if self.fence.is_none() {
                    browser_completion_prefix(&self.pending)
                } else {
                    None
                };
                if let Some(end) = adjacent_end {
                    if end < self.pending.len()
                        && !matches!(self.pending.as_bytes()[end], b'\n' | b'\r')
                    {
                        let pending = std::mem::take(&mut self.pending);
                        let marker = pending[..end].to_string();
                        let body = pending[end..].to_string();
                        push_segment(&mut segments, marker, true);
                        self.ordinary = true;
                        push_segment(&mut segments, body, false);
                        if has_newline {
                            self.ordinary = false;
                        }
                        text = rest;
                        continue;
                    }
                }

                if has_newline {
                    self.flush_line(&mut segments);
                } else if !self.possible_special_line() {
                    let pending = std::mem::take(&mut self.pending);
                    self.ordinary = true;
                    push_segment(&mut segments, pending, false);
                }
            }

            if has_newline {
                self.ordinary = false;
            }
            text = rest;
        }

        segments
    }

    fn finish(&mut self) -> Vec<TextSegment> {
        let mut segments = Vec::new();
        if !self.pending.is_empty() {
            self.flush_line(&mut segments);
        }
        segments
    }

    fn possible_special_line(&self) -> bool {
        let line = self.pending.trim_start_matches([' ', '\t']);
        if line.is_empty() {
            return true;
        }

        for fence in ["```", "~~~"] {
            if fence.starts_with(line) || line.starts_with(fence) {
                return true;
            }
        }

        self.fence.is_none()
            && (BROWSER_COMPLETE_PREFIX.starts_with(&self.pending)
                || self.pending.starts_with(BROWSER_COMPLETE_PREFIX))
    }

    fn flush_line(&mut self, segments: &mut Vec<TextSegment>) {
        let line = self.pending.strip_suffix('\n').unwrap_or(&self.pending);
        let marker = self.fence.is_none() && browser_completion_line(line);
        let trimmed = line.trim_start_matches([' ', '\t']);

        for fence in ["```", "~~~"] {
            if trimmed.starts_with(fence) {
                if self.fence.is_none() {
                    self.fence = Some(fence.to_string());
                } else if self.fence.as_deref() == Some(fence) {
                    self.fence = None;
                }
                break;
            }
        }

        let text = std::mem::take(&mut self.pending);
        push_segment(segments, text, marker);
    }
}

fn browser_completion_line(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(rest) = line.strip_prefix(BROWSER_COMPLETE_PREFIX) else {
        return false;
    };
    let Some(body) = rest.strip_suffix('}') else {
        return false;
    };
    let Some(title) = body.strip_prefix("title=") else {
        return false;
    };

    serde_json::from_str::<String>(title).is_ok_and(|title| !title.trim().is_empty())
}

fn browser_completion_prefix(text: &str) -> Option<usize> {
    if !text.starts_with(BROWSER_COMPLETE_PREFIX) {
        return None;
    }

    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in text.bytes().enumerate().skip(BROWSER_COMPLETE_PREFIX.len()) {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b'}' {
            return browser_completion_line(&text[..=index]).then_some(index + 1);
        }
    }

    None
}

fn split_response_markers(text: &str) -> Vec<TextSegment> {
    let mut decoder = MarkerTextDecoder::default();
    let mut segments = decoder.feed(text);
    for segment in decoder.finish() {
        push_segment(&mut segments, segment.text, segment.marker);
    }
    segments
}

fn set_phase(item: &mut Map<String, Value>, phase: Option<&str>) {
    if let Some(phase) = phase {
        item.insert("phase".to_string(), Value::String(phase.to_string()));
    } else {
        item.remove("phase");
    }
}

fn message_text_part(item: &Value) -> Option<(String, String)> {
    if item.get("type").and_then(Value::as_str) != Some("message")
        || item.get("role").and_then(Value::as_str) != Some("assistant")
        || item.get("phase").and_then(Value::as_str) == Some("commentary")
    {
        return None;
    }

    let Some(content) = item.get("content") else {
        return Some((String::new(), "output_text".to_string()));
    };
    if content.is_null() {
        return Some((String::new(), "output_text".to_string()));
    }
    let parts = content.as_array()?;
    if parts.is_empty() {
        return Some((String::new(), "output_text".to_string()));
    }
    if parts.len() != 1 {
        return None;
    }

    let part = &parts[0];
    let part_type = part.get("type").and_then(Value::as_str)?;
    if part_type != "output_text" && part_type != "text" {
        return None;
    }
    let text = part.get("text").and_then(Value::as_str)?.to_string();
    Some((text, part_type.to_string()))
}

fn message_id(item: &Value, upstream_output_index: u64) -> String {
    item.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("msg_modelhub_{upstream_output_index}"))
}

fn split_message_item(item: &Value, upstream_output_index: u64) -> Option<Vec<Value>> {
    let (text, part_type) = message_text_part(item)?;
    let segments = split_response_markers(&text);
    if !segments.iter().any(|segment| segment.marker) {
        return None;
    }

    let base_id = message_id(item, upstream_output_index);
    let mut items = Vec::with_capacity(segments.len());
    for (index, segment) in segments.into_iter().enumerate() {
        let mut message = item.clone();
        let id = if index == 0 {
            base_id.clone()
        } else {
            format!("{base_id}{MODELHUB_MESSAGE_ID_SUFFIX}{index}")
        };

        let original_phase = message
            .get("phase")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(object) = message.as_object_mut() {
            object.insert("id".to_string(), Value::String(id));
            object.insert(
                "content".to_string(),
                json!([{ "type": part_type, "text": segment.text }]),
            );
            object.remove("encrypted_content");
            set_phase(
                object,
                if segment.marker {
                    Some("commentary")
                } else {
                    original_phase.as_deref()
                },
            );
        }
        items.push(message);
    }

    Some(items)
}

fn message_content_text(item: &Value) -> Option<String> {
    let content = item.get("content")?.as_array()?;
    let parts = content
        .iter()
        .filter_map(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("output_text" | "text")
            )
            .then(|| part.get("text").and_then(Value::as_str))
            .flatten()
        })
        .collect::<String>();
    Some(parts)
}

#[derive(Debug, Clone, Copy, Default)]
struct BrowserMarkerContinuation {
    saw_marker_commentary: bool,
    saw_terminal_output: bool,
}

impl BrowserMarkerContinuation {
    fn observe_item(&mut self, item: &Value) {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {}
            Some("message") if item.get("role").and_then(Value::as_str) == Some("assistant") => {
                let Some(text) = message_content_text(item) else {
                    self.saw_terminal_output = true;
                    return;
                };
                match item.get("phase").and_then(Value::as_str) {
                    Some("commentary") => {
                        let segments = split_response_markers(&text);
                        if !segments.is_empty() && segments.iter().all(|segment| segment.marker) {
                            self.saw_marker_commentary = true;
                        }
                    }
                    Some("partial_answer") => {}
                    _ => {
                        if !text.trim().is_empty() {
                            self.saw_terminal_output = true;
                        }
                    }
                }
            }
            _ => self.saw_terminal_output = true,
        }
    }

    fn observe_items<'a>(&mut self, items: impl IntoIterator<Item = &'a Value>) {
        for item in items {
            self.observe_item(item);
        }
    }

    fn should_continue(&self) -> bool {
        self.saw_marker_commentary && !self.saw_terminal_output
    }
}

/// Normalize a completed or non-streaming Responses body in place.
///
/// Returns `true` when at least one assistant message was split or an
/// `end_turn` flag was changed to continue a turn that emitted only a marker.
pub(crate) fn normalize_modelhub_response_output(response: &mut Value) -> bool {
    normalize_modelhub_response_output_with_observed(response, Default::default())
}

fn normalize_modelhub_response_output_with_observed(
    response: &mut Value,
    mut observed_continuation: BrowserMarkerContinuation,
) -> bool {
    let completed = response
        .get("status")
        .and_then(Value::as_str)
        .is_none_or(|status| status == "completed");
    let mut changed = false;
    if let Some(output) = response.get_mut("output").and_then(Value::as_array_mut) {
        let original = std::mem::take(output);
        let mut normalized = Vec::with_capacity(original.len());
        for (output_index, item) in original.into_iter().enumerate() {
            if let Some(parts) = split_message_item(&item, output_index as u64) {
                changed = true;
                normalized.extend(parts);
            } else {
                normalized.push(item);
            }
        }
        *output = normalized;
        observed_continuation.observe_items(output.iter());
    }
    let needs_continuation = completed && observed_continuation.should_continue();
    if needs_continuation {
        let object = response.as_object_mut().expect("response is an object");
        if object.get("end_turn") != Some(&Value::Bool(false)) {
            object.insert("end_turn".to_string(), Value::Bool(false));
            changed = true;
        }
    }
    changed
}

/// Normalize a non-streaming ModelHub response body. Returns `None` when the
/// body is unchanged or cannot be parsed, allowing callers to forward the
/// original bytes untouched.
pub(crate) fn normalize_modelhub_response_body(body: &Bytes) -> Option<Bytes> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    if !normalize_modelhub_response_output(&mut value) {
        return None;
    }
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

#[derive(Debug)]
struct OpenMessageSegment {
    item_id: String,
    output_index: u64,
    phase: Option<String>,
    marker: bool,
    text: String,
}

#[derive(Debug)]
struct ActiveMessage {
    upstream_item_id: String,
    base_item_id: String,
    part_type: String,
    template: Value,
    done_item: Option<Value>,
    original_phase: Option<String>,
    first_output_index: u64,
    segments_opened: usize,
    current: Option<OpenMessageSegment>,
    decoder: MarkerTextDecoder,
    saw_marker: bool,
    seen_text: bool,
}

impl ActiveMessage {
    fn new(
        upstream_output_index: u64,
        item: &Value,
        part_type: String,
        first_output_index: u64,
    ) -> Self {
        let base_item_id = message_id(item, upstream_output_index);
        Self {
            upstream_item_id: base_item_id.clone(),
            base_item_id,
            part_type,
            template: item.clone(),
            done_item: None,
            original_phase: item
                .get("phase")
                .and_then(Value::as_str)
                .map(str::to_string),
            first_output_index,
            segments_opened: 0,
            current: None,
            decoder: MarkerTextDecoder::default(),
            saw_marker: false,
            seen_text: false,
        }
    }

    fn feed_text(&mut self, text: &str, next_output_index: &mut u64) -> Vec<Bytes> {
        if text.is_empty() {
            return Vec::new();
        }
        self.seen_text = true;
        let segments = self.decoder.feed(text);
        self.apply_segments(segments, next_output_index)
    }

    fn apply_segments(
        &mut self,
        segments: Vec<TextSegment>,
        next_output_index: &mut u64,
    ) -> Vec<Bytes> {
        let mut events = Vec::new();

        for segment in segments {
            let needs_boundary = if segment.marker {
                self.current.is_some()
            } else {
                self.current.as_ref().is_some_and(|current| current.marker)
            };
            if needs_boundary {
                self.saw_marker |= segment.marker;
                events.extend(self.close_current());
            }
            if self.current.is_none() {
                events.extend(self.open_segment(segment.marker, next_output_index));
            }

            let current = self.current.as_mut().expect("message segment is open");
            current.text.push_str(&segment.text);
            events.push(sse_event(
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": current.item_id,
                    "output_index": current.output_index,
                    "content_index": 0,
                    "delta": segment.text,
                }),
            ));
        }

        events
    }

    fn open_segment(&mut self, marker: bool, next_output_index: &mut u64) -> Vec<Bytes> {
        let output_index = if self.segments_opened == 0 {
            self.first_output_index
        } else {
            let index = *next_output_index;
            *next_output_index += 1;
            index
        };
        let item_id = if self.segments_opened == 0 {
            self.base_item_id.clone()
        } else {
            format!(
                "{}{}{}",
                self.base_item_id, MODELHUB_MESSAGE_ID_SUFFIX, self.segments_opened
            )
        };
        let phase = if marker {
            Some("commentary".to_string())
        } else {
            self.original_phase.clone()
        };
        let part_type = self.part_type.clone();

        let mut item = self.template.clone();
        if let Some(object) = item.as_object_mut() {
            object.insert("id".to_string(), Value::String(item_id.clone()));
            object.insert("type".to_string(), Value::String("message".to_string()));
            object.insert("role".to_string(), Value::String("assistant".to_string()));
            object.insert(
                "status".to_string(),
                Value::String("in_progress".to_string()),
            );
            object.insert("content".to_string(), Value::Array(Vec::new()));
            set_phase(object, phase.as_deref());
            if self.segments_opened > 0 {
                object.remove("encrypted_content");
            }
        }

        if marker {
            self.saw_marker = true;
        }
        self.segments_opened += 1;
        self.current = Some(OpenMessageSegment {
            item_id: item_id.clone(),
            output_index,
            phase,
            marker,
            text: String::new(),
        });

        vec![
            sse_event(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": item,
                }),
            ),
            sse_event(
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": { "type": part_type, "text": "" },
                }),
            ),
        ]
    }

    fn close_current(&mut self) -> Vec<Bytes> {
        let Some(current) = self.current.take() else {
            return Vec::new();
        };

        let unsplit = !self.saw_marker && self.segments_opened == 1;
        let done_status = self
            .done_item
            .as_ref()
            .and_then(|item| item.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_string();
        let mut item = self
            .done_item
            .clone()
            .unwrap_or_else(|| self.template.clone());
        if let Some(object) = item.as_object_mut() {
            object.insert("id".to_string(), Value::String(current.item_id.clone()));
            if !unsplit {
                let part_type = self.part_type.clone();
                object.insert("type".to_string(), Value::String("message".to_string()));
                object.insert("role".to_string(), Value::String("assistant".to_string()));
                object.insert("status".to_string(), Value::String(done_status));
                object.insert(
                    "content".to_string(),
                    json!([{ "type": part_type, "text": current.text }]),
                );
                object.remove("encrypted_content");
                set_phase(object, current.phase.as_deref());
            } else if self.done_item.is_none() {
                object.insert("status".to_string(), Value::String(done_status));
                let part_type = self.part_type.clone();
                object.insert(
                    "content".to_string(),
                    json!([{ "type": part_type, "text": current.text }]),
                );
            }
        }

        let part_type = self.part_type.clone();
        vec![
            sse_event(
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "item_id": current.item_id,
                    "output_index": current.output_index,
                    "content_index": 0,
                    "text": current.text,
                }),
            ),
            sse_event(
                "response.content_part.done",
                json!({
                    "type": "response.content_part.done",
                    "item_id": current.item_id,
                    "output_index": current.output_index,
                    "content_index": 0,
                    "part": { "type": part_type, "text": current.text },
                }),
            ),
            sse_event(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": current.output_index,
                    "item": item,
                }),
            ),
        ]
    }

    fn finish(&mut self, done_item: Option<Value>, next_output_index: &mut u64) -> Vec<Bytes> {
        let mut events = Vec::new();
        if done_item.is_some() {
            self.done_item = done_item;
        }

        if !self.seen_text {
            let text = self
                .done_item
                .as_ref()
                .and_then(message_text_part)
                .map(|(text, _)| text)
                .filter(|text| !text.is_empty());
            if let Some(text) = text {
                events.extend(self.feed_text(&text, next_output_index));
            }
        }

        let pending = self.decoder.finish();
        events.extend(self.apply_segments(pending, next_output_index));
        events.extend(self.close_current());

        if self.segments_opened == 0 {
            events.extend(self.open_segment(false, next_output_index));
            events.extend(self.close_current());
        }

        events
    }
}

#[derive(Debug, Default)]
struct ModelhubResponseRewriter {
    next_output_index: u64,
    output_indexes: HashMap<u64, u64>,
    active_messages: BTreeMap<u64, ActiveMessage>,
    active_by_item_id: HashMap<String, u64>,
    observed_continuation: BrowserMarkerContinuation,
}

impl ModelhubResponseRewriter {
    fn map_output_index(&mut self, upstream_output_index: u64) -> u64 {
        if let Some(mapped) = self.output_indexes.get(&upstream_output_index) {
            return *mapped;
        }
        let mapped = self.next_output_index;
        self.next_output_index += 1;
        self.output_indexes.insert(upstream_output_index, mapped);
        mapped
    }

    fn active_message_index(&self, event: &Value) -> Option<u64> {
        if let Some(item_id) = event.get("item_id").and_then(Value::as_str) {
            if let Some(index) = self.active_by_item_id.get(item_id) {
                return Some(*index);
            }
        }
        let item_id = event
            .get("item")
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str);
        if let Some(item_id) = item_id {
            if let Some(index) = self.active_by_item_id.get(item_id) {
                return Some(*index);
            }
        }
        event
            .get("output_index")
            .and_then(Value::as_u64)
            .filter(|index| self.active_messages.contains_key(index))
    }

    fn pass_event(&mut self, kind: &str, mut event: Value, raw: Bytes) -> Bytes {
        if let Some(upstream_index) = event.get("output_index").and_then(Value::as_u64) {
            let mapped = self.map_output_index(upstream_index);
            if let Some(object) = event.as_object_mut() {
                object.insert("output_index".to_string(), json!(mapped));
            }
            sse_event(kind, event)
        } else {
            raw
        }
    }

    fn finish_message(&mut self, upstream_index: u64, done_item: Option<Value>) -> Vec<Bytes> {
        let Some(mut message) = self.active_messages.remove(&upstream_index) else {
            return Vec::new();
        };
        self.active_by_item_id.remove(&message.upstream_item_id);
        let mut next_output_index = self.next_output_index;
        let events = message.finish(done_item, &mut next_output_index);
        self.next_output_index = next_output_index;
        events
    }

    fn rewrite_block(&mut self, block: &str) -> Vec<Bytes> {
        let raw = Bytes::from(format!("{block}\n\n"));
        let mut event_name: Option<&str> = None;
        let mut data_parts: Vec<&str> = Vec::new();

        for line in block.lines() {
            if let Some(event) = strip_sse_field(line, "event") {
                event_name = Some(event.trim());
            }
            if let Some(data) = strip_sse_field(line, "data") {
                data_parts.push(data);
            }
        }

        if data_parts.is_empty() {
            return vec![raw];
        }
        let data = data_parts.join("\n");
        if data.trim() == "[DONE]" {
            return vec![raw];
        }

        let Ok(mut event) = serde_json::from_str::<Value>(&data) else {
            return vec![raw];
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .or(event_name)
            .unwrap_or_default()
            .to_string();
        if kind.is_empty() {
            return vec![raw];
        }

        if kind == "response.output_item.done" {
            if let Some(item) = event.get("item").cloned() {
                let upstream_index = event
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                if let Some(parts) = split_message_item(&item, upstream_index) {
                    self.observed_continuation.observe_items(parts.iter());
                } else {
                    self.observed_continuation.observe_item(&item);
                }
            }
        }

        match kind.as_str() {
            "response.created" => {
                self.observed_continuation = BrowserMarkerContinuation::default();
                vec![raw]
            }
            "response.output_item.added" => {
                let Some(upstream_index) = event.get("output_index").and_then(Value::as_u64) else {
                    return vec![raw];
                };
                let Some(item) = event.get("item") else {
                    return vec![raw];
                };
                if let Some((initial_text, part_type)) = message_text_part(item) {
                    let first_output_index = self.map_output_index(upstream_index);
                    let mut active =
                        ActiveMessage::new(upstream_index, item, part_type, first_output_index);
                    let upstream_item_id = active.upstream_item_id.clone();
                    let mut events = Vec::new();
                    if !initial_text.is_empty() {
                        let mut next_output_index = self.next_output_index;
                        events.extend(active.feed_text(&initial_text, &mut next_output_index));
                        self.next_output_index = next_output_index;
                    }
                    self.active_by_item_id
                        .insert(upstream_item_id, upstream_index);
                    self.active_messages.insert(upstream_index, active);
                    return events;
                }
                vec![self.pass_event(&kind, event, raw)]
            }
            "response.output_text.delta" => {
                if let Some(index) = self.active_message_index(&event) {
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let mut next_output_index = self.next_output_index;
                    let events = self
                        .active_messages
                        .get_mut(&index)
                        .expect("active message exists")
                        .feed_text(&delta, &mut next_output_index);
                    self.next_output_index = next_output_index;
                    return events;
                }
                vec![self.pass_event(&kind, event, raw)]
            }
            "response.output_text.done" => {
                if let Some(index) = self.active_message_index(&event) {
                    if let Some(text) = event.get("text").and_then(Value::as_str) {
                        let mut next_output_index = self.next_output_index;
                        let message = self
                            .active_messages
                            .get_mut(&index)
                            .expect("active message exists");
                        if !message.seen_text && !text.is_empty() {
                            let events = message.feed_text(text, &mut next_output_index);
                            self.next_output_index = next_output_index;
                            return events;
                        }
                    }
                    return Vec::new();
                }
                vec![self.pass_event(&kind, event, raw)]
            }
            "response.content_part.added" | "response.content_part.done" => {
                if let Some(index) = self.active_message_index(&event) {
                    if let Some(text) = event
                        .pointer("/part/text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        let mut next_output_index = self.next_output_index;
                        let message = self
                            .active_messages
                            .get_mut(&index)
                            .expect("active message exists");
                        if !message.seen_text {
                            let events = message.feed_text(text, &mut next_output_index);
                            self.next_output_index = next_output_index;
                            return events;
                        }
                    }
                    return Vec::new();
                }
                vec![self.pass_event(&kind, event, raw)]
            }
            "response.output_item.done" => {
                if let Some(index) = self.active_message_index(&event) {
                    let done_item = event.get("item").cloned();
                    return self.finish_message(index, done_item);
                }
                if let Some(done_item) = event.get("item") {
                    if let Some((text, part_type)) = message_text_part(done_item) {
                        let has_marker = split_response_markers(&text)
                            .iter()
                            .any(|segment| segment.marker);
                        if has_marker {
                            let upstream_index = event
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .unwrap_or_default();
                            let first_output_index = self.map_output_index(upstream_index);
                            let mut active = ActiveMessage::new(
                                upstream_index,
                                done_item,
                                part_type,
                                first_output_index,
                            );
                            let mut next_output_index = self.next_output_index;
                            let events =
                                active.finish(Some(done_item.clone()), &mut next_output_index);
                            self.next_output_index = next_output_index;
                            return events;
                        }
                    }
                }
                vec![self.pass_event(&kind, event, raw)]
            }
            "response.completed" | "response.incomplete" => {
                let mut events = Vec::new();
                let active_indexes: Vec<u64> = self.active_messages.keys().copied().collect();
                let response_output = event
                    .pointer("/response/output")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for index in active_indexes {
                    let upstream_item_id = self
                        .active_messages
                        .get(&index)
                        .map(|message| message.upstream_item_id.clone());
                    let done_item = upstream_item_id.and_then(|item_id| {
                        response_output
                            .iter()
                            .find(|item| item.get("id").and_then(Value::as_str) == Some(&item_id))
                            .cloned()
                    });
                    events.extend(self.finish_message(index, done_item));
                }

                let _ = event.get_mut("response").is_some_and(|response| {
                    normalize_modelhub_response_output_with_observed(
                        response,
                        self.observed_continuation,
                    )
                });
                events.push(sse_event(&kind, event));
                events
            }
            _ => vec![self.pass_event(&kind, event, raw)],
        }
    }
}

/// Wrap a native ModelHub Responses SSE stream and add the missing phase for
/// valid Codex browser completion markers.
pub(crate) fn create_modelhub_responses_sse_stream<E>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    E: std::error::Error + Send + 'static,
{
    async_stream::stream! {
        let mut rewriter = ModelhubResponseRewriter::default();
        let mut buffer = String::new();
        let mut utf8_remainder = Vec::new();

        tokio::pin!(stream);
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    append_utf8_safe(&mut buffer, &mut utf8_remainder, &bytes);
                    while let Some(block) = take_sse_block(&mut buffer) {
                        if block.trim().is_empty() {
                            continue;
                        }
                        for event in rewriter.rewrite_block(&block) {
                            yield Ok(event);
                        }
                    }
                }
                Err(error) => {
                    yield Err(std::io::Error::other(error.to_string()));
                    return;
                }
            }
        }

        if !utf8_remainder.is_empty() {
            buffer.push_str(&String::from_utf8_lossy(&utf8_remainder));
        }
        let tail = std::mem::take(&mut buffer);
        if !tail.trim().is_empty() {
            for event in rewriter.rewrite_block(&tail) {
                yield Ok(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::StreamExt;

    const MARKER: &str = "::browser-complete{title=\"Checked both tasks running status\"}";

    fn event(value: Value) -> String {
        let kind = value["type"].as_str().expect("event type");
        format!(
            "event: {kind}\ndata: {}\n\n",
            serde_json::to_string(&value).expect("serialize event")
        )
    }

    fn message_item(text: &str, phase: Option<&str>) -> Value {
        let mut item = json!({
            "id": "msg_upstream",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text }],
        });
        if let Some(phase) = phase {
            item["phase"] = json!(phase);
        }
        item
    }

    fn message_stream(text: &str, deltas: &[&str], phase: Option<&str>, suffix: &str) -> String {
        let mut added_item = message_item("", phase);
        added_item["status"] = json!("in_progress");
        added_item["content"] = json!([]);
        let done_item = message_item(text, phase);

        let mut output = String::new();
        output.push_str(&event(json!({
            "type": "response.created",
            "response": { "id": "resp_upstream" }
        })));
        output.push_str(&event(json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": added_item,
        })));
        output.push_str(&event(json!({
            "type": "response.content_part.added",
            "item_id": "msg_upstream",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "output_text", "text": "" },
        })));
        for delta in deltas {
            output.push_str(&event(json!({
                "type": "response.output_text.delta",
                "item_id": "msg_upstream",
                "output_index": 0,
                "content_index": 0,
                "delta": delta,
            })));
        }
        output.push_str(&event(json!({
            "type": "response.output_text.done",
            "item_id": "msg_upstream",
            "output_index": 0,
            "content_index": 0,
            "text": text,
        })));
        output.push_str(&event(json!({
            "type": "response.content_part.done",
            "item_id": "msg_upstream",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "output_text", "text": text },
        })));
        output.push_str(&event(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": done_item,
        })));
        output.push_str(suffix);
        output
    }

    fn completed_event(output: Value) -> Value {
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_upstream",
                "status": "completed",
                "output": output,
            }
        })
    }

    fn completed_event_without_output() -> Value {
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_upstream",
                "status": "completed",
            }
        })
    }

    fn parse_events(bytes: &[Bytes]) -> Vec<Value> {
        let text = String::from_utf8(
            bytes
                .iter()
                .flat_map(|bytes| bytes.iter().copied())
                .collect(),
        )
        .expect("UTF-8 SSE output");
        text.split("\n\n")
            .filter_map(|block| {
                block.lines().find_map(|line| {
                    strip_sse_field(line, "data")
                        .filter(|data| *data != "[DONE]")
                        .and_then(|data| serde_json::from_str::<Value>(data).ok())
                })
            })
            .collect()
    }

    async fn transform_with_chunks(sse: &str, cuts: &[usize]) -> Vec<Vec<Value>> {
        let bytes = sse.as_bytes();
        let mut ranges = Vec::new();
        let mut start = 0;
        for cut in cuts {
            assert!(*cut >= start && *cut <= bytes.len());
            ranges.push(&bytes[start..*cut]);
            start = *cut;
        }
        ranges.push(&bytes[start..]);
        let chunks: Vec<Result<Bytes, std::io::Error>> = ranges
            .into_iter()
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let stream = futures::stream::iter(chunks);
        let output = create_modelhub_responses_sse_stream(stream)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.expect("transformed stream"))
            .collect::<Vec<_>>();
        vec![parse_events(&output)]
    }

    #[test]
    fn marker_parser_matches_valid_lines_and_preserves_code_examples() {
        let valid = format!("Progress\n{}\nAnswer", MARKER);
        assert_eq!(
            split_response_markers(&valid),
            vec![
                TextSegment {
                    text: "Progress\n".to_string(),
                    marker: false,
                },
                TextSegment {
                    text: format!("{MARKER}\n"),
                    marker: true,
                },
                TextSegment {
                    text: "Answer".to_string(),
                    marker: false,
                },
            ]
        );
        assert_eq!(
            split_response_markers(&format!("{MARKER}Answer")),
            vec![
                TextSegment {
                    text: MARKER.to_string(),
                    marker: true,
                },
                TextSegment {
                    text: "Answer".to_string(),
                    marker: false,
                },
            ]
        );

        for ordinary in [
            format!("Use {MARKER}"),
            format!("```text\n{MARKER}\n```"),
            "::browser-complete{title=bad}".to_string(),
            "::browser-complete{title=\"x\",extra=true}".to_string(),
            "::browser-complete{title=\"\"}".to_string(),
        ] {
            assert_eq!(
                split_response_markers(&ordinary),
                vec![TextSegment {
                    text: ordinary,
                    marker: false,
                }]
            );
        }
    }

    #[test]
    fn escaped_quoted_braces_are_one_marker() {
        let marker = "::browser-complete{title=\"Verified } \\\"quoted\\\" title\"}";
        let segments = split_response_markers(&format!("{marker}Answer"));
        assert_eq!(segments.len(), 2);
        assert!(segments[0].marker);
        assert_eq!(segments[0].text, marker);
        assert_eq!(segments[1].text, "Answer");
    }

    #[test]
    fn non_streaming_response_splits_marker_and_keeps_normal_phase() {
        let mut response = json!({
            "output": [
                message_item(&format!("Progress\n{MARKER}\nAnswer"), None),
                message_item("Already done", Some("final_answer")),
            ]
        });
        assert!(normalize_modelhub_response_output(&mut response));
        let output = response["output"].as_array().unwrap();
        assert_eq!(output.len(), 4);
        assert_eq!(output[0]["id"], "msg_upstream");
        assert!(output[0].get("phase").is_none());
        assert_eq!(output[1]["phase"], "commentary");
        assert_eq!(output[1]["content"][0]["text"], format!("{MARKER}\n"));
        assert_eq!(output[2]["id"], "msg_upstream__mh2");
        assert!(output[2].get("phase").is_none());
        assert_eq!(output[3]["content"][0]["text"], "Already done");
        assert_eq!(output[3]["phase"], "final_answer");
    }

    #[test]
    fn non_streaming_marker_only_forces_continuation() {
        let mut response = json!({
            "status": "completed",
            "output": [message_item(MARKER, None)],
        });
        assert!(normalize_modelhub_response_output(&mut response));
        let output = response["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["phase"], "commentary");
        assert_eq!(response["end_turn"], false);
    }

    #[tokio::test]
    async fn stream_existing_commentary_marker_forces_continuation() {
        let sse = message_stream(
            MARKER,
            &[MARKER],
            Some("commentary"),
            &event(completed_event(json!([message_item(
                MARKER,
                Some("commentary")
            )]))),
        );
        let events = transform_with_chunks(&sse, &[]).await.remove(0);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["end_turn"], false);
        assert_eq!(completed["response"]["output"][0]["phase"], "commentary");
    }

    #[tokio::test]
    async fn stream_reads_text_from_content_part_added() {
        let text = format!("{MARKER}Answer");
        let mut added = message_item("", None);
        added["status"] = json!("in_progress");
        added["content"] = json!([]);
        let done_item = message_item(&text, None);
        let output = format!(
            "{}{}{}{}{}",
            event(json!({
                "type": "response.created",
                "response": { "id": "resp_upstream" }
            })),
            event(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": added,
            })),
            event(json!({
                "type": "response.content_part.added",
                "item_id": "msg_upstream",
                "output_index": 0,
                "content_index": 0,
                "part": { "type": "output_text", "text": MARKER },
            })),
            event(json!({
                "type": "response.output_text.delta",
                "item_id": "msg_upstream",
                "output_index": 0,
                "delta": "Answer",
            })),
            event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": done_item,
            })),
        ) + &event(completed_event(json!([done_item])));

        let events = transform_with_chunks(&output, &[]).await.remove(0);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .filter_map(|event| event.get("item"))
            .collect();
        assert_eq!(done_items.len(), 2);
        assert_eq!(done_items[0]["phase"], "commentary");
        assert_eq!(done_items[0]["content"][0]["text"], MARKER);
        assert_eq!(done_items[1]["content"][0]["text"], "Answer");
    }

    #[tokio::test]
    async fn stream_splits_marker_for_every_delta_boundary() {
        let text = format!("Progress\n{MARKER}\nAnswer");
        for split in 0..=text.len() {
            let mut prefix_end = split;
            while !text.is_char_boundary(prefix_end) {
                prefix_end += 1;
            }
            let first = &text[..prefix_end];
            let second = &text[prefix_end..];
            let mut output = String::new();
            output.push_str(&event(json!({
                "type": "response.created",
                "response": { "id": "resp_upstream" }
            })));
            let mut added = message_item("", None);
            added["status"] = json!("in_progress");
            added["content"] = json!([]);
            output.push_str(&event(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": added,
            })));
            for delta in [first, second] {
                if delta.is_empty() {
                    continue;
                }
                output.push_str(&event(json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_upstream",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": delta,
                })));
            }
            let done_item = message_item(&text, None);
            output.push_str(&event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": done_item,
            })));
            output.push_str(&event(completed_event(json!([done_item]))));

            let events = transform_with_chunks(&output, &[]).await.remove(0);
            let added_events: Vec<&Value> = events
                .iter()
                .filter(|event| event["type"] == "response.output_item.added")
                .collect();
            assert_eq!(added_events.len(), 3, "split={split}");
            assert!(added_events[0].pointer("/item/phase").is_none());
            assert_eq!(added_events[1]["item"]["phase"], "commentary");
            assert!(added_events[2].pointer("/item/phase").is_none());
            assert_eq!(
                added_events
                    .iter()
                    .map(|event| event["output_index"].as_u64().unwrap())
                    .collect::<Vec<_>>(),
                vec![0, 1, 2]
            );

            let completed = events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .unwrap();
            let output = completed["response"]["output"].as_array().unwrap();
            assert_eq!(output.len(), 3);
            assert_eq!(output[0]["content"][0]["text"], "Progress\n");
            assert_eq!(output[1]["content"][0]["text"], format!("{MARKER}\n"));
            assert_eq!(output[1]["phase"], "commentary");
            assert_eq!(output[2]["content"][0]["text"], "Answer");
            assert_eq!(output[0]["id"], "msg_upstream");
            assert_eq!(output[1]["id"], "msg_upstream__mh1");
            assert_eq!(output[2]["id"], "msg_upstream__mh2");
        }
    }

    #[tokio::test]
    async fn stream_splits_adjacent_marker_and_remaps_later_tool_call_index() {
        let text = format!("{MARKER}Answer");
        let mut output = String::new();
        let mut added = message_item("", None);
        added["status"] = json!("in_progress");
        added["content"] = json!([]);
        output.push_str(&event(json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": added,
        })));
        let mid = text.find('}').unwrap() + 1;
        for delta in [&text[..mid], &text[mid..]] {
            output.push_str(&event(json!({
                "type": "response.output_text.delta",
                "item_id": "msg_upstream",
                "output_index": 0,
                "delta": delta,
            })));
        }
        let done_item = message_item(&text, None);
        output.push_str(&event(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": done_item,
        })));
        let tool_done = json!({
            "id": "call_1",
            "type": "function_call",
            "call_id": "call_1",
            "name": "exec",
            "arguments": "{}",
            "status": "completed",
        });
        output.push_str(&event(json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": { "id": "call_1", "type": "function_call", "call_id": "call_1", "name": "exec" }
        })));
        output.push_str(&event(json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "call_1",
            "output_index": 1,
            "delta": "{}"
        })));
        output.push_str(&event(json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": tool_done
        })));
        output.push_str(&event(completed_event(json!([done_item, tool_done]))));

        let events = transform_with_chunks(&output, &[]).await.remove(0);
        let tool_events: Vec<&Value> = events
            .iter()
            .filter(|event| {
                event["type"] == "response.function_call_arguments.delta"
                    || (event["type"] == "response.output_item.done"
                        && event["item"]["type"] == "function_call")
            })
            .collect();
        assert_eq!(tool_events.len(), 2);
        assert!(tool_events.iter().all(|event| event["output_index"] == 2));
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let final_output = completed["response"]["output"].as_array().unwrap();
        assert_eq!(final_output.len(), 3);
        assert_eq!(final_output[0]["phase"], "commentary");
        assert!(final_output[1].get("phase").is_none());
        assert_eq!(final_output[2]["type"], "function_call");
    }

    #[tokio::test]
    async fn stream_preserves_existing_phase_and_non_marker_text() {
        for (text, phase, expected_markers) in [
            (format!("{MARKER}\nAnswer"), "final_answer", 1),
            (format!("Use {MARKER}"), "", 0),
            (format!("```text\n{MARKER}\n```"), "", 0),
        ] {
            let phase = (!phase.is_empty()).then_some(phase);
            let suffix = event(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_upstream",
                    "status": "completed",
                    "output": [message_item(&text, phase)],
                }
            }));
            let sse = message_stream(&text, &[text.as_str()], phase, &suffix);
            let events = transform_with_chunks(&sse, &[]).await.remove(0);
            let done_items: Vec<&Value> = events
                .iter()
                .filter(|event| event["type"] == "response.output_item.done")
                .filter_map(|event| event.get("item"))
                .collect();
            assert_eq!(
                done_items
                    .iter()
                    .filter(|item| item.get("phase").and_then(Value::as_str) == Some("commentary"))
                    .count(),
                expected_markers,
                "text={text}"
            );
            if expected_markers == 0 {
                assert_eq!(done_items.len(), 1);
                assert_eq!(done_items[0]["content"][0]["text"], text);
            }
        }
    }

    #[tokio::test]
    async fn stream_extracts_marker_when_only_done_payload_contains_text() {
        let text = format!("{MARKER}Answer");
        let output = format!(
            "{}{}",
            event(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": message_item(&text, None),
            })),
            event(completed_event(json!([message_item(&text, None)]))),
        );
        let events = transform_with_chunks(&output, &[]).await.remove(0);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .filter_map(|event| event.get("item"))
            .collect();
        assert_eq!(done_items.len(), 2);
        assert_eq!(done_items[0]["phase"], "commentary");
        assert!(done_items[1].get("phase").is_none());
    }

    #[tokio::test]
    async fn stream_only_marker_forces_follow_up_sampling() {
        let sse = message_stream(
            MARKER,
            &[MARKER],
            None,
            &event(completed_event(json!([message_item(MARKER, None)]))),
        );
        let events = transform_with_chunks(&sse, &[]).await.remove(0);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .filter_map(|event| event.get("item"))
            .collect();
        assert_eq!(done_items.len(), 1);
        assert_eq!(done_items[0]["phase"], "commentary");
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["end_turn"], false);
    }

    #[tokio::test]
    async fn stream_only_marker_continues_when_completed_omits_output() {
        let sse = message_stream(
            MARKER,
            &[MARKER],
            None,
            &event(completed_event_without_output()),
        );
        let events = transform_with_chunks(&sse, &[]).await.remove(0);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["end_turn"], false);
    }

    #[tokio::test]
    async fn stream_marker_plus_final_keeps_terminal_turn() {
        let text = format!("{MARKER}Answer");
        let sse = message_stream(
            &text,
            &[&text],
            None,
            &event(completed_event(json!([message_item(&text, None)]))),
        );
        let events = transform_with_chunks(&sse, &[]).await.remove(0);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.done")
            .filter_map(|event| event.get("item"))
            .collect();
        assert_eq!(done_items.len(), 2);
        assert_eq!(done_items[0]["phase"], "commentary");
        assert!(done_items[1].get("phase").is_none());
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert!(completed["response"].get("end_turn").is_none());
    }

    #[tokio::test]
    async fn stream_marker_plus_tool_call_does_not_force_follow_up_flag() {
        let text = format!("{MARKER}Answer");
        let mut output = String::new();
        let mut added = message_item("", None);
        added["status"] = json!("in_progress");
        added["content"] = json!([]);
        output.push_str(&event(json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": added,
        })));
        output.push_str(&event(json!({
            "type": "response.output_text.delta",
            "item_id": "msg_upstream",
            "output_index": 0,
            "delta": text,
        })));
        let done_item = message_item(&text, None);
        output.push_str(&event(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": done_item,
        })));
        let tool_done = json!({
            "id": "call_1",
            "type": "function_call",
            "call_id": "call_1",
            "name": "exec",
            "arguments": "{}",
            "status": "completed",
        });
        output.push_str(&event(json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": tool_done,
        })));
        output.push_str(&event(completed_event(json!([done_item, tool_done]))));

        let events = transform_with_chunks(&output, &[]).await.remove(0);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert!(completed["response"].get("end_turn").is_none());
    }

    #[test]
    fn modelhub_response_normalization_is_scoped_to_non_compaction_codex_routes() {
        let mut modelhub = Provider::with_id(
            "modelhub-test".to_string(),
            "ModelHub Test".to_string(),
            json!({}),
            None,
        );
        modelhub.meta = Some(crate::provider::ProviderMeta {
            local_proxy_request_overrides: Some(crate::provider::LocalProxyRequestOverrides {
                codex_session_header_adapter: Some(
                    crate::provider::CodexSessionHeaderAdapter::Modelhub,
                ),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert!(should_normalize_modelhub_codex_responses(
            &AppType::Codex,
            "/responses",
            &modelhub,
        ));
        assert!(should_normalize_modelhub_codex_responses(
            &AppType::Codex,
            "/v1/responses?stream=true",
            &modelhub,
        ));
        assert!(!should_normalize_modelhub_codex_responses(
            &AppType::Codex,
            "/v1/responses/compact",
            &modelhub,
        ));
        assert!(!should_normalize_modelhub_codex_responses(
            &AppType::GrokBuild,
            "/responses",
            &modelhub,
        ));
        let mut other_provider = modelhub.clone();
        other_provider.meta = Some(crate::provider::ProviderMeta::default());
        assert!(!should_normalize_modelhub_codex_responses(
            &AppType::Codex,
            "/responses",
            &other_provider,
        ));
        let mut official = modelhub.clone();
        official.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string();
        official.category = Some("official".to_string());
        assert!(!should_normalize_modelhub_codex_responses(
            &AppType::Codex,
            "/responses",
            &official,
        ));
    }
}
