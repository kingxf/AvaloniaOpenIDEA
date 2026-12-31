//! Avalonia UI for OpenIDEA.
//!
//! Two things live here:
//! * **Live preview** — a pane in the AXAML editor streams interactive
//!   frames from the Avalonia designer via a .NET bridge.
//! * **Project scaffolding** — a command that runs `dotnet new` with the official
//!   Avalonia templates inside the open folder and opens the result in a new window.

use std::collections::HashMap;
use std::time::Instant;

use decompile::{
    AVALONIA_XMLNS, CachedLocation, DECOMPILE_TIMER, DecompileKind, DecompileRequest, XAML_XMLNS,
    ensure_decompiler, find_csharp_type, is_xaml_identifier, load_decompile_index,
    qualified_xaml_target, read_project_text,
};
use mvvm::{
    MVVM_INDEX_TIMER, MvvmIndex, find_range, line_range, range_for, scan_mvvm, type_declaration,
    word_prefix,
};
use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::host;
use openidea_plugin::providers::Document as EditorDocument;
use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Diagnostic, Error, Event, EventKind, Invocation, Location, LogLevel, Plugin, Position,
    Project, Range, register_plugin,
};
use diagnostics::csharp_diagnostics;
use util::{
    BuildInfo, LaunchableProject, ProjectKind, base_name, build_info, chinese_ui, ensure_axsg_lsp,
    ensure_tool_files, find_csproj, is_axaml, is_viewmodel_candidate, join, launchable_projects,
    norm, parent_dir, preview_path_key, project_key, rel_in_project, same_path, startup_candidates,
    tail, xml_tag_text,
};

use completion::{
    apply_case_insensitive_completion_to_open_projects, simple_type_name, xaml_data_type,
};

mod axaml_diagnostics;
mod xaml_events;
mod xaml_values;
mod commands;
mod completion;
mod decompile;
mod diagnostics;
mod mvvm;
mod preview;
mod util;

use crate::preview::{
    PREVIEW_EDITOR_ID, PREVIEW_IDLE_TIMER, PreviewTarget, Session, WindowState,
    active_axaml_from_editors, focused_axaml, preview_disabled_notice, preview_enabled,
};

struct Main {
    /// One previewer session per project window, keyed by the window's project root.
    /// Several OpenIDEA windows (each on a different project) can preview at once
    /// without stealing each other's previewer.
    sessions: HashMap<String, Session>,
    session_counter: u32,
    touch_counter: u64,
    builds: HashMap<String, BuildInfo>,
    preview_targets: HashMap<String, PreviewTarget>,
    preview_projects: HashMap<String, String>,
    /// Candidate launchable projects per previewed .csproj (the toolbar
    /// dropdown's list), enumerated once per candidate set until the project
    /// closes (see `preview::preview_candidate_set`).
    preview_candidates: HashMap<String, Vec<LaunchableProject>>,
    windows: HashMap<String, WindowState>,
    preview_idle_timer_active: bool,
    /// Cached CommunityToolkit.Mvvm generated members for editor assistance.
    mvvm: MvvmIndex,
    /// True after `preview.enabled` was observed as off: the previewer processes
    /// have been stopped and nothing runs until the setting is turned back on.
    preview_disabled: bool,
    /// Types waiting for background decompilation (see `DECOMPILE_TIMER`).
    pending_decompiles: Vec<DecompileRequest>,
    /// Whether the repeating decompile poll timer is currently armed.
    decompile_timer_active: bool,
    /// csproj path -> directory of its built assemblies (cached for decompilation).
    decompile_dirs: HashMap<String, String>,
    /// Cached symbol positions in decompiled files (`decompile-index.json`).
    decompile_index: HashMap<String, CachedLocation>,
    /// Latest version seen for each document path and when that version was
    /// first observed. Preview uses it to wait for a typing pause before
    /// rendering and to avoid reading documents while editor providers run.
    recent_documents: HashMap<String, (u64, Instant)>,
    /// When completion, diagnostics or navigation last saw a document change.
    /// Preview work is skipped while this is recent so typing stays responsive.
    last_editor_activity: Option<Instant>,
}

impl Default for Main {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            session_counter: 0,
            touch_counter: 0,
            builds: HashMap::new(),
            preview_targets: HashMap::new(),
            preview_projects: HashMap::new(),
            preview_candidates: HashMap::new(),
            windows: HashMap::new(),
            preview_idle_timer_active: false,
            mvvm: MvvmIndex::default(),
            preview_disabled: false,
            pending_decompiles: Vec::new(),
            decompile_timer_active: false,
            decompile_dirs: HashMap::new(),
            decompile_index: HashMap::new(),
            recent_documents: HashMap::new(),
            last_editor_activity: None,
        }
    }
}

