//! Avalonia UI for OpenIDEA.
//!
//! Two things live here:
//! * **Live preview** — two web views poll this plugin: the **Avalonia Preview** tool
//!   window and the split custom editor opened for every `.axaml` file. The plugin reads
//!   the active document, starts a small .NET bridge (`AvaloniaPreviewBridge`) which
//!   speaks Avalonia's designer protocol to the `Avalonia.Designer.HostApp` that ships
//!   inside the project's own Avalonia NuGet package, and forwards rendered PNG frames to
//!   whichever view asked for them.
//! * **Project scaffolding** — a command that runs `dotnet new` with the official
//!   Avalonia templates inside the open folder and opens the result in a new window.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::host::{self, Child, Command};
use openidea_plugin::providers::{
    CompletionItem, CompletionKind, Document as EditorDocument, Providers,
};
use openidea_plugin::text;
use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Diagnostic, Error, Invocation, LogLevel, NotificationLevel, PickItem, Plugin, Position, Project, Range,
    Severity, register_plugin,
};
use serde_json::{Value, json};

/// The right-side tool window.
const VIEW: &str = "preview";
/// The split custom editor opened for every `.axaml` file.
const EDITOR_VIEW: &str = "preview-editor";

/// The .NET bridge, compiled ahead of time and embedded into the Wasm component.
/// On first use it is written to the plugin's private directory and run with `dotnet`.
const BRIDGE_FILES: [(&str, &[u8]); 4] = [
    ("AvaloniaPreviewBridge.dll", include_bytes!("../bridge-bin/AvaloniaPreviewBridge.dll")),
    ("Avalonia.Remote.Protocol.dll", include_bytes!("../bridge-bin/Avalonia.Remote.Protocol.dll")),
    (
        "AvaloniaPreviewBridge.runtimeconfig.json",
        include_bytes!("../bridge-bin/AvaloniaPreviewBridge.runtimeconfig.json"),
    ),
    ("AvaloniaPreviewBridge.deps.json", include_bytes!("../bridge-bin/AvaloniaPreviewBridge.deps.json")),
];

#[derive(Clone)]
struct BuildInfo {
    target_path: String,
    host_app: String,
}

/// One generated or handwritten member that can be suggested in XAML/C#.
#[derive(Clone, Debug, Default)]
struct MvvmMember {
    name: String,
    detail: String,
    is_command: bool,
}

/// What a lightweight scan of one C# file found. This is deliberately textual:
/// it never invokes Roslyn inside the tight editor-provider budget.
#[derive(Clone, Debug, Default)]
struct MvvmSymbols {
    properties: Vec<MvvmMember>,
    commands: Vec<MvvmMember>,
    hooks: Vec<MvvmMember>,
    can_execute: Vec<String>,
    notified_commands: Vec<String>,
    methods: Vec<String>,
    manual_commands: Vec<String>,
    field_naming: Vec<(u32, String)>,
    partial_type: bool,
    observable_attribute: bool,
    relay_attribute: bool,
    uses_component_model: bool,
    uses_input: bool,
    first_generator_line: Option<u32>,
}

/// Cache of generated MVVM members across the project. Refreshed when the
/// project generation changes or when a C# provider/diagnostic sees newer text.
#[derive(Default)]
struct MvvmIndex {
    generation: Option<u64>,
    files: HashMap<String, MvvmSymbols>,
}

struct Session {
    xaml_path: String,
    /// Directory of the .csproj the session was started for.
    project_dir: String,
    session_dir: String,
    child: Child,
    buf: String,
    /// Document version last sent to the previewer.
    version: Option<u64>,
    /// Latest frame produced by the bridge: `(seq, data URI)`. Kept so a newly
    /// mounted view (tool window or custom editor) can be sent the current
    /// picture immediately with `hello`.
    last_frame: Option<(u32, String)>,
    /// Last frame sequence already delivered to each web view, so the same
    /// frame is not posted twice to one view.
    sent_seq: HashMap<String, u32>,
}

struct Main {
    session: Option<Session>,
    session_counter: u32,
    builds: HashMap<String, BuildInfo>,
    /// Which view the current invocation came from; replies go back to it.
    active_view: String,
    /// Views that have sent a message at least once (i.e. are mounted).
    seen_views: Vec<String>,
    /// Cached CommunityToolkit.Mvvm generated members for editor assistance.
    mvvm: MvvmIndex,
}

