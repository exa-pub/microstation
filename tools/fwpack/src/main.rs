//! `fwpack`: wrap a station firmware image into an update package, check a package, write the
//! manifest for static hosting. See `README.md`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fwupdate::image::{self, ImageError};
use fwupdate::manifest::MAX_URL;
use fwupdate::package::{EXTENSION, HEADER_LEN};
use fwupdate::{BoardId, Header, Version};
use sha2::{Digest, Sha256};

const USAGE: &str = "\
fwpack: firmware packages for the station's over-the-air update

usage:
  fwpack pack --image APP.bin --for ID --chip SOC [--version X.Y.Z] [options] [-o OUT.gbfw]
      --image FILE       application image as the bootloader expects it in a slot
                         (espflash save-image --chip esp32 ELF APP.bin; not the merged image)
      --for ID           the image's id (s3-compact); a board's (core2-v13) for the stations from
                         when each board had its own image
      --version X.Y.Z    firmware version (major, minor up to 255; patch up to 65535);
                         default: the version in the image's application descriptor, and
                         it must equal that one (the station would refuse the package)
      --force-version    pack although --version differs from the image's own (tests only)
      --min-from X.Y.Z   the package may only be installed over this version or newer
      --build TEXT       build tag shown to the user (default: the version; 32 characters)
      --chip SOC         the chip: esp32 | esp32s3 | esp32p4 (a descriptor's [chip] soc) | 0xNNNN;
                         the image must be for it
      --allow-invalid-image   pack an image that fails validation (for tests only)
      -o FILE            output (default: ID-VERSION.gbfw in the current directory)

  fwpack verify PACKAGE [--for ID] [--chip SOC]
      check header, SHA-256 and the image inside; print what the package contains

  fwpack manifest [options] -o manifest.json PACKAGE...
      write the manifest that lists the given packages (upload it next to them)
      --base-url URL     prefix for the package URLs (default: relative to the manifest)
      --boards \"ID ...\"  the boards the releases are for (default: not said: any)
      --rollout X.Y.Z=N  offer this version automatically to N percent of the stations
      --notes X.Y.Z=TEXT free text for humans

Packages are not signed: the station checks integrity (checksum, SHA-256), not origin.
";

struct Fail(String);

impl<E: std::error::Error> From<E> for Fail {
    fn from(e: E) -> Self {
        Fail(e.to_string())
    }
}

fn fail<T>(msg: impl Into<String>) -> Result<T, Fail> {
    Err(Fail(msg.into()))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("pack") => pack(&args[1..]),
        Some("verify") => verify(&args[1..]),
        Some("manifest") => manifest(&args[1..]),
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Fail(msg)) => {
            eprintln!("fwpack: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// Options with a value, flags, positional arguments.
struct Args {
    options: Vec<(String, String)>,
    flags: Vec<String>,
    positional: Vec<String>,
}

fn parse_args(args: &[String], with_value: &[&str], flags: &[&str]) -> Result<Args, Fail> {
    let mut out = Args {
        options: Vec::new(),
        flags: Vec::new(),
        positional: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if with_value.contains(&a.as_str()) {
            let Some(value) = it.next() else {
                return fail(format!("{a} needs a value"));
            };
            out.options.push((a.clone(), value.clone()));
        } else if flags.contains(&a.as_str()) {
            out.flags.push(a.clone());
        } else if a.starts_with('-') && a.len() > 1 {
            return fail(format!("unknown option {a}"));
        } else {
            out.positional.push(a.clone());
        }
    }
    Ok(out)
}

impl Args {
    fn get(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.options
            .iter()
            .filter(move |(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn need(&self, name: &str) -> Result<&str, Fail> {
        match self.get(name) {
            Some(v) => Ok(v),
            None => fail(format!("{name} is required")),
        }
    }
}

fn version(text: &str) -> Result<Version, Fail> {
    match Version::parse(text) {
        Some(v) if !v.is_none() => Ok(v),
        _ => fail(format!("\"{text}\" is not a version (X.Y.Z, not 0.0.0)")),
    }
}

/// `--chip`: the board's SoC as its descriptor names it (`[chip] soc`), or a chip id.
fn chip_arg(text: &str) -> Result<u16, Fail> {
    if let Some(id) = image::chip_of_soc(text) {
        return Ok(id);
    }
    u16::from_str_radix(text.trim_start_matches("0x"), 16)
        .or_else(|_| fail("--chip: esp32, esp32s3, esp32p4 or 0xNNNN"))
}

fn chip_name(id: u16) -> String {
    match id {
        image::CHIP_ESP32 => "ESP32".into(),
        image::CHIP_ESP32S3 => "ESP32-S3".into(),
        image::CHIP_ESP32P4 => "ESP32-P4".into(),
        other => format!("chip {other:#06x}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn pack(args: &[String]) -> Result<(), Fail> {
    let a = parse_args(
        args,
        &[
            "--image",
            "--for",
            "--version",
            "--min-from",
            "--build",
            "--chip",
            "-o",
        ],
        &["--allow-invalid-image", "--force-version"],
    )?;
    if !a.positional.is_empty() {
        return fail(format!("unexpected argument {}", a.positional[0]));
    }
    let id = image_id(a.need("--for")?)?;
    let chip = chip_arg(a.need("--chip")?)?;
    let path = a.need("--image")?;
    let mut data = std::fs::read(path).map_err(|e| Fail(format!("{path}: {e}")))?;
    match image::validate(&data) {
        Ok(info) => {
            // espflash may pad the file; a slot dump has old bytes behind the image
            if data[info.len as usize..].iter().any(|&b| b != 0xFF) {
                return fail(format!(
                    "{path}: {} bytes follow the image (a merged flash image? pack the application image only)",
                    data.len() - info.len as usize
                ));
            }
            data.truncate(info.len as usize);
            if info.chip_id != chip {
                return fail(format!(
                    "{path} is an image for {}, {id} is for an {}",
                    chip_name(info.chip_id),
                    chip_name(chip)
                ));
            }
        }
        Err(e) if a.flags.iter().any(|f| f == "--allow-invalid-image") => {
            eprintln!("fwpack: warning: {path}: {e} (packed anyway)");
        }
        Err(ImageError::NotAnImage) if data.get(0x1000) == Some(&image::IMAGE_MAGIC) => {
            return fail(format!(
                "{path} looks like a merged flash image; pack the application image (espflash save-image without --merge)"
            ));
        }
        Err(e) => return fail(format!("{path}: {e}")),
    }
    if data.is_empty() || data.len() > u32::MAX as usize {
        return fail(format!("{path}: unusable length"));
    }
    // the version: what the image says about itself, unless told otherwise
    let own = image::app_desc_version(&data).and_then(Version::parse);
    let version = match (a.get("--version"), own) {
        (Some(text), Some(own)) => {
            let given = version(text)?;
            if given != own && !a.flags.iter().any(|f| f == "--force-version") {
                return fail(format!(
                    "{path} reports version {own} (its application descriptor), --version says {given}: the station would refuse this package"
                ));
            }
            given
        }
        (Some(text), None) => version(text)?,
        (None, Some(own)) if !own.is_none() => own,
        (None, _) => return fail("the image has no application descriptor: --version is required"),
    };
    let min_from = match a.get("--min-from") {
        Some(t) => version_or_any(t)?,
        None => Version::NONE,
    };
    if min_from > version {
        return fail("--min-from is above --version");
    }
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&Sha256::digest(&data));
    let build = a
        .get("--build")
        .map_or_else(|| version.to_string(), str::to_string);
    let header = Header {
        image: id,
        version,
        min_from,
        image_len: data.len() as u32,
        sha256,
        build: Header::build_tag(&build),
        trailer_len: 0,
    };
    let out = a.get("-o").map_or_else(
        || PathBuf::from(format!("{id}-{version}.{EXTENSION}")),
        PathBuf::from,
    );
    let mut bytes = header.encode().to_vec();
    bytes.extend_from_slice(&data);
    std::fs::write(&out, &bytes).map_err(|e| Fail(format!("{}: {e}", out.display())))?;
    println!(
        "{}: {id} {version}, image {} bytes, package {} bytes, sha256 {}",
        out.display(),
        data.len(),
        bytes.len(),
        hex(&sha256)
    );
    Ok(())
}

fn image_id(text: &str) -> Result<BoardId, Fail> {
    match BoardId::new(text) {
        Some(id) => Ok(id),
        None => fail(format!("\"{text}\" is not an id (1..16 of a-z 0-9 - _)")),
    }
}

fn version_or_any(text: &str) -> Result<Version, Fail> {
    if text == "any" || text == "0.0.0" {
        Ok(Version::NONE)
    } else {
        version(text)
    }
}

/// A package file, checked: header, lengths, hash.
struct Package {
    header: Header,
    image: Vec<u8>,
    file_len: u64,
}

fn load_package(path: &str) -> Result<Package, Fail> {
    let bytes = std::fs::read(path).map_err(|e| Fail(format!("{path}: {e}")))?;
    let header = Header::parse(&bytes).map_err(|e| Fail(format!("{path}: {e}")))?;
    let start = header.data_offset() as usize;
    let end = start + header.image_len as usize;
    if bytes.len() < end {
        return fail(format!(
            "{path}: truncated ({} of {end} bytes)",
            bytes.len()
        ));
    }
    if bytes.len() > end {
        return fail(format!(
            "{path}: {} bytes after the end of the package",
            bytes.len() - end
        ));
    }
    let image = bytes[start..end].to_vec();
    if Sha256::digest(&image)[..] != header.sha256 {
        return fail(format!(
            "{path}: the image does not match the SHA-256 in the header"
        ));
    }
    Ok(Package {
        header,
        image,
        file_len: bytes.len() as u64,
    })
}

fn verify(args: &[String]) -> Result<(), Fail> {
    let a = parse_args(args, &["--for", "--chip"], &[])?;
    let [path] = a.positional.as_slice() else {
        return fail("verify takes one package file");
    };
    let pkg = load_package(path)?;
    let h = &pkg.header;
    println!("package: {path}");
    println!("format: {}", fwupdate::package::FORMAT);
    println!("for: {}", h.image);
    println!("version: {}", h.version);
    if h.min_from.is_none() {
        println!("min_from: any");
    } else {
        println!("min_from: {}", h.min_from);
    }
    println!("build: {}", h.build_str());
    println!(
        "size: {} (header {HEADER_LEN}, trailer {})",
        pkg.file_len, h.trailer_len
    );
    println!("sha256: {}", hex(&h.sha256));
    let info = image::validate(&pkg.image).map_err(|e| Fail(format!("{path}: {e}")))?;
    if info.len != h.image_len {
        return fail(format!(
            "{path}: the application image is {} bytes, the package carries {}",
            info.len, h.image_len
        ));
    }
    println!(
        "image: {} bytes, {}, {} segments, entry {:#010x}",
        info.len,
        chip_name(info.chip_id),
        info.segments,
        info.entry
    );
    if let Some(own) = image::app_desc_version(&pkg.image).and_then(Version::parse)
        && own != h.version
    {
        return fail(format!(
            "{path}: the image reports version {own}, the package says {}: a station refuses it",
            h.version
        ));
    }
    if let Some(chip) = a.get("--chip").map(chip_arg).transpose()?
        && chip != info.chip_id
    {
        return fail(format!(
            "{path}: {} is for an {}, the image is for {}",
            h.image,
            chip_name(chip),
            chip_name(info.chip_id)
        ));
    }
    if let Some(want) = a.get("--for")
        && want != h.image.as_str()
    {
        return fail(format!("{path}: package is for {}, not {want}", h.image));
    }
    println!("OK");
    Ok(())
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `--name VERSION=VALUE` options as (version, value).
fn per_version<'a>(a: &'a Args, name: &'a str) -> Result<Vec<(Version, &'a str)>, Fail> {
    a.all(name)
        .map(|item| match item.split_once('=') {
            Some((ver, value)) => Ok((version(ver)?, value)),
            None => fail(format!("{name} takes VERSION=VALUE")),
        })
        .collect()
}

fn manifest(args: &[String]) -> Result<(), Fail> {
    let a = parse_args(
        args,
        &["--base-url", "--boards", "--rollout", "--notes", "-o"],
        &[],
    )?;
    let out = a.need("-o")?;
    if a.positional.is_empty() {
        return fail("manifest needs at least one package");
    }
    let rollouts = per_version(&a, "--rollout")?;
    let notes = per_version(&a, "--notes")?;
    let base = a.get("--base-url").unwrap_or("");
    if !base.is_empty() && !(base.starts_with("https://") || base.starts_with("http://")) {
        return fail("--base-url must start with https:// or http://");
    }
    let mut releases: Vec<(Version, String)> = Vec::new();
    let mut image: Option<BoardId> = None;
    let mut boards = String::new();
    for id in a.get("--boards").unwrap_or("").split_ascii_whitespace() {
        let sep = if boards.is_empty() { "" } else { ", " };
        let _ = write!(boards, "{sep}\"{}\"", image_id(id)?);
    }
    for path in &a.positional {
        let pkg = load_package(path)?;
        let h = &pkg.header;
        image::validate(&pkg.image).map_err(|e| Fail(format!("{path}: {e}")))?;
        match image {
            None => image = Some(h.image),
            Some(i) if i != h.image => {
                return fail(format!(
                    "{path} is for {}, the others for {i}: one manifest per image",
                    h.image
                ));
            }
            Some(_) => {}
        }
        if releases.iter().any(|(ver, _)| *ver == h.version) {
            return fail(format!("version {} is listed twice", h.version));
        }
        let name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Fail(format!("{path}: unusable file name")))?;
        let url = if base.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", base.trim_end_matches('/'))
        };
        if url.len() > MAX_URL || !url.bytes().all(|b| (0x21..0x7F).contains(&b)) {
            return fail(format!(
                "{url}: URLs must be printable ASCII without spaces, at most {MAX_URL} bytes"
            ));
        }
        let mut entry = format!(
            "    {{\n      \"version\": \"{}\",\n      \"url\": {},\n      \"size\": {},\n      \"sha256\": \"{}\"",
            h.version,
            json_string(&url),
            pkg.file_len,
            hex(&h.sha256)
        );
        if !boards.is_empty() {
            let _ = write!(entry, ",\n      \"boards\": [{boards}]");
        }
        if !h.min_from.is_none() {
            let _ = write!(entry, ",\n      \"min_from\": \"{}\"", h.min_from);
        }
        if let Some((_, pct)) = rollouts.iter().find(|(ver, _)| *ver == h.version) {
            match pct.parse::<u8>() {
                Ok(n) if n <= 100 => {
                    let _ = write!(entry, ",\n      \"rollout\": {n}");
                }
                _ => return fail("--rollout: a percentage 0..100"),
            }
        }
        if let Some((_, text)) = notes.iter().find(|(ver, _)| *ver == h.version) {
            let _ = write!(entry, ",\n      \"notes\": {}", json_string(text));
        }
        entry.push_str("\n    }");
        releases.push((h.version, entry));
    }
    for (ver, _) in rollouts.iter().chain(&notes) {
        if !releases.iter().any(|(listed, _)| listed == ver) {
            return fail(format!("version {ver} is not among the packages"));
        }
    }
    releases.sort_by_key(|x| std::cmp::Reverse(x.0));
    let image = image.expect("at least one package");
    let text = format!(
        "{{\n  \"format\": 1,\n  \"board\": \"{image}\",\n  \"releases\": [\n{}\n  ]\n}}\n",
        releases
            .iter()
            .map(|(_, e)| e.as_str())
            .collect::<Vec<_>>()
            .join(",\n")
    );
    if text.len() >= fwupdate::install::PAGE {
        return fail(format!(
            "the manifest would be {} bytes; the station reads at most {}: list fewer releases",
            text.len(),
            fwupdate::install::PAGE - 1
        ));
    }
    std::fs::write(out, &text).map_err(|e| Fail(format!("{out}: {e}")))?;
    println!(
        "{out}: {image}, {} release(s), newest {}",
        releases.len(),
        releases[0].0
    );
    Ok(())
}