fn setting_integer(key: &str, default: u64, minimum: u64, maximum: u64) -> u64 {
    host::setting_number(key)
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(minimum as f64, maximum as f64) as u64)
        .unwrap_or(default)
}


fn axaml_attribute_definition(
    source: &str, offset: usize, path: &str,
) -> Option<AxamlAttributeDefinition> {
    let document = roxmltree::Document::parse(source).ok()?;
    let node = document.descendants().filter(|node| node.is_element() && node.range().contains(&offset)).last()?;
    for attribute in node.attributes() {
        let name = attribute.range_qname();
        let value = attribute.range_value();
        let on_name = name.contains(&offset);
        if !on_name && !value.contains(&offset) { continue; }
        if on_name && source[name.clone()].contains('.') {
            return qualified_xaml_target(node, source, name, offset)
                .map(|(key, kind)| AxamlAttributeDefinition::Decompile(key, kind));
        }
        if !on_name && node.tag_name().name() == "Setter"
            && attribute.namespace().is_none() && attribute.name() == "Property"
        {
            return qualified_xaml_target(node, source, value, offset)
                .map(|(key, kind)| AxamlAttributeDefinition::Decompile(key, kind));
        }
        let handler = attribute.value().trim();
        if attribute.namespace().is_none() && is_xaml_identifier(handler) {
            let class = document.root_element().attribute((XAML_XMLNS, "Class"))?;
            let project = host::project_of(path)?;
            return axaml_code_behind_handler(&project, path, Some(class), handler)
                .map(AxamlAttributeDefinition::Source);
        }
        break;
    }
    None
}

enum AxamlAttributeDefinition {
    Decompile(String, DecompileKind),
    Source(Location),
}

fn axaml_code_behind_handler(project: &Project, path: &str, class: Option<&str>, handler: &str) -> Option<Location> {
    let paired = format!("{path}.cs");
    if let Some(source) = read_project_text(project, &paired) {
        if let Some(location) = find_csharp_member(&source, &paired, handler, true) {
            return Some(location);
        }
    }
    let class = class?;
    let (namespace, name) = class.rsplit_once('.').unwrap_or(("", class));
    if !is_xaml_identifier(name) { return None; }
    for glob in [format!("**/{name}.axaml.cs"), format!("**/{name}.cs"), format!("**/{name}.*.cs")] {
        for candidate in project.find_files(&glob, 32).unwrap_or_default() {
            if same_path(&candidate, &paired) { continue; }
            let Some(source) = read_project_text(project, &candidate) else { continue; };
            let source_namespace = source.lines().find_map(|line| {
                line.trim_start().strip_prefix("namespace ").map(|value| value.split([';', '{']).next().unwrap_or_default().trim())
            }).unwrap_or_default();
            if source_namespace == namespace && find_csharp_type(&source, &candidate, name).is_some() {
                if let Some(location) = find_csharp_member(&source, &candidate, handler, true) {
                    return Some(location);
                }
            }
        }
    }
    None
}

fn axaml_stem(path: &str) -> String {
    let name = base_name(path);
    name.rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(name)
        .to_string()
}

fn utf16_len(text: &str) -> u32 {
    text.chars().map(|c| c.len_utf16() as u32).sum()
}

fn is_xaml_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Identifier under the caret (or immediately before it), excluding `.` and `:`
/// so a qualified `vm:MainWindowViewModel` yields `MainWindowViewModel`.
fn xaml_word_at(text: &str, offset: usize) -> Option<(usize, usize, String)> {
    let mut pos = offset.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    let current = text[pos..].chars().next();
    if !current.is_some_and(is_xaml_word_char) {
        if pos == 0 {
            return None;
        }
        let previous = text[..pos].chars().next_back()?;
        if !is_xaml_word_char(previous) {
            return None;
        }
        pos -= previous.len_utf8();
    }
    let mut start = pos;
    while let Some((i, c)) = text[..start].char_indices().next_back() {
        if is_xaml_word_char(c) {
            start = i;
        } else {
            break;
        }
    }
    let mut end = pos;
    for (i, c) in text[pos..].char_indices() {
        if is_xaml_word_char(c) {
            end = pos + i + c.len_utf8();
        } else {
            break;
        }
    }
    (start < end).then(|| (start, end, text[start..end].to_string()))
}

/// Attribute whose quoted value contains the caret: `(name, value)`.
fn attribute_value_at(line: &str, rel: usize) -> Option<(String, String)> {
    let before = line.get(..rel)?;
    let open_rel = before.rfind('"').or_else(|| before.rfind('\''))?;
    let quote = line[open_rel..].chars().next()?;
    let value_start = open_rel + quote.len_utf8();
    let rest = line.get(value_start..)?;
    let value_end = value_start + rest.find(quote)?;
    if rel < value_start || rel > value_end {
        return None;
    }
    let eq_part = line.get(..open_rel)?.trim_end();
    let attr_end = eq_part.strip_suffix('=')?.trim_end();
    let attr_start = attr_end
        .rfind(|c: char| c.is_whitespace() || c == '<')
        .map_or(0, |i| i + 1);
    let attr = attr_end[attr_start..].trim();
    (!attr.is_empty()).then(|| (attr.to_string(), line[value_start..value_end].to_string()))
}

