use std::collections::BTreeSet;
use std::io;

use hstn_core::{Digest, RPath, Root};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScriptKey(pub Digest);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchDigest {
    File(Digest),
    Dir(Digest),
    Missing,
}

const WATCH_DIR_PREFIX: &str = "dir:";
const WATCH_MISSING: &str = "missing";

impl WatchDigest {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw == WATCH_MISSING {
            return Some(Self::Missing);
        }
        match raw.strip_prefix(WATCH_DIR_PREFIX) {
            Some(hex) => canonical_digest(hex).map(Self::Dir),
            None => canonical_digest(raw).map(Self::File),
        }
    }

    pub fn encode(&self) -> String {
        match self {
            Self::File(digest) => digest.to_hex(),
            Self::Dir(digest) => format!("{WATCH_DIR_PREFIX}{}", digest.to_hex()),
            Self::Missing => WATCH_MISSING.to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptEntry {
    pub files: Vec<(String, WatchDigest)>,
    pub env: Vec<(String, Option<String>)>,
    pub scan: Option<Digest>,
    pub pinned: Vec<(String, String)>,
    pub result: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptOutput {
    pub rel: String,
    pub blob: Digest,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptResult {
    pub out: Vec<ScriptOutput>,
    pub stdout: String,
    pub stderr: String,
}

impl ScriptEntry {
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let doc = parse_document(bytes)?;
        Self::from_document(&doc).ok_or_else(|| malformed("build-script entry"))
    }

    pub fn encode(&self) -> Vec<u8> {
        let pairs = |items: &[(String, String)]| -> Vec<Value> {
            items
                .iter()
                .map(|(first, second)| json!([first, second]))
                .collect()
        };
        let env: Vec<Value> = self
            .env
            .iter()
            .map(|(name, value)| json!([name, value]))
            .collect();
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|(path, watch)| json!([path, watch.encode()]))
            .collect();
        let pinned = pairs(&self.pinned);
        encode_document(&json!({
            "env": env,
            "files": files,
            "pinned": pinned,
            "result": self.result.to_hex(),
            "scan": self.scan.map(|digest| digest.to_hex()),
        }))
    }

    pub fn required_blobs(&self, result: &ScriptResult) -> BTreeSet<Digest> {
        std::iter::once(self.result)
            .chain(result.out.iter().map(|item| item.blob))
            .collect()
    }

    fn from_document(doc: &Value) -> Option<Self> {
        let files = doc["files"]
            .as_array()?
            .iter()
            .map(|item| Some((text_at(item, 0)?, WatchDigest::parse(&text_at(item, 1)?)?)))
            .collect::<Option<_>>()?;
        let env = doc["env"]
            .as_array()?
            .iter()
            .map(|item| Some((text_at(item, 0)?, optional_text(pair(item)?.get(1)?)?)))
            .collect::<Option<_>>()?;
        let pinned = doc["pinned"]
            .as_array()?
            .iter()
            .map(|item| Some((text_at(item, 0)?, text_at(item, 1)?)))
            .collect::<Option<_>>()?;
        let scan = match optional_text(&doc["scan"])? {
            Some(hex) => Some(Digest::from_hex(&hex).ok()?),
            None => None,
        };
        Some(Self {
            files,
            env,
            scan,
            pinned,
            result: digest_field(doc, "result")?,
        })
    }
}

impl ScriptResult {
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        let doc = parse_document(bytes)?;
        Self::from_document(&doc).ok_or_else(|| malformed("build-script result"))
    }

    pub fn encode(&self) -> Vec<u8> {
        let out: Vec<Value> = self
            .out
            .iter()
            .map(|item| {
                json!({
                    "blob": item.blob.to_hex(),
                    "executable": item.executable,
                    "rel": item.rel,
                })
            })
            .collect();
        encode_document(&json!({
            "out": out,
            "stderr": self.stderr,
            "stdout": self.stdout,
        }))
    }

    fn from_document(doc: &Value) -> Option<Self> {
        let out = doc["out"]
            .as_array()?
            .iter()
            .map(|item| {
                Some(ScriptOutput {
                    rel: safe_output_rel(item["rel"].as_str()?)?,
                    blob: digest_field(item, "blob")?,
                    executable: item["executable"].as_bool()?,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            out,
            stdout: doc["stdout"].as_str()?.to_string(),
            stderr: doc["stderr"].as_str()?.to_string(),
        })
    }
}

fn parse_document(bytes: &[u8]) -> io::Result<Value> {
    serde_json::from_slice(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn encode_document(doc: &Value) -> Vec<u8> {
    doc.to_string().into_bytes()
}

fn malformed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("malformed {what}"))
}

fn pair(item: &Value) -> Option<&Vec<Value>> {
    item.as_array().filter(|fields| fields.len() == 2)
}

fn text_at(item: &Value, index: usize) -> Option<String> {
    pair(item)?.get(index)?.as_str().map(str::to_string)
}

fn optional_text(value: &Value) -> Option<Option<String>> {
    match value {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text.clone())),
        _ => None,
    }
}

fn safe_output_rel(rel: &str) -> Option<String> {
    (!rel.is_empty() && RPath::from_utf8(Root::Target, rel).is_ok()).then(|| rel.to_string())
}

fn canonical_digest(hex: &str) -> Option<Digest> {
    Digest::from_hex(hex)
        .ok()
        .filter(|digest| digest.to_hex() == hex)
}

fn digest_field(doc: &Value, name: &str) -> Option<Digest> {
    Digest::from_hex(doc[name].as_str()?).ok()
}
