//! The server events of the realtime voice endpoint (protocol spec §4.7), parsed as a stream.
//!
//! One WebSocket text message is one JSON object. [`EventParser`] reads it piece by piece and
//! never holds the message: the base64 of an `…audio.delta` is handed on while it arrives,
//! identifiers go into small fixed captures, and other text (transcripts, error messages, tool
//! arguments) into a bounded *hold* buffer supplied by the caller.
//!
//! JSON objects have no key order. If `"delta"` comes before `"type"` the parser does not know
//! yet whether it is audio or caption text. It then collects the value in the hold buffer;
//! once a kilobyte of it ([`UNDECIDED_AUDIO_AT`], or the whole buffer if that is smaller)
//! consists of base64 characters only it is taken to be audio and streamed (captions contain
//! spaces or punctuation long before a kilobyte is reached). A larger hold buffer (the tool
//! arguments of a call) therefore does not hold audio back for longer.

use crate::json::{JsonError, Token, Tokenizer};
use crate::net::{utf8_prefix, FixedStr};

/// The events the client acts on (spec §4.7 table); everything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EventKind {
    SessionCreated,
    SessionUpdated,
    ConversationCreated,
    ResponseCreated,
    /// `response.done` or `response.cancelled`.
    ResponseDone,
    /// `response.output_audio.delta` / `response.audio.delta`.
    AudioDelta,
    AudioDone,
    /// `response.output_audio_transcript.delta` / `response.audio_transcript.delta`.
    TranscriptDelta,
    TranscriptDone,
    SpeechStarted,
    SpeechStopped,
    /// `conversation.item.input_audio_transcription.completed`.
    UserTranscript,
    /// `…input_audio_transcription.updated`: an interim text.
    UserTranscriptPartial,
    UserTranscriptFailed,
    ItemAdded,
    ItemTruncated,
    /// `response.function_call_arguments.done` (app-run calls).
    ToolCall,
    Error,
    Ping,
    Other,
}

impl EventKind {
    /// Every kind, in the order of their numbers (`kind as u8`).
    const ALL: [EventKind; 20] = [
        Self::SessionCreated,
        Self::SessionUpdated,
        Self::ConversationCreated,
        Self::ResponseCreated,
        Self::ResponseDone,
        Self::AudioDelta,
        Self::AudioDone,
        Self::TranscriptDelta,
        Self::TranscriptDone,
        Self::SpeechStarted,
        Self::SpeechStopped,
        Self::UserTranscript,
        Self::UserTranscriptPartial,
        Self::UserTranscriptFailed,
        Self::ItemAdded,
        Self::ItemTruncated,
        Self::ToolCall,
        Self::Error,
        Self::Ping,
        Self::Other,
    ];

    /// The kind numbered `v` (`kind as u8`); `Other` for an unknown number.
    pub fn from_u8(v: u8) -> Self {
        Self::ALL
            .get(usize::from(v))
            .copied()
            .unwrap_or(Self::Other)
    }

    pub fn of(ty: &str) -> Self {
        match ty {
            "session.created" => Self::SessionCreated,
            "session.updated" => Self::SessionUpdated,
            "conversation.created" => Self::ConversationCreated,
            "response.created" => Self::ResponseCreated,
            "response.done" | "response.cancelled" => Self::ResponseDone,
            "response.output_audio.delta" | "response.audio.delta" => Self::AudioDelta,
            "response.output_audio.done" | "response.audio.done" => Self::AudioDone,
            "response.output_audio_transcript.delta" | "response.audio_transcript.delta" => {
                Self::TranscriptDelta
            }
            "response.output_audio_transcript.done" | "response.audio_transcript.done" => {
                Self::TranscriptDone
            }
            "input_audio_buffer.speech_started" => Self::SpeechStarted,
            "input_audio_buffer.speech_stopped" => Self::SpeechStopped,
            "conversation.item.input_audio_transcription.completed" => Self::UserTranscript,
            "conversation.item.input_audio_transcription.updated" => Self::UserTranscriptPartial,
            "conversation.item.input_audio_transcription.failed" => Self::UserTranscriptFailed,
            "conversation.item.added" => Self::ItemAdded,
            "conversation.item.truncated" => Self::ItemTruncated,
            "response.function_call_arguments.done" => Self::ToolCall,
            "error" => Self::Error,
            "ping" => Self::Ping,
            _ => Self::Other,
        }
    }
}

