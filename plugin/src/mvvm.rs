use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use openidea_plugin::host;
use openidea_plugin::providers::Document as EditorDocument;
use openidea_plugin::text;
use openidea_plugin::{Invocation, Position, Project, Range};

use crate::completion::{simple_type_name, xaml_data_type};
use crate::{Main, axaml_stem, base_name, is_viewmodel_candidate, norm, setting_integer};

// ---------------------------------------------------------------------------
// Lightweight CommunityToolkit.Mvvm editor assistance
//
// OpenIDEA calls editor providers on every keystroke, with a ~50 ms budget.
// Everything below is plain text scanning: no Roslyn, no build, no LSP.
// ---------------------------------------------------------------------------

pub(super) const MVVM_INDEX_TIMER: &str = "mvvm-index";
const EDITOR_SCAN_FILE_LIMIT_SETTING: &str = "editor.scanFileLimit";
const EDITOR_SCAN_FILE_LIMIT_DEFAULT: u64 = 20_000;
const EDITOR_SCAN_FILE_LIMIT_MIN: u64 = 100;
const EDITOR_SCAN_FILE_LIMIT_MAX: u64 = 100_000;

/// One generated or handwritten member that can be suggested in XAML/C#.
#[derive(Clone, Debug, Default)]
pub(super) struct MvvmMember {
    pub(super) name: String,
    pub(super) detail: String,
    pub(super) is_command: bool,
    /// 0-based line of the source declaration (field for generated members).
    pub(super) line: u32,
    /// UTF-16 column of the name on that line.
    pub(super) column: u32,
}

/// What a lightweight scan of one C# file found. This is deliberately textual:
/// it never invokes Roslyn inside the tight editor-provider budget.
#[derive(Clone, Debug, Default)]
pub(super) struct MvvmSymbols {
    pub(super) properties: Vec<MvvmMember>,
    pub(super) commands: Vec<MvvmMember>,
    pub(super) hooks: Vec<MvvmMember>,
    /// Handwritten members (properties, fields, methods) with their positions.
    pub(super) declarations: Vec<MvvmMember>,
    /// Types declared in the file (class, record, struct, interface).
    pub(super) types: Vec<MvvmMember>,
    pub(super) can_execute: Vec<String>,
    pub(super) notified_commands: Vec<String>,
    pub(super) methods: Vec<String>,
    pub(super) manual_commands: Vec<String>,
    pub(super) field_naming: Vec<(u32, String)>,
    pub(super) partial_type: bool,
    pub(super) observable_attribute: bool,
    pub(super) relay_attribute: bool,
    pub(super) uses_component_model: bool,
    pub(super) uses_input: bool,
    pub(super) first_generator_line: Option<u32>,
}

/// Cache of generated MVVM members across the project. Refreshed when the
/// project generation changes or when a C# provider/diagnostic sees newer text.
#[derive(Default)]
pub(super) struct MvvmIndex {
    pub(super) generation: Option<u64>,
    pub(super) files: HashMap<String, MvvmSymbols>,
    /// Document path -> version whose text produced `files[path]`.
    pub(super) versions: HashMap<String, u64>,
    /// Per-document keys (`dataType|stem`) whose focused ViewModel scan ran.
    pub(super) prepared: HashSet<String>,
    pub(super) scanned: bool,
    /// Project root the file list and background candidates belong to.
    pub(super) root: String,
    /// All project `.cs` paths from the last `find_files` sweep.
    pub(super) cs_files: Vec<String>,
    pub(super) cs_files_loaded: bool,
    /// ViewModel-like files waiting for the incremental background scan.
    pub(super) candidates: Vec<String>,
    pub(super) next_candidate: usize,
    pub(super) timer_active: bool,
}

impl MvvmIndex {
    pub(super) fn reset(&mut self) {
        self.files.clear();
        self.versions.clear();
        self.prepared.clear();
        self.scanned = false;
        self.root.clear();
        self.cs_files.clear();
        self.cs_files_loaded = false;
        self.candidates.clear();
        self.next_candidate = 0;
        self.timer_active = false;
    }

    pub(super) fn reset_documents(&mut self) {
        self.prepared.clear();
        self.cs_files_loaded = false;
        self.candidates.clear();
        self.next_candidate = 0;
    }
}

