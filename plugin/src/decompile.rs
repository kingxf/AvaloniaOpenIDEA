//! Decompilation cache and "Go to Decompiled Source": the background queue
//! and timer that decompile Avalonia types/members from the project's built
//! assemblies, the persisted symbol index (`decompile-index.json`), and the
//! definition jumps that consume both.

use std::collections::HashMap;

use openidea_plugin::host::{self, Command};
use openidea_plugin::providers::Document as EditorDocument;
use openidea_plugin::text;
use openidea_plugin::{
    Error, FileKind, Invocation, Location, LogLevel, NotificationLevel, Position, Project, Range,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AxamlAttributeDefinition, Main, attribute_value_at, axaml_attribute_definition, axaml_stem,
    base_name, chinese_ui, ensure_tool_files, find_csharp_member, find_csproj, is_cs_ident_char,
    join, location_from_pos, norm, parent_dir, same_path, simple_type_name, tail,
    type_declaration, utf16_len, xaml_data_type, xaml_word_at, xml_tag_text,
};

/// The ICSharpCode.Decompiler-based helper used for "Go to Decompiled Source".
/// Extracted to the plugin's private directory on activation; run with `dotnet`.
const DECOMPILER_FILES: [(&str, &[u8]); 4] = [
    (
        "AvaloniaDecompiler.dll",
        include_bytes!("../decompiler-bin/AvaloniaDecompiler.dll"),
    ),
    (
        "ICSharpCode.Decompiler.dll",
        include_bytes!("../decompiler-bin/ICSharpCode.Decompiler.dll"),
    ),
    (
        "AvaloniaDecompiler.runtimeconfig.json",
        include_bytes!("../decompiler-bin/AvaloniaDecompiler.runtimeconfig.json"),
    ),
    (
        "AvaloniaDecompiler.deps.json",
        include_bytes!("../decompiler-bin/AvaloniaDecompiler.deps.json"),
    ),
];

/// Timer event that runs queued background decompilations and auto-opens the result.
pub(super) const DECOMPILE_TIMER: &str = "decompile-poll";

const DOCUMENTED_SOURCE_PREFIX: &str = "AvaloniaDecompiled-docs-nav-";

#[derive(Clone)]
pub(super) enum DecompileKind {
    Type { name: String },
    Member { owner: String, member: String },
    XamlType {
        name: String,
        assembly: Option<String>,
        xml_namespace: Option<String>,
        member: Option<String>,
    },
    Symbol(SymbolTarget),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SymbolTarget {
    module: String,
    mvid: String,
    #[serde(rename = "type")]
    owner: String,
    token: u32,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct SymbolPosition {
    line: u32,
    col: u32,
    width: u32,
}

impl SymbolPosition {
    fn cached(self, path: String) -> CachedLocation {
        CachedLocation { path, line: self.line, col: self.col, width: self.width }
    }
}

#[derive(Serialize, Deserialize)]
struct SymbolLink {
    from: SymbolPosition,
    local: Option<SymbolPosition>,
    target: Option<SymbolTarget>,
}

#[derive(Serialize, Deserialize)]
struct SourceNavigation {
    origin: String,
    fingerprint: String,
    links: Vec<SymbolLink>,
}

#[derive(Clone)]
pub(super) struct DecompileRequest {
    /// Cache key in `decompile-index.json` (e.g. `T|Button`, `M|Button|Content`).
    key: String,
    kind: DecompileKind,
    doc_path: String,
}

/// A verified jump target in a decompiled C# file, persisted between sessions.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedLocation {
    path: String,
    line: u32,
    col: u32,
    width: u32,
}

impl CachedLocation {
    fn into_location(self) -> Location {
        Location {
            path: self.path,
            range: Range::new(
                Position::new(self.line, self.col),
                Position::new(self.line, self.col + self.width),
            ),
        }
    }
}

pub(super) const AVALONIA_XMLNS: &str = "https://github.com/avaloniaui";
pub(super) const XAML_XMLNS: &str = "http://schemas.microsoft.com/winfx/2006/xaml";

fn clr_xaml_target(uri: &str, name: &str, member: Option<&str>) -> Option<(String, DecompileKind)> {
    let mapping = uri.strip_prefix("clr-namespace:").or_else(|| uri.strip_prefix("using:"));
    let (name, assembly, xml_namespace) = if let Some(mapping) = mapping {
        let (namespace, assembly) = mapping.split_once(";assembly=").unwrap_or((mapping, ""));
        let name = if namespace.is_empty() { name.into() } else { format!("{namespace}.{name}") };
        (name, (!assembly.is_empty()).then(|| assembly.to_string()), None)
    } else {
        (name.into(), None, Some(uri.to_string()))
    };
    let key = format!("X|{uri}|{name}|{}", member.unwrap_or_default());
    Some((key, DecompileKind::XamlType {
        name, assembly, xml_namespace, member: member.map(str::to_string),
    }))
}

fn xaml_owner_target(node: roxmltree::Node<'_, '_>, owner: &str, member: Option<&str>) -> Option<(String, DecompileKind)> {
    let (prefix, name) = owner.split_once(':').map_or((None, owner), |(prefix, name)| (Some(prefix), name));
    if !is_xaml_identifier(name) || member.is_some_and(|name| !is_xaml_identifier(name)) { return None; }
    let uri = node.lookup_namespace_uri(prefix);
    match uri {
        Some(AVALONIA_XMLNS) | None if prefix.is_none() || uri.is_some() => Some(match member {
            Some(member) => (format!("M|{name}|{member}"), DecompileKind::Member { owner: name.into(), member: member.into() }),
            None => (format!("T|{name}"), DecompileKind::Type { name: name.into() }),
        }),
        Some(uri) => clr_xaml_target(uri, name, member),
        None => None,
    }
}

pub(super) fn is_xaml_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|ch| ch == '_' || ch.is_alphabetic()) && chars.all(is_cs_ident_char)
}

pub(super) fn qualified_xaml_target(
    node: roxmltree::Node<'_, '_>, source: &str, span: std::ops::Range<usize>, word_start: usize,
) -> Option<(String, DecompileKind)> {
    let raw = source.get(span.clone())?;
    let value = raw.trim();
    let (owner, member) = value.rsplit_once('.')?;
    if member.contains('.') || !is_xaml_identifier(member) { return None; }
    let start = span.start + raw.len() - raw.trim_start().len();
    let owner_start = owner.split_once(':').map_or(start, |(prefix, _)| start + prefix.len() + 1);
    let member_start = start + owner.len() + 1;
    if word_start >= member_start && word_start < member_start + member.len() {
        xaml_owner_target(node, owner, Some(member))
    } else if word_start >= owner_start && word_start < member_start - 1 {
        xaml_owner_target(node, owner, None)
    } else {
        None
    }
}

