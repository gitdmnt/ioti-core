//! ZIP document packages (pi-utils `ar/zip-package.ts`) and the XML helpers the converters share.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

use roxmltree::{Document, Node, ParsingOptions};
use zip::ZipArchive;

use super::ConvertError;

/// Cap on distinct inflated bytes per package (pi-utils `DEFAULT_ARCHIVE_LIMITS.maxInMemorySize`).
const MAX_INFLATED_BYTES: usize = 256 * 1024 * 1024;

/// A ZIP package (OOXML, EPUB) whose members are inflated only when read. Each member counts once
/// toward the inflated-bytes cap, so a crafted package cannot amplify past it one member at a time.
pub(super) struct ZipPackage<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    members: HashSet<String>,
    counted: HashSet<String>,
    inflated: usize,
}

impl<'a> ZipPackage<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<Self, ConvertError> {
        let archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let members = archive
            .file_names()
            .filter_map(Result::ok)
            .filter(|name| !name.ends_with('/'))
            .map(|name| name.into_owned())
            .collect();
        Ok(Self {
            archive,
            members,
            counted: HashSet::new(),
            inflated: 0,
        })
    }

    /// Exact paths of every file member.
    pub fn members(&self) -> &HashSet<String> {
        &self.members
    }

    /// Inflate one member, or `None` when absent.
    pub fn read_bytes(&mut self, member: &str) -> Result<Option<Vec<u8>>, ConvertError> {
        if !self.members.contains(member) {
            return Ok(None);
        }
        let first_read = !self.counted.contains(member);
        let budget = if first_read {
            MAX_INFLATED_BYTES - self.inflated
        } else {
            MAX_INFLATED_BYTES
        };
        let file = self.archive.by_name(member).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(budget as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if first_read {
            self.counted.insert(member.to_string());
            self.inflated += bytes.len();
            if self.inflated > MAX_INFLATED_BYTES {
                return Err(format!(
                    "Archive is too large to read in memory ({} > {} limit)",
                    format_bytes(self.inflated),
                    format_bytes(MAX_INFLATED_BYTES)
                ));
            }
        }
        Ok(Some(bytes))
    }

    /// Inflate one member as UTF-8 text (BOM stripped, invalid bytes replaced), or `None` when
    /// absent. An empty member reads as `None`, matching omp's falsy checks on the text.
    pub fn read_text(&mut self, member: &str) -> Result<Option<String>, ConvertError> {
        let Some(bytes) = self.read_bytes(member)? else {
            return Ok(None);
        };
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let text = String::from_utf8_lossy(bytes).into_owned();
        Ok((!text.is_empty()).then_some(text))
    }
}

fn format_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", b / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1}MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.1}GB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

pub(super) fn parse_xml(xml: &str) -> Result<Document<'_>, ConvertError> {
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    Document::parse_with_options(xml, options).map_err(|e| format!("Invalid XML: {e}"))
}

/// Direct element children with local name `name`.
pub(super) fn children<'a, 'i>(
    node: Node<'a, 'i>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// First direct element child with local name `name`.
pub(super) fn child<'a, 'i>(
    node: Option<Node<'a, 'i>>,
    name: &'static str,
) -> Option<Node<'a, 'i>> {
    children(node?, name).next()
}

/// Follow a path of local names through first children.
pub(super) fn path<'a, 'i>(node: Node<'a, 'i>, names: &[&'static str]) -> Option<Node<'a, 'i>> {
    names.iter().try_fold(node, |n, name| child(Some(n), name))
}

/// Attribute by local name, ignoring its namespace prefix.
pub(super) fn attr<'a>(node: Option<Node<'a, '_>>, name: &str) -> Option<&'a str> {
    node?
        .attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

/// Element text as fast-xml-parser yields it: each text run between child elements trimmed.
pub(super) fn text_value(node: Node<'_, '_>) -> String {
    node.children()
        .filter(Node::is_text)
        .filter_map(|t| t.text())
        .map(str::trim)
        .collect()
}

/// `Id → Target` of an OOXML `.rels` part.
pub(super) fn relationship_targets(
    xml: Option<&str>,
) -> Result<HashMap<String, String>, ConvertError> {
    let Some(xml) = xml else {
        return Ok(HashMap::new());
    };
    let doc = parse_xml(xml)?;
    Ok(children(doc.root_element(), "Relationship")
        .filter_map(|r| {
            Some((
                attr(Some(r), "Id")?.to_string(),
                attr(Some(r), "Target")?.to_string(),
            ))
        })
        .collect())
}