fn is_ident(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

pub(super) fn word_prefix(text: &str, offset: usize) -> (usize, &str) {
    let before = &text[..offset];
    let mut start = offset;
    for (i, c) in before.char_indices().rev() {
        if is_ident(c) {
            start = i;
        } else {
            break;
        }
    }
    (start, &text[start..offset])
}

pub(super) fn range_for(text: &str, start: usize, end: usize) -> Range {
    Range::new(text::position(text, start), text::position(text, end))
}

pub(super) fn line_range(text: &str, line: u32) -> Range {
    let start = text::offset(text, Position::new(line, 0)).unwrap_or(0);
    let end = text[start..]
        .find(|c| c == '\n' || c == '\r')
        .map(|i| start + i)
        .unwrap_or(text.len());
    Range::new(text::position(text, start), text::position(text, end))
}

pub(super) fn find_range(text: &str, needle: &str) -> Range {
    let start = text.find(needle).unwrap_or(0);
    range_for(text, start, start + needle.len())
}

fn upper_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// The Toolkit assumes `lowerCamel`, `_lowerCamel` or `m_lowerCamel` fields.
fn generated_property_name(field: &str) -> String {
    let name = field.strip_prefix("m_").unwrap_or(field);
    upper_first(name.trim_start_matches('_'))
}

/// `[RelayCommand]` strips a leading `On`, strips a trailing `Async` for async
/// methods, and appends `Command`. `IncludeCancelCommand` adds `...CancelCommand`.
fn generated_command_names(method: &str, is_async: bool, include_cancel: bool) -> Vec<String> {
    let mut base = method;
    if let Some(rest) = base.strip_prefix("On") {
        if rest.chars().next().is_some_and(|c| c.is_uppercase()) {
            base = rest;
        }
    }
    if is_async {
        if let Some(rest) = base.strip_suffix("Async") {
            base = rest;
        }
    }
    let command = format!("{base}Command");
    if include_cancel {
        vec![command, format!("{base}CancelCommand")]
    } else {
        vec![command]
    }
}

fn names_in_nameof(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("nameof(") {
        rest = &rest[i + 7..];
        let Some(end) = rest.find(')') else { break };
        let name = rest[..end].trim();
        if !name.is_empty() {
            out.push(name.to_string());
        }
        rest = &rest[end + 1..];
    }
    out
}

/// Best-effort name of the member declared on a line. Handles fields,
/// properties (`{ get; set; }`, `=>`) and methods (`Name(...)`).
fn member_name(line: &str) -> Option<String> {
    let mut s = line.trim();
    if let Some(i) = s.find("=>") {
        s = &s[..i];
    }
    if let Some(i) = s.find('{') {
        s = &s[..i];
    }
    if let Some(i) = s.find('(') {
        s = &s[..i];
    }
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let name = tokens
        .last()?
        .trim()
        .trim_end_matches(|c: char| matches!(c, ';' | ',' | ')' | '?'));
    (!name.is_empty()).then(|| name.to_string())
}

fn token_column(raw: &str, token: &str) -> u32 {
    raw.find(token)
        .map(|i| raw[..i].chars().map(|c| c.len_utf16() as u32).sum())
        .unwrap_or(0)
}

fn member_with_position(
    name: String,
    detail: String,
    is_command: bool,
    line: u32,
    column: u32,
) -> MvvmMember {
    MvvmMember {
        name,
        detail,
        is_command,
        line,
        column,
    }
}

pub(super) fn type_declaration(raw: &str) -> Option<(String, u32)> {
    let line = raw.trim();
    if line.starts_with("//")
        || line.starts_with('*')
        || line.starts_with('[')
        || line.starts_with("using ")
    {
        return None;
    }
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let keyword = tokens[i];
        if matches!(keyword, "class" | "record" | "struct" | "interface") {
            let mut next = i + 1;
            if matches!(tokens.get(next).copied(), Some("class" | "struct")) {
                next += 1;
            }
            let Some(token) = tokens.get(next) else { break };
            let name = token
                .split(['<', ':', '(', '{'])
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_'));
            if !name.is_empty() {
                return Some((name.to_string(), token_column(raw, name)));
            }
        }
        i += 1;
    }
    None
}

