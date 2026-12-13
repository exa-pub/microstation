//! Encoders of the response frames the station submits (spec §3.9) and the texts the agent
//! reads when a request is refused (sent verbatim, as the desktop words them).

use alloc::vec::Vec;

use crate::json;
use crate::pbstream::{
    len_field_size, put_bytes, put_str, put_tag, put_uint, put_varint, varint_len,
};

/// Server-authoritative or local `ask`: nothing authorised this request.
pub const NOT_APPROVED: &str = "That action was not approved on the user's computer, so nothing ran. Ask the user to approve it (or to set Settings → Bot → Execution on Local Computer to \"Always allow\"), and use your own computer (Shell, Read, AwaitShell) in the meantime.";
/// Local mode `never`.
pub const TURNED_OFF: &str = "Local tools are turned off. The user has set local tool access to \"Never\", so Shell, Read, and AwaitShell with machineId, plus CopyToBox and CopyFromBox, cannot run on their computer. Do not retry them while this setting remains \"Never\". Use your own computer instead by omitting machineId, or ask the user to change the setting in Settings → Bot → Execution on Local Computer. If they change it away from \"Never\", you may try again.";
pub const UNKNOWN_FRAME: &str = "This computer's local-exec daemon does not understand that request frame; update the desktop app.";
pub const CANCELLED_BEFORE_START: &str = "Cancelled before it started on the user's computer.";
pub const BUSY: &str =
    "The user's computer is busy with other requests right now; try again shortly.";
pub const STOPPED: &str = "The user's computer stopped serving requests before this one started. Retry it once the computer is back.";
pub const PARTIAL_FILE: &str = "Part of the file did not upload from the user's computer, so the copy stopped. Copy the file again.";
pub const CONTEXT_CANCELED: &str = "context canceled";
pub const NO_MCP_HOST: &str = "Desktop MCP host is not available on this computer.";
pub const MESSAGES_OFF: &str = "Messages is turned off in the user's settings, so their Messages cannot be read or sent from here. Do not retry while it stays off. If the user wants this, ask them to turn it back on in [Messages](grokbot://app/v1/messages) (Connect apps → Mac → Messages).";

/// `This computer has no "<tool_id>" tool.`
pub fn no_local_tool(tool_id: &str) -> alloc::string::String {
    alloc::format!("This computer has no \"{tool_id}\" tool.")
}

/// Field numbers of `GrokBotUserComputerResponseFrame.frame`.
mod field {
    pub const CLIENT: u32 = 2;
    pub const CONTROL: u32 = 3;
    pub const FILE: u32 = 4;
    pub const FILE_ERROR: u32 = 5;
    pub const MESSAGES_ERROR: u32 = 7;
    pub const MESSAGES_CONSENT_RESULT: u32 = 8;
    pub const MESSAGES_ACCEPTED: u32 = 9;
    pub const LOCAL_TOOL_RESULT: u32 = 11;
    pub const DESKTOP_MCP_RESULT: u32 = 14;
}

fn frame(request_id: &str, kind: u32, inner: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(request_id.len() + inner.len() + 12);
    put_str(&mut out, 1, request_id);
    put_bytes(&mut out, kind, inner);
    out
}

/// `client{message_json}`: one `agent.v1.ExecClientMessage` as JSON.
pub fn client(request_id: &str, message_json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(request_id.len() + message_json.len() + 16);
    put_str(&mut out, 1, request_id);
    put_tag(&mut out, field::CLIENT, 2);
    put_varint(&mut out, len_field_size(1, message_json.len()) as u64);
    put_bytes(&mut out, 1, message_json);
    out
}

/// `control{message_json, cwd_state?}`: one `agent.v1.ExecClientControlMessage` as JSON.
pub fn control(request_id: &str, message_json: &[u8], cwd_state: Option<&str>) -> Vec<u8> {
    let mut inner = Vec::with_capacity(message_json.len() + 16);
    put_bytes(&mut inner, 1, message_json);
    if let Some(state) = cwd_state {
        put_bytes(&mut inner, 2, state.as_bytes());
    }
    frame(request_id, field::CONTROL, &inner)
}

/// `{"heartbeat":{"id":N}}`
pub fn heartbeat(request_id: &str, exec_id: u32) -> Vec<u8> {
    let mut json = Vec::with_capacity(32);
    let mut o = json::Obj::begin(&mut json);
    o.obj("heartbeat", |h| {
        h.u64_nz("id", u64::from(exec_id));
    });
    o.end();
    control(request_id, &json, None)
}