/// One complete server event. The string slices live until the next `feed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event<'a> {
    pub kind: EventKind,
    /// `item_id`, or `item.id`.
    pub item_id: &'a str,
    /// `response_id`, or `response.id`.
    pub response_id: &'a str,
    /// `conversation.id`, or `call_id` of a tool call.
    pub id: &'a str,
    /// `error.code`, `response.status` (`completed`, `cancelled`, …) or `item.role`.
    pub code: &'a str,
    /// `error.type`, tool `name`, or `response.metadata.trigger`.
    pub name: &'a str,
    /// Transcript, error message or tool arguments, cut at the size of the hold buffer.
    pub text: &'a str,
    pub text_truncated: bool,
    /// `audio_start_ms` / `audio_end_ms`.
    pub ms: Option<u32>,
    /// `content_index` (0 if absent).
    pub content_index: u8,
    /// Audio was streamed for this event before its type was known and the type then turned
    /// out not to be an audio delta (the heuristic was wrong; never seen, but reported).
    pub stray_audio: bool,
}

/// What [`EventParser::feed`] produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Item<'a> {
    /// All input consumed; nothing to report yet.
    None,
    /// The next thing is audio and `audio_budget` is 0: call again when there is room.
    Blocked,
    /// base64 characters of bot audio, in order (at most `audio_budget` of them).
    Audio(&'a [u8]),
    /// A piece of bot caption text (UTF-8; may end inside a character).
    BotText(&'a [u8]),
    Event(Event<'a>),
}

/// Keys the parser cares about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum K {
    Other,
    /// An array level (transparent for paths).
    Elem,
    Type,
    Delta,
    Transcript,
    Text,
    Arguments,
    ItemId,
    ResponseId,
    CallId,
    Name,
    AudioStartMs,
    ContentIndex,
    AudioEndMs,
    Response,
    Id,
    Status,
    Metadata,
    Trigger,
    Conversation,
    Error,
    Code,
    Message,
    Item,
    Role,
    Content,
}

fn key_id(key: &str) -> K {
    match key {
        "type" => K::Type,
        "delta" => K::Delta,
        "transcript" => K::Transcript,
        "text" => K::Text,
        "arguments" => K::Arguments,
        "item_id" => K::ItemId,
        "response_id" => K::ResponseId,
        "call_id" => K::CallId,
        "name" => K::Name,
        "audio_start_ms" => K::AudioStartMs,
        "content_index" => K::ContentIndex,
        "audio_end_ms" => K::AudioEndMs,
        "response" => K::Response,
        "id" => K::Id,
        "status" => K::Status,
        "metadata" => K::Metadata,
        "trigger" => K::Trigger,
        "conversation" => K::Conversation,
        "error" => K::Error,
        "code" => K::Code,
        "message" => K::Message,
        "item" => K::Item,
        "role" => K::Role,
        "content" => K::Content,
        _ => K::Other,
    }
}

/// Where the value at the current path goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Ignore,
    Type,
    Delta,
    /// Text for the hold buffer.
    Text,
    ItemId,
    ResponseId,
    AuxId,
    Code,
    Name,
    Ms,
    ContentIndex,
}

/// What happens to the pieces of the string value being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Discard,
    Capture(Field),
    /// Text into the hold buffer.
    Hold,
    /// A `delta` whose event type is not known yet: into the hold buffer, watching whether it
    /// could be base64.
    Undecided,
    /// The hold buffer overflowed with base64 only: its content goes out as audio first.
    AudioDrain(usize),
    /// A `delta` of unknown kind that is not base64 and no longer fits: the rest is dropped.
    UndecidedFull,
    Audio,
    BotText,
}

/// What to do with a string piece after routing.
enum Out {
    Nothing,
    Audio,
    BotText,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldKind {
    Empty,
    Text,
    /// A complete `delta` of unknown kind; `true` if all of it is base64 alphabet.
    Delta(bool),
}

/// The steps after the closing brace of an event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fin {
    No,
    HoldAudio(usize),
    HoldText(usize),
    Event,
}

const PATH_MAX: usize = 6;

/// Caption text is handed out in pieces of at most this many bytes.
pub const TEXT_PIECE_MAX: usize = 192;

/// A `delta` of unknown kind that is base64 only for this many bytes is audio (or at the end
/// of the hold buffer, if it is smaller).
pub const UNDECIDED_AUDIO_AT: usize = 1024;