/// Scan one C# document for MVVM Toolkit generator inputs and generated names.
pub(super) fn scan_mvvm(text: &str) -> MvvmSymbols {
    let mut symbols = MvvmSymbols::default();
    let mut pending_observable = false;
    let mut pending_relay = false;
    let mut pending_cancel = false;

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx as u32;
        let line = raw.trim();
        let lower = line.to_ascii_lowercase();

        if line.starts_with("using ") {
            if lower.contains("communitytoolkit.mvvm.componentmodel") {
                symbols.uses_component_model = true;
            }
            if lower.contains("communitytoolkit.mvvm.input") {
                symbols.uses_input = true;
            }
            continue;
        }
        if line.is_empty()
            || line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
        {
            continue;
        }

        if let Some((name, column)) = type_declaration(raw) {
            if !symbols.types.iter().any(|t| t.name == name) {
                symbols.types.push(member_with_position(
                    name.clone(),
                    format!("Type `{name}` declared in this file"),
                    false,
                    line_no,
                    column,
                ));
            }
        }

        if line.contains("partial class")
            || line.contains("partial record")
            || line.contains("partial struct")
        {
            symbols.partial_type = true;
        }

        if line.starts_with("[ObservableProperty")
            || line.starts_with("[global::CommunityToolkit.Mvvm.ComponentModel.ObservableProperty")
        {
            pending_observable = true;
            symbols.observable_attribute = true;
            symbols.first_generator_line.get_or_insert(line_no);
            continue;
        }
        if line.starts_with("[NotifyCanExecuteChangedFor")
            || line.starts_with("[NotifyPropertyChangedFor")
        {
            symbols.notified_commands.extend(names_in_nameof(line));
            continue;
        }
        if line.starts_with("[RelayCommand")
            || line.starts_with("[global::CommunityToolkit.Mvvm.Input.RelayCommand")
        {
            pending_relay = true;
            symbols.relay_attribute = true;
            symbols.first_generator_line.get_or_insert(line_no);
            symbols.can_execute.extend(names_in_nameof(line));
            pending_cancel = lower.contains("includecancelcommand = true");
            continue;
        }
        if line.starts_with('[') {
            continue;
        }

        if pending_observable {
            if let Some(decl) = line.split(';').next() {
                let decl = decl.split('=').next().unwrap_or(decl).trim();
                let tokens: Vec<&str> = decl.split_whitespace().collect();
                if tokens.len() >= 2 {
                    let field = tokens
                        .last()
                        .unwrap()
                        .trim_end_matches('?')
                        .trim_start_matches("this.");
                    let ty = tokens[tokens.len() - 2].trim_end_matches('?');
                    let property = generated_property_name(field);
                    let column = token_column(raw, field);
                    symbols.properties.push(member_with_position(
                        property.clone(),
                        format!("Generated from {field} ({ty}) by [ObservableProperty]"),
                        false,
                        line_no,
                        column,
                    ));
                    symbols.hooks.push(member_with_position(
                        format!("On{property}Changing"),
                        format!("Generated partial hook for {property}"),
                        false,
                        line_no,
                        column,
                    ));
                    symbols.hooks.push(member_with_position(
                        format!("On{property}Changed"),
                        format!("Generated partial hook for {property}"),
                        false,
                        line_no,
                        column,
                    ));
                    if field.chars().next().is_some_and(|c| c.is_uppercase()) {
                        symbols.field_naming.push((line_no, field.to_string()));
                    }
                }
            }
            pending_observable = false;
            continue;
        }

        if pending_relay && line.contains('(') {
            let before = line.split('(').next().unwrap_or(line);
            if let Some(method) = member_name(before) {
                let is_async = lower.starts_with("async ") || lower.contains(" async ");
                let column = token_column(raw, &method);
                for name in generated_command_names(&method, is_async, pending_cancel) {
                    symbols.commands.push(member_with_position(
                        name,
                        format!("Generated by [RelayCommand] from {method}"),
                        true,
                        line_no,
                        column,
                    ));
                }
                symbols.methods.push(method);
            }
            pending_relay = false;
            pending_cancel = false;
            continue;
        }

        // Handwritten command properties are valid binding targets too.
        let visible = line.starts_with("public ")
            || line.starts_with("internal ")
            || line.starts_with("protected ");
        if visible && (lower.contains("icommand") || lower.contains("irelaycommand")) {
            if let Some(name) = member_name(line) {
                if name.ends_with("Command") {
                    symbols.manual_commands.push(name);
                }
            }
        }
        if line.contains('(') && !line.starts_with('[') {
            if let Some(name) = member_name(line) {
                symbols.methods.push(name);
            }
        }

        // Handwritten members, so definition/completion can resolve bindings that
        // do not come from the MVVM generators (`{Binding Controls}`, `{Binding #x}`).
        if visible
            && !line.contains(" class ")
            && !line.contains(" struct ")
            && !line.contains(" record ")
            && !line.contains(" interface ")
            && !line.contains(" enum ")
            && !line.contains(" delegate ")
        {
            let head = line.split('{').next().unwrap_or(line);
            let head = head.split("=>").next().unwrap_or(head);
            let is_method = head.contains('(');
            let name = member_name(if is_method { head } else { line });
            if let Some(name) =
                name.filter(|n| !n.is_empty() && n.chars().any(|c| c.is_alphanumeric() || c == '_'))
            {
                symbols.declarations.push(member_with_position(
                    name.clone(),
                    if is_method {
                        format!("Method `{name}` declared in this file")
                    } else {
                        format!("Member `{name}` declared in this file")
                    },
                    false,
                    line_no,
                    token_column(raw, &name),
                ));
            }
        }
    }

    symbols
}