/// `{"streamClose":{"id":N}}` (`id` omitted when 0).
pub fn stream_close(request_id: &str, exec_id: u32) -> Vec<u8> {
    let mut json = Vec::with_capacity(32);
    let mut o = json::Obj::begin(&mut json);
    o.obj("streamClose", |h| {
        h.u64_nz("id", u64::from(exec_id));
    });
    o.end();
    control(request_id, &json, None)
}

/// `{"throw":{"id":N,"error":"…","stackTrace":"Error: …"}}`. A refusal before an exec id exists
/// has id 0 (omitted), no stack trace and no `cwd_state`.
pub fn throw(
    request_id: &str,
    exec_id: u32,
    error: &str,
    stack_trace: bool,
    cwd_state: Option<&str>,
) -> Vec<u8> {
    let mut json = Vec::with_capacity(2 * error.len() + 64);
    let mut o = json::Obj::begin(&mut json);
    o.obj("throw", |t| {
        t.u64_nz("id", u64::from(exec_id)).str("error", error);
        if stack_trace {
            t.with("stackTrace", |out| {
                out.push(b'"');
                out.extend_from_slice(b"Error: ");
                json::escape_into(out, error);
                out.push(b'"');
            });
        }
    });
    o.end();
    control(request_id, &json, cwd_state)
}

pub fn file_error(request_id: &str, error: &str) -> Vec<u8> {
    let mut inner = Vec::with_capacity(error.len() + 4);
    put_str(&mut inner, 1, error);
    frame(request_id, field::FILE_ERROR, &inner)
}

/// `file{data, seq, last}` for data already in memory.
pub fn file(request_id: &str, data: &[u8], seq: u32, last: bool) -> Vec<u8> {
    let mut chunk = FileChunk::new(request_id, data.len());
    chunk.space()[..data.len()].copy_from_slice(data);
    chunk.finish(data.len(), seq, last)
}

/// Builds a `file` frame in place: the file bytes are read straight into the frame's buffer.
pub struct FileChunk<'a> {
    request_id: &'a str,
    buf: Vec<u8>,
    head: usize,
}

impl<'a> FileChunk<'a> {
    /// A frame with room for `capacity` bytes of file data.
    pub fn new(request_id: &'a str, capacity: usize) -> Self {
        // request_id field + frame tag/len + data tag/len, each length at most 5 bytes.
        let head = 1 + varint_len(request_id.len() as u64) + request_id.len() + 6 + 6;
        let buf = alloc::vec![0u8; head + capacity];
        Self {
            request_id,
            buf,
            head,
        }
    }

    /// Where to put the file bytes.
    pub fn space(&mut self) -> &mut [u8] {
        &mut self.buf[self.head..]
    }

    /// Completes the frame with `len` bytes of data in [`FileChunk::space`].
    pub fn finish(mut self, len: usize, seq: u32, last: bool) -> Vec<u8> {
        let len = len.min(self.buf.len() - self.head);
        self.buf.truncate(self.head + len);
        put_uint(&mut self.buf, 2, u64::from(seq));
        put_uint(&mut self.buf, 3, u64::from(last));
        let tail = self.buf.len() - self.head - len;
        let mut inner_len = tail;
        let mut header = Vec::with_capacity(self.head);
        put_str(&mut header, 1, self.request_id);
        let mut data_head = Vec::with_capacity(6);
        if len > 0 {
            put_tag(&mut data_head, 1, 2);
            put_varint(&mut data_head, len as u64);
            inner_len += data_head.len() + len;
        }
        put_tag(&mut header, field::FILE, 2);
        put_varint(&mut header, inner_len as u64);
        header.extend_from_slice(&data_head);
        // Right-align the real header in the reserved space and drop the unused front.
        let start = self.head - header.len();
        self.buf[start..self.head].copy_from_slice(&header);
        self.buf.drain(..start);
        self.buf
    }
}

/// `messages_error{error, error_code?}`.
pub fn messages_error(request_id: &str, error: &str) -> Vec<u8> {
    let mut inner = Vec::with_capacity(error.len() + 4);
    put_str(&mut inner, 1, error);
    frame(request_id, field::MESSAGES_ERROR, &inner)
}

/// `messages_consent_result{verdict: REFUSED, reason}`: the answer to a send that needs consent.
pub fn messages_consent_refused(request_id: &str, reason: &str) -> Vec<u8> {
    let mut inner = Vec::with_capacity(reason.len() + 6);
    // GROK_BOT_USER_COMPUTER_MESSAGES_CONSENT_VERDICT_REFUSED = 2
    put_uint(&mut inner, 1, 2);
    put_str(&mut inner, 2, reason);
    frame(request_id, field::MESSAGES_CONSENT_RESULT, &inner)
}

/// The keep-alive: `messages_accepted{}` (despite its name, used for every request kind).
pub fn keep_alive(request_id: &str) -> Vec<u8> {
    frame(request_id, field::MESSAGES_ACCEPTED, &[])
}