impl Default for Main {
    fn default() -> Self {
        Self {
            session: None,
            session_counter: 0,
            builds: HashMap::new(),
            active_view: VIEW.to_string(),
            seen_views: Vec::new(),
            mvvm: MvvmIndex::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Small path helpers (paths may come with either separator)
// ---------------------------------------------------------------------------

fn norm(path: &str) -> String {
    path.replace('\\', "/")
}

fn trim_dir(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

fn parent_dir(path: &str) -> &str {
    let p = trim_dir(path);
    match p.rfind(['/', '\\']) {
        Some(i) => &p[..i],
        None => "",
    }
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{}", trim_dir(dir), name.trim_start_matches(['/', '\\']))
}

fn is_axaml(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".axaml") || lower.ends_with(".xaml")
}

/// Project-relative path of `path`, prefixed with `/`, as Avalonia's previewer expects.
fn rel_in_project(project_dir: &str, path: &str) -> String {
    let dir = format!("{}/", norm(project_dir).trim_end_matches('/'));
    let p = norm(path);
    if p.len() > dir.len() && p[..dir.len()].eq_ignore_ascii_case(&dir) {
        format!("/{}", &p[dir.len()..])
    } else {
        format!("/{}", p.rsplit('/').next().unwrap_or(&p))
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(path)
}

fn post_file(view: &str, path: &str) {
    post(view, json!({ "op": "file", "name": base_name(path), "path": path }));
}

fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

// ---------------------------------------------------------------------------
// Lightweight CommunityToolkit.Mvvm editor assistance
//
// OpenIDEA calls editor providers on every keystroke, with a ~50 ms budget.
// Everything below is plain text scanning: no Roslyn, no build, no LSP.
// ---------------------------------------------------------------------------

fn is_ident(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn word_prefix(text: &str, offset: usize) -> (usize, &str) {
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

fn range_for(text: &str, start: usize, end: usize) -> Range {
    Range::new(text::position(text, start), text::position(text, end))
}

fn line_range(text: &str, line: u32) -> Range {
    let start = text::offset(text, Position::new(line, 0)).unwrap_or(0);
    let end = text[start..]
        .find(|c| c == '\n' || c == '\r')
        .map(|i| start + i)
        .unwrap_or(text.len());
    Range::new(text::position(text, start), text::position(text, end))
}

fn find_range(text: &str, needle: &str) -> Range {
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

/// Scan one C# document for MVVM Toolkit generator inputs and generated names.
fn scan_mvvm(text: &str) -> MvvmSymbols {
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
        if line.is_empty() || line.starts_with("//") || line.starts_with("/*") || line.starts_with('*') {
            continue;
        }

        if line.contains("partial class") || line.contains("partial record") || line.contains("partial struct") {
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
        if line.starts_with("[NotifyCanExecuteChangedFor") || line.starts_with("[NotifyPropertyChangedFor") {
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
                    let field = tokens.last().unwrap().trim_end_matches('?').trim_start_matches("this.");
                    let ty = tokens[tokens.len() - 2].trim_end_matches('?');
                    let property = generated_property_name(field);
                    symbols.properties.push(MvvmMember {
                        name: property.clone(),
                        detail: format!("Generated from {field} ({ty}) by [ObservableProperty]"),
                        is_command: false,
                    });
                    symbols.hooks.push(MvvmMember {
                        name: format!("On{property}Changing"),
                        detail: format!("Generated partial hook for {property}"),
                        is_command: false,
                    });
                    symbols.hooks.push(MvvmMember {
                        name: format!("On{property}Changed"),
                        detail: format!("Generated partial hook for {property}"),
                        is_command: false,
                    });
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
                for name in generated_command_names(&method, is_async, pending_cancel) {
                    symbols.commands.push(MvvmMember {
                        name,
                        detail: format!("Generated by [RelayCommand] from {method}"),
                        is_command: true,
                    });
                }
                symbols.methods.push(method);
            }
            pending_relay = false;
            pending_cancel = false;
            continue;
        }

        // Handwritten command properties are valid binding targets too.
        let visible = line.starts_with("public ") || line.starts_with("internal ") || line.starts_with("protected ");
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
    }

    symbols
}

fn push_completion(
    items: &mut Vec<CompletionItem>,
    seen: &mut HashSet<String>,
    label: String,
    insert_text: String,
    kind: CompletionKind,
    detail: &str,
    documentation: &str,
    snippet: bool,
    replace: Range,
) {
    if !seen.insert(label.clone()) {
        return;
    }
    let mut item = CompletionItem::new(&label, kind);
    item.insert_text = insert_text;
    item.snippet = snippet;
    item.replace = Some(replace);
    item.detail = Some(detail.to_string());
    item.documentation = Some(documentation.to_string());
    items.push(item);
}

fn xaml_data_type(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(i) = line.find("x:DataType=") else { continue };
        let rest = &line[i + "x:DataType=".len()..];
        let Some(quote) = rest.chars().next() else { continue };
        if quote != '"' && quote != '\'' {
            continue;
        }
        let rest = &rest[quote.len_utf8()..];
        let end = rest.find(quote).unwrap_or(rest.len());
        let value = rest[..end].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn axaml_stem(path: &str) -> String {
    let name = base_name(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name).to_string()
}

/// Post a message to one specific web view. The tool window and the custom
/// editor are different views, and the frontend delivers by `pluginId/view`,
/// so a reply sent to the wrong id never reaches the frame that asked.
fn post(view: &str, payload: Value) {
    let _ = host::post_view_message(view, &payload.to_string());
}

fn set_status(view: &str, text: &str) {
    post(view, json!({ "op": "status", "text": text }));
}

fn post_error(view: &str, text: &str) {
    post(view, json!({ "op": "error", "message": text }));
}

/// The plugin's private directory is created by the host, but `write_bytes`
/// cannot create intermediate directories. Keep the bridge files directly in
/// it instead of a `bridge/` subfolder.
fn bridge_dir() -> Result<String, Error> {
    host::fs::plugin_dir()
}

fn ensure_bridge(dir: &str) -> Result<(), Error> {
    for (name, bytes) in BRIDGE_FILES {
        let path = join(dir, name);
        let up_to_date = host::fs::read_bytes(&path).map(|b| b.as_slice() == bytes).unwrap_or(false);
        if !up_to_date {
            host::fs::write_bytes(&path, bytes)
                .map_err(|e| Error::Failed(format!("Cannot write the embedded bridge file {path}: {e}")))?;
        }
    }
    Ok(())
}

/// Picks the .csproj whose directory is the closest ancestor of the XAML file.
fn find_csproj(project: &Project, xaml_path: &str) -> Result<String, Error> {
    let x = norm(xaml_path).to_ascii_lowercase();
    let mut best: Option<(usize, String)> = None;
    for csproj in project.find_files("**/*.csproj", 500)? {
        let dir = norm(parent_dir(&csproj)).trim_end_matches('/').to_ascii_lowercase();
        if dir.is_empty() {
            continue;
        }
        let prefix = format!("{dir}/");
        if x.starts_with(&prefix) && best.as_ref().is_none_or(|(len, _)| prefix.len() > *len) {
            best = Some((prefix.len(), csproj));
        }
    }
    best.map(|(_, c)| c)
        .ok_or_else(|| Error::Failed(format!("No .csproj file contains {xaml_path}. Open the Avalonia project folder.")))
}

/// Parses the JSON printed by `dotnet build --getProperty:...`.
fn parse_props(stdout: &str, csproj: &str) -> Result<BuildInfo, String> {
    let start = stdout.find('{').ok_or("no JSON in the MSBuild output")?;
    let end = stdout.rfind('}').ok_or("no JSON in the MSBuild output")?;
    let value: Value = serde_json::from_str(&stdout[start..=end]).map_err(|e| e.to_string())?;
    let props = value.get("Properties").ok_or("the MSBuild output has no Properties object")?;
    let get = |key: &str| {
        props
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let target_path = get("TargetPath").ok_or("TargetPath is empty")?;
    let host_app = get("AvaloniaPreviewerNetCoreToolPath").ok_or_else(|| {
        format!(
            "{} does not look like an Avalonia project: the AvaloniaPreviewerNetCoreToolPath MSBuild property is empty. \
             Reference the Avalonia package (11 or newer) and restore it.",
            parent_dir(csproj)
        )
    })?;
    Ok(BuildInfo { target_path, host_app })
}

/// Builds the project and reads the paths the previewer needs.
fn build_info(project: &Project, csproj: &str) -> Result<BuildInfo, Error> {
    let task = host::begin_task("Building Avalonia project", false);
    task.report(0, None, Some("dotnet build"));
    let out = host::run_command(
        &Command::new("dotnet").args(["build", csproj, "-c", "Debug", "--nologo", "-v:q"]),
        Some(project),
        None,
    )?;
    if out.status != Some(0) {
        let code = out.status.map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
        return Err(Error::Failed(format!(
            "dotnet build failed (exit {code}):\n{}",
            tail(&format!("{}{}", out.stdout, out.stderr), 4000)
        )));
    }
    task.report(1, None, Some("reading MSBuild properties"));
    let out = host::run_command(
        &Command::new("dotnet").args([
            "build",
            csproj,
            "-c",
            "Debug",
            "--nologo",
            "--no-restore",
            "--getProperty:TargetPath",
            "--getProperty:AvaloniaPreviewerNetCoreToolPath",
        ]),
        Some(project),
        None,
    )?;
    parse_props(&out.stdout, csproj).map_err(|e| {
        Error::Failed(format!("{e}\n{}", tail(&format!("{}{}", out.stdout, out.stderr), 3000)))
    })
}

fn send_update(session: &mut Session, text: &str, rel: &str) -> Result<(), Error> {
    let message = json!({ "op": "update", "xaml": text, "xamlRel": rel });
    session.child.write(&message.to_string())
}

impl Main {
    fn stop_session(&mut self) {
        self.session = None;
    }

    fn start_session(
        &mut self,
        ctx: &Invocation,
        xaml_path: &str,
        csproj: &str,
        version: u64,
        text: &str,
        view: &str,
    ) -> Result<(), Error> {
        let project = ctx.project().ok_or_else(|| Error::Failed("Open a folder to preview Avalonia XAML.".into()))?;
        let info = match self.builds.get(csproj) {
            Some(info) => info.clone(),
            None => {
                let info = build_info(&project, csproj)?;
                self.builds.insert(csproj.to_string(), info.clone());
                info
            }
        };
        let dir = bridge_dir()?;
        ensure_bridge(&dir)?;

        self.session_counter += 1;
        let session_dir = join(&host::fs::plugin_dir()?, &format!("session-{}", self.session_counter));
        let project_dir = parent_dir(csproj).to_string();
        let rel = rel_in_project(&project_dir, xaml_path);
        let bridge = join(&dir, "AvaloniaPreviewBridge.dll");
        let cmd = Command::new("dotnet").args([
            bridge.as_str(),
            "--host-app",
            info.host_app.as_str(),
            "--app",
            info.target_path.as_str(),
            "--xaml",
            xaml_path,
            "--project-dir",
            project_dir.as_str(),
            "--xaml-rel",
            rel.as_str(),
            "--session-dir",
            session_dir.as_str(),
        ]);
        let child = host::start(&cmd, Some(&project))?;
        let mut session = Session {
            xaml_path: xaml_path.to_string(),
            project_dir,
            session_dir,
            child,
            buf: String::new(),
            version: None,
            last_frame: None,
            sent_seq: HashMap::new(),
        };
        send_update(&mut session, text, &rel)?;
        session.version = Some(version);
        self.session = Some(session);
        post_file(view, xaml_path);
        set_status(view, "Starting the Avalonia previewer…");
        Ok(())
    }

    /// Deliver the newest frame to the views that are actually mounted. Each
    /// view keeps its own sequence, so opening the tool window beside a custom
    /// editor (or vice versa) does not leave one of them on an old picture.
    /// `force_view` is used on `hello`, when a page has just (re)loaded and may
    /// have lost its frame even though the sequence was already recorded.
    fn deliver_frames(&mut self, force_view: Option<&str>) {
        let Some(session) = self.session.as_mut() else { return };
        let Some((seq, data)) = session.last_frame.clone() else { return };
        let views = self.seen_views.clone();
        for view in views {
            if Some(view.as_str()) != force_view && session.sent_seq.get(&view).copied() == Some(seq) {
                continue;
            }
            post(&view, json!({ "op": "frame", "seq": seq, "data": data }));
            session.sent_seq.insert(view, seq);
        }
    }

    /// Reads pending bridge output, forwards frames/errors to the web view and sends
    /// changed XAML. Never blocks for long: the bridge prints a line per event.
    fn poll(&mut self, ctx: &Invocation) {
        let view = self.active_view.clone();
        let Some(editor) = ctx.editor() else {
            set_status(&view, "Open an .axaml file, then run Avalonia: Preview Current XAML.");
            return;
        };
        let path = editor.path();
        if !is_axaml(&path) {
            set_status(&view, "The active file is not an .axaml file.");
            return;
        }
        let doc = match editor.document() {
            Ok(doc) => doc,
            Err(e) => {
                set_status(&view, &format!("Cannot read the active document: {e}"));
                return;
            }
        };
        let Some(project) = ctx.project() else {
            set_status(&view, "Open a folder to preview Avalonia XAML.");
            return;
        };

        // Restart when the active file belongs to a different project.
        if let Some(session) = &self.session {
            if session.xaml_path != path {
                match find_csproj(&project, &path) {
                    Ok(csproj) if parent_dir(&csproj) == session.project_dir => {}
                    _ => self.stop_session(),
                }
            }
        }

        if self.session.is_none() {
            let csproj = match find_csproj(&project, &path) {
                Ok(c) => c,
                Err(e) => {
                    post_error(&view, &e.to_string());
                    return;
                }
            };
            if let Err(e) = self.start_session(ctx, &path, &csproj, doc.version, &doc.text, &view) {
                self.stop_session();
                post_error(&view, &e.to_string());
                return;
            }
        }

        let mut died: Option<String> = None;
        if let Some(session) = self.session.as_mut() {
            if session.xaml_path != path {
                session.xaml_path = path.clone();
                session.version = None;
                post_file(&view, &path);
            }

            // Drain what the bridge printed since the last poll.
            let mut events: Vec<Value> = Vec::new();
            loop {
                match session.child.poll(1_000_000) {
                    Ok(chunk) => {
                        if !chunk.stdout.is_empty() {
                            session.buf.push_str(&chunk.stdout);
                            while let Some(idx) = session.buf.find('\n') {
                                let line = session.buf[..idx].trim().to_string();
                                session.buf.drain(..=idx);
                                if !line.is_empty() {
                                    events.push(serde_json::from_str(&line).unwrap_or_else(|_| json!({ "type": "log", "message": line })));
                                }
                            }
                            if session.buf.len() > 2_000_000 {
                                session.buf.clear();
                            }
                        }
                        if let Some(code) = chunk.status {
                            died = Some(format!("The Avalonia previewer exited (code {code})."));
                            break;
                        }
                        if chunk.stdout.is_empty() {
                            break;
                        }
                    }
                    Err(e) => {
                        died = Some(format!("Previewer process error: {e}"));
                        break;
                    }
                }
            }

            // Push changed XAML (including unsaved editor text).
            if session.version != Some(doc.version) && died.is_none() {
                let rel = rel_in_project(&session.project_dir, &path);
                match send_update(session, &doc.text, &rel) {
                    Ok(()) => session.version = Some(doc.version),
                    Err(e) => died = Some(format!("Cannot send XAML to the previewer: {e}")),
                }
            }

            for ev in events {
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "frame" => {
                        let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let frame_path = join(&session.session_dir, "frame.png");
                        if let Ok(bytes) = host::fs::read_bytes(&frame_path) {
                            let data = format!("data:image/png;base64,{}", STANDARD.encode(&bytes));
                            session.last_frame = Some((seq, data));
                        }
                    }
                    "error" => {
                        let exception = ev.get("exception");
                        let line = exception.and_then(|e| e.get("line")).and_then(Value::as_u64);
                        let position = exception.and_then(|e| e.get("position")).and_then(Value::as_u64);
                        post(&view, json!({
                            "op": "error",
                            "message": ev.get("message").and_then(Value::as_str).unwrap_or("XAML error"),
                            "line": line,
                            "position": position,
                        }));
                    }
                    "ok" => post(&view, json!({ "op": "ok" })),
                    "ready" => set_status(&view, "Previewer ready"),
                    "fatal" => {
                        let message = ev.get("message").and_then(Value::as_str).unwrap_or("Previewer failed to start").to_string();
                        died = Some(message);
                    }
                    "host-exited" => {
                        if died.is_none() {
                            let code = ev.get("code").and_then(Value::as_i64).unwrap_or(-1);
                            died = Some(format!("The Avalonia previewer exited (code {code})."));
                        }
                    }
                    "log" => {
                        if let Some(message) = ev.get("message").and_then(Value::as_str) {
                            host::log(LogLevel::Debug, message);
                        }
                    }
                    _ => {}
                }
            }
        }

        self.deliver_frames(None);

        if let Some(message) = died {
            self.stop_session();
            post_error(&view, &message);
        }
    }

    /// Keep the project-wide cache in sync with the C# text we are already
    /// looking at. Providers and diagnostics both receive unsaved text.
    fn update_mvvm_cache(&mut self, doc: &EditorDocument) -> MvvmSymbols {
        let symbols = scan_mvvm(&doc.text);
        self.mvvm.files.insert(doc.path.clone(), symbols.clone());
        symbols
    }

    /// Generated properties/commands of the ViewModels belonging to an AXAML
    /// document. The first call indexes likely ViewModel files; later calls
    /// reuse the cached result until the project generation changes.
    fn mvvm_symbols_for_document(&mut self, doc: &EditorDocument) -> Vec<MvvmMember> {
        let Some(project) = host::project_of(&doc.path)
            .or_else(|| host::projects().ok().and_then(|mut projects| projects.pop()))
        else {
            return Vec::new();
        };
        if let Some(generation) = project.generation().ok() {
            if self.mvvm.generation != Some(generation) {
                self.mvvm.generation = Some(generation);
                self.mvvm.files.clear();
            }
        }
        if self.mvvm.files.is_empty() {
            let data_type = xaml_data_type(&doc.text).unwrap_or_default();
            let stem = axaml_stem(&doc.path);
            let mut wanted: Vec<String> = Vec::new();
            if !data_type.is_empty() {
                wanted.push(data_type.rsplit('.').next().unwrap_or(&data_type).to_ascii_lowercase());
            }
            if !stem.is_empty() {
                wanted.push(format!("{}viewmodel", stem.to_ascii_lowercase()));
                wanted.push(stem.to_ascii_lowercase());
            }
            let files = project.find_files("**/*.cs", 300).unwrap_or_default();
            let mut selected: Vec<String> = files
                .iter()
                .filter(|path| {
                    let name = base_name(path).to_ascii_lowercase();
                    name.contains("viewmodel") || wanted.iter().any(|w| name.starts_with(w))
                })
                .cloned()
                .collect();
            if selected.is_empty() {
                selected = files.into_iter().take(120).collect();
            }
            for path in selected {
                if self.mvvm.files.contains_key(&path) {
                    continue;
                }
                let text = project
                    .document(&path)
                    .map(|d| d.text)
                    .or_else(|_| project.read_file(&path))
                    .unwrap_or_default();
                if text.contains("ObservableProperty")
                    || text.contains("RelayCommand")
                    || text.contains("ICommand")
                    || text.contains("IRelayCommand")
                {
                    self.mvvm.files.insert(path, scan_mvvm(&text));
                }
            }
        }
        let mut members = Vec::new();
        for symbols in self.mvvm.files.values() {
            members.extend(symbols.commands.iter().cloned());
            members.extend(symbols.properties.iter().cloned());
        }
        members
    }

    fn csharp_completion(&mut self, doc: &EditorDocument, at: Position) -> Vec<CompletionItem> {
        let Some(offset) = text::offset(&doc.text, at) else { return Vec::new() };
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        let inside_attribute = line_prefix.rfind('[').is_some_and(|i| !line_prefix[i + 1..].contains(']'));
        let after_nameof = line_prefix.rfind("nameof(").is_some_and(|i| !line_prefix[i..].contains(')'));
        let after_hook = line_prefix.to_ascii_lowercase().contains("partial void on");

        if inside_attribute
            || lower_prefix.starts_with("obs")
            || lower_prefix.starts_with("rel")
            || lower_prefix.starts_with("not")
        {
            let wrap = !inside_attribute;
            let attributes = [
                (
                    "ObservableProperty",
                    "ObservableProperty",
                    "Generate a public property with change notification",
                    "Place on a lowerCamel field in a partial ObservableObject/ObservableValidator. Generates `Name`, `OnNameChanging` and `OnNameChanged`.",
                ),
                (
                    "RelayCommand",
                    "RelayCommand",
                    "Generate an IRelayCommand property",
                    "Place on a method in a partial class. `SaveAsync` becomes `SaveCommand`; `OnSave` becomes `SaveCommand`.",
                ),
                (
                    "NotifyPropertyChangedFor(nameof($1))",
                    "NotifyPropertyChangedFor(nameof($1))",
                    "Notify dependent properties",
                    "Raises PropertyChanged for another property whenever this generated property changes.",
                ),
                (
                    "NotifyCanExecuteChangedFor(nameof($1Command))",
                    "NotifyCanExecuteChangedFor(nameof($1Command))",
                    "Refresh a generated command",
                    "Calls `NotifyCanExecuteChanged()` on the named generated command when this property changes.",
                ),
                (
                    "NotifyDataErrorInfo",
                    "NotifyDataErrorInfo",
                    "Validate the generated property",
                    "Requires ObservableValidator. Runs validation attributes when the generated property changes.",
                ),
            ];
            for (label, insert, detail, documentation) in attributes {
                let insert_text = if wrap { format!("[{insert}]") } else { insert.to_string() };
                push_completion(
                    &mut items,
                    &mut seen,
                    label.to_string(),
                    insert_text,
                    CompletionKind::Snippet,
                    detail,
                    documentation,
                    insert.contains('$'),
                    replace,
                );
            }
        }

        let symbols = self.update_mvvm_cache(doc);
        if after_nameof || after_hook || !prefix.is_empty() {
            for member in symbols.properties.iter().chain(symbols.commands.iter()) {
                let insert_text = if after_hook && member.name.starts_with("On") {
                    format!("{}($1 value)\n{{\n    $0\n}}", member.name)
                } else {
                    member.name.clone()
                };
                let kind = if member.is_command {
                    CompletionKind::Property
                } else if member.name.starts_with("On") {
                    CompletionKind::Method
                } else {
                    CompletionKind::Property
                };
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    insert_text,
                    kind,
                    &member.detail,
                    "Generated by the CommunityToolkit.Mvvm source generators in this file.",
                    after_hook,
                    replace,
                );
            }
            for member in &symbols.hooks {
                let insert_text = if after_hook {
                    format!("{}($1 value)\n{{\n    $0\n}}", member.name)
                } else {
                    member.name.clone()
                };
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    insert_text,
                    CompletionKind::Method,
                    &member.detail,
                    "Implement this partial method to run code when the generated property changes.",
                    after_hook,
                    replace,
                );
            }
            if after_nameof {
                for name in symbols.can_execute.iter().chain(symbols.methods.iter()) {
                    push_completion(
                        &mut items,
                        &mut seen,
                        name.clone(),
                        name.clone(),
                        CompletionKind::Method,
                        "Member in this view model",
                        "Uses a member declared in this file.",
                        false,
                        replace,
                    );
                }
            }
        }

        let extensions = [
            (
                "NotifyCanExecuteChanged()",
                "IRelayCommand extension method",
                "Invalidates CanExecute so Avalonia re-evaluates the command's enabled state.",
            ),
            (
                "Cancel()",
                "IAsyncRelayCommand.Cancel",
                "Requests cancellation of a running async command generated by [RelayCommand].",
            ),
            (
                "ExecuteAsync($1)",
                "IAsyncRelayCommand.ExecuteAsync",
                "Executes an async command and returns its Task.",
            ),
        ];
        for (label, detail, documentation) in extensions {
            if prefix.is_empty() || label.to_ascii_lowercase().starts_with(&lower_prefix) {
                push_completion(
                    &mut items,
                    &mut seen,
                    label.to_string(),
                    label.to_string(),
                    CompletionKind::Method,
                    detail,
                    documentation,
                    label.contains('$'),
                    replace,
                );
            }
        }
        items
    }

    fn axaml_completion(&mut self, doc: &EditorDocument, at: Position) -> Vec<CompletionItem> {
        let Some(offset) = text::offset(&doc.text, at) else { return Vec::new() };
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let binding_start = line_prefix.rfind("{Binding").or_else(|| line_prefix.rfind("{x:Bind"));
        let in_binding = binding_start.is_some_and(|i| !line_prefix[i..].contains('}'));
        let members = self.mvvm_symbols_for_document(doc);
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if in_binding {
            for member in &members {
                push_completion(
                    &mut items,
                    &mut seen,
                    member.name.clone(),
                    member.name.clone(),
                    CompletionKind::Property,
                    &member.detail,
                    "Generated or declared in a ViewModel of this project.",
                    false,
                    replace,
                );
            }
        } else {
            let line_lower = line_prefix.to_ascii_lowercase();
            if line_lower.contains("command=") || lower_prefix.starts_with("command") {
                for member in members.iter().filter(|m| m.is_command) {
                    let insert = format!("Command=\"{{Binding {}}}\"", member.name);
                    push_completion(
                        &mut items,
                        &mut seen,
                        insert.clone(),
                        insert,
                        CompletionKind::Snippet,
                        &member.detail,
                        "Binds a control to a generated CommunityToolkit.Mvvm command.",
                        false,
                        replace,
                    );
                }
            }
            if lower_prefix.is_empty() || "button".contains(lower_prefix.as_str()) {
                let default_command = members
                    .iter()
                    .find(|m| m.is_command)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "SaveCommand".to_string());
                let insert = format!("<Button Content=\"$2\" Command=\"{{Binding {default_command}}}\" />");
                push_completion(
                    &mut items,
                    &mut seen,
                    "Avalonia Button with generated command".to_string(),
                    insert,
                    CompletionKind::Snippet,
                    "Button bound to a generated command",
                    "Inserts an Avalonia Button bound to a Toolkit.MVVM command property.",
                    true,
                    replace,
                );
            }
        }
        items
    }

    fn axaml_diagnostics(&mut self, doc: &EditorDocument) -> Vec<Diagnostic> {
        let members = self.mvvm_symbols_for_document(doc);
        let known: HashSet<String> = members.iter().map(|m| m.name.clone()).collect();
        if known.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut running = 0usize;
        for line_with_end in doc.text.split_inclusive('\n') {
            let line = line_with_end.trim_end_matches(['\n', '\r']);
            let line_start = running;
            running += line_with_end.len();
            let Some(cmd) = line.find("Command=") else { continue };
            let rest = &line[cmd + "Command=".len()..];
            let Some(bind) = rest.find("{Binding") else { continue };
            let after = &rest[bind + "{Binding".len()..];
            let expr = after.split(['}', ',']).next().unwrap_or("").trim();
            if expr.is_empty()
                || expr.contains('.')
                || expr.contains("ElementName")
                || expr.contains("StaticResource")
                || expr.contains("RelativeSource")
                || expr.contains("x:Static")
            {
                continue;
            }
            let leading = after.len() - after.trim_start().len();
            let expr_start = line_start + cmd + "Command=".len() + bind + "{Binding".len() + leading;
            let range = range_for(&doc.text, expr_start, expr_start + expr.len());
            if let Some(base) = expr.strip_suffix("Command") {
                if base.is_empty() || known.contains(expr) {
                    continue;
                }
                if known.contains(&format!("{base}Command")) {
                    out.push(
                        Diagnostic::new(
                            range,
                            Severity::Warning,
                            format!("No command named `{expr}` was found; bind to `{base}Command` instead."),
                        )
                        .code("AVXAML001"),
                    );
                }
            } else if known.contains(&format!("{expr}Command")) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        format!("No command named `{expr}` was found; the Toolkit generates `{expr}Command`."),
                    )
                    .code("AVXAML001"),
                );
            } else if !known.contains(expr) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        format!("No generated or declared command named `{expr}` was found in the project's ViewModels."),
                    )
                    .code("AVXAML002"),
                );
            }
        }
        out
    }

    fn new_project(&mut self, ctx: &Invocation) -> Result<Option<String>, Error> {
        let Some(project) = ctx.project() else {
            host::notify(
                NotificationLevel::Warning,
                "Avalonia",
                "Open a folder first (File › Open), then run Avalonia: New Project again. The project is created inside the open folder.",
            );
            return Ok(None);
        };
        let Some(template) = host::pick(
            "Avalonia: choose a project template",
            &[
                PickItem::new("avalonia.mvvm", "Avalonia MVVM App")
                    .description("Recommended: views, view models and CommunityToolkit.Mvvm"),
                PickItem::new("avalonia.app", "Avalonia App").description("Minimal code-behind application"),
                PickItem::new("avalonia.xplat", "Avalonia Cross-Platform Solution")
                    .description("Desktop plus Android, iOS and browser heads"),
            ],
        )?
        else {
            return Ok(None);
        };
        let Some(name) = host::input("Avalonia: project name", Some("MyAvaloniaApp"))? else {
            return Ok(None);
        };
        let name = name.trim().to_string();
        if name.is_empty()
            || name.starts_with('.')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            host::notify(
                NotificationLevel::Error,
                "Avalonia",
                "Use a project name made of letters, digits, '_', '-' or '.' (no spaces or path separators).",
            );
            return Ok(None);
        }
        let root = project.root()?;
        let task = host::begin_task("Creating Avalonia project", false);

        let list = host::run_command(&Command::new("dotnet").args(["new", "list", "avalonia"]), Some(&project), None);
        let installed = list.map(|o| o.stdout.to_ascii_lowercase().contains("avalonia.app")).unwrap_or(false);
        if !installed {
            task.report(0, Some(2), Some("Installing Avalonia.Templates"));
            let out = host::run_command(
                &Command::new("dotnet").args(["new", "install", "Avalonia.Templates"]),
                Some(&project),
                None,
            )?;
            if out.status != Some(0) {
                return Err(Error::Failed(format!(
                    "Could not install Avalonia.Templates:\n{}",
                    tail(&format!("{}{}", out.stdout, out.stderr), 3000)
                )));
            }
        }
        task.report(1, Some(2), Some("Running dotnet new"));
        let out = host::run_command(
            &Command::new("dotnet").args(["new", &template, "-o", &name, "-n", &name, "--no-restore"]),
            Some(&project),
            None,
        )?;
        if out.status != Some(0) {
            return Err(Error::Failed(format!(
                "dotnet new {template} failed:\n{}",
                tail(&format!("{}{}", out.stdout, out.stderr), 3000)
            )));
        }
        let new_dir = join(&root, &name);
        host::notify(
            NotificationLevel::Info,
            "Avalonia project created",
            &format!("{new_dir}\nOpen the new window and edit any .axaml file: the Avalonia Preview opens beside it."),
        );
        let _ = host::open_project(&new_dir, true);
        Ok(None)
    }
}