pub(super) fn find_csharp_type(text: &str, path: &str, name: &str) -> Option<Location> {
    for (idx, raw) in text.lines().enumerate() {
        if let Some((declared, column)) = type_declaration(raw) {
            if declared == name {
                return Some(Location {
                    path: path.to_string(),
                    range: Range::new(
                        Position::new(idx as u32, column),
                        Position::new(idx as u32, column + utf16_len(&declared)),
                    ),
                });
            }
        }
    }
    None
}

pub(super) fn read_project_text(project: &Project, path: &str) -> Option<String> {
    project.read_file(path).ok()
}

fn find_element_or_key(text: &str, path: &str, name: &str, include_key: bool) -> Option<Location> {
    let attrs: &[&str] = if include_key {
        &["x:Key", "Key", "x:Name", "Name"]
    } else {
        &["x:Name", "Name"]
    };
    for (idx, raw) in text.lines().enumerate() {
        for attr in attrs {
            for quote in ['"', '\''] {
                let pattern = format!("{attr}={quote}{name}{quote}");
                if let Some(i) = raw.find(&pattern) {
                    let value_at = i + attr.len() + 2;
                    return Some(location_from_pos(
                        path,
                        raw,
                        idx as u32,
                        value_at,
                        name.len(),
                    ));
                }
            }
        }
    }
    None
}

pub(super) fn ensure_decompiler(dir: &str) -> Result<(), Error> {
    ensure_tool_files(dir, &DECOMPILER_FILES, "decompiler")
}

fn decompile_index_path() -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    Some(join(&dir, "decompile-index.json"))
}

pub(super) fn load_decompile_index() -> HashMap<String, CachedLocation> {
    let Some(path) = decompile_index_path() else {
        return HashMap::new();
    };
    let mut index: HashMap<String, CachedLocation> = host::fs::read_file(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<HashMap<String, CachedLocation>>(&text).ok())
        .unwrap_or_default();
    index.retain(|_, location| base_name(&location.path).starts_with(DOCUMENTED_SOURCE_PREFIX));
    index
}

/// Records one step of the Go to Definition pipeline in the IDE log and in
/// `decompile-trace.log` (plugin directory) so silent failures can be
/// diagnosed from the user's machine.
fn decompile_trace(message: &str) {
    host::log(
        LogLevel::Info,
        &format!("kingxf.avalonia decompile: {message}"),
    );
    let Ok(dir) = host::fs::plugin_dir() else {
        return;
    };
    let path = join(&dir, "decompile-trace.log");
    let mut buffer = host::fs::read_file(&path).unwrap_or_default();
    if buffer.len() > 24_000 {
        buffer.clear();
    }
    buffer.push_str(message);
    buffer.push('\n');
    let _ = host::fs::write_file(&path, &buffer);
}

fn decompile_cache_key(path: &str, symbol: &str) -> String {
    format!("{}\n{symbol}", norm(path))
}

fn is_decompiled_source(path: &str, dir: &str) -> bool {
    same_path(parent_dir(path), dir)
        && base_name(path).starts_with(DOCUMENTED_SOURCE_PREFIX)
        && base_name(path).ends_with(".cs")
}

