//! Unix-style path helpers. All VFS paths are absolute and normalised:
//! they start with `/`, contain no `.`/`..`/empty components and have no
//! trailing slash (except the root itself, which is `/`).

use alloc::string::String;

/// Normalise `path` relative to `cwd` (which must itself be absolute).
/// `..` above the root stays at the root, as on Unix.
pub fn resolve(cwd: &str, path: &str) -> String {
    let mut out = String::with_capacity(cwd.len() + path.len() + 1);
    if !path.starts_with('/') {
        push_components(&mut out, cwd);
    }
    push_components(&mut out, path);
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// Normalise an absolute path (a relative one is taken relative to `/`).
pub fn normalize(path: &str) -> String {
    resolve("/", path)
}

fn push_components(out: &mut String, path: &str) {
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(i) = out.rfind('/') {
                    out.truncate(i);
                }
            }
            c => {
                out.push('/');
                out.push_str(c);
            }
        }
    }
}

/// Parent directory of a normalised path (`/` for the root and top-level entries).
pub fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

/// Last component of a path (empty for `/`). Trailing slashes are ignored.
pub fn basename(path: &str) -> &str {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// Join a directory and a child name without normalising.
pub fn join(dir: &str, name: &str) -> String {
    let mut s = String::with_capacity(dir.len() + name.len() + 1);
    s.push_str(dir);
    if !dir.ends_with('/') {
        s.push('/');
    }
    s.push_str(name);
    s
}

/// If `path` is `prefix` or below it, return the remainder as an absolute
/// path inside `prefix` (`/` when equal).
pub fn strip_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix == "/" {
        return Some(path);
    }
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() {
        Some("/")
    } else if rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves() {
        assert_eq!(resolve("/", "a/b"), "/a/b");
        assert_eq!(resolve("/x/y", "../z"), "/x/z");
        assert_eq!(resolve("/x/y", "/q//w/./e/"), "/q/w/e");
        assert_eq!(resolve("/x", "../../.."), "/");
        assert_eq!(resolve("/x", ""), "/x");
        assert_eq!(resolve("/x", "."), "/x");
        assert_eq!(normalize("a"), "/a");
        assert_eq!(parent("/a/b"), "/a");
        assert_eq!(parent("/a"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(basename("/a/b"), "b");
        assert_eq!(basename("a/b/"), "b");
        assert_eq!(basename("/"), "");
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/a", "b"), "/a/b");
        assert_eq!(strip_prefix("/tmp/x", "/tmp"), Some("/x"));
        assert_eq!(strip_prefix("/tmp", "/tmp"), Some("/"));
        assert_eq!(strip_prefix("/tmpx", "/tmp"), None);
        assert_eq!(strip_prefix("/a", "/"), Some("/a"));
    }
}
