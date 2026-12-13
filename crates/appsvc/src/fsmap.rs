//! Where an app's paths lead.
//!
//! The runtime hands over paths without a leading `/` and without `.`/`..` components. They
//! are resolved like this:
//!
//! | App path | VFS path | Access |
//! | --- | --- | --- |
//! | `data/log.txt`, `/data/log.txt` | `/apps/<name>/data/log.txt` | read, write (directory quota) |
//! | `tmp/x`, `/tmp/x` | `/tmp/x` | read, write (per-run byte limit) |
//! | `sd/…`, `home/…`, `apps/…` | `/sd/…`, `/home/…`, `/apps/…` | read only (`apps/<name>/…` is the app's own directory again) |
//!
//! So an app sees the station's normal tree under the usual names, can only change its own
//! directory and `/tmp`, and has no way to name `/dev`, `/proc` or `/etc`: a first component
//! other than `tmp`, `sd`, `home`, `apps` is a name inside the app's directory. Device nodes
//! are refused wherever they appear.

use alloc::format;
use alloc::string::String;

use apprt::Errno;
use vfs::{Error as FsError, FileType, Vfs};

/// Which rules apply to a resolved path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    /// The app's own directory: writable, counted against the directory quota.
    Own,
    /// `/tmp`: writable, counted against the per-run limit.
    Tmp,
    /// Somewhere else in the tree: read only.
    Shared,
}

/// Directory of an app.
pub(crate) fn app_dir(name: &str) -> String {
    format!("/apps/{name}")
}

/// Resolves an app path.
pub(crate) fn resolve(name: &str, rel: &str) -> (String, Area) {
    let own = app_dir(name);
    let (first, rest) = rel.split_once('/').unwrap_or((rel, ""));
    match first {
        "tmp" => (format!("/{rel}"), Area::Tmp),
        "apps" => {
            let (who, _) = rest.split_once('/').unwrap_or((rest, ""));
            if who == name {
                (format!("/{rel}"), Area::Own)
            } else {
                (format!("/{rel}"), Area::Shared)
            }
        }
        "sd" | "home" => (format!("/{rel}"), Area::Shared),
        "" => (own, Area::Own),
        _ => (format!("{own}/{rel}"), Area::Own),
    }
}

/// A name that is safe as one path component: the app name from the manifest, or the file
/// stem. Anything else becomes `app`.
pub(crate) fn safe_name(manifest_name: &str, path: &str) -> String {
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 32
            && !s.starts_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    if ok(manifest_name) {
        return String::from(manifest_name);
    }
    let base = vfs::path::basename(path);
    let stem = base.rsplit_once('.').map_or(base, |(s, _)| s);
    if ok(stem) {
        String::from(stem)
    } else {
        String::from("app")
    }
}

/// File name of a settings key inside `<app dir>/kv/`: bytes outside `[A-Za-z0-9_-]` are
/// written as `%XX`, so every key (up to 64 bytes) maps to a distinct, valid name.
pub(crate) fn kv_file(name: &str, key: &str) -> String {
    let mut out = format!("{}/kv/", app_dir(name));
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
            out.push(char::from_digit((b & 15) as u32, 16).unwrap_or('0'));
        }
    }
    out
}

/// The error code an app sees for a filesystem error.
pub(crate) fn errno(e: FsError) -> Errno {
    match e {
        FsError::NotFound => Errno::NotFound,
        FsError::Exists | FsError::NotEmpty => Errno::Exists,
        FsError::NoSpace | FsError::FileTooBig => Errno::NoSpace,
        FsError::ReadOnly | FsError::PermissionDenied => Errno::Denied,
        FsError::Invalid
        | FsError::NameTooLong
        | FsError::NotDir
        | FsError::IsDir
        | FsError::CrossDevice => Errno::Inval,
        FsError::Busy => Errno::Busy,
        FsError::TooManyOpen => Errno::Limit,
        FsError::Unsupported => Errno::Unsupported,
        FsError::BadHandle => Errno::BadHandle,
        FsError::Io | FsError::Corrupt => Errno::Io,
    }
}

/// Bytes held by the files below `dir` (0 if it does not exist). Bounded: at most `max_nodes`
/// entries are visited and 8 levels descended; a tree larger than that counts as full
/// (`u64::MAX`).
pub(crate) async fn dir_usage(vfs: &Vfs, dir: &str, max_nodes: usize) -> u64 {
    let mut total = 0u64;
    let mut nodes = 0usize;
    let mut stack = alloc::vec![(String::from(dir), 0u8)];
    while let Some((path, depth)) = stack.pop() {
        let Ok(mut d) = vfs.read_dir(&path).await else {
            continue;
        };
        while let Ok(Some(entry)) = d.next().await {
            nodes += 1;
            if nodes > max_nodes {
                return u64::MAX;
            }
            match entry.meta.kind {
                // A directory costs something too (a metadata block on flash).
                FileType::Dir => {
                    total += 64;
                    if depth >= 8 {
                        return u64::MAX;
                    }
                    stack.push((format!("{path}/{}", entry.name), depth + 1));
                }
                FileType::File => total += entry.meta.size + 64,
                FileType::Device => {}
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_resolve_into_the_right_area() {
        let r = |p| resolve("clock", p);
        assert_eq!(
            r("data/log.txt"),
            ("/apps/clock/data/log.txt".into(), Area::Own)
        );
        assert_eq!(r(""), ("/apps/clock".into(), Area::Own));
        assert_eq!(r("tmp/x"), ("/tmp/x".into(), Area::Tmp));
        assert_eq!(r("tmp"), ("/tmp".into(), Area::Tmp));
        assert_eq!(
            r("sd/music/a.wav"),
            ("/sd/music/a.wav".into(), Area::Shared)
        );
        assert_eq!(
            r("home/notes.txt"),
            ("/home/notes.txt".into(), Area::Shared)
        );
        assert_eq!(r("apps/other/x"), ("/apps/other/x".into(), Area::Shared));
        assert_eq!(r("apps"), ("/apps".into(), Area::Shared));
        assert_eq!(r("apps/clock/x"), ("/apps/clock/x".into(), Area::Own));
        // Not reachable: these are names inside the app's directory.
        assert_eq!(
            r("dev/mic.wav"),
            ("/apps/clock/dev/mic.wav".into(), Area::Own)
        );
        assert_eq!(r("proc/apps"), ("/apps/clock/proc/apps".into(), Area::Own));
        assert_eq!(
            r("etc/passwd"),
            ("/apps/clock/etc/passwd".into(), Area::Own)
        );
        assert_eq!(r("tmpfile"), ("/apps/clock/tmpfile".into(), Area::Own));
    }

    #[test]
    fn names_are_safe_components() {
        assert_eq!(safe_name("clock", "/apps/x.wasm"), "clock");
        assert_eq!(safe_name("", "/apps/hello.wasm"), "hello");
        assert_eq!(safe_name("../etc", "/apps/hello-2.wasm"), "hello-2");
        assert_eq!(safe_name("a/b", "/apps/..wasm"), "app");
        assert_eq!(safe_name("имя", "/tmp/Тест.wasm"), "app");
        assert_eq!(safe_name(".hidden", "/x/y"), "y");
        assert_eq!(
            kv_file("clock", "a b/..%"),
            "/apps/clock/kv/a%20b%2f%2e%2e%25"
        );
        assert_eq!(
            kv_file("clock", "ключ").len(),
            "/apps/clock/kv/".len() + 8 * 3
        );
    }
}