fn source_fingerprint(source: &str) -> String {
    let mut hash = 14695981039346656037u64;
    let mut bytes = source.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte == b'\r' && bytes.peek() == Some(&b'\n') { continue; }
        hash = (hash ^ u64::from(byte)).wrapping_mul(1099511628211);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
fn decompiled_file_path(name: &str) -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    Some(join(&dir, &format!("{DOCUMENTED_SOURCE_PREFIX}{name}.cs")))
}
/// Parses the XAML tag name or attribute name under the caret and returns the
/// decompilation key (`T|<Type>` or `M|<Owner>|<Member>`) and request kind.
/// Only tag names and attribute names (`Spacing` in `Spacing="0"`) qualify;
/// attribute values, markup extensions and `x:`/`mc:`/`d:` attributes do not.
fn decompiled_xaml_target(
    text: &str,
    word_start: usize,
    word: &str,
) -> Option<(String, DecompileKind)> {
    let before_word = text.get(..word_start)?;
    let lt = before_word.rfind('<')?;
    if before_word.rfind('>').is_some_and(|gt| gt > lt) {
        return None;
    }
    let tag_start = lt + 1;
    let region = text.get(tag_start..)?;
    let leading = region.len() - region.trim_start().len();
    let name_start = tag_start + leading;
    let rest = text.get(name_start..)?;
    if rest.starts_with('/') || rest.starts_with('!') || rest.starts_with('?') {
        return None;
    }
    let name_len = rest
        .char_indices()
        .take_while(|(_, c)| c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    if name_len == 0 {
        return None;
    }
    let tag_qname = &text[name_start..name_start + name_len];
    if word_start >= name_start && word_start < name_start + name_len {
        let name = tag_qname.rsplit(':').next().unwrap_or(tag_qname).to_string();
        return Some((
            format!("T|{name}"),
            DecompileKind::Type {
                name,
            },
        ));
    }

    // Attribute name under the caret inside the current tag.
    let mut token_start = word_start;
    while token_start > tag_start {
        let Some(prev) = text[..token_start].chars().next_back() else {
            break;
        };
        if prev.is_whitespace() || prev == '<' {
            break;
        }
        token_start -= prev.len_utf8();
    }
    if token_start < name_start + name_len {
        return None;
    }
    let mut token_end = word_start;
    while token_end < text.len() {
        let Some(ch) = text[token_end..].chars().next() else {
            break;
        };
        if ch.is_whitespace() || matches!(ch, '=' | '>' | '<' | '/' | '"' | '\'') {
            break;
        }
        token_end += ch.len_utf8();
    }
    let token = text.get(token_start..token_end)?;
    if token.contains('{') || token.contains('"') || token.contains('\'') || token.starts_with('/')
    {
        return None;
    }
    let after = text.get(token_end..)?.trim_start();
    if !after.starts_with('=') {
        return None;
    }

    let owner_short = tag_qname.rsplit(':').next().unwrap_or(tag_qname);
    if let Some(dot) = token.rfind('.') {
        let owner = &token[..dot];
        let member = &token[dot + 1..];
        let dot_abs = token_start + dot;
        if word_start + word.len() <= dot_abs {
            let owner_name = owner.rsplit(':').next().unwrap_or(owner).to_string();
            return Some((
                format!("T|{owner_name}"),
                DecompileKind::Type {
                    name: owner_name,
                },
            ));
        }
        if owner.starts_with("x:") || owner.starts_with("mc:") || owner.starts_with("d:") {
            return None;
        }
        let owner_name = owner.rsplit(':').next().unwrap_or(owner).to_string();
        return Some((
            format!("M|{owner_name}|{member}"),
            DecompileKind::Member {
                owner: owner_name,
                member: member.to_string(),
            },
        ));
    }
    if let Some((prefix, _)) = token.split_once(':') {
        if matches!(prefix, "x" | "mc" | "d" | "design" | "xmlns" | "xml") {
            return None;
        }
    }
    Some((
        format!("M|{owner_short}|{token}"),
        DecompileKind::Member {
            owner: owner_short.to_string(),
            member: token.to_string(),
        },
    ))
}

impl Main {
    /// Go to Definition for `.axaml`: bindings to ViewModel members (including
    /// generator-produced ones), event handlers and types in code-behind,
    /// `StaticResource`/element-name references in the same document, and
    /// documented Avalonia types/members decompiled from the project's built
    /// assemblies (queued before the slower local lookups, see
    /// `decompiled_xaml_target`).
    pub(super) fn axaml_definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
        let Some(offset) = text::offset(&doc.text, at) else {
            return Vec::new();
        };
        let Some((word_start, _word_end, word)) = xaml_word_at(&doc.text, offset) else {
            return Vec::new();
        };
        match axaml_attribute_definition(&doc.text, word_start, &doc.path) {
            Some(AxamlAttributeDefinition::Source(location)) => return vec![location],
            Some(AxamlAttributeDefinition::Decompile(key, kind)) => {
                return self.request_decompile_location(key, kind, &doc.path).into_iter().collect();
            }
            None => {}
        }
        let word_lower = word.to_ascii_lowercase();
        if matches!(
            word_lower.as_str(),
            "binding"
                | "compiledbinding"
                | "reflectionbinding"
                | "x:bind"
                | "staticresource"
                | "dynamicresource"
        ) {
            return Vec::new();
        }

        let line_start = doc.text[..word_start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = doc.text[offset..]
            .find('\n')
            .map_or(doc.text.len(), |i| offset + i);
        let line = &doc.text[line_start..line_end];
        let before_offset = &doc.text[line_start..offset];
        let lower_before = before_offset.to_ascii_lowercase();
        let binding_open = [
            "{binding",
            "{compiledbinding",
            "{reflectionbinding",
            "{x:bind",
        ]
        .iter()
        .filter_map(|marker| lower_before.rfind(marker))
        .max();
        let in_binding = binding_open.is_some_and(|i| !lower_before[i..].contains('}'));

        // Queue the background decompilation before any slow project lookup:
        // the queue key is parsed from text alone, so the timer is armed even
        // when the host cuts this provider call at its 50 ms / 500 ms budget.
        let mut pending_key: Option<String> = None;
        if !in_binding {
            if let Some((key, kind)) = decompiled_xaml_target(&doc.text, word_start, &word) {
                pending_key = Some(key.clone());
                if let Some(location) = self.request_decompile_location(key, kind, &doc.path) {
                    return vec![location];
                }
            }
        }

        let project = self.ensure_mvvm_cache(doc);

        if in_binding {
            if let Some(location) = self.resolve_member_definition(doc, &word, project.as_ref()) {
                return vec![location];
            }
        }

        let rel = offset.saturating_sub(line_start);
        if let Some((attr, value)) = attribute_value_at(line, rel) {
            let attr_lower = attr.to_ascii_lowercase();
            if attr_lower == "x:class" || attr_lower.ends_with(":class") {
                if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
                    return vec![location];
                }
            }
            if attr_lower == "x:datatype" || attr_lower.ends_with(":datatype") {
                if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
                    return vec![location];
                }
            }
            if value.trim() == word {
                // Event handlers (`Click="OnSaveClick"`) live in the code-behind.
                if let Some(project) = project.as_ref() {
                    let code_path = format!("{}.cs", doc.path);
                    if let Some(text) = read_project_text(project, &code_path) {
                        if let Some(location) = find_csharp_member(&text, &code_path, &word, true) {
                            return vec![location];
                        }
                    }
                }
                if let Some(location) = self.resolve_member_definition(doc, &word, project.as_ref())
                {
                    return vec![location];
                }
                if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
                    return vec![location];
                }
            }
        }

        let is_resource_ref = ["{staticresource", "{dynamicresource"]
            .iter()
            .any(|marker| {
                lower_before
                    .rfind(marker)
                    .is_some_and(|i| !lower_before[i..].contains('}'))
            });
        let is_element_ref = lower_before.ends_with('#')
            || ["elementname=", "#"].iter().any(|marker| {
                lower_before
                    .rfind(marker)
                    .is_some_and(|i| !lower_before[i..].contains('}'))
            });
        if is_resource_ref || is_element_ref {
            if let Some(location) =
                find_element_or_key(&doc.text, &doc.path, &word, is_resource_ref)
            {
                self.cancel_pending_decompile(pending_key.take(), &doc.path);
                return vec![location];
            }
        }

        if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
            self.cancel_pending_decompile(pending_key.take(), &doc.path);
            return vec![location];
        }
        if let Some(location) = self.resolve_member_definition(doc, &word, project.as_ref()) {
            self.cancel_pending_decompile(pending_key.take(), &doc.path);
            return vec![location];
        }
        if let Some(location) = find_element_or_key(&doc.text, &doc.path, &word, true) {
            self.cancel_pending_decompile(pending_key.take(), &doc.path);
            return vec![location];
        }
        Vec::new()
    }

    pub(super) fn decompiled_definition(&mut self, doc: &EditorDocument, at: Position) -> Option<Location> {
        let dir = host::fs::plugin_dir().ok()?;
        if !is_decompiled_source(&doc.path, &dir) { return None; }
        let contents = host::fs::read_file(&format!("{}.links.json", doc.path)).ok()?;
        let navigation: SourceNavigation = serde_json::from_str(&contents).ok()?;
        if navigation.fingerprint != source_fingerprint(&doc.text) { return None; }

        let link = navigation.links.iter().find(|link| {
            link.from.line == at.line && at.character >= link.from.col
                && at.character < link.from.col.saturating_add(link.from.width)
        })?;
        if let Some(local) = link.local {
            return Some(local.cached(doc.path.clone()).into_location());
        }
        let target = link.target.clone()?;
        let key = format!("S|{}|{}|{:08x}", target.owner, target.mvid, target.token);
        self.request_decompile_location(key, DecompileKind::Symbol(target), &navigation.origin)
    }
    fn resolve_member_definition(
        &self,
        doc: &EditorDocument,
        name: &str,
        project: Option<&Project>,
    ) -> Option<Location> {
        let data_type =
            xaml_data_type(&doc.text).map(|value| simple_type_name(&value).to_ascii_lowercase());
        let stem_lower = axaml_stem(&doc.path).to_ascii_lowercase();
        let code_path = format!("{}.cs", doc.path);
        let prefer_code_behind = data_type.as_deref() == Some(stem_lower.as_str());

        if prefer_code_behind {
            if let Some(project) = project {
                if let Some(text) = read_project_text(project, &code_path) {
                    if let Some(location) = find_csharp_member(&text, &code_path, name, false) {
                        return Some(location);
                    }
                }
            }
        }

        let mut paths: Vec<String> = self.mvvm.files.keys().cloned().collect();
        paths.sort_by_key(|path| {
            let stem = base_name(path)
                .rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(path)
                .to_ascii_lowercase();
            if data_type.as_deref() == Some(stem.as_str()) {
                0
            } else if stem == format!("{stem_lower}viewmodel") {
                1
            } else if stem == stem_lower {
                2
            } else if stem.contains("viewmodel") {
                3
            } else {
                4
            }
        });
        for path in paths {
            let Some(symbols) = self.mvvm.files.get(&path) else {
                continue;
            };
            let member = symbols
                .commands
                .iter()
                .chain(symbols.properties.iter())
                .chain(symbols.hooks.iter())
                .chain(symbols.declarations.iter())
                .find(|member| member.name.eq_ignore_ascii_case(name));
            if let Some(member) = member {
                return Some(Location {
                    path: path.clone(),
                    range: Range::new(
                        Position::new(member.line, member.column),
                        Position::new(member.line, member.column + utf16_len(&member.name)),
                    ),
                });
            }
        }

        if !prefer_code_behind {
            if let Some(project) = project {
                if let Some(text) = read_project_text(project, &code_path) {
                    if let Some(location) = find_csharp_member(&text, &code_path, name, false) {
                        return Some(location);
                    }
                }
            }
        }
        None
    }

    fn resolve_type_definition(
        &self,
        doc: &EditorDocument,
        name: &str,
        project: Option<&Project>,
    ) -> Option<Location> {
        let code_path = format!("{}.cs", doc.path);
        if let Some(project) = project {
            if let Some(text) = read_project_text(project, &code_path) {
                if let Some(location) = find_csharp_type(&text, &code_path, name) {
                    return Some(location);
                }
            }
        }
        for (path, symbols) in &self.mvvm.files {
            if let Some(member) = symbols.types.iter().find(|member| member.name == name) {
                return Some(Location {
                    path: path.clone(),
                    range: Range::new(
                        Position::new(member.line, member.column),
                        Position::new(member.line, member.column + utf16_len(&member.name)),
                    ),
                });
            }
        }
        if let Some(project) = project {
            if let Ok(files) = project.find_files(&format!("**/{name}.cs"), 8) {
                for path in files {
                    if let Some(text) = read_project_text(project, &path) {
                        if let Some(location) = find_csharp_type(&text, &path, name) {
                            return Some(location);
                        }
                    }
                }
            }
        }
        None
    }

    /// Directory holding the project's built assemblies (where Avalonia and
    /// third-party reference DLLs live), used by the background decompiler.
    fn resolve_assemblies_dir(&mut self, project: &Project, csproj: &str) -> Option<String> {
        if let Some(dir) = self.decompile_dirs.get(csproj) {
            return Some(dir.clone());
        }
        let mut candidate = self
            .builds
            .get(csproj)
            .map(|info| parent_dir(&info.target_path).to_string())
            .filter(|dir| !dir.is_empty());
        if candidate.is_none() {
            let text = project.read_file(csproj).ok().unwrap_or_default();
            let project_dir = parent_dir(csproj);
            let mut tfms: Vec<String> = Vec::new();
            if let Some(value) = xml_tag_text(&text, "TargetFrameworks")
                .or_else(|| xml_tag_text(&text, "TargetFramework"))
            {
                tfms.extend(
                    value
                        .split(';')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string),
                );
            }
            for tfm in &tfms {
                for config in ["Debug", "Release"] {
                    let dir = join(project_dir, &format!("bin/{config}/{tfm}"));
                    if project
                        .exists(&dir)
                        .unwrap_or(false)
                    {
                        candidate = Some(dir);
                        break;
                    }
                }
                if candidate.is_some() {
                    break;
                }
            }
            if candidate.is_none() {
                for config in ["Debug", "Release"] {
                    let dir = join(project_dir, &format!("bin/{config}"));
                    if project
                        .exists(&dir)
                        .unwrap_or(false)
                    {
                        candidate = Some(dir);
                        break;
                    }
                }
            }
        }
        let dir = candidate?;
        self.decompile_dirs.insert(csproj.to_string(), dir.clone());
        Some(dir)
    }

    /// Returns the cached decompiled symbol immediately or queues a background
    /// decompilation for `key` and returns `None` (no plugin-generated stub).
    fn request_decompile_location(
        &mut self,
        key: String,
        kind: DecompileKind,
        doc_path: &str,
    ) -> Option<Location> {
        if let Some(cached) = self.decompile_index.get(&decompile_cache_key(doc_path, &key)).filter(|location| {
            host::fs::stat(&location.path).is_ok_and(|stat| stat.kind == FileKind::File)
        }) {
            return Some(cached.clone().into_location());
        }
        if self
            .pending_decompiles
            .iter()
            .any(|request| request.key == key && same_path(&request.doc_path, doc_path))
        {
            return None;
        }
        if self.pending_decompiles.len() >= 32 {
            decompile_trace(&format!("queue full, dropping {key}"));
            return None;
        }
        self.pending_decompiles.push(DecompileRequest {
            key: key.clone(),
            kind,
            doc_path: doc_path.to_string(),
        });
        let timer = self.arm_decompile_timer();
        decompile_trace(&format!("queued {key} for {doc_path} (timer: {timer})"));
        None
    }

    /// Arms the background decompile timer; returns a status for the trace log.
    pub(super) fn arm_decompile_timer(&mut self) -> String {
        if self.decompile_timer_active {
            return "already armed".into();
        }
        match host::schedule(DECOMPILE_TIMER, 250) {
            Ok(()) => {
                self.decompile_timer_active = true;
                "armed".into()
            }
            Err(e) => format!("schedule failed: {e}"),
        }
    }

    /// Drops a queue entry whose symbol was resolved locally after all.
    fn cancel_pending_decompile(&mut self, key: Option<String>, doc_path: &str) {
        let Some(key) = key else { return };
        let before = self.pending_decompiles.len();
        self.pending_decompiles.retain(|request| request.key != key || !same_path(&request.doc_path, doc_path));
        if self.pending_decompiles.len() != before {
            decompile_trace(&format!("cancelled {key} (resolved locally)"));
        }
    }

    /// Re-arms the decompile timer from a windowed event or poll when requests
    /// are waiting and the provider call could not schedule the timer itself.
    pub(super) fn kick_decompile_queue(&mut self) {
        if !self.pending_decompiles.is_empty() && !self.decompile_timer_active {
            let timer = self.arm_decompile_timer();
            decompile_trace(&format!("kick: {timer}"));
        }
    }

    /// Runs one queued decompilation and opens the decompiled file at the
    /// requested type/member. Called from a Timer event or a windowed poll.
    fn process_pending_decompiles(&mut self, ctx: &Invocation) {
        let Some(request) = self.pending_decompiles.first().cloned() else {
            return;
        };
        let windowed_project = ctx.project();
        let has_window = windowed_project.is_some();
        let project = host::project_of(&request.doc_path).or(windowed_project);
        let Some(project) = project else {
            decompile_trace(&format!(
                "{}: no project for {}",
                request.key, request.doc_path
            ));
            self.pending_decompiles.remove(0);
            return;
        };
        let project_file = if matches!(&request.kind, DecompileKind::Symbol(_)) {
            (request.doc_path.to_ascii_lowercase().ends_with(".csproj")
                && project.stat(&request.doc_path).is_ok_and(|stat| stat.kind == FileKind::File))
                .then(|| request.doc_path.clone())
        } else {
            find_csproj(&project, &request.doc_path).ok()
        };
        let Some(csproj) = project_file else {
            host::notify(NotificationLevel::Warning, "Avalonia Go to Definition", &if chinese_ui() {
                "找不到反编译源码对应的项目。请从原 AXAML 重新跳转。"
            } else {
                "The project for this decompiled source is unavailable. Reopen it from the original AXAML."
            });
            self.pending_decompiles.remove(0);
            return;
        };
        let project_dir = parent_dir(&csproj);
        let assets = join(project_dir, "obj/project.assets.json");
        let assemblies_dir = self.resolve_assemblies_dir(&project, &csproj)
            .unwrap_or_else(|| join(project_dir, "bin/Debug"));
        let target_framework = base_name(&assemblies_dir).to_string();
        let Ok(plugin_dir) = host::fs::plugin_dir() else {
            self.pending_decompiles.remove(0);
            return;
        };
        if let Err(e) = ensure_decompiler(&plugin_dir) {
            decompile_trace(&format!("{}: cannot extract helper: {e}", request.key));
            self.pending_decompiles.remove(0);
            return;
        }
        let helper = join(&plugin_dir, "AvaloniaDecompiler.dll");
        let (type_name, member) = match &request.kind {
            DecompileKind::Type { name } => (name.as_str(), None),
            DecompileKind::Member { owner, member } => (owner.as_str(), Some(member.as_str())),
            DecompileKind::XamlType { name, member, .. } => (name.as_str(), member.as_deref()),
            DecompileKind::Symbol(target) => (target.owner.as_str(), None),
        };
        let mut command = Command::new("dotnet").args([
            helper.as_str(),
            "--assemblies",
            assemblies_dir.as_str(),
            "--assets",
            assets.as_str(),
            "--framework",
            target_framework.as_str(),
            "--out-dir",
            plugin_dir.as_str(),
            "--origin",
            csproj.as_str(),
        ]);
        match &request.kind {
            DecompileKind::Symbol(target) => {
                command = command.arg("--target").arg(&serde_json::to_string(target).unwrap_or_default());
            }
            _ => command = command.arg("--type").arg(type_name),
        }
        if let Some(member) = member {
            command = command.arg("--member").arg(member);
        }
        if let DecompileKind::XamlType { assembly, xml_namespace, .. } = &request.kind {
            if let Some(assembly) = assembly {
                command = command.arg("--assembly").arg(assembly);
            }
            if let Some(xml_namespace) = xml_namespace {
                command = command.arg("--xmlns").arg(xml_namespace);
            }
        }
        decompile_trace(&format!(
            "running {} (member {:?}) from {} (window={})",
            request.key, member, assemblies_dir, has_window
        ));
        // The helper starts a separate .NET process and scans the built DLLs;
        // a task gives it the background budget (60 s, renewed on report)
        // instead of the few seconds a plain event call allows.
        let result = {
            let task = host::begin_task("Decompiling Avalonia source", false);
            task.report(0, None, Some(&format!("Decompiling {type_name}")));
            let result = host::run_command(&command, Some(&project), None);
            task.report(1, None, Some("Decompiled"));
            result
        };
        self.pending_decompiles.remove(0);
        match result {
            Ok(output) if output.status == Some(0) => {
                let response = output
                    .stdout
                    .lines()
                    .rev()
                    .find_map(|line| serde_json::from_str::<Value>(line).ok());
                let Some(response) = response else {
                    decompile_trace(&format!(
                        "{}: invalid helper output: {}",
                        request.key,
                        tail(&output.stdout, 400)
                    ));
                    return;
                };
                if response.get("ok").and_then(Value::as_bool) != Some(true) {
                    let error = response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    decompile_trace(&format!("{} failed: {error}", request.key));
                    host::notify(
                        NotificationLevel::Warning,
                        "Avalonia Go to Definition",
                        &format!("Cannot decompile {}: {error}", request.key),
                    );
                    return;
                }
                let Some(file) = response["file"].as_str().filter(|file| is_decompiled_source(file, &plugin_dir)) else { return; };
                let Ok(position) = serde_json::from_value::<SymbolPosition>(response["position"].clone()) else { return; };
                let cached = position.cached(file.to_string());
                let location = cached.clone().into_location();
                self.decompile_index.insert(decompile_cache_key(&request.doc_path, &request.key), cached);
                self.save_decompile_index();
                match host::open_location(
                    &location.path,
                    location.range.start.line,
                    location.range.start.character,
                ) {
                    Ok(()) => decompile_trace(&format!(
                        "decompiled {} -> {}:{}",
                        request.key,
                        location.path,
                        location.range.start.line + 1
                    )),
                    Err(e) => {
                        decompile_trace(&format!(
                            "decompiled {} -> {}:{} but open_location failed: {e}",
                            request.key,
                            location.path,
                            location.range.start.line + 1
                        ));
                        host::notify(
                            NotificationLevel::Warning,
                            "Avalonia Go to Definition",
                            &format!(
                                "Decompiled {} to {} but could not open it: {e}",
                                request.key, location.path
                            ),
                        );
                    }
                }
            }
            Ok(output) => {
                let detail = output
                    .stdout
                    .lines()
                    .rev()
                    .find_map(|line| serde_json::from_str::<Value>(line).ok())
                    .and_then(|response| {
                        response
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| tail(&format!("{}{}", output.stdout, output.stderr), 600));
                decompile_trace(&format!(
                    "{} failed (exit {:?}): {detail}",
                    request.key, output.status
                ));
                host::notify(
                    NotificationLevel::Warning,
                    "Avalonia Go to Definition",
                    &detail,
                );
            }
            Err(e) => {
                decompile_trace(&format!("{} failed: {e}", request.key));
                host::notify(
                    NotificationLevel::Warning,
                    "Avalonia Go to Definition",
                    &format!("Decompilation could not run: {e}"),
                );
            }
        }
    }

    pub(super) fn on_decompile_timer(&mut self, ctx: &Invocation) {
        decompile_trace(&format!(
            "timer fired (window project: {}, pending: {})",
            ctx.project().is_some(),
            self.pending_decompiles.len()
        ));
        self.process_pending_decompiles(ctx);
        if self.pending_decompiles.is_empty() {
            self.decompile_timer_active = false;
        } else {
            match host::schedule(DECOMPILE_TIMER, 250) {
                Ok(()) => self.decompile_timer_active = true,
                Err(e) => {
                    self.decompile_timer_active = false;
                    decompile_trace(&format!("reschedule failed: {e}"));
                }
            }
        }
    }

    fn save_decompile_index(&self) {
        let Some(path) = decompile_index_path() else {
            return;
        };
        if let Ok(text) = serde_json::to_string(&self.decompile_index) {
            let _ = host::fs::write_file(&path, &text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::providers::Providers;
    use crate::tests::host_project;
    use crate::{completion::apply_case_insensitive_completion, scan_mvvm};
    use serde_json::json;

    #[test]
    fn decompile_index_ignores_sources_generated_without_documentation() {
        use openidea_plugin::mock::MockHost;
        let _host = MockHost::install();
        let dir = host::fs::plugin_dir().unwrap();
        let old = CachedLocation {
            path: join(&dir, "AvaloniaDecompiled-Old.cs"),
            line: 1,
            col: 0,
            width: 3,
        };
        let new = CachedLocation {
            path: decompiled_file_path("New").unwrap(),
            ..old.clone()
        };
        let index = HashMap::from([("T|Old", old), ("T|New", new)]);
        host::fs::write_file(
            &decompile_index_path().unwrap(),
            &serde_json::to_string(&index).unwrap(),
        )
        .unwrap();
        let loaded = load_decompile_index();
        assert!(!loaded.contains_key("T|Old"));
        assert!(loaded.contains_key("T|New"));
    }

    #[test]
    fn locates_xaml_words_and_attribute_values() {
        let line = r#"<Button Command="{Binding OpenWebUrlCommand}" Click="OnOpenClick" />"#;
        let binding_at = line.find("WebUrl").unwrap();
        assert_eq!(
            xaml_word_at(line, binding_at).unwrap().2,
            "OpenWebUrlCommand"
        );
        let attr = attribute_value_at(line, binding_at).unwrap();
        assert_eq!(attr.0, "Command");
        assert!(attr.1.starts_with("{Binding"));

        let click_at = line.find("OnOpenClick").unwrap() + 2;
        let click = attribute_value_at(line, click_at).unwrap();
        assert_eq!(click.0, "Click");
        assert_eq!(click.1, "OnOpenClick");
        assert_eq!(xaml_word_at(line, click_at).unwrap().2, "OnOpenClick");

        let type_word = xaml_word_at("x:DataType=\"vm:MainWindowViewModel\"", 20).unwrap();
        assert_eq!(type_word.2, "MainWindowViewModel");
    }

    #[test]
    fn scans_declarations_and_types_with_positions() {
        let source = r#"using CommunityToolkit.Mvvm.ComponentModel;

namespace Demo.ViewModels
{
    public partial class MainWindowViewModel : ViewModelBase
    {
        public string Greeting { get; } = "Hi";

        [ObservableProperty]
        private string? _url;

        public void OpenWebUrl()
        {
        }
    }
}"#;
        let symbols = scan_mvvm(source);
        assert!(
            symbols
                .types
                .iter()
                .any(|t| t.name == "MainWindowViewModel" && t.line == 4)
        );
        assert!(
            symbols
                .declarations
                .iter()
                .any(|m| m.name == "Greeting" && m.line == 6)
        );
        assert!(
            symbols
                .declarations
                .iter()
                .any(|m| m.name == "OpenWebUrl" && m.line == 11)
        );
        assert!(
            symbols
                .properties
                .iter()
                .any(|m| m.name == "Url" && m.line == 9)
        );
    }

    #[test]
    fn finds_csharp_members_and_types() {
        let source = r#"namespace Demo.Views;

public partial class MainWindow : Window
{
    private void OnOpenClick()
    {
    }

    public string Title { get; set; } = "";
}"#;
        let method =
            find_csharp_member(source, "/p/MainWindow.axaml.cs", "OnOpenClick", true).unwrap();
        assert_eq!(
            (method.range.start.line, method.range.start.character),
            (4, 17)
        );
        let property =
            find_csharp_member(source, "/p/MainWindow.axaml.cs", "Title", false).unwrap();
        assert_eq!(property.range.start.line, 8);
        let ty = find_csharp_type(source, "/p/MainWindow.axaml.cs", "MainWindow").unwrap();
        assert_eq!((ty.range.start.line, ty.range.start.character), (2, 21));
        assert!(find_csharp_member(source, "/p/MainWindow.axaml.cs", "Missing", true).is_none());
        assert!(find_csharp_type(source, "/p/MainWindow.axaml.cs", "Missing").is_none());
    }

    #[test]
    fn axaml_definition_jumps_to_viewmodel_and_code_behind() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        let vm = r#"using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;

namespace Demo.ViewModels
{
    public partial class MainWindowViewModel : ViewModelBase
    {
        public string Title { get; set; } = "";

        [ObservableProperty]
        private string? _url;

        [RelayCommand]
        private void OpenWebUrl()
        {
        }
    }
}
"#;
        let code_behind = r#"using Avalonia.Controls;

namespace Demo.Views
{
    public partial class MainWindow : Window
    {
        public MainWindow()
        {
            InitializeComponent();
        }

        private void OnOpenClick()
        {
        }
    }
}
"#;
        let axaml = r#"<Window xmlns="https://github.com/avaloniaui"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        xmlns:vm="using:Demo.ViewModels"
        x:Class="Demo.Views.MainWindow"
        x:DataType="vm:MainWindowViewModel">
    <StackPanel>
        <TextBox Text="{Binding url}" />
        <Button Command="{Binding openweburlcommand}" Click="OnOpenClick" />
    </StackPanel>
</Window>
"#;
        host.add_file("/project/ViewModels/MainWindowViewModel.cs", vm);
        host.add_file("/project/Views/MainWindow.axaml.cs", code_behind);
        host.add_file("/project/Views/MainWindow.axaml", axaml);
        let doc = EditorDocument {
            path: "/project/Views/MainWindow.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: axaml.into(),
        };
        let mut main = Main::default();

        let pos_at = |needle: &str, extra: usize| {
            let offset = axaml.find(needle).unwrap() + extra;
            text::position(&axaml, offset)
        };
        let binding = main.definition(&doc, pos_at("openweburlcommand", 3));
        assert_eq!(binding.len(), 1);
        assert!(binding[0].path.ends_with("MainWindowViewModel.cs"));
        assert_eq!(binding[0].range.start.line, 13);

        let generated_prop = main.definition(&doc, pos_at("url}", 1));
        assert_eq!(generated_prop[0].range.start.line, 10);

        let handler = main.definition(&doc, pos_at("OnOpenClick", 3));
        assert_eq!(handler.len(), 1);
        assert!(handler[0].path.ends_with("MainWindow.axaml.cs"));
        assert_eq!(handler[0].range.start.line, 11);

        let ty = main.definition(&doc, pos_at("MainWindowViewModel", 4));
        assert_eq!(ty.len(), 1);
        assert!(ty[0].path.ends_with("MainWindowViewModel.cs"));
        assert_eq!(ty[0].range.start.line, 5);

        // Lower-case typed binding member still gets a case-correct filterText.
        let typed = axaml.replace("{Binding url}", "{Binding url}");
        let doc = EditorDocument {
            path: doc.path.clone(),
            language: "axaml".into(),
            version: 2,
            text: typed.clone(),
        };
        let at = text::position(&typed, typed.find("url}").unwrap() + 3);
        let items = main.axaml_completion(&doc, at);
        let item = items
            .iter()
            .find(|i| i.label == "Url")
            .expect("Url completion");
        assert_eq!(item.filter_text.as_deref(), Some("url"));
    }

    #[test]
    fn lost_focus_jumps_from_event_name_and_multiline_value() {
        let host = openidea_plugin::mock::MockHost::install();
        let code = "namespace Demo;\npartial class Example\n{\n    void Call() { OnLostFocus(null, null); }\n    private void OnLostFocus(object? sender, EventArgs args) {}\n}";
        host.add_file("/project/Example.axaml.cs", code);
        let source = r#"<TextBox xmlns="https://github.com/avaloniaui"
            xmlns:alias="http://schemas.microsoft.com/winfx/2006/xaml"
            alias:Class="Demo.Example"
            LostFocus=
                'OnLostFocus' />"#;
        let document = EditorDocument {
            path: "/project/Example.axaml".into(), language: "axaml".into(),
            version: 1, text: source.into(),
        };
        let mut main = Main::default();
        for name in ["LostFocus=", "OnLostFocus"] {
            let position = text::position(source, source.find(name).unwrap() + 2);
            let locations = main.definition(&document, position);
            assert_eq!(locations.len(), 1, "{name}");
            assert_eq!(locations[0].path, "/project/Example.axaml.cs");
            assert_eq!(locations[0].range.start.line, 4);
        }
        assert!(main.pending_decompiles.is_empty());
    }

    #[test]
    fn setter_resolves_attached_owner_and_member_in_xml_namespace_scope() {
        let _host = openidea_plugin::mock::MockHost::install();
        let source = r#"<Styles xmlns="https://github.com/avaloniaui" xmlns:ext="using:Wrong">
          <Style Selector="AutoCompleteBox" xmlns:ext="clr-namespace:Demo.Extensions;assembly=Demo.Controls">
            <Setter Property =
                'ext:AutoCompleteBoxHelper.ShowAllOnOpen' Value="True"/>
          </Style>
        </Styles>"#;
        let document = EditorDocument {
            path: "/project/Styles.axaml".into(), language: "axaml".into(),
            version: 1, text: source.into(),
        };
        let mut main = Main::default();
        for (symbol, expected) in [("AutoCompleteBoxHelper", None), ("ShowAllOnOpen", Some("ShowAllOnOpen"))] {
            let position = text::position(source, source.find(symbol).unwrap() + 2);
            assert!(main.definition(&document, position).is_empty());
            let request = main.pending_decompiles.pop().expect("qualified decompilation request");
            assert!(matches!(request.kind, DecompileKind::XamlType { name, assembly, member, .. }
                if name == "Demo.Extensions.AutoCompleteBoxHelper" && assembly.as_deref() == Some("Demo.Controls")
                    && member.as_deref() == expected));
            assert!(main.pending_decompiles.is_empty());
        }
    }

    #[test]
    fn decompiled_csharp_files_keep_following_types_and_members() {
        use openidea_plugin::mock::MockHost;
        use openidea_plugin::ProcessOutput;
        let host = MockHost::install().with_capabilities(&["project.read", "process:dotnet"]);
        host.set_project_root(Some("/project"));
        let origin = "/project/Demo.csproj";
        host.add_file(origin, "<Project/>");
        let source = "class Button : ContentControl { void Run() { var value = 1; Use(value); } }";
        let path = decompiled_file_path("Avalonia.Controls.Button").unwrap();
        let second = decompiled_file_path("Avalonia.Controls.ContentControl").unwrap();
        let second_source = "class ContentControl { public IBrush Background { get; set; } }";
        let position = |source: &str, byte, width| {
            let at = text::position(source, byte);
            SymbolPosition { line: at.line, col: at.character, width }
        };
        let external = |owner: &str, token| SymbolTarget {
            module: "/project/bin/Debug/net10.0/Avalonia.Controls.dll".into(),
            mvid: "9c8ea9d2-a248-40d9-a549-11b302acfca0".into(),
            owner: owner.into(),
            token,
        };
        let write_nav = |path: &str, source, links| {
            let nav = SourceNavigation { origin: origin.into(), fingerprint: source_fingerprint(source), links };
            host::fs::write_file(&format!("{path}.links.json"), &serde_json::to_string(&nav).unwrap()).unwrap();
        };
        write_nav(&path, source, vec![
            SymbolLink {
                from: position(source, source.find("ContentControl").unwrap(), 14),
                local: None,
                target: Some(external("Avalonia.Controls.ContentControl", 0x02000001)),
            },
            SymbolLink {
                from: position(source, source.rfind("value").unwrap(), 5),
                local: Some(position(source, source.find("value").unwrap(), 5)),
                target: None,
            },
        ]);
        write_nav(&second, second_source, vec![SymbolLink {
            from: position(second_source, second_source.find("IBrush").unwrap(), 6),
            local: None,
            target: Some(external("Avalonia.Media.IBrush", 0x02000002)),
        }]);
        let destination = second.clone();
        host::fs::write_file(&second, second_source).unwrap();
        host.on_process("dotnet", move |args, _| {
            if args[0] == "msbuild" {
                return Ok(ProcessOutput { status: Some(0), stdout: json!({ "Properties": {
                    "TargetPath": "/project/bin/Debug/net10.0/Demo.dll"
                }}).to_string(), stderr: String::new() });
            }
            let index = args.iter().position(|arg| arg == "--target").unwrap();
            let target: SymbolTarget = serde_json::from_str(&args[index + 1]).unwrap();
            assert_eq!(target.token, 0x02000001);
            Ok(ProcessOutput { status: Some(0), stdout: json!({
                "ok": true, "file": destination, "position": { "line": 0, "col": 6, "width": 14 }
            }).to_string(), stderr: String::new() })
        });
        let doc = EditorDocument {
            path: path.clone(),
            language: "csharp".into(),
            version: 1,
            text: source.into(),
        };
        let mut main = Main::default();
        let local = main.definition(&doc, text::position(source, source.rfind("value").unwrap()));
        assert_eq!(local[0].path, path);
        assert_eq!(local[0].range.start, text::position(source, source.find("value").unwrap()));
        let at = text::position(source, source.find("ContentControl").unwrap());
        assert!(main.definition(&doc, at).is_empty());
        main.process_pending_decompiles(&host.invocation());
        let locations = main.definition(&doc, at);
        assert_eq!(locations.first().map(|location| &location.path), Some(&second), "{:?}", host.logs());
        assert_eq!(host.opened_locations(), vec![(second.clone(), 0, 6)]);

        let mut second_doc = EditorDocument { path: second, text: second_source.into(), ..doc };
        let at = text::position(second_source, second_source.find("IBrush").unwrap());
        assert!(main.pending_decompiles.is_empty());
        assert!(main.definition(&second_doc, at).is_empty());
        assert!(matches!(&main.pending_decompiles[0].kind, DecompileKind::Symbol(target) if target.token == 0x02000002));
        main.pending_decompiles.clear();
        second_doc.text.insert(0, ' ');
        assert!(main.definition(&second_doc, at).is_empty());
        assert!(main.pending_decompiles.is_empty(), "edited text must not use stale positions");
    }

    #[test]
    fn decompiled_definition_uses_cache_and_queues_missing_symbols() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.add_file(
            "/project/Demo.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><PackageReference Include="Avalonia" Version="12.2.2" /></ItemGroup></Project>"#,
        );
        let axaml = r#"<Window xmlns="https://github.com/avaloniaui"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml">
    <StackPanel>
        <Button Command="{Binding SaveCommand}" Content="Save" />
    </StackPanel>
</Window>
"#;
        host.add_file("/project/MainWindow.axaml", axaml);
        let doc = EditorDocument {
            path: "/project/MainWindow.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: axaml.into(),
        };
        let mut main = Main::default();
        let at = |needle: &str, extra: usize| {
            text::position(&axaml, axaml.find(needle).unwrap() + extra)
        };

        // No decompiled cache yet: no location is returned and no metadata stub is
        // generated; the request is queued for the background decompiler.
        let class = main.definition(&doc, at("<Button", 2));
        assert!(
            class.is_empty(),
            "uncached clicks are answered asynchronously"
        );
        assert_eq!(main.pending_decompiles.len(), 1);
        assert_eq!(main.pending_decompiles[0].key, "T|Button");

        // Once the background decompiler has produced a file and cached the symbol,
        // Go to Definition returns the decompiled location directly.
        let path = decompiled_file_path("Avalonia.Controls.Button").unwrap();
        let source = r#"using Avalonia.Controls;
using Avalonia.Input;
namespace Avalonia.Controls
{
    public class Button : ContentControl, ICommandSource
    {
        public static readonly StyledProperty<ICommand?> CommandProperty;
        public ICommand? Command { get; set; }
    }
}
"#;
        host::fs::write_file(&path, source).unwrap();
        let command_line = 7u32;
        let command_line_text = source.lines().nth(command_line as usize).unwrap();
        let command_col = (command_line_text.find(" Command {").unwrap() + 1) as u32;
        main.decompile_index.insert(
            decompile_cache_key(&doc.path, "T|Button"),
            CachedLocation {
                path: path.clone(),
                line: 4,
                col: 17,
                width: 6,
            },
        );
        let class = main.definition(&doc, at("<Button", 2));
        assert_eq!(class.len(), 1, "Button should resolve to decompiled source");
        assert_eq!(class[0].path, path);
        assert_eq!(class[0].range.start.line, 4);

        let command = main.definition(&doc, at("Command=", 3));
        assert!(command.is_empty(), "uncached member queues decompilation");
        assert!(
            main.pending_decompiles
                .iter()
                .any(|r| r.key == "M|Button|Command")
        );
        main.decompile_index.insert(
            decompile_cache_key(&doc.path, "M|Button|Command"),
            CachedLocation {
                path: path.clone(),
                line: command_line,
                col: command_col,
                width: 7,
            },
        );
        let command = main.definition(&doc, at("Command=", 3));
        assert_eq!(
            command.len(),
            1,
            "Command should resolve to decompiled source"
        );
        assert_eq!(command[0].range.start.line, command_line);
        assert_eq!(command[0].range.start.character, command_col);

        // Applying the project preference writes .openidea/settings.toml once.
        let settings =
            apply_case_insensitive_completion(&host_project(&doc.path)).expect("settings update");
        assert_eq!(settings, "/project/.openidea/settings.toml");
        let written = host_project(&doc.path).read_file(&settings).unwrap();
        assert!(written.contains("matchCase = false"), "{written}");
    }

    #[test]
    fn decompiled_target_parses_tags_and_attribute_names() {
        let text = "<StackPanel Spacing=\"0\">\n    <Button Content=\"Hi\" Grid.Row=\"1\" />\n</StackPanel>";
        let word_at = |needle: &str, rel: usize| {
            let offset = text.find(needle).expect("needle") + rel;
            let (start, _end, word) = xaml_word_at(text, offset).expect("word");
            decompiled_xaml_target(text, start, &word)
        };

        let (key, _) = word_at("StackPanel", 3).expect("tag");
        assert_eq!(key, "T|StackPanel");

        let (key, _) = word_at("Spacing", 3).expect("attribute");
        assert_eq!(key, "M|StackPanel|Spacing");

        let (key, _) = word_at("Button ", 2).expect("Button tag");
        assert_eq!(key, "T|Button");

        let (key, _) = word_at("Content", 2).expect("Content attribute");
        assert_eq!(key, "M|Button|Content");

        let (key, _) = word_at("Grid.Row", 6).expect("attached property");
        assert_eq!(key, "M|Grid|Row");

        // Caret on the owner of an attached property (`Grid` in `Grid.Row`)
        // resolves the owner type; attribute values are never candidates.
        let (key, _) = word_at("Grid.Row", 2).expect("attached property owner");
        assert_eq!(key, "T|Grid");
        assert!(word_at("\"Hi\"", 2).is_none());
        // A closing tag (`</StackPanel>`) is not a decompilation target.
        let close = text.rfind("StackPanel").expect("closing tag") + 3;
        let (start, _end, word) = xaml_word_at(text, close).expect("word");
        assert!(decompiled_xaml_target(text, start, &word).is_none());
    }
}