fn csharp_diagnostics(doc: &EditorDocument) -> Vec<Diagnostic> {
    let symbols = scan_mvvm(&doc.text);
    let mut out = Vec::new();

    if symbols.observable_attribute
        && !symbols.uses_component_model
        && !doc.text.contains("CommunityToolkit.Mvvm.ComponentModel.ObservableProperty")
    {
        out.push(
            Diagnostic::new(
                find_range(&doc.text, "[ObservableProperty"),
                Severity::Warning,
                "Add `using CommunityToolkit.Mvvm.ComponentModel;` for [ObservableProperty].",
            )
            .code("AVMVVM001"),
        );
    }
    if symbols.relay_attribute
        && !symbols.uses_input
        && !doc.text.contains("CommunityToolkit.Mvvm.Input.RelayCommand")
    {
        out.push(
            Diagnostic::new(
                find_range(&doc.text, "[RelayCommand"),
                Severity::Warning,
                "Add `using CommunityToolkit.Mvvm.Input;` for [RelayCommand].",
            )
            .code("AVMVVM002"),
        );
    }
    if (symbols.observable_attribute || symbols.relay_attribute) && !symbols.partial_type {
        out.push(
            Diagnostic::new(
                line_range(&doc.text, symbols.first_generator_line.unwrap_or(0)),
                Severity::Warning,
                "CommunityToolkit.Mvvm generators require a `partial` class. Add `partial` to the class declaration.",
            )
            .code("AVMVVM003"),
        );
    }
    for (line, field) in &symbols.field_naming {
        out.push(
            Diagnostic::new(
                line_range(&doc.text, *line),
                Severity::Hint,
                format!(
                    "The Toolkit expects lowerCamel, _lowerCamel or m_lowerCamel fields; `{field}` may generate an unexpected property name."
                ),
            )
            .code("AVMVVM004"),
        );
    }

    let mut known_members: HashSet<String> = HashSet::new();
    for member in symbols.properties.iter().chain(symbols.commands.iter()).chain(symbols.hooks.iter()) {
        known_members.insert(member.name.clone());
    }
    for method in &symbols.methods {
        known_members.insert(method.clone());
    }
    for can_execute in &symbols.can_execute {
        if !known_members.contains(can_execute) {
            out.push(
                Diagnostic::new(
                    find_range(&doc.text, can_execute),
                    Severity::Warning,
                    format!("`{can_execute}` is used as CanExecute but is not declared in this file."),
                )
                .code("AVMVVM005"),
            );
        }
    }

    let known_commands: HashSet<String> = symbols
        .commands
        .iter()
        .map(|m| m.name.clone())
        .chain(symbols.manual_commands.iter().cloned())
        .collect();
    for command in &symbols.notified_commands {
        if !known_commands.contains(command) {
            out.push(
                Diagnostic::new(
                    find_range(&doc.text, command),
                    Severity::Warning,
                    format!("`{command}` is not a generated or declared command in this file."),
                )
                .code("AVMVVM006"),
            );
        }
    }
    out
}