impl Main {
    /// Keeps the project-wide cache in sync with the C# text we are already
    /// looking at. Providers and diagnostics both receive unsaved text.
    pub(super) fn update_mvvm_cache(&mut self, doc: &EditorDocument) -> MvvmSymbols {
        if self.mvvm.versions.get(&doc.path) == Some(&doc.version) {
            if let Some(symbols) = self.mvvm.files.get(&doc.path) {
                return symbols.clone();
            }
        }
        let symbols = scan_mvvm(&doc.text);
        self.mvvm.versions.insert(doc.path.clone(), doc.version);
        self.mvvm.files.insert(doc.path.clone(), symbols.clone());
        symbols
    }

    /// Indexes the C# files likely to hold the ViewModel for `doc`. Focused
    /// candidates (matching `x:DataType` or the view name) are read on demand;
    /// the rest of the project's ViewModel files are filled by the background
    /// `MVVM_INDEX_TIMER` sweep, which scales to large projects.
    pub(super) fn ensure_mvvm_cache(&mut self, doc: &EditorDocument) -> Option<Project> {
        let project = host::project_of(&doc.path).or_else(|| {
            host::projects()
                .ok()
                .and_then(|mut projects| projects.pop())
        })?;
        let root = norm(&project.root().unwrap_or_default());
        if !self.mvvm.root.is_empty() && !self.mvvm.root.eq_ignore_ascii_case(&root) {
            self.mvvm.reset();
        }
        if self.mvvm.root.is_empty() {
            self.mvvm.root = root;
        }
        if let Some(generation) = project.generation().ok() {
            if self.mvvm.generation != Some(generation) {
                self.mvvm.generation = Some(generation);
                self.mvvm.files.clear();
                self.mvvm.versions.clear();
                self.mvvm.reset_documents();
            }
        }
        let data_type = xaml_data_type(&doc.text).unwrap_or_default();
        let stem_original = axaml_stem(&doc.path);
        let stem = stem_original.to_ascii_lowercase();
        let prepared_key = format!("{data_type}|{stem}");
        if self.mvvm.prepared.contains(&prepared_key) {
            return Some(project);
        }
        let mut wanted: Vec<String> = Vec::new();
        let mut exact_names: Vec<String> = Vec::new();
        if !data_type.is_empty() {
            let simple = simple_type_name(&data_type);
            wanted.push(simple.to_ascii_lowercase());
            exact_names.push(simple.to_string());
        }
        if !stem_original.is_empty() {
            wanted.push(format!("{stem}viewmodel"));
            wanted.push(stem.clone());
            exact_names.push(format!("{stem_original}ViewModel"));
            exact_names.push(stem_original.to_string());
        }
        let mut selected: Vec<String> = Vec::new();
        if self.mvvm.cs_files_loaded {
            selected = self
                .mvvm
                .cs_files
                .iter()
                .filter(|path| wanted.iter().any(|w| base_name(path).to_ascii_lowercase().starts_with(w)))
                .take(8)
                .cloned()
                .collect();
            if selected.is_empty() {
                selected = self
                    .mvvm
                    .candidates
                    .iter()
                    .filter(|path| !self.mvvm.files.contains_key(*path))
                    .take(8)
                    .cloned()
                    .collect();
            }
        } else {
            // Before the background sweep finishes, targeted globs find the
            // current view's ViewModel without listing thousands of files.
            for name in exact_names.iter().take(3) {
                if selected.len() >= 8 {
                    break;
                }
                if let Ok(paths) = project.find_files(&format!("**/{name}.cs"), 4) {
                    for path in paths {
                        if !selected.contains(&path) {
                            selected.push(path);
                        }
                    }
                }
            }
            if selected.is_empty() {
                if let Ok(paths) = project.find_files("**/*ViewModel*.cs", 8) {
                    selected = paths;
                }
            }
        }
        selected.truncate(8);
        for path in selected {
            if self.mvvm.files.contains_key(&path) {
                continue;
            }
            if let Ok(text) = project.read_file(&path) {
                self.mvvm.files.insert(path, scan_mvvm(&text));
            }
            if self.mvvm.files.len() > 4000 {
                break;
            }
        }
        self.mvvm.prepared.insert(prepared_key);
        self.mvvm.scanned = true;
        self.kick_mvvm_index(&project);
        Some(project)
    }