fn is_b64(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

/// Streaming parser of server events.
pub struct EventParser<'h> {
    tok: Tokenizer,
    /// Key of each open container, outermost first.
    path: [K; PATH_MAX],
    route: Route,
    fin: Fin,
    kind: Option<EventKind>,
    ty: FixedStr<64>,
    item_id: FixedStr<48>,
    response_id: FixedStr<48>,
    aux_id: FixedStr<64>,
    code: FixedStr<48>,
    name: FixedStr<48>,
    ms: Option<u32>,
    content_index: u8,
    hold: &'h mut [u8],
    hold_len: usize,
    hold_kind: HoldKind,
    hold_truncated: bool,
    undecided_b64: bool,
    /// Audio went out before the type was known.
    early_audio: bool,
    /// A message that is not an object is skipped.
    not_object: bool,
    /// The bytes of the last escape sequence, so that they can be handed out.
    esc: crate::json::Piece,
}

impl<'h> EventParser<'h> {
    /// `hold`: 512 bytes are enough for identifiers and short captions; 2–4 kB keep long
    /// transcripts whole; tool arguments need more (`call::CALL_HOLD`). May live in PSRAM.
    pub fn new(hold: &'h mut [u8]) -> Self {
        Self {
            tok: Tokenizer::new(),
            path: [K::Other; PATH_MAX],
            route: Route::Discard,
            fin: Fin::No,
            kind: None,
            ty: FixedStr::new(),
            item_id: FixedStr::new(),
            response_id: FixedStr::new(),
            aux_id: FixedStr::new(),
            code: FixedStr::new(),
            name: FixedStr::new(),
            ms: None,
            content_index: 0,
            hold,
            hold_len: 0,
            hold_kind: HoldKind::Empty,
            hold_truncated: false,
            undecided_b64: true,
            early_audio: false,
            not_object: false,
            esc: crate::json::Piece::default(),
        }
    }

    /// Forgets the message in progress (after an error, or when a message is skipped).
    pub fn reset(&mut self) {
        self.tok.reset();
        self.begin_event();
        self.fin = Fin::No;
        self.not_object = false;
    }

    fn begin_event(&mut self) {
        self.route = Route::Discard;
        self.kind = None;
        self.ty.clear();
        self.item_id.clear();
        self.response_id.clear();
        self.aux_id.clear();
        self.code.clear();
        self.name.clear();
        self.ms = None;
        self.content_index = 0;
        self.hold_len = 0;
        self.hold_kind = HoldKind::Empty;
        self.hold_truncated = false;
        self.undecided_b64 = true;
        self.early_audio = false;
    }

    /// The type of the event being read, once its `type` key has been seen.
    pub fn kind(&self) -> Option<EventKind> {
        self.kind
    }

    /// `true` when the next output can only be audio (so a `Blocked` would follow with no
    /// budget).
    pub fn wants_audio(&self) -> bool {
        matches!(self.fin, Fin::HoldAudio(_))
            || matches!(self.route, Route::AudioDrain(_))
            || (self.route == Route::Audio && self.tok.in_string())
    }

    /// `true` while output is waiting that needs no further input: keep calling `feed` (an
    /// empty slice will do) before ending the message.
    pub fn has_pending(&self) -> bool {
        self.fin != Fin::No || matches!(self.route, Route::AudioDrain(_))
    }

    /// End of the WebSocket message. An error if the JSON document is not complete.
    pub fn end_of_message(&mut self) -> Result<(), JsonError> {
        let result = if self.fin != Fin::No {
            Err(JsonError::Incomplete)
        } else {
            self.tok.finish()
        };
        self.tok.reset();
        self.fin = Fin::No;
        self.not_object = false;
        self.route = Route::Discard;
        result
    }

    fn field(&self) -> Field {
        // The path without array levels.
        let depth = self.tok.depth().min(PATH_MAX);
        let mut p = [K::Other; 4];
        let mut n = 0;
        for k in &self.path[..depth] {
            if *k == K::Elem {
                continue;
            }
            if n == p.len() {
                return Field::Ignore;
            }
            p[n] = *k;
            n += 1;
        }
        if self.tok.depth() > PATH_MAX {
            return Field::Ignore;
        }
        match p[..n] {
            [K::Type] => Field::Type,
            [K::Delta] => Field::Delta,
            [K::Transcript] | [K::Text] | [K::Arguments] | [K::Message] => Field::Text,
            [K::ItemId] => Field::ItemId,
            [K::ResponseId] => Field::ResponseId,
            [K::CallId] => Field::AuxId,
            [K::Name] => Field::Name,
            [K::Code] => Field::Code,
            [K::AudioStartMs] | [K::AudioEndMs] => Field::Ms,
            [K::ContentIndex] => Field::ContentIndex,
            [K::Response, K::Id] => Field::ResponseId,
            [K::Response, K::Status] => Field::Code,
            [K::Response, K::Metadata, K::Trigger] => Field::Name,
            [K::Conversation, K::Id] => Field::AuxId,
            [K::Error, K::Code] => Field::Code,
            [K::Error, K::Type] => Field::Name,
            [K::Error, K::Message] => Field::Text,
            [K::Item, K::Id] => Field::ItemId,
            [K::Item, K::Role] => Field::Code,
            [K::Item, K::Content, K::Transcript] | [K::Item, K::Content, K::Text] => Field::Text,
            _ => Field::Ignore,
        }
    }

