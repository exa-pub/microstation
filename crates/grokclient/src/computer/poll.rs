//! Stream parser of `PollGrokBotUserComputerRequestsResponse`.
//!
//! One Poll response is a single protobuf message that can hold a whole file inline (an
//! `upload` frame, up to 100 MiB). It is therefore never held in memory: this walker reads tags
//! off the socket, keeps the small fields (ids, paths, the exec JSON, the authorisation flags)
//! and hands the bytes of `upload.data` to the [`PollHandler`] piece by piece. Fields that
//! exceed their limit are skipped and reported as such, so the caller can answer the request
//! with a proper error instead of failing the poll.

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::Result;
use crate::pbstream::{PbReader, Wire};
use crate::stream::ByteStream;

/// The authorisation the server attached to a request (spec §3.8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuthFlags {
    pub by_standing: bool,
    pub by_approval: bool,
    pub has_approval_id: bool,
}

impl AuthFlags {
    pub fn authorized(&self) -> bool {
        self.by_standing || self.by_approval
    }
}

/// What a queued request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingKind {
    /// `exec`: the JSON of an `agent.v1.ExecServerMessage`; `None` if it exceeded the limit.
    Exec {
        json: Option<Vec<u8>>,
    },
    /// `upload`. The data itself went through [`PollHandler::upload_begin`] /
    /// [`PollHandler::upload_data`] if `had_data`; an empty file has no data field at all.
    Upload {
        path: String,
        size: u64,
        had_data: bool,
    },
    Download {
        path: String,
    },
    RetireApproval,
    Cancel,
    MessagesOp {
        op_json: Option<Vec<u8>>,
        draft_card: bool,
    },
    LocalTool {
        tool_id: String,
    },
    DiscoverAiTool {
        source: String,
    },
    PutFileToUrl,
    GetFileFromUrl,
    DesktopMcpOp {
        op_json: Option<Vec<u8>>,
    },
    /// No payload, or one this client does not know.
    Unknown,
}

/// One item of the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    /// `QueuedRequest.id`: what the next poll acknowledges.
    pub queue_id: String,
    pub request_id: String,
    pub kind: IncomingKind,
    pub auth: AuthFlags,
}

/// Receives the requests of a poll response as they are parsed.
pub trait PollHandler {
    /// The bytes of an upload are about to arrive (`size` of them). `path` is empty if the
    /// server sent the data before the path (never seen; such an upload cannot be stored).
    /// Return `false` to have the data skipped.
    async fn upload_begin(
        &mut self,
        queue_id: &str,
        request_id: &str,
        path: &str,
        size: u64,
    ) -> bool;
    /// The next piece of the upload. Return `false` to have the rest skipped.
    async fn upload_data(&mut self, data: &[u8]) -> bool;
    /// A complete queued request (for an upload: after its data).
    async fn request(&mut self, incoming: Incoming);
}

/// Size limits for the buffered fields.
#[derive(Debug, Clone, Copy)]
pub struct PollLimits {
    /// Largest `server_message_json` / `op_json` kept.
    pub max_json: usize,
    /// Largest path, id or tool name kept.
    pub max_text: usize,
}

impl Default for PollLimits {
    fn default() -> Self {
        Self {
            max_json: 16 * 1024,
            max_text: 1024,
        }
    }
}

async fn text<S: ByteStream>(r: &mut PbReader<S>, end: u64, max: usize) -> Result<String> {
    Ok(r.string_prefix(Some(end), max).await?.0)
}

async fn blob<S: ByteStream>(r: &mut PbReader<S>, end: u64, max: usize) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    Ok(r.bytes(Some(end), max, &mut out).await?.then_some(out))
}