impl Providers for Main {
    fn completion(&mut self, doc: &EditorDocument, at: Position, _trigger: Option<&str>) -> Vec<CompletionItem> {
        match doc.language.as_str() {
            "csharp" | "cs" => self.csharp_completion(doc, at),
            "axaml" | "xaml" => self.axaml_completion(doc, at),
            _ => Vec::new(),
        }
    }
}

impl DiagnosticsProvider for Main {
    fn diagnostics(&mut self, doc: &EditorDocument) -> Vec<Diagnostic> {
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
    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "preview" => {
                match ctx.editor() {
                    Some(editor) if is_axaml(&editor.path()) => {}
                    _ => {
                        host::notify(NotificationLevel::Info, "Avalonia", "Open an .axaml file, then run Avalonia: Preview Current XAML.");
                        return Ok(None);
                    }
                }
                self.active_view = VIEW.to_string();
                host::reveal_view(VIEW)?;
                post(VIEW, json!({ "op": "wake" }));
                Ok(None)
            }
            "restart-preview" => {
                self.stop_session();
                self.builds.clear();
                if self.active_view == EDITOR_VIEW {
                    // Restart from the split editor's toolbar: wake that view,
                    // don't steal focus by revealing the tool window.
                    post(EDITOR_VIEW, json!({ "op": "wake" }));
                } else {
                    self.active_view = VIEW.to_string();
                    host::reveal_view(VIEW)?;
                    post(VIEW, json!({ "op": "wake" }));
                }
                Ok(None)
            }
            "new-project" => self.new_project(ctx),
            other => Err(Error::NotFound(format!("command {other}"))),
        }
    }
}