    /// Decides the route of a string value that starts now.
    fn start_string(&mut self) {
        self.route = match self.field() {
            Field::Ignore | Field::Ms | Field::ContentIndex => Route::Discard,
            Field::Delta => match self.kind {
                Some(EventKind::AudioDelta) => Route::Audio,
                Some(EventKind::TranscriptDelta) => Route::BotText,
                Some(_) => Route::Discard,
                None if self.hold_kind == HoldKind::Empty => {
                    self.undecided_b64 = true;
                    self.hold_len = 0;
                    Route::Undecided
                }
                None => Route::Discard,
            },
            Field::Text if self.hold_kind == HoldKind::Empty => {
                self.hold_len = 0;
                Route::Hold
            }
            Field::Text => Route::Discard,
            f => Route::Capture(f),
        };
    }

    fn capture(&mut self, field: Field, bytes: &[u8]) {
        match field {
            Field::Type => self.ty.push_bytes(bytes),
            Field::ItemId => self.item_id.push_bytes(bytes),
            Field::ResponseId => self.response_id.push_bytes(bytes),
            Field::AuxId => self.aux_id.push_bytes(bytes),
            Field::Code => self.code.push_bytes(bytes),
            Field::Name => self.name.push_bytes(bytes),
            _ => {}
        }
    }

    fn string_piece(&mut self, piece: &[u8]) -> Out {
        match self.route {
            Route::Discard | Route::UndecidedFull | Route::AudioDrain(_) => {}
            Route::Capture(field) => self.capture(field, piece),
            Route::Hold => {
                if !self.hold_push(piece) {
                    self.hold_truncated = true;
                }
            }
            Route::Undecided => {
                self.undecided_b64 &= is_b64(piece);
                if !self.hold_push(piece) {
                    self.hold_truncated = true;
                }
            }
            Route::Audio => {
                self.early_audio |= self.kind.is_none();
                return Out::Audio;
            }
            Route::BotText => return Out::BotText,
        }
        Out::Nothing
    }

    /// Appends to the hold buffer; `false` if not all of it fitted.
    fn hold_push(&mut self, bytes: &[u8]) -> bool {
        let take = bytes.len().min(self.hold.len() - self.hold_len);
        self.hold[self.hold_len..self.hold_len + take].copy_from_slice(&bytes[..take]);
        self.hold_len += take;
        take == bytes.len()
    }