    /// Starts or continues the background ViewModel index for `project`.
    pub(super) fn kick_mvvm_index(&mut self, project: &Project) {
        let root = norm(&project.root().unwrap_or_default());
        if !root.is_empty() && !self.mvvm.root.is_empty() && !self.mvvm.root.eq_ignore_ascii_case(&root) {
            self.mvvm.reset();
        }
        if self.mvvm.root.is_empty() {
            self.mvvm.root = root;
        }
        if let Some(generation) = project.generation().ok() {
            if self.mvvm.generation != Some(generation) {
                self.mvvm.generation = Some(generation);
                self.mvvm.files.clear();
                self.mvvm.versions.clear();
                self.mvvm.reset_documents();
            }
        }
        if self.mvvm.timer_active || self.mvvm.root.is_empty() {
            return;
        }
        let more = !self.mvvm.cs_files_loaded || self.mvvm.next_candidate < self.mvvm.candidates.len();
        if more && host::schedule(MVVM_INDEX_TIMER, 250).is_ok() {
            self.mvvm.timer_active = true;
        }
    }

    /// One bounded slice of the background ViewModel index: loads the project's
    /// `.cs` file list once, then reads and scans ViewModel-like files within a
    /// short time budget so editor providers are never blocked for long.
    pub(super) fn on_mvvm_index_timer(&mut self, ctx: &Invocation) {
        self.mvvm.timer_active = false;
        if self.mvvm.root.is_empty() {
            return;
        }
        // Background work yields while the user is typing; editor providers
        // and preview scheduling come first.
        if self.editor_is_editing(250) {
            if host::schedule(MVVM_INDEX_TIMER, 250).is_ok() {
                self.mvvm.timer_active = true;
            }
            return;
        }
        let project = ctx
            .project()
            .filter(|project| norm(&project.root().unwrap_or_default()).eq_ignore_ascii_case(&self.mvvm.root))
            .or_else(|| {
                host::projects().ok().and_then(|projects| {
                    projects
                        .into_iter()
                        .find(|project| norm(&project.root().unwrap_or_default()).eq_ignore_ascii_case(&self.mvvm.root))
                })
            });
        let Some(project) = project else { return };
        if let Some(generation) = project.generation().ok() {
            if self.mvvm.generation != Some(generation) {
                self.mvvm.generation = Some(generation);
                self.mvvm.files.clear();
                self.mvvm.versions.clear();
                self.mvvm.reset_documents();
            }
        }
        if !self.mvvm.cs_files_loaded {
            let limit = setting_integer(
                EDITOR_SCAN_FILE_LIMIT_SETTING,
                EDITOR_SCAN_FILE_LIMIT_DEFAULT,
                EDITOR_SCAN_FILE_LIMIT_MIN,
                EDITOR_SCAN_FILE_LIMIT_MAX,
            ) as u32;
            match project.find_files("**/*.cs", limit) {
                Ok(files) => {
                    self.mvvm.candidates = files
                        .iter()
                        .filter(|path| is_viewmodel_candidate(path))
                        .cloned()
                        .collect();
                    self.mvvm.cs_files = files;
                    self.mvvm.cs_files_loaded = true;
                    self.mvvm.next_candidate = 0;
                }
                Err(_) => {
                    self.mvvm.cs_files.clear();
                    self.mvvm.candidates.clear();
                    self.mvvm.cs_files_loaded = true;
                    self.mvvm.next_candidate = 0;
                }
            }
        }
        let started = Instant::now();
        let budget = Duration::from_millis(35);
        while self.mvvm.next_candidate < self.mvvm.candidates.len() {
            if started.elapsed() >= budget {
                break;
            }
            let path = self.mvvm.candidates[self.mvvm.next_candidate].clone();
            self.mvvm.next_candidate += 1;
            if self.mvvm.files.contains_key(&path) {
                continue;
            }
            if let Ok(text) = project.read_file(&path) {
                self.mvvm.files.insert(path, scan_mvvm(&text));
                if self.mvvm.files.len() > 4000 {
                    break;
                }
            }
        }
        let more = !self.mvvm.cs_files_loaded || self.mvvm.next_candidate < self.mvvm.candidates.len();
        if more && host::schedule(MVVM_INDEX_TIMER, 250).is_ok() {
            self.mvvm.timer_active = true;
        }
    }