/// Parses the response body in `src`, reporting to `handler`. Returns the number of queued
/// requests seen. On an error (truncated body, malformed protobuf) the requests reported so far
/// stand; an upload whose data was being delivered is not reported.
pub async fn walk_poll<S: ByteStream, H: PollHandler>(
    src: S,
    limits: &PollLimits,
    handler: &mut H,
) -> Result<u32> {
    let mut r = PbReader::new(src);
    let mut count = 0;
    while let Some(tag) = r.tag(None).await? {
        if tag.field == 1 && tag.wire == Wire::Len {
            let end = r.enter(None).await?;
            queued(&mut r, end, limits, handler).await?;
            count += 1;
        } else {
            r.skip(tag.wire, None).await?;
        }
    }
    Ok(count)
}

async fn queued<S: ByteStream, H: PollHandler>(
    r: &mut PbReader<S>,
    end: u64,
    limits: &PollLimits,
    handler: &mut H,
) -> Result<()> {
    let mut queue_id = String::new();
    let mut request_id = String::new();
    let mut kind = IncomingKind::Unknown;
    let mut auth = AuthFlags::default();
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Len) => queue_id = text(r, end, limits.max_text).await?,
            (2, Wire::Len) => {
                let frame_end = r.enter(Some(end)).await?;
                while let Some(tag) = r.tag(Some(frame_end)).await? {
                    if tag.field == 1 && tag.wire == Wire::Len {
                        request_id = text(r, frame_end, limits.max_text).await?;
                    } else if tag.wire == Wire::Len {
                        let body_end = r.enter(Some(frame_end)).await?;
                        // A later payload field replaces an earlier one (oneof semantics).
                        auth = AuthFlags::default();
                        kind = payload(
                            r,
                            tag.field,
                            body_end,
                            limits,
                            handler,
                            &queue_id,
                            &request_id,
                            &mut auth,
                        )
                        .await?;
                    } else {
                        r.skip(tag.wire, Some(frame_end)).await?;
                    }
                }
            }
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    handler
        .request(Incoming {
            queue_id,
            request_id,
            kind,
            auth,
        })
        .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn payload<S: ByteStream, H: PollHandler>(
    r: &mut PbReader<S>,
    field: u32,
    end: u64,
    limits: &PollLimits,
    handler: &mut H,
    queue_id: &str,
    request_id: &str,
    auth: &mut AuthFlags,
) -> Result<IncomingKind> {
    // Field numbers of approval_id / authorized_by_standing / authorized_by_approval per kind.
    let (approval, standing, by_approval) = match field {
        2 | 4 | 12 | 15 => (2, 3, 4),
        3 => (2, 4, 5),
        7 => (2, 0, 5),
        9 => (3, 0, 0),
        13 => (4, 5, 6),
        14 => (5, 6, 7),
        _ => (0, 0, 0),
    };
    let mut first_text = String::new();
    let mut json: Option<Vec<u8>> = None;
    let mut json_seen = false;
    let mut upload_size = 0u64;
    let mut had_data = false;
    let mut draft_card = false;
    while let Some(tag) = r.tag(Some(end)).await? {
        let f = tag.field;
        match tag.wire {
            Wire::Varint => {
                let v = r.varint().await? != 0;
                if f != 0 && f == standing {
                    auth.by_standing = v;
                } else if f != 0 && f == by_approval {
                    auth.by_approval = v;
                } else if field == 7 && f == 4 {
                    draft_card = v;
                }
            }
            Wire::Len if f != 0 && f == approval => {
                let end_field = r.enter(Some(end)).await?;
                auth.has_approval_id = end_field > r.pos();
                r.skip_to(end_field).await?;
            }
            // exec.server_message_json, messages_op.op_json, desktop_mcp_op.op_json
            Wire::Len if f == 1 && matches!(field, 2 | 7 | 15) => {
                json = blob(r, end, limits.max_json).await?;
                json_seen = true;
            }
            // path / tool_id / source
            Wire::Len if f == 1 && matches!(field, 3 | 4 | 9 | 12 | 13 | 14) => {
                first_text = text(r, end, limits.max_text).await?
            }
            Wire::Len if f == 3 && field == 3 => {
                let data_end = r.enter(Some(end)).await?;
                upload_size = data_end - r.pos();
                had_data = true;
                let mut wanted = handler
                    .upload_begin(queue_id, request_id, &first_text, upload_size)
                    .await;
                loop {
                    let piece = r.chunk(data_end).await?;
                    let n = piece.len();
                    if n == 0 {
                        break;
                    }
                    if wanted {
                        wanted = handler.upload_data(piece).await;
                    }
                    r.advance(n);
                }
            }
            wire => r.skip(wire, Some(end)).await?,
        }
    }
    Ok(match field {
        2 => IncomingKind::Exec {
            json: if json_seen { json } else { Some(Vec::new()) },
        },
        3 => IncomingKind::Upload {
            path: first_text,
            size: upload_size,
            had_data,
        },
        4 => IncomingKind::Download { path: first_text },
        5 => IncomingKind::RetireApproval,
        6 => IncomingKind::Cancel,
        7 => IncomingKind::MessagesOp {
            op_json: if json_seen { json } else { Some(Vec::new()) },
            draft_card,
        },
        9 => IncomingKind::LocalTool {
            tool_id: first_text,
        },
        12 => IncomingKind::DiscoverAiTool { source: first_text },
        13 => IncomingKind::PutFileToUrl,
        14 => IncomingKind::GetFileFromUrl,
        15 => IncomingKind::DesktopMcpOp {
            op_json: if json_seen { json } else { Some(Vec::new()) },
        },
        _ => IncomingKind::Unknown,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::stream::SliceStream;
    use crate::testutil::block_on;
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use grokpb::aiserver::v1 as pb;
    use grokpb::aiserver::v1::grok_bot_user_computer_request_frame::Frame;
    use grokpb::Message;

    #[derive(Default)]
    pub struct Collect {
        pub requests: Vec<Incoming>,
        pub uploads: Vec<(String, String, String, u64, Vec<u8>)>,
        pub refuse_uploads: bool,
        pub stop_after: Option<usize>,
    }

    impl PollHandler for Collect {
        async fn upload_begin(
            &mut self,
            queue_id: &str,
            request_id: &str,
            path: &str,
            size: u64,
        ) -> bool {
            self.uploads.push((
                queue_id.into(),
                request_id.into(),
                path.into(),
                size,
                Vec::new(),
            ));
            !self.refuse_uploads
        }
        async fn upload_data(&mut self, data: &[u8]) -> bool {
            assert!(!data.is_empty());
            let got = &mut self.uploads.last_mut().unwrap().4;
            got.extend_from_slice(data);
            self.stop_after.is_none_or(|n| got.len() < n)
        }
        async fn request(&mut self, incoming: Incoming) {
            self.requests.push(incoming);
        }
    }

    fn item(
        id: &str,
        request_id: &str,
        frame: Option<Frame>,
    ) -> pb::GrokBotUserComputerQueuedRequest {
        pb::GrokBotUserComputerQueuedRequest {
            id: id.into(),
            frame: Some(pb::GrokBotUserComputerRequestFrame {
                request_id: request_id.into(),
                frame,
            }),
            enqueued_at_ms: 1_765_000_000_000,
        }
    }

    pub fn sample() -> (Vec<u8>, Vec<u8>) {
        let file: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 256) as u8).collect();
        let response = pb::PollGrokBotUserComputerRequestsResponse {
            requests: vec![
                item(
                    "q1",
                    "r-exec",
                    Some(Frame::Exec(pb::GrokBotUserComputerExec {
                        server_message_json: r#"{"id":1,"shellStreamArgs":{"command":"ls"}}"#
                            .into(),
                        approval_id: Some("ap".into()),
                        authorized_by_standing: false,
                        authorized_by_approval: true,
                    })),
                ),
                item(
                    "q2",
                    "r-up",
                    Some(Frame::Upload(pb::GrokBotUserComputerUpload {
                        path: "dir/file.bin".into(),
                        approval_id: None,
                        data: file.clone(),
                        authorized_by_standing: true,
                        authorized_by_approval: false,
                    })),
                ),
                item(
                    "q3",
                    "r-empty-up",
                    Some(Frame::Upload(pb::GrokBotUserComputerUpload {
                        path: "empty".into(),
                        authorized_by_standing: true,
                        ..Default::default()
                    })),
                ),
                item(
                    "q4",
                    "r-down",
                    Some(Frame::Download(pb::GrokBotUserComputerDownload {
                        path: "x".into(),
                        authorized_by_approval: true,
                        ..Default::default()
                    })),
                ),
                item(
                    "q5",
                    "r-exec",
                    Some(Frame::Cancel(pb::GrokBotUserComputerCancel {})),
                ),
                item(
                    "q6",
                    "",
                    Some(Frame::RetireApproval(
                        pb::GrokBotUserComputerRetireApproval {
                            approval_id: "a".into(),
                        },
                    )),
                ),
                item(
                    "q7",
                    "r-msg",
                    Some(Frame::MessagesOp(pb::GrokBotUserComputerMessagesOp {
                        op_json: r#"{"kind":"send"}"#.into(),
                        draft_card: Some(true),
                        authorized_by_approval: true,
                        ..Default::default()
                    })),
                ),
                item(
                    "q8",
                    "r-tool",
                    Some(Frame::LocalTool(pb::GrokBotUserComputerLocalToolCall {
                        tool_id: "screenshot".into(),
                        input_json: "{}".into(),
                        ..Default::default()
                    })),
                ),
                item(
                    "q9",
                    "r-disc",
                    Some(Frame::DiscoverAiTool(
                        pb::GrokBotUserComputerDiscoverAiTool {
                            source: "codex".into(),
                            authorized_by_standing: true,
                            ..Default::default()
                        },
                    )),
                ),
                item(
                    "q10",
                    "r-put",
                    Some(Frame::PutFileToUrl(pb::GrokBotUserComputerPutFileToUrl {
                        path: "p".into(),
                        url: "https://x".into(),
                        headers: BTreeMap::from([("a".into(), "b".into())]),
                        authorized_by_approval: true,
                        ..Default::default()
                    })),
                ),
                item(
                    "q11",
                    "r-get",
                    Some(Frame::GetFileFromUrl(
                        pb::GrokBotUserComputerGetFileFromUrl {
                            path: "p".into(),
                            size_bytes: 9,
                            ..Default::default()
                        },
                    )),
                ),
                item(
                    "q12",
                    "r-mcp",
                    Some(Frame::DesktopMcpOp(pb::GrokBotUserComputerDesktopMcpOp {
                        op_json: "{}".into(),
                        authorized_by_standing: true,
                        ..Default::default()
                    })),
                ),
                item("q13", "r-none", None),
            ],
        };
        (response.encode_to_vec(), file)
    }

    #[test]
    fn every_frame_kind_at_any_split() {
        let (wire, file) = sample();
        for piece in [1usize, 2, 5, 64, 1000, 1 << 20] {
            let mut h = Collect::default();
            let n = block_on(walk_poll(
                SliceStream::pieces(&wire, piece),
                &PollLimits::default(),
                &mut h,
            ))
            .unwrap();
            assert_eq!(n, 13);
            let kinds: Vec<&IncomingKind> = h.requests.iter().map(|r| &r.kind).collect();
            assert_eq!(h.requests[0].queue_id, "q1");
            assert_eq!(h.requests[0].request_id, "r-exec");
            assert_eq!(
                kinds[0],
                &IncomingKind::Exec {
                    json: Some(br#"{"id":1,"shellStreamArgs":{"command":"ls"}}"#.to_vec())
                }
            );
            assert_eq!(
                h.requests[0].auth,
                AuthFlags {
                    by_standing: false,
                    by_approval: true,
                    has_approval_id: true
                }
            );
            assert_eq!(
                kinds[1],
                &IncomingKind::Upload {
                    path: "dir/file.bin".into(),
                    size: 5000,
                    had_data: true
                }
            );
            assert_eq!(
                h.requests[1].auth,
                AuthFlags {
                    by_standing: true,
                    by_approval: false,
                    has_approval_id: false
                }
            );
            assert_eq!(h.uploads.len(), 1);
            assert_eq!(
                h.uploads[0],
                (
                    "q2".into(),
                    "r-up".into(),
                    "dir/file.bin".into(),
                    5000,
                    file.clone()
                )
            );
            assert_eq!(
                kinds[2],
                &IncomingKind::Upload {
                    path: "empty".into(),
                    size: 0,
                    had_data: false
                }
            );
            assert_eq!(kinds[3], &IncomingKind::Download { path: "x".into() });
            assert!(h.requests[3].auth.by_approval);
            assert_eq!(
                (kinds[4], h.requests[4].request_id.as_str()),
                (&IncomingKind::Cancel, "r-exec")
            );
            assert_eq!(kinds[5], &IncomingKind::RetireApproval);
            assert_eq!(
                kinds[6],
                &IncomingKind::MessagesOp {
                    op_json: Some(br#"{"kind":"send"}"#.to_vec()),
                    draft_card: true
                }
            );
            assert!(h.requests[6].auth.by_approval && !h.requests[6].auth.has_approval_id);
            assert_eq!(
                kinds[7],
                &IncomingKind::LocalTool {
                    tool_id: "screenshot".into()
                }
            );
            assert_eq!(
                kinds[8],
                &IncomingKind::DiscoverAiTool {
                    source: "codex".into()
                }
            );
            assert!(h.requests[8].auth.by_standing);
            assert_eq!(kinds[9], &IncomingKind::PutFileToUrl);
            assert!(h.requests[9].auth.by_approval);
            assert_eq!(kinds[10], &IncomingKind::GetFileFromUrl);
            assert_eq!(
                kinds[11],
                &IncomingKind::DesktopMcpOp {
                    op_json: Some(b"{}".to_vec())
                }
            );
            assert_eq!(
                (kinds[12], h.requests[12].queue_id.as_str()),
                (&IncomingKind::Unknown, "q13")
            );
        }
    }

    #[test]
    fn limits_and_refused_uploads() {
        let (wire, _) = sample();
        let mut h = Collect {
            refuse_uploads: true,
            ..Default::default()
        };
        block_on(walk_poll(
            SliceStream::pieces(&wire, 100),
            &PollLimits {
                max_json: 10,
                max_text: 4,
            },
            &mut h,
        ))
        .unwrap();
        assert_eq!(h.requests[0].kind, IncomingKind::Exec { json: None });
        assert_eq!(h.requests[0].request_id, "r-ex");
        assert!(h.uploads[0].4.is_empty());
        assert_eq!(
            h.requests[1].kind,
            IncomingKind::Upload {
                path: "dir/".into(),
                size: 5000,
                had_data: true
            }
        );
        assert!(
            h.requests[1].auth.by_standing,
            "fields after the skipped data are still read"
        );
        // A handler that stops half-way gets no more data, and the walk still completes.
        let mut h = Collect {
            stop_after: Some(1000),
            ..Default::default()
        };
        assert_eq!(
            block_on(walk_poll(
                SliceStream::pieces(&wire, 300),
                &PollLimits::default(),
                &mut h
            ))
            .unwrap(),
            13
        );
        assert!(h.uploads[0].4.len() >= 1000 && h.uploads[0].4.len() < 1400);
    }

    #[test]
    fn truncated_and_empty_responses() {
        let (wire, _) = sample();
        let mut h = Collect::default();
        assert_eq!(
            block_on(walk_poll(
                SliceStream::new(&[]),
                &PollLimits::default(),
                &mut h
            ))
            .unwrap(),
            0
        );
        for cut in (1..wire.len()).step_by(37) {
            let mut h = Collect::default();
            let r = block_on(walk_poll(
                SliceStream::pieces(&wire[..cut], 50),
                &PollLimits::default(),
                &mut h,
            ));
            // Either a clean prefix (cut between top-level items) or an error; never a panic,
            // and never a request made of half a message.
            if r.is_err() {
                assert!(h.requests.len() < 13);
            }
            for req in &h.requests {
                assert!(req.queue_id.starts_with('q'));
            }
        }
    }
}