    /// The event reported last (valid until the next `feed`).
    pub fn last_event(&self) -> Event<'_> {
        self.event()
    }

    fn event(&self) -> Event<'_> {
        let kind = self.kind.unwrap_or(EventKind::Other);
        let text = if self.hold_kind == HoldKind::Text {
            utf8_prefix(&self.hold[..self.hold_len])
        } else {
            ""
        };
        Event {
            kind,
            item_id: self.item_id.as_str(),
            response_id: self.response_id.as_str(),
            id: self.aux_id.as_str(),
            code: self.code.as_str(),
            name: self.name.as_str(),
            text,
            text_truncated: self.hold_truncated,
            ms: self.ms,
            content_index: self.content_index,
            stray_audio: self.early_audio && kind != EventKind::AudioDelta,
        }
    }

    /// Feeds payload bytes of the current message. Returns `(bytes consumed, item)`; call
    /// again with the rest until it returns `Item::None` with everything consumed.
    ///
    /// `audio_budget`: how many base64 characters of audio may be handed out now.
    pub fn feed<'a>(
        &'a mut self,
        input: &'a [u8],
        audio_budget: usize,
    ) -> Result<(usize, Item<'a>), JsonError> {
        let mut pos = 0;
        loop {
            // After the closing brace: flush the hold buffer, then report the event.
            match self.fin {
                Fin::No => {}
                Fin::HoldAudio(off) => {
                    if off >= self.hold_len {
                        self.fin = Fin::Event;
                        continue;
                    }
                    if audio_budget == 0 {
                        return Ok((pos, Item::Blocked));
                    }
                    let n = (self.hold_len - off).min(audio_budget);
                    self.fin = Fin::HoldAudio(off + n);
                    return Ok((pos, Item::Audio(&self.hold[off..off + n])));
                }
                Fin::HoldText(off) => {
                    if off >= self.hold_len {
                        self.fin = Fin::Event;
                        self.hold_kind = HoldKind::Empty;
                        continue;
                    }
                    let n = (self.hold_len - off).min(TEXT_PIECE_MAX);
                    self.fin = Fin::HoldText(off + n);
                    return Ok((pos, Item::BotText(&self.hold[off..off + n])));
                }
                Fin::Event => {
                    self.fin = Fin::No;
                    return Ok((pos, Item::Event(self.event())));
                }
            }
            if let Route::AudioDrain(off) = self.route {
                if off >= self.hold_len {
                    self.hold_len = 0;
                    self.hold_kind = HoldKind::Empty;
                    self.route = Route::Audio;
                    continue;
                }
                if audio_budget == 0 {
                    return Ok((pos, Item::Blocked));
                }
                let n = (self.hold_len - off).min(audio_budget);
                self.route = Route::AudioDrain(off + n);
                return Ok((pos, Item::Audio(&self.hold[off..off + n])));
            }
            if pos == input.len() {
                return Ok((pos, Item::None));
            }
            let mut limit = input.len();
            if self.tok.in_string() {
                match self.route {
                    Route::Audio => {
                        if audio_budget == 0 {
                            return Ok((pos, Item::Blocked));
                        }
                        limit = limit.min(pos + audio_budget);
                    }
                    Route::BotText => limit = limit.min(pos + TEXT_PIECE_MAX),
                    Route::Undecided => {
                        // Pieces must fit the hold buffer; when it is full, decide. Base64 so
                        // far: decide at a kilobyte, however large the buffer.
                        let room = if self.undecided_b64 {
                            self.hold.len().min(UNDECIDED_AUDIO_AT)
                        } else {
                            self.hold.len()
                        };
                        let free = room.saturating_sub(self.hold_len);
                        if free < 4 {
                            if self.undecided_b64 && self.hold_len > 0 {
                                self.early_audio = true;
                                self.route = Route::AudioDrain(0);
                            } else {
                                self.hold_truncated = true;
                                self.route = Route::UndecidedFull;
                            }
                            continue;
                        }
                        limit = limit.min(pos + free);
                    }
                    _ => {}
                }
            }
            let base = pos;
            let (n, token) = self.tok.feed(&input[base..limit])?;
            pos += n;
            let Some(token) = token else { continue };
            if self.not_object {
                continue;
            }
            match token {
                Token::ObjectStart | Token::ArrayStart => {
                    let depth = self.tok.depth();
                    if depth == 1 {
                        if token == Token::ArrayStart {
                            self.not_object = true;
                            continue;
                        }
                        self.begin_event();
                    } else if token == Token::ArrayStart && depth <= PATH_MAX {
                        self.path[depth - 1] = K::Elem;
                    }
                }
                Token::ArrayEnd => {}
                Token::ObjectEnd => {
                    if self.tok.depth() == 0 {
                        self.fin = match (self.hold_kind, self.kind) {
                            (HoldKind::Delta(_), Some(EventKind::AudioDelta)) => Fin::HoldAudio(0),
                            (HoldKind::Delta(_), Some(EventKind::TranscriptDelta)) => {
                                Fin::HoldText(0)
                            }
                            _ => Fin::Event,
                        };
                    }
                }
                Token::Key => {
                    let depth = self.tok.depth();
                    if depth <= PATH_MAX {
                        self.path[depth - 1] = key_id(self.tok.key());
                    }
                }
                Token::StrStart => self.start_string(),
                Token::Str { start, end } => {
                    // `start..end` is relative to the slice given to the tokenizer.
                    let piece = &input[base + start..base + end];
                    match self.string_piece(piece) {
                        Out::Nothing => {}
                        Out::Audio => return Ok((pos, Item::Audio(piece))),
                        Out::BotText => return Ok((pos, Item::BotText(piece))),
                    }
                }
                Token::StrChar(p) => {
                    // Escapes do occur inside base64 ("\/").
                    self.esc = p;
                    match self.string_piece(p.as_bytes()) {
                        Out::Nothing => {}
                        Out::Audio => return Ok((pos, Item::Audio(self.esc.as_bytes()))),
                        Out::BotText => return Ok((pos, Item::BotText(self.esc.as_bytes()))),
                    }
                }
                Token::StrEnd => {
                    match self.route {
                        Route::Capture(Field::Type) => {
                            self.kind = Some(EventKind::of(self.ty.as_str()))
                        }
                        Route::Hold => self.hold_kind = HoldKind::Text,
                        Route::Undecided => self.hold_kind = HoldKind::Delta(self.undecided_b64),
                        Route::UndecidedFull => self.hold_kind = HoldKind::Delta(false),
                        _ => {}
                    }
                    self.route = Route::Discard;
                }
                Token::Num => {
                    let field = self.field();
                    if matches!(field, Field::Ms | Field::ContentIndex) {
                        let text = self.tok.number();
                        let int = text.split(['.', 'e', 'E']).next().unwrap_or("");
                        if field == Field::Ms {
                            self.ms = int.parse::<u32>().ok();
                        } else {
                            self.content_index = int.parse::<u8>().unwrap_or(0);
                        }
                    }
                }
                Token::Bool(_) | Token::Null => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::ToOwned;
    use std::string::String;
    use std::vec::Vec;

    /// kind, item_id, response_id, id, code, name, text, ms, stray
    type Row = (
        EventKind,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<u32>,
        bool,
    );

    #[derive(Debug, Default, PartialEq, Eq)]
    struct Got {
        audio: Vec<u8>,
        bot_text: Vec<u8>,
        events: Vec<Row>,
        truncated: bool,
    }

    fn run(messages: &[&str], chunk: usize, budget: usize, hold: usize) -> Got {
        let mut hold = std::vec![0u8; hold];
        let mut p = EventParser::new(&mut hold);
        let mut got = Got::default();
        for msg in messages {
            for piece in msg.as_bytes().chunks(chunk.max(1)) {
                let mut rest = piece;
                loop {
                    let (n, item) = p.feed(rest, budget).unwrap();
                    rest = &rest[n..];
                    match item {
                        Item::None => {
                            assert!(rest.is_empty());
                            break;
                        }
                        Item::Blocked => panic!("blocked with budget {budget}"),
                        Item::Audio(a) => {
                            assert!(a.len() <= budget && !a.is_empty());
                            got.audio.extend_from_slice(a);
                        }
                        Item::BotText(t) => got.bot_text.extend_from_slice(t),
                        Item::Event(e) => {
                            got.truncated |= e.text_truncated;
                            got.events.push((
                                e.kind,
                                e.item_id.to_owned(),
                                e.response_id.to_owned(),
                                e.id.to_owned(),
                                e.code.to_owned(),
                                e.name.to_owned(),
                                e.text.to_owned(),
                                e.ms,
                                e.stray_audio,
                            ));
                        }
                    }
                }
            }
            p.end_of_message().unwrap();
        }
        got
    }

    fn ev(kind: EventKind) -> Row {
        (
            kind,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            None,
            false,
        )
    }

    #[test]
    fn audio_delta_in_either_key_order() {
        let b64 = "QUJD".repeat(700); // 2800 characters
        let type_first = std::format!(
            r#"{{"type":"response.output_audio.delta","response_id":"resp_1","item_id":"item_1","output_index":0,"content_index":0,"delta":"{b64}","event_id":"e"}}"#
        );
        let delta_first = std::format!(
            r#"{{"content_index":0,"delta":"{b64}","event_id":"e","item_id":"item_1","output_index":0,"response_id":"resp_1","type":"response.audio.delta"}}"#
        );
        let mut want = ev(EventKind::AudioDelta);
        want.1 = "item_1".into();
        want.2 = "resp_1".into();
        for doc in [&type_first, &delta_first] {
            for chunk in [1, 7, 100, 4096] {
                for budget in [1, 5, 64, 100_000] {
                    for hold in [16, 256, 4096] {
                        let got = run(&[doc], chunk, budget, hold);
                        assert_eq!(
                            got.audio,
                            b64.as_bytes(),
                            "chunk {chunk} budget {budget} hold {hold}"
                        );
                        assert_eq!(got.events, [want.clone()]);
                        assert!(got.bot_text.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn escaped_slashes_in_audio() {
        let doc = r#"{"delta":"ab\/cd\/\/ef","type":"response.output_audio.delta"}"#;
        for chunk in [1, 3, 64] {
            assert_eq!(run(&[doc], chunk, 2, 64).audio, b"ab/cd//ef");
        }
        let doc = r#"{"type":"response.output_audio.delta","delta":"ab\/cd\/\/ef"}"#;
        for chunk in [1, 3, 64] {
            assert_eq!(run(&[doc], chunk, 2, 64).audio, b"ab/cd//ef");
        }
    }

    #[test]
    fn captions_in_either_key_order() {
        let text = "Привет, мир! This is a \"quoted\" caption.\n".repeat(3);
        let json_text = serde_json_escape(&text);
        let type_first = std::format!(
            r#"{{"type":"response.output_audio_transcript.delta","item_id":"i","delta":"{json_text}"}}"#
        );
        let delta_first = std::format!(
            r#"{{"delta":"{json_text}","item_id":"i","type":"response.audio_transcript.delta"}}"#
        );
        for doc in [&type_first, &delta_first] {
            for chunk in [1, 5, 1000] {
                let got = run(&[doc], chunk, 64, 1024);
                assert_eq!(
                    String::from_utf8(got.bot_text).unwrap(),
                    text,
                    "chunk {chunk}"
                );
                assert!(got.audio.is_empty());
                assert_eq!(got.events.len(), 1);
                assert_eq!(
                    (got.events[0].0, got.events[0].1.as_str()),
                    (EventKind::TranscriptDelta, "i")
                );
            }
        }
        // A caption that does not fit the hold buffer and came before its type is cut, not
        // mistaken for audio.
        let got = run(&[&delta_first], 9, 64, 32);
        assert!(got.audio.is_empty());
        assert!(
            text.as_bytes().starts_with(&got.bot_text)
                && got.bot_text.len() <= 32
                && got.bot_text.len() >= 28
        );
        // A short caption that happens to be base64 alphabet stays text.
        let got = run(
            &[r#"{"delta":"Hello","type":"response.output_audio_transcript.delta"}"#],
            2,
            64,
            32,
        );
        assert_eq!(
            (got.bot_text.as_slice(), got.audio.len()),
            (&b"Hello"[..], 0)
        );
    }

    fn serde_json_escape(s: &str) -> String {
        let mut out = Vec::new();
        crate::json::escape_into(s, &mut |b| out.extend_from_slice(b));
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_events_of_a_call() {
        let msgs = [
            r#"{"event_id":"event_1","session":{"id":"sess_1","model":"m","object":"realtime.session"},"type":"session.created"}"#,
            r#"{"conversation":{"id":"conv_42","object":"realtime.conversation"},"type":"conversation.created"}"#,
            r#"{"type":"input_audio_buffer.speech_started","audio_start_ms":480,"item_id":"item_u1"}"#,
            r#"{"audio_end_ms":1980.0,"item_id":"item_u1","type":"input_audio_buffer.speech_stopped"}"#,
            r#"{"item":{"content":[{"transcript":null,"type":"input_audio"}],"id":"item_u1","role":"user","type":"message"},"type":"conversation.item.added"}"#,
            r#"{"content_index":0,"item_id":"item_u1","transcript":"turn on the light","type":"conversation.item.input_audio_transcription.completed"}"#,
            r#"{"response":{"id":"resp_7","metadata":{"trigger":"async_update"},"status":"in_progress"},"type":"response.created"}"#,
            r#"{"item_id":"item_b1","response_id":"resp_7","transcript":"Sure.","type":"response.output_audio_transcript.done"}"#,
            r#"{"response":{"id":"resp_7","status":"cancelled"},"type":"response.done"}"#,
            r#"{"type":"response.cancelled","response_id":"resp_8"}"#,
            r#"{"error":{"code":"usage_exhausted","message":"out of minutes","type":"bot_call_error"},"type":"error"}"#,
            r#"{"arguments":"{\"task\":\"x\"}","call_id":"call_9","item_id":"item_t","name":"send_task","response_id":"resp_9","type":"response.function_call_arguments.done"}"#,
            r#"{"timestamp":1765238400000,"type":"ping"}"#,
            r#"{"type":"something.new","nested":[[{"type":"inner","delta":"x"}]],"delta":{"not":"a string"}}"#,
            r#"[1,2,{"type":"error"}]"#,
            r#"{"type":"conversation.item.truncated","item_id":"item_b1","audio_end_ms":4294967296,"content_index":0}"#,
        ];
        for chunk in [1, 4, 33, 4096] {
            let got = run(&msgs, chunk, 64, 256);
            let s = |x: &str| x.to_owned();
            let want = [
                ev(EventKind::SessionCreated),
                (
                    EventKind::ConversationCreated,
                    s(""),
                    s(""),
                    s("conv_42"),
                    s(""),
                    s(""),
                    s(""),
                    None,
                    false,
                ),
                (
                    EventKind::SpeechStarted,
                    s("item_u1"),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    Some(480),
                    false,
                ),
                (
                    EventKind::SpeechStopped,
                    s("item_u1"),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    Some(1980),
                    false,
                ),
                (
                    EventKind::ItemAdded,
                    s("item_u1"),
                    s(""),
                    s(""),
                    s("user"),
                    s(""),
                    s(""),
                    None,
                    false,
                ),
                (
                    EventKind::UserTranscript,
                    s("item_u1"),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    s("turn on the light"),
                    None,
                    false,
                ),
                (
                    EventKind::ResponseCreated,
                    s(""),
                    s("resp_7"),
                    s(""),
                    s("in_progress"),
                    s("async_update"),
                    s(""),
                    None,
                    false,
                ),
                (
                    EventKind::TranscriptDone,
                    s("item_b1"),
                    s("resp_7"),
                    s(""),
                    s(""),
                    s(""),
                    s("Sure."),
                    None,
                    false,
                ),
                (
                    EventKind::ResponseDone,
                    s(""),
                    s("resp_7"),
                    s(""),
                    s("cancelled"),
                    s(""),
                    s(""),
                    None,
                    false,
                ),
                (
                    EventKind::ResponseDone,
                    s(""),
                    s("resp_8"),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    None,
                    false,
                ),
                (
                    EventKind::Error,
                    s(""),
                    s(""),
                    s(""),
                    s("usage_exhausted"),
                    s("bot_call_error"),
                    s("out of minutes"),
                    None,
                    false,
                ),
                (
                    EventKind::ToolCall,
                    s("item_t"),
                    s("resp_9"),
                    s("call_9"),
                    s(""),
                    s("send_task"),
                    s("{\"task\":\"x\"}"),
                    None,
                    false,
                ),
                ev(EventKind::Ping),
                ev(EventKind::Other),
                (
                    EventKind::ItemTruncated,
                    s("item_b1"),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    s(""),
                    None,
                    false,
                ),
            ];
            assert_eq!(got.events, want, "chunk {chunk}");
            assert!(got.audio.is_empty() && got.bot_text.is_empty());
        }
    }

    #[test]
    fn blocked_without_budget_and_errors() {
        let mut hold = [0u8; 64];
        let mut p = EventParser::new(&mut hold);
        let doc = br#"{"type":"response.output_audio.delta","delta":"QUJD"}"#;
        let (n, item) = p.feed(doc, 0).unwrap();
        assert_eq!(item, Item::Blocked);
        assert!(p.wants_audio());
        assert_eq!(&doc[n..], b"QUJD\"}");
        let (m, item) = p.feed(&doc[n..], 3).unwrap();
        assert_eq!((m, item), (3, Item::Audio(b"QUJ")));
        // An incomplete message is an error at its end, and the parser recovers.
        assert_eq!(p.end_of_message(), Err(JsonError::Incomplete));
        let (_, item) = p.feed(br#"{"type":"ping"}"#, 0).unwrap();
        assert!(matches!(
            item,
            Item::Event(Event {
                kind: EventKind::Ping,
                ..
            })
        ));
        p.end_of_message().unwrap();
        assert!(p.feed(b"}{", 0).is_err());
        p.reset();
        // Long text is cut at the hold size and flagged.
        let long = std::format!(
            r#"{{"type":"error","error":{{"message":"{}"}}}}"#,
            "x".repeat(500)
        );
        let got = run(&[&long], 50, 0, 64);
        assert!(got.truncated);
        assert_eq!(got.events[0].6.len(), 64);
    }

    #[test]
    fn a_long_base64_looking_non_audio_delta_is_reported_as_stray() {
        let doc = std::format!(
            r#"{{"delta":"{}","type":"response.output_text.delta"}}"#,
            "A".repeat(300)
        );
        let got = run(&[&doc], 50, 1000, 64);
        assert_eq!(got.audio.len(), 300);
        assert!(got.events[0].8, "stray audio flagged");
    }
}