    pub(super) fn cached_mvvm_members(&self) -> impl Iterator<Item = &MvvmMember> {
        self.mvvm.files.values().flat_map(|symbols| {
            symbols.commands.iter()
                .chain(&symbols.properties)
                .chain(symbols.declarations.iter().filter(|member| !member.detail.starts_with("Method ")))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{csharp_diagnostics, utf16_len};
    use openidea_plugin::providers::Providers;
    use openidea_plugin::Plugin;

    #[test]
    fn editing_attributes_and_formatting_do_not_start_a_viewmodel_scan() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.write"]);
        host.add_file("/project/ExampleViewModel.cs", "public class ExampleViewModel {}");
        let path = "/project/Example.axaml";
        let source = r#"<Button xmlns="https://github.com/avaloniaui" HorizontalAlignment="bad" Command="{Binding Save}" />"#;
        let end = utf16_len(source);
        host.open_editor(path, "axaml", source, &[]);
        let mut main = Main::default();
        host.refresh_diagnostics(&mut main);
        assert_eq!(host.provider_diagnostics()[path][0].code.as_deref(), Some("AVXAML102"));

        let fixed = "<Button xmlns=\"https://github.com/avaloniaui\"\n        HorizontalAlignment=\"Center\"\n        Command=\"{Binding Save}\" />";
        let editor = host.invocation().editor().unwrap();
        editor.apply_edits(1, &[openidea_plugin::TextEdit {
            range: Range::new(Position::new(0, 0), Position::new(0, end)),
            text: fixed.into(),
        }]).unwrap();
        assert_eq!(host.editor_text(), fixed);
        host.refresh_diagnostics(&mut main);
        assert!(!host.provider_diagnostics().contains_key(path));
        let doc = EditorDocument {
            path: path.into(), language: "axaml".into(), version: 2, text: fixed.into(),
        };
        let name = fixed.find("HorizontalAlignment").unwrap() + "HorizontalAlignment".len();
        let attributes = main.completion(&doc, text::position(fixed, name), None);
        assert!(attributes.iter().any(|item| item.label == "HorizontalAlignment"));
        let value = fixed.find("Center").unwrap();
        assert!(main.completion(&doc, text::position(fixed, value), None)
            .iter().any(|item| item.label == "Center"));
        assert!(!main.mvvm.scanned);
    }

    #[test]
    fn relay_command_names_follow_source_generator_rules() {
        assert_eq!(
            generated_command_names("GreetUser", false, false),
            ["GreetUserCommand"]
        );
        assert_eq!(
            generated_command_names("GreetUserAsync", true, false),
            ["GreetUserCommand"]
        );
        assert_eq!(
            generated_command_names("OnSave", false, false),
            ["SaveCommand"]
        );
        assert_eq!(
            generated_command_names("DoWorkAsync", true, true),
            ["DoWorkCommand", "DoWorkCancelCommand"]
        );
    }

    #[test]
    fn scans_mvvm_toolkit_generated_members() {
        let source = r#"
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;

public partial class MainViewModel : ObservableObject
{
    [ObservableProperty]
    [NotifyCanExecuteChangedFor(nameof(SaveCommand))]
    private string? name;

    [RelayCommand(CanExecute = nameof(CanSave))]
    private async Task SaveAsync() { }

    [RelayCommand(IncludeCancelCommand = true)]
    private async Task DoWorkAsync(CancellationToken token) { }
}
"#;
        let symbols = scan_mvvm(source);
        assert!(symbols.partial_type);
        assert!(symbols.uses_component_model);
        assert!(symbols.uses_input);
        assert!(symbols.properties.iter().any(|m| m.name == "Name"));
        assert!(symbols.hooks.iter().any(|m| m.name == "OnNameChanged"));
        assert!(symbols.commands.iter().any(|m| m.name == "SaveCommand"));
        assert!(
            symbols
                .commands
                .iter()
                .any(|m| m.name == "DoWorkCancelCommand")
        );
        assert!(symbols.can_execute.iter().any(|n| n == "CanSave"));
        assert!(symbols.notified_commands.iter().any(|n| n == "SaveCommand"));
    }

    #[test]
    fn warns_when_mvvm_generators_need_using_or_partial() {
        let source = "public class MainViewModel\n{\n    [ObservableProperty]\n    private string? name;\n}\n";
        let doc = EditorDocument {
            path: "/p/MainViewModel.cs".into(),
            language: "csharp".into(),
            version: 1,
            text: source.into(),
        };
        let diagnostics = csharp_diagnostics(&doc);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code.as_deref() == Some("AVMVVM001"))
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code.as_deref() == Some("AVMVVM003"))
        );
    }

    #[test]
    fn background_mvvm_index_covers_projects_larger_than_the_old_file_limit() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read"]);
        host.set_project_root(Some("/project"));
        for index in 0..350 {
            host.add_file(&format!("/project/Generated/File{index:03}.cs"), "public class Other { }");
        }
        let vm_path = "/project/Features/Orders/OrderEntryViewModel.cs";
        host.add_file(
            vm_path,
            "public partial class OrderEntryViewModel : ObservableObject {\n    [ObservableProperty]\n    private string? customerName;\n    [RelayCommand]\n    private void Save() { }\n}\n",
        );
        let view_path = "/project/Features/Orders/OrderEntryView.axaml";
        let source = r#"<UserControl xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml" x:DataType="OrderEntryViewModel"><Button Command="{Binding Sa}" /></UserControl>"#;
        host.open_editor(view_path, "axaml", source, &[]);
        let invocation = host.invocation();
        let mut main = Main::default();

        // Focused fallback before the sweep loads the list still finds the ViewModel.
        let doc = EditorDocument {
            path: view_path.into(),
            language: "axaml".into(),
            version: 1,
            text: source.into(),
        };
        let caret = text::position(source, source.find("Sa}").unwrap() + 2);
        let items = main.completion(&doc, caret, None);
        assert!(items.iter().any(|item| item.label == "SaveCommand"), "focused VM lookup works before indexing");
        assert!(!main.mvvm.cs_files_loaded);

        // One background slice lists every .cs file and scans ViewModel candidates.
        let project = invocation.project().unwrap();
        main.kick_mvvm_index(&project);
        let timer = host.fire_timer(MVVM_INDEX_TIMER).expect("index timer armed");
        main.handle_events(&[timer], &invocation);
        assert!(main.mvvm.cs_files_loaded);
        assert!(main.mvvm.cs_files.len() >= 351, "all project files are listed, not just the first 300");
        let symbols = main.mvvm.files.get(vm_path).expect("background ViewModel indexed");
        assert!(symbols.properties.iter().any(|member| member.name == "CustomerName"));
        assert!(symbols.commands.iter().any(|member| member.name == "SaveCommand"));
    }
}