/// `local_tool_result{status: "failed", error}`.
pub fn local_tool_failed(request_id: &str, error: &str) -> Vec<u8> {
    let mut inner = Vec::with_capacity(error.len() + 12);
    put_str(&mut inner, 1, "failed");
    put_str(&mut inner, 3, error);
    frame(request_id, field::LOCAL_TOOL_RESULT, &inner)
}

/// `desktop_mcp_result{result_json: {"kind":"error","error":…}}`.
pub fn desktop_mcp_error(request_id: &str, error: &str) -> Vec<u8> {
    let mut json = Vec::with_capacity(error.len() + 32);
    let mut o = json::Obj::begin(&mut json);
    o.str("kind", "error").str("error", error);
    o.end();
    let mut inner = Vec::with_capacity(json.len() + 4);
    put_bytes(&mut inner, 1, &json);
    frame(request_id, field::DESKTOP_MCP_RESULT, &inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grokpb::aiserver::v1 as pb;
    use grokpb::aiserver::v1::grok_bot_user_computer_response_frame::Frame;
    use grokpb::Message;

    fn decode(bytes: &[u8]) -> pb::GrokBotUserComputerResponseFrame {
        pb::GrokBotUserComputerResponseFrame::decode(bytes).expect("valid frame")
    }

    #[test]
    fn frames_decode_as_the_generated_types() {
        let f = decode(&client("r1", br#"{"id":1}"#));
        assert_eq!(f.request_id, "r1");
        assert!(matches!(f.frame, Some(Frame::Client(c)) if c.message_json == r#"{"id":1}"#));

        let f = decode(&heartbeat("r1", 7));
        assert!(
            matches!(f.frame, Some(Frame::Control(c)) if c.message_json == r#"{"heartbeat":{"id":7}}"# && c.cwd_state.is_none())
        );
        let f = decode(&stream_close("r1", 0));
        assert!(
            matches!(f.frame, Some(Frame::Control(c)) if c.message_json == r#"{"streamClose":{}}"#)
        );
        let f = decode(&throw("r1", 3, "bad \"x\"", true, Some("missing")));
        let Some(Frame::Control(c)) = f.frame else {
            panic!()
        };
        assert_eq!(
            c.message_json,
            r#"{"throw":{"id":3,"error":"bad \"x\"","stackTrace":"Error: bad \"x\""}}"#
        );
        assert_eq!(c.cwd_state.as_deref(), Some("missing"));
        let f = decode(&throw("r1", 0, NOT_APPROVED, false, None));
        let Some(Frame::Control(c)) = f.frame else {
            panic!()
        };
        assert!(c
            .message_json
            .starts_with(r#"{"throw":{"error":"That action was not approved"#));

        assert!(
            matches!(decode(&file_error("r", "nope")).frame, Some(Frame::FileError(e)) if e.error == "nope")
        );
        assert!(
            matches!(decode(&messages_error("r", MESSAGES_OFF)).frame, Some(Frame::MessagesError(e)) if e.error == MESSAGES_OFF && e.error_code.is_none())
        );
        assert!(
            matches!(decode(&messages_consent_refused("r", "why")).frame, Some(Frame::MessagesConsentResult(r)) if r.verdict == 2 && r.reason.as_deref() == Some("why"))
        );
        assert!(matches!(
            decode(&keep_alive("r")).frame,
            Some(Frame::MessagesAccepted(_))
        ));
        assert!(
            matches!(decode(&local_tool_failed("r", &no_local_tool("screenshot"))).frame,
            Some(Frame::LocalToolResult(r)) if r.status == "failed" && r.error == "This computer has no \"screenshot\" tool.")
        );
        assert!(matches!(decode(&desktop_mcp_error("r", NO_MCP_HOST)).frame,
            Some(Frame::DesktopMcpResult(r)) if r.result_json == r#"{"kind":"error","error":"Desktop MCP host is not available on this computer."}"#));
    }

    #[test]
    fn file_chunks_built_in_place() {
        for (len, seq, last) in [
            (0usize, 0u32, true),
            (1, 0, false),
            (5, 3, false),
            (300, 200, true),
            (20_000, 1, false),
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut chunk = FileChunk::new("request-id", 20_000);
            chunk.space()[..len].copy_from_slice(&data);
            let bytes = chunk.finish(len, seq, last);
            let f = decode(&bytes);
            assert_eq!(f.request_id, "request-id");
            let Some(Frame::File(file)) = f.frame else {
                panic!()
            };
            assert_eq!((file.data.len(), file.seq, file.last), (len, seq, last));
            assert_eq!(file.data, data);
            assert_eq!(bytes, super::file("request-id", &data, seq, last));
        }
    }
}