fn is_cs_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn find_identifier(line: &str, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    for (i, _) in line.match_indices(name) {
        let before = line[..i].chars().next_back();
        let after = line[i + name.len()..].chars().next();
        if !before.is_some_and(is_cs_ident_char) && !after.is_some_and(is_cs_ident_char) {
            return Some(i);
        }
    }
    None
}

fn location_from_pos(
    path: &str,
    raw_line: &str,
    line_no: u32,
    byte_index: usize,
    len: usize,
) -> Location {
    let column: u32 = raw_line[..byte_index]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    let width: u32 = raw_line[byte_index..byte_index + len]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    Location {
        path: path.to_string(),
        range: Range::new(
            Position::new(line_no, column),
            Position::new(line_no, column + width),
        ),
    }
}

/// Finds a C# method (or, when `method_only` is false, a property/field) named `name`.
fn find_csharp_member(text: &str, path: &str, name: &str, method_only: bool) -> Option<Location> {
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("//")
            || line.starts_with("/*")
            || line.starts_with('*')
            || line.starts_with('[')
            || line.starts_with("using ")
            || line.contains(" class ")
            || line.contains(" struct ")
            || line.contains(" record ")
            || line.contains(" interface ")
        {
            continue;
        }
        let Some(pos) = find_identifier(raw, name) else {
            continue;
        };
        let after = raw[pos + name.len()..].trim_start();
        if after.starts_with('(') {
            let before = raw[..pos].trim_end();
            if method_only && before.split_whitespace().next_back() != Some("void") {
                continue;
            }
            if before.ends_with('.') || before.ends_with("new") || before.ends_with('=') {
                continue;
            }
            return Some(location_from_pos(path, raw, idx as u32, pos, name.len()));
        }
        if !method_only
            && (after.starts_with('{') || after.starts_with("=>") || after.starts_with(';'))
            && line.contains(' ')
        {
            return Some(location_from_pos(path, raw, idx as u32, pos, name.len()));
        }
    }
    None
}



impl DiagnosticsProvider for Main {
    fn diagnostics(&mut self, doc: &EditorDocument) -> Vec<Diagnostic> {
        self.observe_document_version(&doc.path, doc.version);
        match doc.language.as_str() {
            "csharp" | "cs" => {
                let _ = self.update_mvvm_cache(doc);
                csharp_diagnostics(doc)
            }
            "axaml" | "xaml" => self.axaml_diagnostics(doc),
            _ => Vec::new(),
        }
    }
}

