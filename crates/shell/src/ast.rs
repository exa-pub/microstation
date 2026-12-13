//! Syntax tree of the supported shell subset.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Debug, Clone, Default)]
pub struct Word {
    pub parts: Vec<WordPart>,
}

#[derive(Debug, Clone)]
pub enum WordPart {
    /// Unquoted literal text (glob characters are active).
    Lit(String),
    /// Quoted literal text (single quotes, backslash escape, `$'..'`).
    Quoted(String),
    /// A double-quoted region; `Lit` parts inside count as quoted.
    DQuoted(Vec<WordPart>),
    Param(Param),
    /// `$(...)` or backticks.
    Cmd(Rc<Script>),
    /// `$((...))`; the body is expanded like a double-quoted string first.
    Arith(Vec<WordPart>),
    /// A leading `~`.
    Tilde,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub op: ParamOp,
}

#[derive(Debug, Clone)]
pub enum ParamOp {
    Plain,
    /// `${#name}`
    Length,
    /// `${name:-word}` / `${name-word}`
    Default {
        colon: bool,
        word: Word,
    },
    /// `${name:=word}`
    Assign {
        colon: bool,
        word: Word,
    },
    /// `${name:+word}`
    Alt {
        colon: bool,
        word: Word,
    },
    /// `${name:?word}`
    Error {
        colon: bool,
        word: Word,
    },
    /// `${name#pat}` / `${name##pat}`
    TrimPrefix {
        longest: bool,
        pat: Word,
    },
    /// `${name%pat}` / `${name%%pat}`
    TrimSuffix {
        longest: bool,
        pat: Word,
    },
    /// `${name/pat/rep}` / `${name//pat/rep}`
    Replace {
        all: bool,
        pat: Word,
        rep: Word,
    },
    /// `${name:offset}` / `${name:offset:length}` (arithmetic expressions)
    Substr {
        offset: String,
        length: Option<String>,
    },
    /// `${name^^}` / `${name,,}` (and the single-character forms)
    Case {
        upper: bool,
        all: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Script {
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub list: Rc<AndOr>,
    pub background: bool,
    /// Source text of a background item (shown by `jobs`).
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct AndOr {
    pub first: Pipeline,
    /// `(true, p)` for `&& p`, `(false, p)` for `|| p`.
    pub rest: Vec<(bool, Pipeline)>,
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    pub negate: bool,
    pub cmds: Vec<Command>,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub kind: CmdKind,
    pub redirs: Vec<Redir>,
}

#[derive(Debug, Clone)]
pub struct Assign {
    pub name: String,
    pub value: Word,
    pub append: bool,
}

#[derive(Debug, Clone)]
pub enum CmdKind {
    Simple {
        assigns: Vec<Assign>,
        words: Vec<Word>,
    },
    Group(Script),
    Subshell(Script),
    If {
        arms: Vec<(Script, Script)>,
        otherwise: Option<Script>,
    },
    While {
        until: bool,
        cond: Script,
        body: Script,
    },
    For {
        var: String,
        /// `None` = iterate over the positional parameters.
        items: Option<Vec<Word>>,
        body: Script,
    },
    Case {
        word: Word,
        arms: Vec<(Vec<Word>, Script)>,
    },
    /// `(( expr ))`
    Arith(String),
    /// `[[ ... ]]`: the words between the brackets, operators as literal words.
    Cond(Vec<Word>),
    FuncDef {
        name: String,
        body: Rc<Command>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirKind {
    /// `< file`
    In,
    /// `> file`
    Out,
    /// `>> file`
    Append,
    /// `>&n` or `>&-`
    DupOut,
    /// `<&n`
    DupIn,
    /// `&> file`
    OutErr,
    /// `&>> file`
    AppendOutErr,
    /// `<<EOF` (the target word holds the body)
    HereDoc,
    /// `<<< word`
    HereString,
}

#[derive(Debug, Clone)]
pub struct Redir {
    pub fd: Option<u32>,
    pub kind: RedirKind,
    pub target: Word,
}

impl Word {
    pub fn lit(s: &str) -> Word {
        Word {
            parts: alloc::vec![WordPart::Lit(String::from(s))],
        }
    }

    /// The text of a word that is a single unquoted literal.
    pub fn as_plain(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [WordPart::Lit(s)] => Some(s),
            _ => None,
        }
    }
}
