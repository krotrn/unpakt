use std::fs::File;
use std::io::Read;
use std::path::Path;

use super::package::{Header, inspect_package};
use super::stream::DataSource;
use super::{Confidence, FormatPlugin, read_head};
use crate::cancel::Cancel;
use crate::error::{Error, IoResultExt, Result};
use crate::model::{Arch, Artifact, FormatKind, PackageFamily, Payload, Script};

const LEAD_MAGIC: [u8; 4] = [0xED, 0xAB, 0xEE, 0xDB];
const HEADER_MAGIC: [u8; 4] = [0x8E, 0xAD, 0xE8, 0x01];
const LEAD_LEN: u64 = 96;
const MAX_INDEX_ENTRIES: u32 = 65_536;
const MAX_STORE_BYTES: u32 = 64 * 1024 * 1024;

const TAG_NAME: u32 = 1000;
const TAG_VERSION: u32 = 1001;
const TAG_RELEASE: u32 = 1002;
const TAG_EPOCH: u32 = 1003;
const TAG_ARCH: u32 = 1022;
const TAG_SOURCERPM: u32 = 1044;
const TAG_REQUIRENAME: u32 = 1049;
/// Install and removal scripts: the tag of the text, the tag of the interpreter
/// with its arguments, the label. `%post -p /sbin/ldconfig` has no text.
const SCRIPT_TAGS: [(u32, u32, &str); 8] = [
    (1023, 1085, "%pre"),
    (1024, 1086, "%post"),
    (1025, 1087, "%preun"),
    (1026, 1088, "%postun"),
    (1151, 1153, "%pretrans"),
    (1152, 1154, "%posttrans"),
    (5103, 5105, "%preuntrans"),
    (5104, 5106, "%postuntrans"),
];
/// Trigger scripts run on other packages' events; the tags are as above, but
/// hold one text and one interpreter per trigger.
const TRIGGER_TAGS: [(u32, u32, &str); 3] = [
    (1065, 1092, "%trigger"),
    (5066, 5067, "%filetrigger"),
    (5076, 5077, "%transfiletrigger"),
];
const DEFAULT_INTERPRETER: &str = "/bin/sh";
const MAX_TRIGGERS: usize = 64;

const TYPE_INT32: u32 = 4;
const TYPE_STRING: u32 = 6;
const TYPE_STRING_ARRAY: u32 = 8;
const TYPE_I18N_STRING: u32 = 9;

pub struct Rpm;

impl FormatPlugin for Rpm {
    fn kind(&self) -> FormatKind {
        FormatKind::Rpm
    }

    fn sniff(&self, a: &Artifact) -> Result<Confidence> {
        Ok(if read_head(&a.path, 4)? == LEAD_MAGIC {
            Confidence::Yes
        } else {
            Confidence::No
        })
    }

    fn inspect(&self, a: &Artifact, cancel: &Cancel) -> Result<Payload> {
        let mut file = File::open(&a.path).at(&a.path)?;
        let mut lead = [0u8; LEAD_LEN as usize];
        read_exact(&mut file, &mut lead, &a.path)?;
        if lead[..4] != LEAD_MAGIC {
            return Err(Error::Parse("not an rpm file".into()));
        }
        if u16::from_be_bytes([lead[6], lead[7]]) != 0 {
            return Err(source_rpm());
        }
        let signature = read_header(&mut file, &a.path)?;
        let skip = (8 - signature.total % 8) % 8;
        let mut padding = vec![0u8; skip as usize];
        read_exact(&mut file, &mut padding, &a.path)?;
        let main = read_header(&mut file, &a.path)?;
        let offset = LEAD_LEN + signature.total + skip + main.total;

        let one = |tag: u32, what: &str| {
            main.strings(tag, 1)?
                .into_iter()
                .next()
                .ok_or_else(|| Error::Parse(format!("rpm has no {what} tag")))
        };
        if main.find(TAG_SOURCERPM).is_none() {
            return Err(source_rpm());
        }
        let name = one(TAG_NAME, "name")?;
        let vr = format!(
            "{}-{}",
            one(TAG_VERSION, "version")?,
            one(TAG_RELEASE, "release")?
        );
        // PackageKit reports the epoch ahead of the version once it is above 0.
        let version = match main.int32(TAG_EPOCH)? {
            Some(epoch) if epoch > 0 => format!("{epoch}:{vr}"),
            _ => vr,
        };
        let arch = one(TAG_ARCH, "arch")?;
        let depends = main
            .strings(TAG_REQUIRENAME, usize::MAX)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !r.starts_with("rpmlib(") && !r.starts_with('/'))
            .collect();
        let scripts = read_scripts(&main)?;
        let header = Header {
            family: PackageFamily::Rpm,
            name,
            version,
            arch,
            depends,
            scripts,
            data: DataSource::Cpio {
                path: a.path.clone(),
                offset,
            },
        };
        inspect_package(a, header, &Arch::current(), cancel)
    }
}

