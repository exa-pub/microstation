//! `shell`: the bot's computer on the station: an emulated POSIX-like shell
//! (parser, expansion, interpreter, builtins, a small regex engine) and the
//! [`Session`] that runs commands and file operations over a `vfs::Vfs`.
//! See `README.md`.
#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;

pub mod arith;
pub mod ast;
mod builtins;
pub mod env;
mod expand;
pub mod glob;
pub(crate) mod interp;
pub mod io;
pub mod parse;
pub mod regex;
pub mod session;

/// Re-export for implementing the async traits of this crate
/// (`#[async_trait(?Send)]`).
pub use async_trait::async_trait;

pub use env::{
    EnvError, EnvResult, ExtArgs, ExternalCommand, HttpRequest, HttpSink, NoEnv, ShellEnv,
    SourceLang,
};
pub use interp::{CancelToken, JobState, Limits};
pub use io::{ByteSink, ByteSource, IoError, IoResult, Utf8Chunker};
pub use session::{
    AbortReason, ContentKind, DirListing, ExecOutcome, ExecRequest, ExecResult, FileReader,
    FileWriter, JobInfo, OnTimeout, OutputSink, Probe, ReadError, Session, SessionConfig, TextInfo,
    TextRange,
};

use vfs::RomFile;

/// The orientation text for the remote agent, shipped as `/README.md`.
pub const README_MD: &[u8] = include_bytes!("../rom/README.md");

/// The ROM entry for `/README.md`; put it into the firmware's ROM table
/// together with `/API.md` and the default apps.
pub const README_ROM_FILE: RomFile = RomFile {
    path: "/README.md",
    data: README_MD,
};
