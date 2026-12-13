//! The `agent.v1` exec messages follow the proto3 JSON mapping (feature `agent-json`).
#![cfg(feature = "agent-json")]

use grokpb::agent::v1 as agent;

#[test]
fn server_message_parses_camel_and_snake_case() {
    let camel = r#"{"id": 7, "execId": "e-1", "shellStreamArgs": {"command": "ls -la", "workingDirectory": "/root", "timeout": 30000, "timeoutBehavior": "TIMEOUT_BEHAVIOR_BACKGROUND"}}"#;
    let snake = r#"{"id": 7, "exec_id": "e-1", "shell_stream_args": {"command": "ls -la", "working_directory": "/root", "timeout": 30000, "timeout_behavior": 2}}"#;
    let a: agent::ExecServerMessage = serde_json::from_str(camel).unwrap();
    let b: agent::ExecServerMessage = serde_json::from_str(snake).unwrap();
    assert_eq!(a, b);
    let Some(agent::exec_server_message::Message::ShellStreamArgs(args)) = a.message else { panic!("shell args") };
    assert_eq!((args.command.as_str(), args.timeout, args.timeout_behavior), ("ls -la", 30000, agent::TimeoutBehavior::Background as i32));
}

#[test]
fn client_message_is_written_like_the_desktop_writes_it() {
    let exit = agent::ExecClientMessage {
        id: 1,
        local_execution_time_ms: Some(12),
        message: Some(agent::exec_client_message::Message::ShellStream(agent::ShellStream {
            event: Some(agent::shell_stream::Event::Exit(agent::ShellStreamExit {
                code: 0,
                cwd: "/root".into(),
                output_location: Some(agent::OutputLocation { file_path: "/root/agent-tools/x.txt".into(), size_bytes: 30, line_count: 5 }),
                aborted: true,
                abort_reason: Some(agent::ShellAbortReason::UserAbort as i32),
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    let json: serde_json::Value = serde_json::to_value(&exit).unwrap();
    // lowerCamelCase names, zero values omitted, enums by name, 64-bit integers as strings.
    assert_eq!(
        json,
        serde_json::json!({
            "id": 1,
            "localExecutionTimeMs": 12,
            "shellStream": {"exit": {
                "cwd": "/root",
                "outputLocation": {"filePath": "/root/agent-tools/x.txt", "sizeBytes": "30", "lineCount": "5"},
                "aborted": true,
                "abortReason": "SHELL_ABORT_REASON_USER_ABORT",
            }},
        })
    );
    assert_eq!(serde_json::from_value::<agent::ExecClientMessage>(json).unwrap(), exit);
}

#[test]
fn control_messages_and_strictness() {
    let throw: agent::ExecClientControlMessage = serde_json::from_str(r#"{"throw":{"id":3,"error":"boom","stackTrace":"Error: boom"}}"#).unwrap();
    assert!(matches!(throw.message, Some(agent::exec_client_control_message::Message::Throw(ref t)) if t.id == 3 && t.error == "boom"));
    let refusal: agent::ExecClientControlMessage = serde_json::from_str(r#"{"throw":{"error":"not approved"}}"#).unwrap();
    assert!(matches!(refusal.message, Some(agent::exec_client_control_message::Message::Throw(ref t)) if t.id == 0));
    assert_eq!(serde_json::to_string(&refusal).unwrap(), r#"{"throw":{"error":"not approved"}}"#);
    // Unknown fields are rejected: the emulator uses this to catch malformed client output.
    assert!(serde_json::from_str::<agent::ExecClientControlMessage>(r#"{"heartbeat":{"id":1,"seq":2}}"#).is_err());
    // Numbers are accepted where the mapping writes strings.
    let read: agent::ExecClientMessage =
        serde_json::from_str(r#"{"id":1,"readResult":{"success":{"path":"/a","content":"x","totalLines":1,"fileSize":3}}}"#).unwrap();
    let Some(agent::exec_client_message::Message::ReadResult(r)) = read.message else { panic!("read result") };
    assert!(matches!(r.result, Some(agent::read_result::Result::Success(ref s)) if s.file_size == 3));
}