impl Plugin for Main {
    fn activate(&mut self, ctx: &Context) -> Result<(), Error> {
        // Parse the embedded Avalonia control schema (warmed for instant
        // completion/diagnostics) and start the background ViewModel index.
        axaml_diagnostics::warm_schema();
        self.decompile_index = load_decompile_index();
        self.preview_disabled = !preview_enabled();
        if let Ok(projects) = host::projects() {
            if let Some(project) = projects.first() {
                self.kick_mvvm_index(project);
            }
        }
        // Follow the focused/previewed document and the preview setting. Subscribing
        // is best-effort so an older host without some event kinds still works.
        for kind in [
            EventKind::EditorFocused,
            EventKind::FileOpened,
            EventKind::FileClosed,
            EventKind::SettingsChanged,
            EventKind::ProjectClosed,
        ] {
            let _ = host::subscribe(kind);
        }
        if ctx.has("project.write") {
            apply_case_insensitive_completion_to_open_projects();
        }
        if ctx.has("process:dotnet") {
            if let Ok(dir) = host::fs::plugin_dir() {
                if let Err(e) = ensure_decompiler(&dir) {
                    host::log(
                        LogLevel::Debug,
                        &format!("Cannot extract the decompiler helper: {e}"),
                    );
                }
            }
            ensure_axsg_lsp();
        }
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        for event in events {
            match event {
                Event::EditorFocused(path) => {
                    if let Some(project) = ctx.project() {
                        match path {
                            Some(path) if is_axaml(path) => self.on_active_editor(&project, path),
                            Some(_) => self.on_non_axaml_editor(&project),
                            None => {}
                        }
                    }
                }
                Event::FileOpened(path) => {
                    // Backup for hosts that only report file-opened: act when the file
                    // is also the focused editor.
                    if let Some(project) = ctx.project() {
                        if host::open_editors().is_ok_and(|editors| editors.iter().any(|editor| editor.active && same_path(&editor.path, path))) {
                            if is_axaml(path) {
                                self.on_active_editor(&project, path);
                            } else {
                                self.on_non_axaml_editor(&project);
                            }
                        }
                    }
                }
                Event::ProjectClosed(root) => {
                    let key = norm(root).to_ascii_lowercase();
                    self.windows.remove(&key);
                    self.sessions.remove(&key);
                    self.preview_candidates
                        .retain(|csproj, _| !preview_path_key(csproj).starts_with(&key));
                    if self.mvvm.root.eq_ignore_ascii_case(&norm(root)) {
                        self.mvvm.reset();
                    }
                }
                Event::Other { kind, data } if kind == "file-closed" => {
                    if let (Some(project), Ok(closed)) = (ctx.project(), serde_json::from_str::<String>(data)) {
                        let key = project_key(&project);
                        if self.windows.get(&key).and_then(|state| state.active_xaml.as_deref()).is_some_and(|active| same_path(active, &closed)) {
                            match active_axaml_from_editors().filter(|path| !same_path(path, &closed)) {
                                Some(path) => self.on_active_editor(&project, &path),
                                None => self.on_non_axaml_editor(&project),
                            }
                        }
                    }
                }
                Event::Timer(id) if id == DECOMPILE_TIMER => {
                    self.on_decompile_timer(ctx);
                }
                Event::Timer(id) if id == PREVIEW_IDLE_TIMER => self.reap_idle_previewers(),
                Event::Timer(id) if id == MVVM_INDEX_TIMER => self.on_mvvm_index_timer(ctx),
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    self.mvvm.files.clear();
                    self.mvvm.versions.clear();
                    self.mvvm.reset_documents();
                    if !preview_enabled() { self.enter_preview_disabled(); }
                }
                _ => {}
            }
        }
        if let Some(project) = ctx.project() {
            self.kick_mvvm_index(&project);
        }
        self.kick_decompile_queue();
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        commands::run_command(self, id, ctx, arg)
    }
}

impl Views for Main {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        _ctx: &Invocation,
    ) -> Result<View, Error> {
        Ok(View::new(Body::Message(if view == PREVIEW_EDITOR_ID {
            "Avalonia Preview".into()
        } else {
            "".into()
        })))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view == PREVIEW_EDITOR_ID {
            if let ViewEvent::Message(text) = event {
                self.handle_preview_message(&text, ctx);
            }
        }
        Ok(())
    }
}

register_plugin!(Main, views, providers, diagnostics, completion_list);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::providers::Providers;
    use openidea_plugin::text;

    #[test]
    fn axaml_errors_follow_ide_language_and_clear_after_unsaved_fix() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&[]);
        let path = "/project/Views/Example.axaml";
        let mut plugin = Main::default();
        host.open_editor(path, "axaml", "<Grid><TextBlock />", &[]);
        host.set_locale("zh-CN");
        host.refresh_diagnostics(&mut plugin);
        assert!(host.provider_diagnostics()[path][0].message.contains("未闭合"));
        host.set_locale("en-US");
        host.refresh_diagnostics(&mut plugin);
        assert_eq!(host.provider_diagnostics()[path][0].code.as_deref(), Some("AVXAML100"));
        assert!(!host.provider_diagnostics()[path][0].message.contains("未闭合"));
        host.type_in_editor("</Grid>");
        host.refresh_diagnostics(&mut plugin);
        assert!(!host.provider_diagnostics().contains_key(path));
        assert!(host.process_runs().is_empty());
    }



    pub(crate) fn host_project(path: &str) -> openidea_plugin::Project {
        // Test helper: obtain the mock project handle through a command-like lookup.
        let project = openidea_plugin::host::project_of(path).expect("mock project");
        project
    }


    #[test]
    fn value_completion_marks_list_incomplete_to_skip_the_language_server() {
        use openidea_plugin::mock::MockHost;
        let _host = MockHost::install();
        let source = r#"<Button HorizontalAlignment="Ce" />"#;
        let doc = EditorDocument {
            path: "/project/Main.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: source.into(),
        };
        let mut main = Main::default();
        let at = text::position(source, source.find("Ce").unwrap() + 2);
        let list = main.completion_list(&doc, at, None);
        assert!(list.items.iter().any(|item| item.label == "Center"));
        assert!(list.incomplete, "typing on asks only this plugin");

        let source = r#"<Button Command="{Binding Sa}" />"#;
        let doc = EditorDocument {
            path: "/project/Main.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: source.into(),
        };
        let at = text::position(source, source.find("Sa}").unwrap() + 2);
        let list = main.completion_list(&doc, at, None);
        assert!(!list.incomplete, "binding completion keeps the language server authoritative");
    }

}