fn read_scripts(main: &RpmHeader) -> Result<Vec<Script>> {
    let mut scripts = Vec::new();
    for (body_tag, interpreter_tag, label) in SCRIPT_TAGS {
        let body = main.strings(body_tag, 1)?.pop();
        let interpreter = main.strings(interpreter_tag, usize::MAX)?;
        if body.is_some() || !interpreter.is_empty() {
            scripts.push(script(
                label,
                body.unwrap_or_default(),
                &interpreter.join(" "),
            ));
        }
    }
    for (body_tag, interpreter_tag, label) in TRIGGER_TAGS {
        let mut bodies = main.strings(body_tag, MAX_TRIGGERS)?;
        let mut interpreters = main.strings(interpreter_tag, MAX_TRIGGERS)?;
        let count = bodies.len().max(interpreters.len());
        bodies.resize_with(count, String::new);
        interpreters.resize_with(count, String::new);
        for (body, interpreter) in bodies.into_iter().zip(&interpreters) {
            scripts.push(script(label, body, interpreter));
        }
    }
    Ok(scripts)
}

/// An interpreter other than the default is a program run as root in its own
/// right, so it shows in the name and is checked as a line of the script.
fn script(label: &str, body: String, interpreter: &str) -> Script {
    if interpreter.is_empty() || interpreter == DEFAULT_INTERPRETER {
        return Script {
            name: label.to_string(),
            text: body,
        };
    }
    Script {
        name: format!("{label} ({})", interpreter.escape_debug()),
        text: if body.is_empty() {
            interpreter.to_string()
        } else {
            format!("{body}\n{interpreter}")
        },
    }
}

fn source_rpm() -> Error {
    Error::Unsupported("source rpm".into())
}

fn read_exact(file: &mut File, buf: &mut [u8], path: &Path) -> Result<()> {
    file.read_exact(buf).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::Parse("rpm is truncated".into())
        } else {
            Error::Io {
                path: path.to_path_buf(),
                source: e,
            }
        }
    })
}

struct Entry {
    tag: u32,
    kind: u32,
    offset: u32,
    count: u32,
}

struct RpmHeader {
    entries: Vec<Entry>,
    store: Vec<u8>,
    /// Bytes the header occupies in the file, excluding any padding.
    total: u64,
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_header(file: &mut File, path: &Path) -> Result<RpmHeader> {
    let mut head = [0u8; 16];
    read_exact(file, &mut head, path)?;
    if head[..4] != HEADER_MAGIC {
        return Err(Error::Parse("invalid rpm header magic".into()));
    }
    let count = be32(&head[8..12]);
    let size = be32(&head[12..16]);
    if count > MAX_INDEX_ENTRIES {
        return Err(Error::Parse("rpm header has too many entries".into()));
    }
    if size > MAX_STORE_BYTES {
        return Err(Error::Parse("rpm header store is too large".into()));
    }
    let mut index = vec![0u8; count as usize * 16];
    read_exact(file, &mut index, path)?;
    let mut store = Vec::new();
    file.take(u64::from(size))
        .read_to_end(&mut store)
        .at(path)?;
    if store.len() != size as usize {
        return Err(Error::Parse("rpm is truncated".into()));
    }
    let entries = index
        .as_chunks::<16>()
        .0
        .iter()
        .map(|c| Entry {
            tag: be32(&c[0..4]),
            kind: be32(&c[4..8]),
            offset: be32(&c[8..12]),
            count: be32(&c[12..16]),
        })
        .collect();
    Ok(RpmHeader {
        entries,
        store,
        total: 16 + u64::from(count) * 16 + u64::from(size),
    })
}

impl RpmHeader {
    fn find(&self, tag: u32) -> Option<&Entry> {
        self.entries.iter().find(|e| e.tag == tag)
    }

    /// The first value of an INT32 tag; `None` when the tag is absent.
    fn int32(&self, tag: u32) -> Result<Option<u32>> {
        let Some(e) = self.find(tag) else {
            return Ok(None);
        };
        if e.kind != TYPE_INT32 || e.count == 0 {
            return Err(Error::Parse(format!("rpm tag {tag} is not an integer")));
        }
        let bad = || Error::Parse(format!("rpm tag {tag} runs past its store"));
        let start = e.offset as usize;
        let end = (e.count as usize)
            .checked_mul(4)
            .and_then(|len| start.checked_add(len))
            .ok_or_else(bad)?;
        let bytes = self.store.get(start..end).ok_or_else(bad)?;
        Ok(Some(be32(bytes)))
    }

    /// Up to `limit` strings of a string, string-array or i18n-string tag;
    /// empty when the tag is absent.
    fn strings(&self, tag: u32, limit: usize) -> Result<Vec<String>> {
        let Some(e) = self.find(tag) else {
            return Ok(Vec::new());
        };
        let wanted = match e.kind {
            TYPE_STRING_ARRAY => e.count as usize,
            TYPE_STRING | TYPE_I18N_STRING => 1,
            _ => return Err(Error::Parse(format!("rpm tag {tag} is not a string"))),
        };
        let bad = || Error::Parse(format!("rpm tag {tag} runs past its store"));
        let mut rest = self.store.get(e.offset as usize..).ok_or_else(bad)?;
        let mut out = Vec::new();
        for _ in 0..wanted.min(limit) {
            let end = rest.iter().position(|b| *b == 0).ok_or_else(bad)?;
            out.push(String::from_utf8_lossy(&rest[..end]).into_owned());
            rest = &rest[end + 1..];
        }
        Ok(out)
    }
}