impl Views for Main {
    fn render(&mut self, view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        if view != VIEW && view != EDITOR_VIEW {
            return Err(Error::NotFound(view.into()));
        }
        // Both declarations are web views; this body is only a fallback.
        Ok(View::new(Body::Message("Avalonia Preview".into())))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != VIEW && view != EDITOR_VIEW {
            return Ok(());
        }
        // The frontend delivers replies by `pluginId/view`: remember which
        // frame is talking so pongs, frames and errors go back to it.
        self.active_view = view.to_string();
        if !self.seen_views.iter().any(|v| v == view) {
            self.seen_views.push(view.to_string());
        }
        let ViewEvent::Message(text) = event else {
            return Ok(());
        };
        let Ok(message) = serde_json::from_str::<Value>(&text) else {
            return Ok(());
        };
        match message.get("op").and_then(Value::as_str).unwrap_or("") {
            "hello" => {
                // A page that just mounted may have lost its frame or file label.
                if let Some(editor) = ctx.editor() {
                    post_file(view, &editor.path());
                } else if let Some(session) = &self.session {
                    post_file(view, &session.xaml_path);
                }
                self.deliver_frames(Some(view));
                self.poll(ctx);
                post(view, json!({ "op": "pong" }));
            }
            "poll" => {
                self.poll(ctx);
                post(view, json!({ "op": "pong" }));
            }
            "restart" => {
                self.stop_session();
                self.builds.clear();
                self.poll(ctx);
                post(view, json!({ "op": "pong" }));
            }
            "open-file" => {
                if let Some(session) = &self.session {
                    let _ = host::open_location(&session.xaml_path, 0, 0);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

register_plugin!(Main, views, providers, diagnostics);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_xaml_paths_use_forward_slashes() {
        assert_eq!(rel_in_project(r"D:\src\App", r"D:\src\App\Views\MainWindow.axaml"), "/Views/MainWindow.axaml");
        assert_eq!(rel_in_project("/home/me/App", "/home/me/App/Views/Main.axaml"), "/Views/Main.axaml");
    }

    #[test]
    fn parses_msbuild_properties() {
        let json = r#"{
          "Properties": {
            "TargetPath": "D:\\src\\App\\bin\\Debug\\net11.0\\App.dll",
            "AvaloniaPreviewerNetCoreToolPath": "D:\\nuget\\avalonia\\12.2.2\\tools\\net8.0\\designer\\Avalonia.Designer.HostApp.dll"
          }
        }"#;
        let info = parse_props(json, r"D:\src\App\App.csproj").expect("properties");
        assert!(info.target_path.ends_with("App.dll"));
        assert!(info.host_app.ends_with("Avalonia.Designer.HostApp.dll"));
    }

    #[test]
    fn relay_command_names_follow_source_generator_rules() {
        assert_eq!(generated_command_names("GreetUser", false, false), ["GreetUserCommand"]);
        assert_eq!(generated_command_names("GreetUserAsync", true, false), ["GreetUserCommand"]);
        assert_eq!(generated_command_names("OnSave", false, false), ["SaveCommand"]);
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
        assert!(symbols.commands.iter().any(|m| m.name == "DoWorkCancelCommand"));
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
        assert!(diagnostics.iter().any(|d| d.code.as_deref() == Some("AVMVVM001")));
        assert!(diagnostics.iter().any(|d| d.code.as_deref() == Some("AVMVVM003")));
    }
}
