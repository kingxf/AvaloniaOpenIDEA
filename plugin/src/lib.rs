//! Avalonia UI for OpenIDEA.
//!
//! Two things live here:
//! * **Live preview** — a plugin web tab (`[[contributes.webTabs]]`) opened beside the
//!   active `.axaml` file polls this plugin. The plugin reads the active document, starts
//!   a small .NET bridge (`AvaloniaPreviewBridge`) which speaks Avalonia's designer
//!   protocol to the `Avalonia.Designer.HostApp` that ships inside the project's own
//!   Avalonia NuGet package, and forwards rendered PNG frames to the preview tab. The
//!   plugin owns the tab's layout (Editor Only / Editor and Preview / Preview Only):
//!   the choice is stored globally in its private directory and turning the preview off
//!   simply closes the tab, so no preview pane remains on the right.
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
use openidea_plugin::views::{
    Body, TabPlacement, View, ViewEvent, Viewport, Views, WebTab, WebTabPatch,
};
use openidea_plugin::{
    Context, Diagnostic, Error, Event, EventKind, FileKind, Invocation, Location, LogLevel,
    NotificationLevel, PickItem, Plugin, Position, Project, Range, Severity, register_plugin,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// `[[contributes.webTabs]]` id and the per-window key of the single preview tab.
const PREVIEW_TAB_ID: &str = "preview";
const PREVIEW_TAB_KEY: &str = "preview";
const PREVIEW_TAB_TITLE: &str = "Avalonia Preview";
/// File in the plugin's private directory remembering the last layout globally.
const LAYOUT_FILE: &str = "preview-layout.txt";
/// Timer event used to reopen the preview tab after closing it to change editor groups.
const PREVIEW_RELAYOUT_TIMER: &str = "preview-relayout";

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

/// The ICSharpCode.Decompiler-based helper used for "Go to Decompiled Source".
/// Extracted to the plugin's private directory on activation; run with `dotnet`.
const DECOMPILER_FILES: [(&str, &[u8]); 4] = [
    ("AvaloniaDecompiler.dll", include_bytes!("../decompiler-bin/AvaloniaDecompiler.dll")),
    ("ICSharpCode.Decompiler.dll", include_bytes!("../decompiler-bin/ICSharpCode.Decompiler.dll")),
    (
        "AvaloniaDecompiler.runtimeconfig.json",
        include_bytes!("../decompiler-bin/AvaloniaDecompiler.runtimeconfig.json"),
    ),
    ("AvaloniaDecompiler.deps.json", include_bytes!("../decompiler-bin/AvaloniaDecompiler.deps.json")),
];

/// Timer event that runs queued background decompilations and auto-opens the result.
const DECOMPILE_TIMER: &str = "decompile-poll";

#[derive(Clone)]
struct DecompileRequest {
    type_full: String,
    type_short: String,
    member: Option<String>,
    doc_path: String,
}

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
    /// 0-based line of the source declaration (field for generated members).
    line: u32,
    /// UTF-16 column of the name on that line.
    column: u32,
}

/// What a lightweight scan of one C# file found. This is deliberately textual:
/// it never invokes Roslyn inside the tight editor-provider budget.
#[derive(Clone, Debug, Default)]
struct MvvmSymbols {
    properties: Vec<MvvmMember>,
    commands: Vec<MvvmMember>,
    hooks: Vec<MvvmMember>,
    /// Handwritten members (properties, fields, methods) with their positions.
    declarations: Vec<MvvmMember>,
    /// Types declared in the file (class, record, struct, interface).
    types: Vec<MvvmMember>,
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

/// Avalonia API metadata used as a metadata-as-source fallback for XAML
/// controls and attributes (generated from the referenced Avalonia assemblies).
#[derive(Clone, Debug, Deserialize)]
struct MetadataMember {
    /// `P` property, `F` field, `E` event, `M` method.
    k: String,
    n: String,
    s: String,
}

#[derive(Clone, Debug, Deserialize)]
struct MetadataType {
    /// Full type name, e.g. `Avalonia.Controls.Button`.
    n: String,
    /// Short type name.
    s: String,
    /// Base type full name (empty for `System.Object`).
    b: String,
    /// `class`, `struct`, `interface` or `enum`.
    k: String,
    m: Vec<MetadataMember>,
}

/// Cache of generated MVVM members across the project. Refreshed when the
/// project generation changes or when a C# provider/diagnostic sees newer text.
#[derive(Default)]
struct MvvmIndex {
    generation: Option<u64>,
    files: HashMap<String, MvvmSymbols>,
}

/// One rendered picture produced by the bridge.
#[derive(Clone)]
struct Frame {
    seq: u32,
    width: u32,
    height: u32,
    /// `data:image/png;base64,...`, ready for an `<img>`.
    data: String,
}

struct Session {
    xaml_path: String,
    /// Directory of the .csproj the session was started for.
    project_dir: String,
    session_dir: String,
    child: Child,
    buf: String,
    /// Tail of the bridge's stderr, used to explain an early exit (for example
    /// a missing .NET 10 runtime on a machine with an older .NET installation).
    stderr_tail: String,
    /// Document version last sent to the previewer.
    version: Option<u64>,
    /// Latest frame produced by the bridge. Kept so the preview tab can show the
    /// current picture immediately after it mounts (hello).
    last_frame: Option<Frame>,
    /// Monotonic counter used to keep the most recently used sessions when
    /// several project windows are open.
    last_used: u64,
}

/// The three preview layouts offered in the preview toolbar and
/// `Avalonia: Preview Layout…`. Stored globally in the plugin directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewLayout {
    /// No preview tab at all; only the text editor is shown.
    EditorOnly,
    /// The preview tab opens in the editor group to the right.
    Split,
    /// The preview tab opens in the active editor group and takes focus.
    PreviewOnly,
}

impl PreviewLayout {
    fn as_str(self) -> &'static str {
        match self {
            Self::EditorOnly => "editor",
            Self::Split => "split",
            Self::PreviewOnly => "preview",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "editor" => Some(Self::EditorOnly),
            "split" => Some(Self::Split),
            "preview" => Some(Self::PreviewOnly),
            _ => None,
        }
    }
}

fn layout_file_path() -> Option<String> {
    host::fs::plugin_dir().ok().map(|dir| join(&dir, LAYOUT_FILE))
}

fn load_preview_layout() -> PreviewLayout {
    let Some(path) = layout_file_path() else { return PreviewLayout::Split };
    host::fs::read_file(&path)
        .ok()
        .and_then(|text| PreviewLayout::parse(&text))
        .unwrap_or(PreviewLayout::Split)
}

fn save_preview_layout(layout: PreviewLayout) {
    if let Some(path) = layout_file_path() {
        let _ = host::fs::write_file(&path, layout.as_str());
    }
}

#[derive(Default)]
struct WindowState {
    /// Absolute root of the project window.
    project_root: String,
    /// Last focused `.axaml` document in this window.
    active_xaml: Option<String>,
    /// Whether the plugin's preview web tab is currently open in this window.
    preview_open: bool,
    /// Set while the plugin closes and immediately reopens the tab to relocate it;
    /// swallows the resulting `tab-closed` event.
    ignore_next_close: bool,
    last_used: u64,
}

struct Main {
    /// One previewer session per project window, keyed by the window's project root.
    /// Several OpenIDEA windows (each on a different project) can preview at once
    /// without stealing each other's previewer.
    sessions: HashMap<String, Session>,
    session_counter: u32,
    touch_counter: u64,
    builds: HashMap<String, BuildInfo>,
    /// Per-window preview tab bookkeeping, keyed like `sessions`.
    windows: HashMap<String, WindowState>,
    /// Global editor/preview layout preference, restored on activation.
    preview_layout: PreviewLayout,
    /// Cached CommunityToolkit.Mvvm generated members for editor assistance.
    mvvm: MvvmIndex,
    /// Parsed Avalonia metadata index; loaded once on activation/first use.
    metadata: Option<Vec<MetadataType>>,
    /// True after `preview.enabled` was observed as off: the previewer processes
    /// have been stopped and nothing runs until the setting is turned back on.
    preview_disabled: bool,
    /// Types waiting for background decompilation (see `DECOMPILE_TIMER`).
    pending_decompiles: Vec<DecompileRequest>,
    /// Whether the repeating decompile poll timer is currently armed.
    decompile_timer_active: bool,
    /// csproj path -> directory of its built assemblies (cached for decompilation).
    decompile_dirs: HashMap<String, String>,
}

impl Default for Main {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            session_counter: 0,
            touch_counter: 0,
            builds: HashMap::new(),
            windows: HashMap::new(),
            preview_layout: PreviewLayout::Split,
            mvvm: MvvmIndex::default(),
            metadata: None,
            preview_disabled: false,
            pending_decompiles: Vec::new(),
            decompile_timer_active: false,
            decompile_dirs: HashMap::new(),
        }
    }
}

/// Plugin setting (Settings › Plugins › Avalonia UI) that turns the live preview
/// and all previewer processes off while keeping every other feature available.
const PREVIEW_ENABLED_SETTING: &str = "preview.enabled";
/// Context key published for the IDE (`when` clauses and a future host-side
/// custom-editor wrapper): `plugin.kingxf.avalonia.previewEnabled`.
const PREVIEW_ENABLED_CONTEXT: &str = "previewEnabled";

fn preview_enabled() -> bool {
    host::setting_bool(PREVIEW_ENABLED_SETTING).unwrap_or(true)
}

/// Publishes whether the preview is on so the host can collapse the preview
/// pane while the switch is off (once OpenIDEA supports it) and menu `when`
/// clauses can test `plugin.kingxf.avalonia.previewEnabled`.
fn publish_preview_context(enabled: bool) {
    let _ = host::set_context(PREVIEW_ENABLED_CONTEXT, enabled);
}

fn preview_disabled_notice() -> &'static str {
    "Live preview is disabled. Enable \"Enable live preview\" in Settings › Plugins › Avalonia UI to use the previewer again."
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

/// Compares two paths from different host APIs, ignoring separator style and case.
fn same_path(a: &str, b: &str) -> bool {
    norm(a).eq_ignore_ascii_case(&norm(b))
}

/// Identifies the project window a previewer session belongs to.
fn project_key(project: &Project) -> String {
    project.root().map(|root| norm(&root).to_ascii_lowercase()).unwrap_or_default()
}

/// True when `path` belongs to an open editor that is not the focused one.
/// OpenIDEA keeps recently used tabs mounted: their preview pages keep polling
/// the plugin after the user switches to another `.axaml` tab. Those background
/// polls must not take the previewer away from the active page.
/// The focused `.axaml` editor reported by the host, when it can tell.
fn active_axaml_from_editors() -> Option<String> {
    host::open_editors()
        .ok()?
        .into_iter()
        .find(|editor| editor.active && is_axaml(&editor.path))
        .map(|editor| editor.path)
}

fn post_file(path: &str) {
    post_page(json!({ "op": "file", "name": base_name(path), "path": path }));
}

fn post_layout(layout: PreviewLayout) {
    post_page(json!({ "op": "layout", "mode": layout.as_str() }));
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
// New Avalonia files and language-server bootstrap
// ---------------------------------------------------------------------------

const LSP_PACKAGE: &str = "XamlToCSharpGenerator.LanguageServer.Tool";

/// The Project view passes `{ path, paths }` to context-menu commands. Other
/// callers pass a plain path. Accept both.
fn command_path(arg: Option<&str>) -> Option<String> {
    let arg = arg?.trim();
    if arg.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(arg) {
        if let Some(path) = value.get("path").and_then(Value::as_str) {
            return Some(path.to_string());
        }
        if let Some(paths) = value.get("paths").and_then(Value::as_array) {
            if let Some(path) = paths.first().and_then(Value::as_str) {
                return Some(path.to_string());
            }
        }
        if let Some(path) = value.as_str() {
            return Some(path.to_string());
        }
        if let Some(path) = value.as_array().and_then(|a| a.first()).and_then(Value::as_str) {
            return Some(path.to_string());
        }
        return None;
    }
    Some(arg.to_string())
}

fn looks_like_file(path: &str) -> bool {
    let name = base_name(path);
    name.contains('.') && !name.starts_with('.')
}

/// Resolves a selected path (absolute or project-relative) to the directory a
/// new view file should be created in.
fn resolve_target_dir(project: &Project, path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let normalized = norm(path);
    let candidate = if (normalized.len() >= 2 && normalized.as_bytes()[1] == b':')
        || normalized.starts_with('/')
        || normalized.starts_with("//")
    {
        normalized
    } else {
        let root = project.root().ok()?;
        join(&root, &normalized)
    };
    let candidate = trim_dir(&candidate).to_string();
    if candidate.is_empty() {
        return None;
    }
    match project.stat(&candidate) {
        Ok(stat) if stat.kind == FileKind::Directory => Some(candidate),
        Ok(stat) if stat.kind == FileKind::File => Some(parent_dir(&candidate).to_string()),
        _ if looks_like_file(&candidate) => Some(parent_dir(&candidate).to_string()),
        _ => Some(candidate),
    }
}

fn target_dir_from(ctx: &Invocation, arg: Option<&str>, project: &Project) -> Result<String, Error> {
    // Right-clicking in the Project view puts the clicked file/folder into the
    // invocation; prefer it so a file open in another folder cannot redirect
    // the new view to the wrong directory.
    for path in ctx.selected_paths() {
        if let Some(dir) = resolve_target_dir(project, &path) {
            return Ok(dir);
        }
    }
    if let Some(path) = command_path(arg) {
        if let Some(dir) = resolve_target_dir(project, &path) {
            return Ok(dir);
        }
    }
    if let Some(editor) = ctx.editor() {
        let path = editor.path();
        if !path.is_empty() {
            return Ok(norm(parent_dir(&path)));
        }
    }
    Ok(norm(&project.root()?))
}

fn relative_dir(from: &str, to: &str) -> String {
    let from = norm(from);
    let to = norm(to);
    let from = trim_dir(&from);
    let to = trim_dir(&to);
    if from.is_empty() {
        return to.trim_start_matches('/').to_string();
    }
    if to.len() <= from.len() || to.as_bytes()[from.len()] != b'/' {
        return String::new();
    }
    match (to.get(..from.len()), to.get(from.len() + 1..)) {
        (Some(head), Some(rest)) if head.eq_ignore_ascii_case(from) => rest.to_string(),
        _ => String::new(),
    }
}

fn extract_root_namespace(csproj: &str) -> Option<String> {
    let start = csproj.find("<RootNamespace>")? + "<RootNamespace>".len();
    let rest = &csproj[start..];
    let end = rest.find("</RootNamespace>")?;
    let value = rest[..end].trim();
    if value.is_empty() { None } else { Some(value.to_string()) }
}

/// Expands the MSBuild property references commonly used in `RootNamespace`.
fn expand_root_namespace(value: &str, project_name: &str) -> String {
    value
        .replace("$(MSBuildProjectName)", project_name)
        .replace("$(AssemblyName)", project_name)
}

fn sanitize_namespace_segment(segment: &str) -> String {
    let mut out = String::new();
    for (i, c) in segment.chars().enumerate() {
        if c.is_alphanumeric() || c == '_' {
            if i == 0 && c.is_numeric() {
                out.push('_');
            }
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "Segment".to_string()
    } else {
        out
    }
}

/// Namespace of a folder: `<RootNamespace>` of the nearest .csproj plus the
/// folder path below it, with separators replaced by dots.
fn namespace_for_dir(project: &Project, dir: &str) -> Result<String, Error> {
    let probe = join(dir, "__namespace_probe__.cs");
    let csproj = find_csproj(project, &probe)?;
    let csproj_dir = parent_dir(&csproj);
    let text = project.read_file(&csproj)?;
    let project_name = base_name(&csproj)
        .rsplit_once('.')
        .map(|(stem, _)| stem.to_string())
        .unwrap_or_else(|| base_name(&csproj).to_string());
    let root = extract_root_namespace(&text)
        .map(|value| expand_root_namespace(&value, &project_name))
        .filter(|value| !value.contains("$("))
        .unwrap_or_else(|| project_name.clone());
    let mut parts: Vec<String> = root
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if parts.is_empty() {
        parts.push(sanitize_namespace_segment(&project_name));
    }
    for segment in relative_dir(csproj_dir, dir).split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        parts.push(sanitize_namespace_segment(segment));
    }
    Ok(parts.join("."))
}

fn validate_class_name(name: &str) -> Result<(), Error> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(Error::Failed("The name cannot be empty.".into()));
    };
    if !(first.is_alphabetic() || first == '_')
        || !chars.all(|c| c.is_alphanumeric() || c == '_')
    {
        return Err(Error::Failed(
            "Use a C# identifier: letters, digits and '_', starting with a letter or '_'.".into(),
        ));
    }
    Ok(())
}

fn paired_file_contents(kind: &str, name: &str, namespace: &str) -> (String, String) {
    let (root, size, base) = if kind == "Window" {
        ("Window", " Width=\"800\" Height=\"450\"", "Window")
    } else {
        ("UserControl", "", "UserControl")
    };
    let axaml = format!(
        "<{root} xmlns=\"https://github.com/avaloniaui\"\n\
         \x20        xmlns:x=\"http://schemas.microsoft.com/winfx/2006/xaml\"\n\
         \x20        x:Class=\"{namespace}.{name}\"{size}>\n\
         \x20   <Grid>\n\
         \x20   </Grid>\n\
         </{root}>\n"
    );
    let code_behind = format!(
        "using Avalonia.Controls;\n\n\
         namespace {namespace}\n\
         {{\n\
         \x20   public partial class {name} : {base}\n\
         \x20   {{\n\
         \x20       public {name}()\n\
         \x20       {{\n\
         \x20           InitializeComponent();\n\
         \x20       }}\n\
         \x20   }}\n\
         }}\n"
    );
    (axaml, code_behind)
}

/// Major version of the .NET SDK selected for `project` (it honours a
/// `global.json` because the command runs in the project directory).
fn dotnet_sdk_major(project: &Project) -> Option<u32> {
    let out = host::run_command(&Command::new("dotnet").args(["--version"]), Some(project), None).ok()?;
    if out.status != Some(0) {
        return None;
    }
    out.stdout.trim().split('.').next()?.parse().ok()
}

/// Installs the XAML language server once. Everything is best-effort: no
// permission or .NET SDK means no failure of the plugin itself.
fn ensure_axsg_lsp() {
    let list = match host::run_command(&Command::new("dotnet").args(["tool", "list", "--global"]), None, None) {
        Ok(output) => output,
        Err(e) => {
            host::log(LogLevel::Debug, &format!("Cannot check global .NET tools: {e}"));
            return;
        }
    };
    if list.status != Some(0) {
        host::log(LogLevel::Debug, &format!("dotnet tool list failed: {}", tail(&list.stderr, 1000)));
        return;
    }
    if list.stdout.to_ascii_lowercase().contains("xamltocsharpgenerator.languageserver.tool") {
        return;
    }
    let output = match host::run_command(
        &Command::new("dotnet").args([
            "tool",
            "install",
            "--global",
            LSP_PACKAGE,
            "--prerelease",
        ]),
        None,
        None,
    ) {
        Ok(output) => output,
        Err(e) => {
            host::notify(
                NotificationLevel::Warning,
                "Avalonia language server",
                &format!("Could not install axsg-lsp automatically: {e}"),
            );
            return;
        }
    };
    let combined = format!("{}{}", output.stdout, output.stderr);
    if output.status == Some(0) || combined.to_ascii_lowercase().contains("already installed") {
        host::notify(
            NotificationLevel::Info,
            "Avalonia language server installed",
            "axsg-lsp is ready. Restart OpenIDEA so the IDE can discover it for XAML completion and navigation.",
        );
    } else {
        host::notify(
            NotificationLevel::Warning,
            "Avalonia language server",
            &format!(
                "Automatic installation of axsg-lsp failed:\n{}\nInstall it manually with: dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease",
                tail(&combined, 700)
            ),
        );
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

fn token_column(raw: &str, token: &str) -> u32 {
    raw.find(token)
        .map(|i| raw[..i].chars().map(|c| c.len_utf16() as u32).sum())
        .unwrap_or(0)
}

fn member_with_position(name: String, detail: String, is_command: bool, line: u32, column: u32) -> MvvmMember {
    MvvmMember { name, detail, is_command, line, column }
}

fn type_declaration(raw: &str) -> Option<(String, u32)> {
    let line = raw.trim();
    if line.starts_with("//") || line.starts_with('*') || line.starts_with('[') || line.starts_with("using ") {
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
            if let Some(name) = name.filter(|n| !n.is_empty() && n.chars().any(|c| c.is_alphanumeric() || c == '_')) {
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

/// OpenIDEA's Editor › Code Completion defaults to matching the first letter's
/// case. Supply a `filterText` whose prefix has the exact case the user typed,
/// so plugin-provided AXAML members complete case-insensitively.
fn case_matching_filter(label: &str, typed: &str) -> Option<String> {
    if typed.is_empty() || label.starts_with(typed) {
        return None;
    }
    let mut label_chars = label.chars();
    for typed_char in typed.chars() {
        let Some(label_char) = label_chars.next() else { return None };
        if label_char.to_lowercase().ne(typed_char.to_lowercase()) {
            return None;
        }
    }
    let rest: String = label.chars().skip(typed.chars().count()).collect();
    Some(format!("{typed}{rest}"))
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

fn simple_type_name(value: &str) -> String {
    let after_prefix = value.rsplit(':').next().unwrap_or(value);
    after_prefix.rsplit('.').next().unwrap_or(after_prefix).to_string()
}

fn axaml_stem(path: &str) -> String {
    let name = base_name(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name).to_string()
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
    let attr_start = attr_end.rfind(|c: char| c.is_whitespace() || c == '<').map_or(0, |i| i + 1);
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

fn location_from_pos(path: &str, raw_line: &str, line_no: u32, byte_index: usize, len: usize) -> Location {
    let column: u32 = raw_line[..byte_index].chars().map(|c| c.len_utf16() as u32).sum();
    let width: u32 = raw_line[byte_index..byte_index + len].chars().map(|c| c.len_utf16() as u32).sum();
    Location {
        path: path.to_string(),
        range: Range::new(Position::new(line_no, column), Position::new(line_no, column + width)),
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
        let Some(pos) = find_identifier(raw, name) else { continue };
        let after = raw[pos + name.len()..].trim_start();
        if after.starts_with('(') {
            let before = raw[..pos].trim_end();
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

fn find_csharp_type(text: &str, path: &str, name: &str) -> Option<Location> {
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

fn read_project_text(project: &Project, path: &str) -> Option<String> {
    project.read_file(path).ok()
}

fn find_element_or_key(text: &str, path: &str, name: &str, include_key: bool) -> Option<Location> {
    let attrs: &[&str] = if include_key { &["x:Key", "Key", "x:Name", "Name"] } else { &["x:Name", "Name"] };
    for (idx, raw) in text.lines().enumerate() {
        for attr in attrs {
            for quote in ['"', '\''] {
                let pattern = format!("{attr}={quote}{name}{quote}");
                if let Some(i) = raw.find(&pattern) {
                    let value_at = i + attr.len() + 2;
                    return Some(location_from_pos(path, raw, idx as u32, value_at, name.len()));
                }
            }
        }
    }
    None
}


/// Posts a message to the preview web tab of the window the current plugin call
/// belongs to (`post_tab_message` targets that window's tab with our key).
fn post_page(payload: Value) {
    let _ = host::post_tab_message(PREVIEW_TAB_ID, PREVIEW_TAB_KEY, &payload.to_string());
}

fn set_status(text: &str) {
    post_page(json!({ "op": "status", "text": text }));
}

fn post_error(text: &str) {
    post_page(json!({ "op": "error", "message": text }));
}

/// Explains why the bridge process ended, including its stderr tail and a
/// hint when the .NET 10 runtime is missing.
fn previewer_exited_message(code: i64, stderr: &str) -> String {
    let mut message = format!("The Avalonia previewer exited (code {code}).");
    let details = stderr.trim();
    if !details.is_empty() {
        message.push('\n');
        message.push_str(&tail(details, 1200));
    }
    let lower = details.to_ascii_lowercase();
    if lower.contains("microsoft.netcore.app") || lower.contains("you must install or update .net") {
        message.push_str("\nAvalonia Preview requires the .NET 10 runtime or newer; install the .NET 10 SDK and restart OpenIDEA.");
    }
    message
}

/// The plugin's private directory is created by the host, but `write_bytes`
/// cannot create intermediate directories. Keep the bridge files directly in
/// it instead of a `bridge/` subfolder.
fn bridge_dir() -> Result<String, Error> {
    host::fs::plugin_dir()
}

fn ensure_tool_files(dir: &str, files: &[(&str, &[u8])], what: &str) -> Result<(), Error> {
    for (name, bytes) in files {
        let path = join(dir, name);
        let up_to_date = host::fs::read_bytes(&path).map(|b| b.as_slice() == *bytes).unwrap_or(false);
        if !up_to_date {
            host::fs::write_bytes(&path, bytes)
                .map_err(|e| Error::Failed(format!("Cannot write the embedded {what} file {path}: {e}")))?;
        }
    }
    Ok(())
}

fn ensure_bridge(dir: &str) -> Result<(), Error> {
    ensure_tool_files(dir, &BRIDGE_FILES, "bridge")
}

fn ensure_decompiler(dir: &str) -> Result<(), Error> {
    ensure_tool_files(dir, &DECOMPILER_FILES, "decompiler")
}

fn decompiled_file_path(type_full: &str) -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    let safe: String = type_full
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    Some(join(&dir, &format!("AvaloniaDecompiled-{safe}.cs")))
}

fn find_ident_token_ci(line: &str, token: &str) -> Option<usize> {
    if token.is_empty() {
        return None;
    }
    let hay = line.to_ascii_lowercase();
    let needle = token.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = hay[from..].find(&needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = line[..start].chars().next_back().is_none_or(|c| !is_ident(c));
        let after_ok = line[end..].chars().next().is_none_or(|c| !is_ident(c));
        if before_ok && after_ok {
            return Some(start);
        }
        from = end;
    }
    None
}

fn utf16_col(line: &str, byte_index: usize) -> u32 {
    line[..byte_index].chars().map(|c| c.len_utf16() as u32).sum()
}

fn find_type_decl_line(lines: &[&str], short_name: &str) -> Option<(u32, u32)> {
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('[') || trimmed.starts_with('#') {
            continue;
        }
        for keyword in [" class ", " struct ", " interface ", " enum ", " record "] {
            let Some(kw_at) = line.find(keyword) else { continue };
            let Some(pos) = find_ident_token_ci(line, short_name) else { continue };
            if pos > kw_at {
                return Some((idx as u32, utf16_col(line, pos)));
            }
        }
    }
    None
}

fn find_member_decl_line(lines: &[&str], member: &str) -> Option<(u32, u32)> {
    let mut best: Option<(i32, u32, u32)> = None;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('[') || trimmed.starts_with("using ")
            || trimmed.starts_with("namespace ")
        {
            continue;
        }
        let Some(pos) = find_ident_token_ci(line, member) else { continue };
        let mut score = 0;
        if line.contains("public ") || line.contains("protected ") || line.contains("internal ") || line.contains("private ") {
            score += 3;
        }
        if line[..pos].chars().next_back().is_some_and(char::is_whitespace) {
            score += 2;
        }
        let after = &line[pos + member.len()..];
        if after.starts_with(' ') || after.starts_with('(') || after.starts_with('{') || after.starts_with("=>")
            || after.starts_with(';') || after.starts_with('<') || after.starts_with(':')
        {
            score += 2;
        }
        if line.contains("return ") || line.trim_start().starts_with("if ") || line.contains("new ") {
            score -= 3;
        }
        let col = utf16_col(line, pos);
        if best.is_none_or(|(best_score, _, _)| score > best_score) {
            best = Some((score, idx as u32, col));
        }
    }
    best.map(|(_, line, col)| (line, col))
}

fn decompiled_location(type_full: &str, type_short: &str, member: Option<&str>) -> Option<Location> {
    if type_full.contains('+') || type_full.contains('/') {
        return None;
    }
    let path = decompiled_file_path(type_full)?;
    let text = host::fs::read_file(&path).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let (type_line, type_col) = find_type_decl_line(&lines, type_short)?;
    let (line, col, width) = match member.and_then(|name| find_member_decl_line(&lines, name).map(|p| (p, name))) {
        Some(((line, col), name)) => (line, col, utf16_len(name)),
        None => (type_line, type_col, utf16_len(type_short)),
    };
    Some(Location {
        path,
        range: Range::new(Position::new(line, col), Position::new(line, col + width)),
    })
}

fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    let value = xml[start..end].trim();
    (!value.is_empty()).then(|| value.to_string())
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

/// Adds `[editor.completion] matchCase = false` to a project settings file,
/// preserving comments and every other key. Returns `None` when unchanged.
fn with_case_insensitive_completion(existing: &str) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = if existing.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        existing.parse().ok()?
    };
    let current = doc
        .get("editor")
        .and_then(|item| item.get("completion"))
        .and_then(|item| item.get("matchCase"))
        .and_then(|item| item.as_bool());
    if current == Some(false) {
        return None;
    }
    let editor_item = doc.entry("editor").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    let editor = editor_item.as_table_mut()?;
    let completion_item = editor.entry("completion").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        toml_edit::Item::Table(table)
    });
    let completion = completion_item.as_table_mut()?;
    completion["matchCase"] = toml_edit::value(false);
    Some(doc.to_string())
}

/// Applies the case-insensitive completion preference to an Avalonia project's
/// `.openidea/settings.toml`. Returns the changed settings path.
fn apply_case_insensitive_completion(project: &Project) -> Option<String> {
    let root = project.root().ok()?;
    let csprojs = project.find_files("**/*.csproj", 30).ok()?;
    let is_avalonia = csprojs.iter().any(|path| {
        project
            .read_file(path)
            .map(|text| text.contains("Avalonia"))
            .unwrap_or(false)
    });
    if !is_avalonia {
        return None;
    }
    let settings_path = join(&root, ".openidea/settings.toml");
    let existing = project.read_file(&settings_path).unwrap_or_default();
    let updated = with_case_insensitive_completion(&existing)?;
    project.write_file(&settings_path, &updated).ok()?;
    Some(settings_path)
}

fn apply_case_insensitive_completion_to_open_projects() {
    let mut changed = Vec::new();
    if let Ok(projects) = host::projects() {
        for project in projects {
            if let Some(path) = apply_case_insensitive_completion(&project) {
                changed.push(path);
            }
        }
    }
    if !changed.is_empty() {
        let chinese = host::locale().to_ascii_lowercase().starts_with("zh");
        let body = if chinese {
            format!(
                "已为 Avalonia 项目开启不区分大小写的代码补全（.openidea/settings.toml 中 editor.completion.matchCase = false）：\n{}",
                changed.join("\n")
            )
        } else {
            format!(
                "Enabled case-insensitive code completion for the Avalonia project (.openidea/settings.toml: editor.completion.matchCase = false):\n{}",
                changed.join("\n")
            )
        };
        host::notify(NotificationLevel::Info, "Avalonia", &body);
    }
}

impl Main {
    fn stop_session(&mut self, key: &str) {
        self.sessions.remove(key);
    }

    fn stop_all_sessions(&mut self) {
        self.sessions.clear();
    }

    fn touch_window(&mut self, key: &str, project: &Project) -> &mut WindowState {
        self.touch_counter += 1;
        let stamp = self.touch_counter;
        let root = project.root().unwrap_or_default();
        let state = self.windows.entry(key.to_string()).or_default();
        state.project_root = root;
        state.last_used = stamp;
        state
    }

    /// Stops every previewer process and build cache while the preview setting is off.
    fn enter_preview_disabled(&mut self) {
        if !self.sessions.is_empty() {
            self.sessions.clear();
        }
        if !self.preview_disabled {
            self.preview_disabled = true;
            self.builds.clear();
        }
    }

    fn start_session(
        &mut self,
        ctx: &Invocation,
        key: &str,
        xaml_path: &str,
        csproj: &str,
        version: u64,
        text: &str,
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
        self.touch_counter += 1;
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
            stderr_tail: String::new(),
            version: None,
            last_frame: None,
            last_used: self.touch_counter,
        };
        send_update(&mut session, text, &rel)?;
        session.version = Some(version);
        // Drop previewers of project windows that have been closed, then keep at
        // most four recently used project sessions alive.
        if let Ok(projects) = host::projects() {
            let open: HashSet<String> = projects
                .iter()
                .filter_map(|project| project.root().ok())
                .map(|root| norm(&root).to_ascii_lowercase())
                .collect();
            self.sessions.retain(|session_key, _| open.contains(session_key));
        }
        while self.sessions.len() >= 4 {
            let Some(oldest) = self.sessions.iter().min_by_key(|(_, s)| s.last_used).map(|(k, _)| k.clone()) else {
                break;
            };
            self.sessions.remove(&oldest);
        }
        self.sessions.insert(key.to_string(), session);
        post_file(xaml_path);
        post_page(json!({ "op": "clear" }));
        post_layout(self.preview_layout);
        set_status("Starting the Avalonia previewer…");
        Ok(())
    }

    fn place_preview_tab(&mut self, key: &str, path: &str, placement: TabPlacement, focus: bool) {
        let mut tab = WebTab::new(PREVIEW_TAB_ID, PREVIEW_TAB_KEY, PREVIEW_TAB_TITLE);
        tab.icon = Some("icons/avalonia.svg".into());
        tab.params = Some(json!({ "path": path }).to_string());
        tab.focus = focus;
        tab.placement = placement;
        match host::open_web_tab(&tab) {
            Ok(()) => {
                if let Some(state) = self.windows.get_mut(key) {
                    state.preview_open = true;
                }
                post_page(json!({ "op": "wake" }));
            }
            Err(e) => host::log(LogLevel::Debug, &format!("cannot open the preview tab: {e}")),
        }
    }

    /// Closes the preview tab of one window. `swallow_close_event` is used when the
    /// tab is immediately reopened in another editor group.
    fn close_preview_tab(&mut self, key: &str, swallow_close_event: bool) {
        if let Some(state) = self.windows.get_mut(key) {
            if state.preview_open && swallow_close_event {
                state.ignore_next_close = true;
            }
            state.preview_open = false;
        }
        let _ = host::close_web_tab(PREVIEW_TAB_ID, PREVIEW_TAB_KEY);
    }

    fn open_or_follow_preview_tab(&mut self, key: &str, path: &str, focus: bool) {
        let state = self.windows.get(key);
        let is_open = state.is_some_and(|s| s.preview_open);
        match self.preview_layout {
            PreviewLayout::EditorOnly => {}
            PreviewLayout::Split => {
                if is_open && !focus {
                    // The tab stays in the right group; only its document changed.
                    let patch = WebTabPatch {
                        params: Some(json!({ "path": path }).to_string()),
                        ..WebTabPatch::default()
                    };
                    let _ = host::update_web_tab(PREVIEW_TAB_ID, PREVIEW_TAB_KEY, &patch);
                    post_page(json!({ "op": "wake" }));
                } else {
                    self.place_preview_tab(key, path, TabPlacement::BesideRight, focus);
                }
            }
            PreviewLayout::PreviewOnly => {
                self.place_preview_tab(key, path, TabPlacement::Active, true);
            }
        }
    }

    /// Applies and persists a layout choice for the invoking window. Changing between
    /// Editor+Preview and Preview Only moves the preview tab between the right group
    /// and the active editor group.
    fn apply_preview_layout(&mut self, ctx: &Invocation, layout: PreviewLayout) {
        let previous = self.preview_layout;
        self.preview_layout = layout;
        save_preview_layout(layout);
        let Some(project) = ctx.project() else { return };
        let key = project_key(&project);
        let mut active = self
            .windows
            .get(&key)
            .and_then(|state| state.active_xaml.clone())
            .or_else(|| ctx.editor().filter(|editor| is_axaml(&editor.path())).map(|editor| editor.path()))
            .or_else(active_axaml_from_editors);
        if let Some(editor) = ctx.editor() {
            if is_axaml(&editor.path()) {
                active = Some(editor.path());
            }
        }
        {
            let state = self.touch_window(&key, &project);
            if let Some(path) = &active {
                state.active_xaml = Some(path.clone());
            }
        }
        if layout == PreviewLayout::EditorOnly {
            self.close_preview_tab(&key, false);
            self.stop_session(&key);
            return;
        }
        if !preview_enabled() {
            publish_preview_context(false);
            self.enter_preview_disabled();
            self.close_preview_tab(&key, false);
            self.stop_all_sessions();
            return;
        }
        let Some(path) = active else {
            return;
        };
        if previous == layout {
            self.open_or_follow_preview_tab(&key, &path, layout == PreviewLayout::PreviewOnly);
            return;
        }
        let is_open = self.windows.get(&key).is_some_and(|state| state.preview_open);
        match (previous, layout) {
            (PreviewLayout::PreviewOnly, PreviewLayout::Split) => {
                // `BesideRight` relocates the existing preview tab into the right group.
                self.place_preview_tab(&key, &path, TabPlacement::BesideRight, false);
            }
            (PreviewLayout::Split, PreviewLayout::PreviewOnly) if is_open => {
                // Close the right-group tab so the active group falls back to the editor,
                // then reopen the preview in that group (full width) once the close has been
                // processed by the IDE.
                self.close_preview_tab(&key, true);
                let _ = host::schedule(PREVIEW_RELAYOUT_TIMER, 250);
            }
            _ => {
                self.open_or_follow_preview_tab(&key, &path, layout == PreviewLayout::PreviewOnly);
            }
        }
    }

    fn on_active_editor(&mut self, project: &Project, path: &str) {
        if !is_axaml(path) {
            return;
        }
        let key = project_key(project);
        {
            let state = self.touch_window(&key, project);
            state.active_xaml = Some(path.to_string());
        }
        self.arm_decompile_timer();
        if !preview_enabled() {
            publish_preview_context(false);
            self.enter_preview_disabled();
            self.close_preview_tab(&key, false);
            return;
        }
        publish_preview_context(true);
        if self.preview_disabled {
            self.preview_disabled = false;
            self.builds.clear();
        }
        match self.preview_layout {
            PreviewLayout::EditorOnly => {
                if self.windows.get(&key).is_some_and(|state| state.preview_open) {
                    self.close_preview_tab(&key, false);
                    self.stop_session(&key);
                }
            }
            PreviewLayout::Split => self.open_or_follow_preview_tab(&key, path, false),
            PreviewLayout::PreviewOnly => self.open_or_follow_preview_tab(&key, path, true),
        }
    }

    /// Reads any open project document (including unsaved edits) for `path`.
    fn read_document(project: &Project, path: &str) -> Result<(u64, String), Error> {
        let root = project.root()?;
        let rel = rel_in_project(&root, path);
        let rel = rel.trim_start_matches('/');
        let doc = project.document(rel)?;
        Ok((doc.version, doc.text))
    }

    /// Polls the bridge for the preview tab's current document: drains bridge
    /// events, pushes changed XAML, forwards errors and the newest frame.
    fn poll_preview(&mut self, ctx: &Invocation, key: &str, project: &Project, path: &str) {
        let (version, text) = match Self::read_document(project, path) {
            Ok(doc) => doc,
            Err(e) => {
                post_error(&format!("Cannot read the active document: {e}"));
                return;
            }
        };

        let mut page_switch = false;
        let mut drop_session = false;
        if let Some(session) = self.sessions.get(key) {
            if !same_path(&session.xaml_path, path) {
                match find_csproj(project, path) {
                    Ok(csproj) if same_path(parent_dir(&csproj), &session.project_dir) => page_switch = true,
                    _ => drop_session = true,
                }
            }
        }
        if drop_session {
            self.sessions.remove(key);
        }
        if page_switch {
            if let Some(session) = self.sessions.get_mut(key) {
                session.xaml_path = path.to_string();
                session.version = None;
                session.last_frame = None;
            }
            post_file(path);
            post_page(json!({ "op": "clear" }));
            post_layout(self.preview_layout);
            set_status("Switching page…");
        }
        if !self.sessions.contains_key(key) {
            let csproj = match find_csproj(project, path) {
                Ok(csproj) => csproj,
                Err(e) => {
                    post_error(&e.to_string());
                    return;
                }
            };
            if let Err(e) = self.start_session(ctx, key, path, &csproj, version, &text) {
                self.sessions.remove(key);
                post_error(&e.to_string());
                return;
            }
        }

        let stamp = {
            self.touch_counter += 1;
            self.touch_counter
        };
        let mut died: Option<String> = None;
        if let Some(session) = self.sessions.get_mut(key) {
            session.last_used = stamp;

            // Drain what the bridge printed since the last poll.
            let mut events: Vec<Value> = Vec::new();
            loop {
                match session.child.poll(1_000_000) {
                    Ok(chunk) => {
                        if !chunk.stderr.is_empty() {
                            session.stderr_tail.push_str(&chunk.stderr);
                            if session.stderr_tail.len() > 8000 {
                                session.stderr_tail = tail(&session.stderr_tail, 6000);
                            }
                        }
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
                            died = Some(previewer_exited_message(i64::from(code), &session.stderr_tail));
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

            // Push changed XAML (including unsaved text and page switches) before
            // handling frame events, so frames always match the current document.
            if session.version != Some(version) && died.is_none() {
                let rel = rel_in_project(&session.project_dir, path);
                match send_update(session, &text, &rel) {
                    Ok(()) => session.version = Some(version),
                    Err(e) => died = Some(format!("Cannot send XAML to the previewer: {e}")),
                }
            }

            let mut latest_frame: Option<(u32, u32, u32)> = None;
            for ev in events {
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "frame" => {
                        let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let width = ev.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let height = ev.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                        latest_frame = Some((seq, width, height));
                    }
                    "viewport" => {}
                    "error" => {
                        let exception = ev.get("exception");
                        let line = exception.and_then(|e| e.get("line")).and_then(Value::as_u64);
                        let position = exception.and_then(|e| e.get("position")).and_then(Value::as_u64);
                        post_page(json!({
                            "op": "error",
                            "message": ev.get("message").and_then(Value::as_str).unwrap_or("XAML error"),
                            "line": line,
                            "position": position,
                        }));
                    }
                    "ok" => post_page(json!({ "op": "ok" })),
                    "ready" => set_status("Previewer ready"),
                    "fatal" => {
                        let message = ev.get("message").and_then(Value::as_str).unwrap_or("Previewer failed to start").to_string();
                        died = Some(message);
                    }
                    "host-exited" => {
                        if died.is_none() {
                            let code = ev.get("code").and_then(Value::as_i64).unwrap_or(-1);
                            let detail = ev.get("detail").and_then(Value::as_str).unwrap_or("");
                            let mut message = format!("The Avalonia previewer host exited (code {code}).");
                            let detail = detail.trim();
                            if !detail.is_empty() {
                                message.push('\n');
                                message.push_str(&tail(detail, 1200));
                            }
                            died = Some(message);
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

            if let Some((seq, width, height)) = latest_frame {
                let frame_path = join(&session.session_dir, "frame.png");
                if let Ok(bytes) = host::fs::read_bytes(&frame_path) {
                    let data = format!("data:image/png;base64,{}", STANDARD.encode(&bytes));
                    let frame = Frame { seq, width, height, data };
                    post_page(json!({
                        "op": "frame",
                        "seq": frame.seq,
                        "width": frame.width,
                        "height": frame.height,
                        "data": frame.data,
                    }));
                    session.last_frame = Some(frame);
                }
            }
        }

        if let Some(message) = died {
            self.sessions.remove(key);
            post_error(&message);
        }
    }

    fn send_cached_frame(&self, key: &str) {
        if let Some(frame) = self.sessions.get(key).and_then(|session| session.last_frame.clone()) {
            post_page(json!({
                "op": "frame",
                "seq": frame.seq,
                "width": frame.width,
                "height": frame.height,
                "data": frame.data,
            }));
        }
    }

    /// Handles a message from the preview web tab (`openidea.postMessage`).
    fn handle_preview_message(&mut self, text: &str, ctx: &Invocation) {
        let Ok(message) = serde_json::from_str::<Value>(text) else { return };
        let op = message.get("op").and_then(Value::as_str).unwrap_or("");
        let Some(project) = ctx.project() else { return };
        let key = project_key(&project);
        let enabled = preview_enabled();
        if !enabled {
            publish_preview_context(false);
            self.enter_preview_disabled();
            self.close_preview_tab(&key, false);
            self.stop_all_sessions();
            return;
        }
        publish_preview_context(true);
        if self.preview_disabled {
            self.preview_disabled = false;
            self.builds.clear();
        }
        {
            let state = self.touch_window(&key, &project);
            if op == "hello" || state.active_xaml.is_none() {
                if let Some(editor) = ctx.editor() {
                    if is_axaml(&editor.path()) {
                        state.active_xaml = Some(editor.path());
                    }
                }
            }
        }
        // A live page means the preview tab is open (also after plugin reload).
        if let Some(state) = self.windows.get_mut(&key) {
            state.preview_open = true;
            if state.active_xaml.is_none() {
                if let Some(editor) = ctx.editor() {
                    if is_axaml(&editor.path()) {
                        state.active_xaml = Some(editor.path());
                    }
                }
            }
        }
        if self.windows.get(&key).and_then(|state| state.active_xaml.clone()).is_none() {
            if let Some(path) = active_axaml_from_editors() {
                if let Some(state) = self.windows.get_mut(&key) {
                    state.active_xaml = Some(path);
                }
            }
        }
        if self.preview_layout == PreviewLayout::EditorOnly {
            self.close_preview_tab(&key, false);
            self.stop_session(&key);
            return;
        }
        match op {
            "hello" => {
                let path = self.windows.get(&key).and_then(|state| state.active_xaml.clone());
                post_layout(self.preview_layout);
                if let Some(path) = path {
                    post_file(&path);
                    self.poll_preview(ctx, &key, &project, &path);
                    self.send_cached_frame(&key);
                } else {
                    set_status("Open an .axaml file to preview it.");
                }
                if !self.pending_decompiles.is_empty() {
                    self.process_pending_decompiles(ctx);
                }
                post_page(json!({ "op": "pong" }));
            }
            "poll" => {
                let path = self.windows.get(&key).and_then(|state| state.active_xaml.clone());
                if let Some(path) = path {
                    self.poll_preview(ctx, &key, &project, &path);
                } else {
                    set_status("Open an .axaml file to preview it.");
                }
                if !self.pending_decompiles.is_empty() {
                    self.process_pending_decompiles(ctx);
                }
                post_page(json!({ "op": "pong" }));
            }
            "restart" => {
                self.stop_session(&key);
                self.builds.clear();
                if let Some(path) = self.windows.get(&key).and_then(|state| state.active_xaml.clone()) {
                    self.poll_preview(ctx, &key, &project, &path);
                }
                post_page(json!({ "op": "pong" }));
            }
            "input" => {
                if !self.preview_disabled {
                    if let Some(path) = self.windows.get(&key).and_then(|state| state.active_xaml.clone()) {
                        if let Some(session) = self.sessions.get_mut(&key) {
                            if same_path(&session.xaml_path, &path) {
                                if let Ok(message) = forward_input_message(&message) {
                                    let _ = session.child.write(&message);
                                }
                            }
                        }
                    }
                }
            }
            "layout" => {
                if let Some(mode) = message.get("mode").and_then(Value::as_str).and_then(PreviewLayout::parse) {
                    self.apply_preview_layout(ctx, mode);
                }
            }
            "open-file" => {
                if let Some(path) = self.windows.get(&key).and_then(|state| state.active_xaml.clone()) {
                    let _ = host::open_location(&path, 0, 0);
                }
            }
            "open-settings" => {
                if let Err(e) = host::open_settings(None) {
                    set_status(&format!("Cannot open settings: {e}"));
                }
            }
            _ => {}
        }
    }

    fn handle_tab_closed(&mut self, ctx: &Invocation) {
        let Some(project) = ctx.project() else { return };
        let root_key = project_key(&project);
        let Some(state) = self.windows.get_mut(&root_key) else { return };
        if state.ignore_next_close {
            state.ignore_next_close = false;
            return;
        }
        state.preview_open = false;
        self.stop_session(&root_key);
    }

    fn handle_preview_settings_changed(&mut self, ctx: &Invocation) {
        let enabled = preview_enabled();
        publish_preview_context(enabled);
        if !enabled {
            self.enter_preview_disabled();
            self.stop_all_sessions();
            if let Some(project) = ctx.project() {
                let key = project_key(&project);
                self.close_preview_tab(&key, false);
            }
            return;
        }
        if self.preview_disabled {
            self.preview_disabled = false;
            self.builds.clear();
        }
        if let Some(project) = ctx.project() {
            let key = project_key(&project);
            let active = self
                .windows
                .get(&key)
                .and_then(|state| state.active_xaml.clone())
                .or_else(|| ctx.editor().filter(|editor| is_axaml(&editor.path())).map(|editor| editor.path()))
                .or_else(active_axaml_from_editors);
            if let Some(path) = active {
                self.on_active_editor(&project, &path);
            }
        }
    }

    /// Keep the project-wide cache in sync with the C# text we are already
    /// looking at. Providers and diagnostics both receive unsaved text.
    fn update_mvvm_cache(&mut self, doc: &EditorDocument) -> MvvmSymbols {
        let symbols = scan_mvvm(&doc.text);
        self.mvvm.files.insert(doc.path.clone(), symbols.clone());
        symbols
    }

    /// Indexes the C# files likely to hold a ViewModel for `doc` (once per
    /// project generation). Returns the owning project for later file reads.
    fn ensure_mvvm_cache(&mut self, doc: &EditorDocument) -> Option<Project> {
        let project = host::project_of(&doc.path)
            .or_else(|| host::projects().ok().and_then(|mut projects| projects.pop()))?;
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
                wanted.push(simple_type_name(&data_type).to_ascii_lowercase());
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
                let text = project.read_file(&path).unwrap_or_default();
                self.mvvm.files.insert(path, scan_mvvm(&text));
            }
        }
        Some(project)
    }

    /// Generated properties/commands of the ViewModels belonging to an AXAML
    /// document. The first call indexes likely ViewModel files; later calls
    /// reuse the cached result until the project generation changes.
    fn mvvm_symbols_for_document(&mut self, doc: &EditorDocument) -> Vec<MvvmMember> {
        self.ensure_mvvm_cache(doc);
        let mut members = Vec::new();
        for symbols in self.mvvm.files.values() {
            members.extend(symbols.commands.iter().cloned());
            members.extend(symbols.properties.iter().cloned());
            members.extend(
                symbols
                    .declarations
                    .iter()
                    .filter(|m| !m.detail.starts_with("Method "))
                    .cloned(),
            );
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
        let line_lower = line_prefix.to_ascii_lowercase();
        let binding_start = ["{binding", "{compiledbinding", "{reflectionbinding", "{x:bind"]
            .iter()
            .filter_map(|marker| line_lower.rfind(marker))
            .max();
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
        for item in &mut items {
            let filter_label = if item.label == "Avalonia Button with generated command" {
                "Button"
            } else {
                &item.label
            };
            item.filter_text = case_matching_filter(filter_label, prefix);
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

    fn create_paired_files(
        &mut self,
        ctx: &Invocation,
        arg: Option<&str>,
        kind: &str,
    ) -> Result<Option<String>, Error> {
        let Some(project) = ctx.project() else {
            host::notify(
                NotificationLevel::Warning,
                "Avalonia",
                "Open a folder first, then add an Avalonia file from the Project view.",
            );
            return Ok(None);
        };
        let dir = target_dir_from(ctx, arg, &project)?;
        let namespace = namespace_for_dir(&project, &dir)?;
        let default_name = if kind == "Window" { "Window1" } else { "UserControl1" };
        let Some(input) = host::input(&format!("Avalonia: new {kind} name"), Some(default_name))? else {
            return Ok(None);
        };
        let mut name = input.trim();
        if let Some(stem) = name.strip_suffix(".axaml.cs").or_else(|| name.strip_suffix(".axaml")) {
            name = stem;
        }
        validate_class_name(name)?;
        let name = name.to_string();

        let axaml_path = join(&dir, &format!("{name}.axaml"));
        let code_path = join(&dir, &format!("{name}.axaml.cs"));
        for path in [&axaml_path, &code_path] {
            if project.exists(path).unwrap_or(false) {
                return Err(Error::Failed(format!("{path} already exists.")));
            }
        }
        let (axaml, code_behind) = paired_file_contents(kind, &name, &namespace);
        project.write_file(&axaml_path, &axaml)?;
        project.write_file(&code_path, &code_behind)?;
        let _ = host::open_location(&axaml_path, 0, 0);
        host::notify(
            NotificationLevel::Info,
            "Avalonia files created",
            &format!("{axaml_path}\n{code_path}\nNamespace: {namespace}"),
        );
        Ok(None)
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
        let mut command = Command::new("dotnet").args(["new", &template, "-o", &name, "-n", &name, "--no-restore"]);
        // Avalonia 12 templates default to net11.0 even when the selected SDK is
        // .NET 10; ask for net10.0 explicitly so new projects build on the
        // minimum supported SDK (and on Windows 10 machines with .NET 10 only).
        if dotnet_sdk_major(&project).is_some_and(|major| major <= 10) {
            command = command.arg("-f").arg("net10.0");
        }
        let out = host::run_command(&command, Some(&project), None)?;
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

    /// Go to Definition for `.axaml`: bindings to ViewModel members (including
    /// generator-produced ones), event handlers and types in code-behind, and
    /// `StaticResource`/element-name references in the same document.
    fn axaml_definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
        let Some(offset) = text::offset(&doc.text, at) else { return Vec::new() };
        let Some((word_start, _word_end, word)) = xaml_word_at(&doc.text, offset) else {
            return Vec::new();
        };
        let word_lower = word.to_ascii_lowercase();
        if matches!(
            word_lower.as_str(),
            "binding" | "compiledbinding" | "reflectionbinding" | "x:bind" | "staticresource" | "dynamicresource"
        ) {
            return Vec::new();
        }

        let project = self.ensure_mvvm_cache(doc);
        let line_start = doc.text[..word_start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = doc.text[offset..].find('\n').map_or(doc.text.len(), |i| offset + i);
        let line = &doc.text[line_start..line_end];
        let before_offset = &doc.text[line_start..offset];
        let lower_before = before_offset.to_ascii_lowercase();
        let binding_open = ["{binding", "{compiledbinding", "{reflectionbinding", "{x:bind"]
            .iter()
            .filter_map(|marker| lower_before.rfind(marker))
            .max();
        let in_binding = binding_open.is_some_and(|i| !lower_before[i..].contains('}'));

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
                if let Some(location) = self.resolve_member_definition(doc, &word, project.as_ref()) {
                    return vec![location];
                }
                if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
                    return vec![location];
                }
            }
        }

        let is_resource_ref = ["{staticresource", "{dynamicresource"]
            .iter()
            .any(|marker| lower_before.rfind(marker).is_some_and(|i| !lower_before[i..].contains('}')));
        let is_element_ref = lower_before.ends_with('#')
            || ["elementname=", "#"]
                .iter()
                .any(|marker| lower_before.rfind(marker).is_some_and(|i| !lower_before[i..].contains('}')));
        if is_resource_ref || is_element_ref {
            if let Some(location) = find_element_or_key(&doc.text, &doc.path, &word, is_resource_ref) {
                return vec![location];
            }
        }

        if let Some(location) = self.resolve_type_definition(doc, &word, project.as_ref()) {
            return vec![location];
        }
        if let Some(location) = self.avalonia_metadata_definition(doc, word_start, &word) {
            return vec![location];
        }
        if let Some(location) = self.resolve_member_definition(doc, &word, project.as_ref()) {
            return vec![location];
        }
        if let Some(location) = find_element_or_key(&doc.text, &doc.path, &word, true) {
            return vec![location];
        }
        Vec::new()
    }

    fn resolve_member_definition(
        &self,
        doc: &EditorDocument,
        name: &str,
        project: Option<&Project>,
    ) -> Option<Location> {
        let data_type = xaml_data_type(&doc.text).map(|value| simple_type_name(&value).to_ascii_lowercase());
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
            let Some(symbols) = self.mvvm.files.get(&path) else { continue };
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

    fn ensure_metadata(&mut self) {
        if self.metadata.is_none() {
            self.metadata = Some(
                serde_json::from_str(include_str!("avalonia_metadata.json")).unwrap_or_else(|e| {
                    host::log(LogLevel::Debug, &format!("Cannot parse embedded Avalonia metadata: {e}"));
                    Vec::new()
                }),
            );
        }
    }

    fn metadata_type_by_name(&self, name: &str) -> Option<MetadataType> {
        let types = self.metadata.as_ref()?;
        let name = name.rsplit(':').next().unwrap_or(name);
        if let Some(ty) = types.iter().find(|ty| ty.n == name) {
            return Some(ty.clone());
        }
        let mut fallback = None;
        for ty in types {
            if ty.s == name || ty.s.eq_ignore_ascii_case(name) {
                if ty.n.starts_with("Avalonia.Controls.") {
                    return Some(ty.clone());
                }
                if fallback.is_none() {
                    fallback = Some(ty);
                }
            }
        }
        fallback.cloned()
    }

    fn metadata_member_owner(&self, owner: &str, member: &str) -> Option<(MetadataType, String)> {
        let mut current = self.metadata_type_by_name(owner)?;
        for _ in 0..16 {
            let found = current
                .m
                .iter()
                .find(|m| m.n.eq_ignore_ascii_case(member))
                .map(|m| m.n.clone());
            if let Some(name) = found {
                return Some((current, name));
            }
            let property_field = format!("{member}Property");
            let found = current
                .m
                .iter()
                .find(|m| m.n.eq_ignore_ascii_case(&property_field))
                .map(|m| m.n.clone());
            if let Some(name) = found {
                return Some((current, name));
            }
            if current.b.is_empty() {
                break;
            }
            current = self.metadata_type_by_name(&current.b)?;
        }
        None
    }

    /// Directory holding the project's built assemblies (where Avalonia and
    /// third-party reference DLLs live), used by the background decompiler.
    fn resolve_assemblies_dir(&mut self, project: &Project, doc_path: &str) -> Option<String> {
        let csproj = find_csproj(project, doc_path).ok()?;
        if let Some(dir) = self.decompile_dirs.get(&csproj) {
            return Some(dir.clone());
        }
        let mut candidate = self
            .builds
            .get(&csproj)
            .map(|info| parent_dir(&info.target_path).to_string())
            .filter(|dir| !dir.is_empty());
        if candidate.is_none() {
            let text = project.read_file(&csproj).ok().unwrap_or_default();
            let project_dir = parent_dir(&csproj);
            let mut tfms: Vec<String> = Vec::new();
            if let Some(value) = xml_tag_text(&text, "TargetFrameworks").or_else(|| xml_tag_text(&text, "TargetFramework")) {
                tfms.extend(value.split(';').map(str::trim).filter(|v| !v.is_empty()).map(str::to_string));
            }
            for tfm in &tfms {
                for config in ["Debug", "Release"] {
                    let dir = join(project_dir, &format!("bin/{config}/{tfm}"));
                    if project.exists(&join(&dir, "Avalonia.Controls.dll")).unwrap_or(false) {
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
                    if project.exists(&join(&dir, "Avalonia.Controls.dll")).unwrap_or(false) {
                        candidate = Some(dir);
                        break;
                    }
                }
            }
        }
        let dir = candidate?;
        self.decompile_dirs.insert(csproj, dir.clone());
        Some(dir)
    }

    fn enqueue_decompile(&mut self, ty: &MetadataType, member: Option<String>, doc_path: &str) {
        if ty.n.contains('+') || ty.n.contains('/') {
            return;
        }
        if let Some(existing) = self.pending_decompiles.iter_mut().find(|request| request.type_full == ty.n) {
            if existing.member.is_none() && member.is_some() {
                existing.member = member;
            }
            return;
        }
        if self.pending_decompiles.len() >= 32 {
            return;
        }
        self.pending_decompiles.push(DecompileRequest {
            type_full: ty.n.clone(),
            type_short: ty.s.clone(),
            member,
            doc_path: doc_path.to_string(),
        });
        if !self.decompile_timer_active && host::schedule(DECOMPILE_TIMER, 250).is_ok() {
            self.decompile_timer_active = true;
        }
    }

    fn arm_decompile_timer(&mut self) {
        if !self.decompile_timer_active && host::schedule(DECOMPILE_TIMER, 300).is_ok() {
            self.decompile_timer_active = true;
        }
    }

    /// Runs one queued decompilation and opens its result at the requested
    /// symbol. Called from a Timer event or a windowed preview poll.
    fn process_pending_decompiles(&mut self, ctx: &Invocation) {
        let Some(request) = self.pending_decompiles.first().cloned() else { return };
        let Some(project) = ctx.project().or_else(|| host::project_of(&request.doc_path)) else {
            self.pending_decompiles.remove(0);
            return;
        };
        let Some(assemblies_dir) = self.resolve_assemblies_dir(&project, &request.doc_path) else {
            host::log(
                LogLevel::Debug,
                &format!("decompile {}: no built assemblies found for {}", request.type_full, request.doc_path),
            );
            self.pending_decompiles.remove(0);
            return;
        };
        let Ok(plugin_dir) = host::fs::plugin_dir() else {
            self.pending_decompiles.remove(0);
            return;
        };
        if let Err(e) = ensure_decompiler(&plugin_dir) {
            host::log(LogLevel::Debug, &format!("decompile cannot extract helper: {e}"));
            self.pending_decompiles.remove(0);
            return;
        }
        let Some(out_path) = decompiled_file_path(&request.type_full) else {
            self.pending_decompiles.remove(0);
            return;
        };
        let helper = join(&plugin_dir, "AvaloniaDecompiler.dll");
        host::log(
            LogLevel::Debug,
            &format!("decompiling {} from {}", request.type_full, assemblies_dir),
        );
        let cmd = Command::new("dotnet").args([
            helper.as_str(),
            "--assemblies",
            assemblies_dir.as_str(),
            "--type",
            request.type_full.as_str(),
            "--out",
            out_path.as_str(),
        ]);
        let result = host::run_command(&cmd, Some(&project), None);
        self.pending_decompiles.remove(0);
        match result {
            Ok(output) if output.status == Some(0) => {
                if let Some(location) = decompiled_location(&request.type_full, &request.type_short, request.member.as_deref()) {
                    let _ = host::open_location(&location.path, location.range.start.line, location.range.start.character);
                    host::log(
                        LogLevel::Debug,
                        &format!("decompiled {} -> {}:{}", request.type_full, location.path, location.range.start.line + 1),
                    );
                }
            }
            Ok(output) => host::log(
                LogLevel::Debug,
                &format!(
                    "decompile {} failed (exit {:?}): {}",
                    request.type_full,
                    output.status,
                    tail(&format!("{}{}", output.stdout, output.stderr), 600)
                ),
            ),
            Err(e) => host::log(LogLevel::Debug, &format!("decompile {} failed: {e}", request.type_full)),
        }
    }

    fn on_decompile_timer(&mut self, ctx: &Invocation) {
        self.process_pending_decompiles(ctx);
        let pending = !self.pending_decompiles.is_empty();
        let active = active_axaml_from_editors().is_some();
        if pending || active {
            let delay = if pending { 250 } else { 750 };
            if host::schedule(DECOMPILE_TIMER, delay).is_ok() {
                self.decompile_timer_active = true;
            } else {
                self.decompile_timer_active = false;
            }
        } else {
            self.decompile_timer_active = false;
        }
    }

    fn metadata_type_location(&mut self, name: &str, doc_path: &str) -> Option<Location> {
        let ty = self.metadata_type_by_name(name)?;
        if let Some(location) = decompiled_location(&ty.n, &ty.s, None) {
            return Some(location);
        }
        self.enqueue_decompile(&ty, None, doc_path);
        let path = write_metadata_stub(&ty)?;
        let (_, _, class_line, class_col) = render_metadata_stub(&ty);
        Some(Location {
            path,
            range: Range::new(
                Position::new(class_line, class_col),
                Position::new(class_line, class_col + utf16_len(&ty.s)),
            ),
        })
    }

    fn metadata_member_location(&mut self, owner: &str, member: &str, doc_path: &str) -> Option<Location> {
        let (ty, member_name) = self.metadata_member_owner(owner, member)?;
        if let Some(location) = decompiled_location(&ty.n, &ty.s, Some(&member_name)) {
            return Some(location);
        }
        self.enqueue_decompile(&ty, Some(member_name.clone()), doc_path);
        let path = write_metadata_stub(&ty)?;
        let (_, members, _, _) = render_metadata_stub(&ty);
        let (_, line, column) = members
            .into_iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case(&member_name))?;
        Some(Location {
            path,
            range: Range::new(
                Position::new(line, column),
                Position::new(line, column + utf16_len(&member_name)),
            ),
        })
    }

    fn avalonia_metadata_definition(
        &mut self,
        doc: &EditorDocument,
        word_start: usize,
        word: &str,
    ) -> Option<Location> {
        self.ensure_metadata();
        if self.metadata.as_ref().is_none_or(Vec::is_empty) {
            return None;
        }
        let text = &doc.text;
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
            let short = tag_qname.rsplit(':').next().unwrap_or(tag_qname);
            return self.metadata_type_location(short, &doc.path);
        }

        // Attribute name under the caret inside the current tag.
        let mut token_start = word_start;
        while token_start > tag_start {
            let Some(prev) = text[..token_start].chars().next_back() else { break };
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
            let Some(ch) = text[token_end..].chars().next() else { break };
            if ch.is_whitespace() || matches!(ch, '=' | '>' | '<' | '/' | '"' | '\'') {
                break;
            }
            token_end += ch.len_utf8();
        }
        let token = text.get(token_start..token_end)?;
        if token.contains('{') || token.contains('"') || token.contains('\'') || token.starts_with('/') {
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
                let owner_short = owner.rsplit(':').next().unwrap_or(owner);
                return self.metadata_type_location(owner_short, &doc.path);
            }
            if owner.starts_with("x:") || owner.starts_with("mc:") || owner.starts_with("d:") {
                return None;
            }
            let owner_short = owner.rsplit(':').next().unwrap_or(owner);
            return self.metadata_member_location(owner_short, member, &doc.path);
        }
        if let Some((prefix, _)) = token.split_once(':') {
            if matches!(prefix, "x" | "mc" | "d" | "design" | "xmlns" | "xml") {
                return None;
            }
        }
        self.metadata_member_location(owner_short, token, &doc.path)
    }
}

fn render_metadata_stub(ty: &MetadataType) -> (String, Vec<(String, u32, u32)>, u32, u32) {
    let namespace = ty.n.rsplit_once('.').map(|(namespace, _)| namespace).unwrap_or("");
    let mut lines: Vec<String> = Vec::new();
    lines.push("// Avalonia metadata as source (generated by the Avalonia UI plugin)".to_string());
    lines.push(String::new());
    let indent = if namespace.is_empty() { "" } else { "    " };
    if !namespace.is_empty() {
        lines.push(format!("namespace {namespace}"));
        lines.push("{".to_string());
    }
    let base = if ty.b.is_empty() { String::new() } else { format!(" : {}", ty.b) };
    let class_line = lines.len() as u32;
    let class_text = format!("{indent}public {} {}{base}", ty.k, ty.s);
    let class_col = class_text
        .find(&ty.s)
        .map(|i| class_text[..i].chars().map(|c| c.len_utf16() as u32).sum())
        .unwrap_or(0);
    lines.push(class_text);
    lines.push(format!("{indent}{{"));
    let member_indent = format!("{indent}    ");
    let mut members = Vec::new();
    for member in &ty.m {
        let line = match member.k.as_str() {
            "P" => format!("{member_indent}public {} {} {{ get; set; }}", member.s, member.n),
            "F" => format!("{member_indent}public {} {};", member.s, member.n),
            "E" => format!("{member_indent}public event {} {};", member.s, member.n),
            _ => {
                let (ret, params) = member.s.split_once('(').unwrap_or((member.s.as_str(), ")"));
                format!(
                    "{member_indent}public {} {}({}) {{ }}",
                    ret.trim(),
                    member.n,
                    params.trim_end_matches(')')
                )
            }
        };
        let line_no = lines.len() as u32;
        let column = find_identifier(&line, &member.n)
            .map(|i| line[..i].chars().map(|c| c.len_utf16() as u32).sum())
            .unwrap_or(0);
        members.push((member.n.clone(), line_no, column));
        lines.push(line);
    }
    lines.push(format!("{indent}}}"));
    if !namespace.is_empty() {
        lines.push("}".to_string());
    }
    lines.push(String::new());
    (lines.join("\n"), members, class_line, class_col)
}

fn write_metadata_stub(ty: &MetadataType) -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    let safe: String = ty
        .n
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    let path = join(&dir, &format!("AvaloniaMetadata-{safe}.cs"));
    let (text, _, _, _) = render_metadata_stub(ty);
    let up_to_date = host::fs::read_file(&path).ok().as_deref() == Some(text.as_str());
    if !up_to_date {
        host::fs::write_file(&path, &text).ok()?;
    }
    Some(path)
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

    fn definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
        match doc.language.as_str() {
            "axaml" | "xaml" => self.axaml_definition(doc, at),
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
    fn activate(&mut self, ctx: &Context) -> Result<(), Error> {
        self.ensure_metadata();
        self.preview_layout = load_preview_layout();
        let enabled = preview_enabled();
        self.preview_disabled = !enabled;
        publish_preview_context(enabled);
        // Follow the focused/previewed document and the preview setting. Subscribing
        // is best-effort so an older host without some event kinds still works.
        for kind in [
            EventKind::EditorFocused,
            EventKind::FileOpened,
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
                    host::log(LogLevel::Debug, &format!("Cannot extract the decompiler helper: {e}"));
                }
            }
            ensure_axsg_lsp();
        }
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        for event in events {
            match event {
                Event::EditorFocused(Some(path)) if is_axaml(path) => {
                    if let Some(project) = ctx.project() {
                        self.on_active_editor(&project, path);
                    }
                }
                Event::FileOpened(path) if is_axaml(path) => {
                    // Backup for hosts that only report file-opened: act when the file
                    // is also the focused editor.
                    if let Some(project) = ctx.project() {
                        if active_axaml_from_editors().is_some_and(|active| same_path(&active, path)) {
                            self.on_active_editor(&project, path);
                        }
                    }
                }
                Event::ProjectClosed(root) => {
                    let key = norm(root).to_ascii_lowercase();
                    self.windows.remove(&key);
                    self.sessions.remove(&key);
                }
                Event::Timer(id) if id == DECOMPILE_TIMER => {
                    self.on_decompile_timer(ctx);
                }
                Event::Timer(id) if id == PREVIEW_RELAYOUT_TIMER => {
                    if self.preview_layout == PreviewLayout::PreviewOnly && preview_enabled() {
                        if let Some(project) = ctx.project() {
                            let key = project_key(&project);
                            let path = ctx
                                .editor()
                                .filter(|editor| is_axaml(&editor.path()))
                                .map(|editor| editor.path())
                                .or_else(|| self.windows.get(&key).and_then(|state| state.active_xaml.clone()))
                                .or_else(active_axaml_from_editors);
                            if let Some(path) = path {
                                self.place_preview_tab(&key, &path, TabPlacement::Active, true);
                            }
                        }
                    }
                }
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    self.handle_preview_settings_changed(ctx);
                }
                _ => {}
            }
        }
    }

    fn run_command(&mut self, id: &str, ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "preview" => {
                if !preview_enabled() {
                    host::notify(NotificationLevel::Info, "Avalonia", preview_disabled_notice());
                    let _ = host::open_settings(None);
                    return Ok(None);
                }
                let Some(editor) = ctx.editor().filter(|editor| is_axaml(&editor.path())) else {
                    host::notify(NotificationLevel::Info, "Avalonia", "Open an .axaml file, then run Avalonia: Preview Current XAML.");
                    return Ok(None);
                };
                let Some(project) = ctx.project() else {
                    host::notify(NotificationLevel::Info, "Avalonia", "Open a folder to preview Avalonia XAML.");
                    return Ok(None);
                };
                let path = editor.path();
                let key = project_key(&project);
                {
                    let state = self.touch_window(&key, &project);
                    state.active_xaml = Some(path.clone());
                }
                if self.preview_disabled {
                    self.preview_disabled = false;
                    self.builds.clear();
                }
                if self.preview_layout == PreviewLayout::EditorOnly {
                    // Explicitly asking for the preview switches the global layout back.
                    self.preview_layout = PreviewLayout::Split;
                    save_preview_layout(self.preview_layout);
                }
                match self.preview_layout {
                    PreviewLayout::PreviewOnly => self.place_preview_tab(&key, &path, TabPlacement::Active, true),
                    _ => self.place_preview_tab(&key, &path, TabPlacement::BesideRight, true),
                }
                Ok(None)
            }
            "restart-preview" => {
                if !preview_enabled() {
                    self.stop_all_sessions();
                    self.builds.clear();
                    self.preview_disabled = true;
                    host::notify(NotificationLevel::Info, "Avalonia", preview_disabled_notice());
                    let _ = host::open_settings(None);
                    return Ok(None);
                }
                let Some(project) = ctx.project() else {
                    self.stop_all_sessions();
                    self.builds.clear();
                    return Ok(None);
                };
                let key = project_key(&project);
                self.stop_session(&key);
                self.builds.clear();
                if self.preview_layout == PreviewLayout::EditorOnly {
                    host::notify(
                        NotificationLevel::Info,
                        "Avalonia",
                        "The preview is in Editor Only layout. Run Avalonia: Preview Layout… to show it again.",
                    );
                    return Ok(None);
                }
                let active = ctx
                    .editor()
                    .filter(|editor| is_axaml(&editor.path()))
                    .map(|editor| editor.path())
                    .or_else(|| self.windows.get(&key).and_then(|state| state.active_xaml.clone()))
                    .or_else(active_axaml_from_editors);
                if let Some(path) = active {
                    {
                        let state = self.touch_window(&key, &project);
                        state.active_xaml = Some(path.clone());
                    }
                    self.open_or_follow_preview_tab(&key, &path, false);
                    post_page(json!({ "op": "wake" }));
                }
                Ok(None)
            }
            "preview-layout" => {
                let Some(choice) = host::pick(
                    "Avalonia: Preview layout",
                    &[
                        PickItem::new("editor", "Editor Only").description("Close the preview tab and show only the editor"),
                        PickItem::new("split", "Editor and Preview").description("Open the preview beside the editor on the right"),
                        PickItem::new("preview", "Preview Only").description("Show the preview in the editor group"),
                    ],
                )? else {
                    return Ok(None);
                };
                if let Some(layout) = PreviewLayout::parse(&choice) {
                    self.apply_preview_layout(ctx, layout);
                }
                Ok(None)
            }
            "preview-settings" => {
                host::open_settings(None)?;
                Ok(None)
            }
            "new-project" => self.new_project(ctx),
            "new-user-control" => self.create_paired_files(ctx, arg, "UserControl"),
            "new-window" => self.create_paired_files(ctx, arg, "Window"),
            other => Err(Error::NotFound(format!("command {other}"))),
        }
    }
}

impl Views for Main {
    fn render(&mut self, _view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        // The preview is a web tab declared under [[contributes.webTabs]].
        Ok(View::new(Body::Message("Avalonia Preview".into())))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != PREVIEW_TAB_ID {
            return Ok(());
        }
        if let Some(message) = event.tab_message() {
            if message.key == PREVIEW_TAB_KEY {
                self.handle_preview_message(&message.text, ctx);
            }
        } else if let Some(visibility) = event.tab_visibility() {
            if visibility.key == PREVIEW_TAB_KEY && visibility.visible {
                if let Some(project) = ctx.project() {
                    let key = project_key(&project);
                    let state = self.touch_window(&key, &project);
                    state.preview_open = true;
                }
            }
        } else if let Some(key) = event.tab_closed() {
            if key == PREVIEW_TAB_KEY {
                self.handle_tab_closed(ctx);
            }
        }
        Ok(())
    }
}

/// Builds the bridge stdin message for an input event. Only known fields are
/// copied, so the web page cannot inject other bridge operations.
fn forward_input_message(message: &Value) -> Result<String, Error> {
    let Some(kind) = message.get("kind").and_then(Value::as_str) else {
        return Err(Error::Failed("input event without kind".into()));
    };
    let allowed = ["x", "y", "dx", "dy", "button", "key", "physicalKey", "keySymbol", "text", "modifiers"];
    let mut fields = serde_json::Map::new();
    for key in allowed {
        if let Some(value) = message.get(key) {
            fields.insert(key.to_string(), value.clone());
        }
    }
    fields.insert("op".into(), json!("input"));
    fields.insert("kind".into(), json!(kind));
    Ok(Value::Object(fields).to_string())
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

    #[test]
    fn parses_project_view_command_paths() {
        assert_eq!(command_path(Some(r"/p/Views")), Some("/p/Views".into()));
        assert_eq!(
            command_path(Some(r#"{"path":"/p/Views/UserControl1.axaml","paths":["/p/Views/UserControl1.axaml"]}"#)),
            Some("/p/Views/UserControl1.axaml".into())
        );
        assert_eq!(
            command_path(Some(r#"{"paths":["/p/Views","/p/Other"]}"#)),
            Some("/p/Views".into())
        );
        assert_eq!(command_path(Some(r#""/p/Views""#)), Some("/p/Views".into()));
        assert_eq!(command_path(Some(r#"["/p/Views"]"#)), Some("/p/Views".into()));
    }

    #[test]
    fn infers_namespace_segments() {
        assert_eq!(
            extract_root_namespace("<Project>\n  <RootNamespace>My.App</RootNamespace>\n</Project>"),
            Some("My.App".into())
        );
        assert_eq!(
            extract_root_namespace("<Project>\n  <RootNamespace>\n    My.App\n  </RootNamespace>\n</Project>"),
            Some("My.App".into())
        );
        assert_eq!(expand_root_namespace("$(MSBuildProjectName).Views", "Demo"), "Demo.Views");
        assert_eq!(sanitize_namespace_segment("View Models"), "View_Models");
        assert_eq!(sanitize_namespace_segment("2d"), "_2d");
        assert_eq!(sanitize_namespace_segment("视图"), "视图");
        assert_eq!(relative_dir(r"D:\src\App", r"D:\src\App\Views\Shared"), "Views/Shared");
        assert_eq!(relative_dir("D:/src/App", "D:/src/App"), "");
        assert_eq!(relative_dir("D:/src/App", "D:/src/App2/Views"), "");
        assert_eq!(relative_dir("D:/src/App", "d:/SRC/app/Views"), "Views");
        assert!(validate_class_name("LoginView").is_ok());
        assert!(validate_class_name("登录视图").is_ok());
        assert!(validate_class_name("1Login").is_err());
        assert!(validate_class_name("Login-View").is_err());
    }

    #[test]
    fn completion_filter_works_regardless_of_case() {
        assert_eq!(
            case_matching_filter("OpenWebUrlCommand", "open"),
            Some("openWebUrlCommand".into())
        );
        assert_eq!(
            case_matching_filter("OpenWebUrlCommand", "OPEN"),
            Some("OPENWebUrlCommand".into())
        );
        assert_eq!(case_matching_filter("OpenWebUrlCommand", "Open"), None);
        assert_eq!(case_matching_filter("Button", "bu"), Some("button".into()));
        assert_eq!(case_matching_filter("Button", "buX"), None);
        assert_eq!(case_matching_filter("Button", ""), None);
    }

    #[test]
    fn locates_xaml_words_and_attribute_values() {
        let line = r#"<Button Command="{Binding OpenWebUrlCommand}" Click="OnOpenClick" />"#;
        let binding_at = line.find("WebUrl").unwrap();
        assert_eq!(xaml_word_at(line, binding_at).unwrap().2, "OpenWebUrlCommand");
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
        assert!(symbols.types.iter().any(|t| t.name == "MainWindowViewModel" && t.line == 4));
        assert!(symbols.declarations.iter().any(|m| m.name == "Greeting" && m.line == 6));
        assert!(symbols.declarations.iter().any(|m| m.name == "OpenWebUrl" && m.line == 11));
        assert!(symbols.properties.iter().any(|m| m.name == "Url" && m.line == 9));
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
        let method = find_csharp_member(source, "/p/MainWindow.axaml.cs", "OnOpenClick", true).unwrap();
        assert_eq!((method.range.start.line, method.range.start.character), (4, 17));
        let property = find_csharp_member(source, "/p/MainWindow.axaml.cs", "Title", false).unwrap();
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
        let item = items.iter().find(|i| i.label == "Url").expect("Url completion");
        assert_eq!(item.filter_text.as_deref(), Some("url"));
    }

    #[test]
    fn updates_project_settings_for_case_insensitive_completion() {
        let fresh = with_case_insensitive_completion("").expect("fresh settings");
        assert!(fresh.contains("[editor.completion]"), "{fresh}");
        assert!(fresh.contains("matchCase = false"), "{fresh}");
        assert_eq!(with_case_insensitive_completion(&fresh), None);

        let existing = "[languages.python]\ninterpreter = \"python\"\n\n# keep me\n[editor.completion]\nsortAlphabetically = true\n";
        let updated = with_case_insensitive_completion(existing).expect("update");
        assert!(updated.contains("sortAlphabetically = true"), "{updated}");
        assert!(updated.contains("matchCase = false"), "{updated}");
        assert!(updated.contains("# keep me"), "{updated}");
        assert!(updated.contains("interpreter = \"python\""), "{updated}");

        let on = with_case_insensitive_completion("[editor.completion]\nmatchCase = true\n").unwrap();
        assert!(on.contains("matchCase = false"), "{on}");
        assert!(!on.contains("matchCase = true"), "{on}");
    }

    #[test]
    fn metadata_definition_opens_generated_avalonia_stub() {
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
        let at = |needle: &str, extra: usize| text::position(&axaml, axaml.find(needle).unwrap() + extra);

        let class = main.definition(&doc, at("<Button", 2));
        assert_eq!(class.len(), 1, "Button should resolve to metadata source");
        let class_path = &class[0].path;
        let stub = openidea_plugin::host::fs::read_file(class_path).expect("generated stub file");
        assert!(stub.contains("public class Button : Avalonia.Controls.ContentControl"));
        assert_eq!(class[0].range.start.line, stub.lines().position(|l| l.contains("class Button")).unwrap() as u32);

        let command = main.definition(&doc, at("Command=", 3));
        assert_eq!(command.len(), 1, "Command attribute should resolve on Button metadata");
        assert_eq!(command[0].path, *class_path);
        let stub = openidea_plugin::host::fs::read_file(&command[0].path).unwrap();
        let line = stub.lines().nth(command[0].range.start.line as usize).unwrap();
        assert!(line.contains("Command"), "{line}");
        assert!(line.contains("ICommand"), "{line}");

        let window = main.definition(&doc, at("<Window", 2));
        assert_eq!(window.len(), 1, "Window type should resolve");
        assert!(openidea_plugin::host::fs::read_file(&window[0].path).unwrap().contains("class Window"));

        // Applying the project preference writes .openidea/settings.toml once.
        let settings = apply_case_insensitive_completion(&host_project(&doc.path)).expect("settings update");
        assert_eq!(settings, "/project/.openidea/settings.toml");
        let written = host_project(&doc.path).read_file(&settings).unwrap();
        assert!(written.contains("matchCase = false"), "{written}");
    }

    fn host_project(path: &str) -> openidea_plugin::Project {
        // Test helper: obtain the mock project handle through a command-like lookup.
        let project = openidea_plugin::host::project_of(path).expect("mock project");
        project
    }

    #[test]
    fn compares_paths_across_separator_styles_and_case() {
        assert!(same_path(r"D:\src\App\Views\Main.axaml", "d:/src/app/views/main.axaml"));
        assert!(!same_path("D:/src/App/Views/A.axaml", "D:/src/App/Views/B.axaml"));
    }

    #[test]
    fn forwards_only_known_input_fields() {
        let message = json!({
            "op": "input",
            "kind": "pointerDown",
            "x": 12.5,
            "y": 3.0,
            "button": "left",
            "modifiers": ["LeftMouseButton"],
            "evil": "quit"
        });
        let forwarded: Value = serde_json::from_str(&forward_input_message(&message).unwrap()).unwrap();
        assert_eq!(forwarded["op"], "input");
        assert_eq!(forwarded["kind"], "pointerDown");
        assert_eq!(forwarded["x"], 12.5);
        assert_eq!(forwarded["button"], "left");
        assert_eq!(forwarded["modifiers"][0], "LeftMouseButton");
        assert!(forwarded.get("evil").is_none());
        assert!(forward_input_message(&json!({ "op": "input" })).is_err());
    }

    #[test]
    fn preview_layout_is_global_and_editor_only_closes_the_tab() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.set_project_root(Some("/project"));
        let mut main = Main::default();
        let inv = host.invocation();
        let axaml = "/project/Views/MainWindow.axaml";

        // Focusing an .axaml opens the preview web tab beside the editor by default.
        main.handle_events(&[Event::EditorFocused(Some(axaml.into()))], &inv);
        let tabs = host.web_tabs();
        let tab = tabs.get(&(PREVIEW_TAB_ID.into(), PREVIEW_TAB_KEY.into())).expect("preview tab opened");
        assert_eq!(tab.placement, TabPlacement::BesideRight);
        assert!(!tab.focus);

        // The Editor Only button in the preview toolbar closes the tab and remembers the choice.
        main.handle(
            PREVIEW_TAB_ID,
            ViewEvent::from_tab_message(PREVIEW_TAB_KEY, r#"{"op":"layout","mode":"editor"}"#),
            &inv,
        )
        .unwrap();
        assert_eq!(main.preview_layout, PreviewLayout::EditorOnly);
        assert!(host.web_tabs().is_empty());
        assert!(host.closed_web_tabs().contains(&(PREVIEW_TAB_ID.into(), PREVIEW_TAB_KEY.into())));
        assert_eq!(load_preview_layout(), PreviewLayout::EditorOnly);

        // Focusing another .axaml in Editor Only does not reopen the tab.
        main.handle_events(&[Event::EditorFocused(Some("/project/Views/LoginView.axaml".into()))], &inv);
        assert!(host.web_tabs().is_empty());

        // Layout choices are global: Preview Only moves the tab to the active group with focus.
        main.apply_preview_layout(&inv, PreviewLayout::PreviewOnly);
        let tabs = host.web_tabs();
        let tab = tabs.get(&(PREVIEW_TAB_ID.into(), PREVIEW_TAB_KEY.into())).expect("preview tab reopened");
        assert_eq!(tab.placement, TabPlacement::Active);
        assert!(tab.focus);
        assert_eq!(load_preview_layout(), PreviewLayout::PreviewOnly);
    }

    #[test]
    fn preview_setting_off_closes_the_preview_tab_without_building() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.set_project_root(Some("/project"));
        let mut main = Main::default();
        let inv = host.invocation();
        main.handle_events(&[Event::EditorFocused(Some("/project/MainWindow.axaml".into()))], &inv);
        assert!(host.web_tabs().contains_key(&(PREVIEW_TAB_ID.into(), PREVIEW_TAB_KEY.into())));

        host.set_setting("preview.enabled", "false");
        main.handle(
            PREVIEW_TAB_ID,
            ViewEvent::from_tab_message(PREVIEW_TAB_KEY, r#"{"op":"poll"}"#),
            &inv,
        )
        .unwrap();
        assert!(host.web_tabs().is_empty());
        assert!(main.sessions.is_empty());
        assert!(main.preview_disabled);

        main.run_command("preview", &inv, None).unwrap();
        main.run_command("restart-preview", &inv, None).unwrap();
        assert_eq!(host.opened_settings(), vec![None, None]);
        assert!(main.sessions.is_empty());
    }

    #[test]
    fn finds_symbols_in_decompiled_source() {
        use openidea_plugin::mock::MockHost;
        let _host = MockHost::install();
        let dir = host::fs::plugin_dir().expect("plugin dir");
        let path = join(&dir, "AvaloniaDecompiled-Test.DecompiledWidget.cs");
        let source = r#"using Avalonia.Controls;
namespace Test
{
    public class DecompiledWidget : ContentControl
    {
        public static readonly StyledProperty<int> CountProperty = AvaloniaProperty.Register<DecompiledWidget, int>("Count");

        public int Count
        {
            get => GetValue(CountProperty);
            set => SetValue(CountProperty, value);
        }

        public void Focus() { }
    }
}
"#;
        host::fs::write_file(&path, source).unwrap();

        let class_location = decompiled_location("Test.DecompiledWidget", "DecompiledWidget", None).expect("class");
        assert_eq!(class_location.path, path);
        assert_eq!(class_location.range.start.line, 3);
        assert_eq!(class_location.range.start.character, 17);

        let field_location = decompiled_location("Test.DecompiledWidget", "DecompiledWidget", Some("CountProperty")).expect("field");
        assert_eq!(field_location.range.start.line, 5);

        let property_location = decompiled_location("Test.DecompiledWidget", "DecompiledWidget", Some("Count")).expect("property");
        assert_eq!(property_location.range.start.line, 7);

        // A missing member falls back to the type declaration instead of failing the jump.
        let fallback = decompiled_location("Test.DecompiledWidget", "DecompiledWidget", Some("Missing")).expect("fallback");
        assert_eq!(fallback.range.start.line, 3);
    }

    #[test]
    fn creates_paired_axaml_and_code_behind() {
        let (axaml, cs) = paired_file_contents("UserControl", "LoginView", "My.App.Views");
        assert!(axaml.contains("x:Class=\"My.App.Views.LoginView\""));
        assert!(axaml.contains("<UserControl"));
        assert!(cs.contains("namespace My.App.Views"));
        assert!(cs.contains("public partial class LoginView : UserControl"));
        assert!(cs.contains("InitializeComponent();"));

        let (window_axaml, window_cs) = paired_file_contents("Window", "MainWindow", "My.App");
        assert!(window_axaml.contains("<Window"));
        assert!(window_axaml.contains("Width=\"800\" Height=\"450\""));
        assert!(window_cs.contains("public partial class MainWindow : Window"));
    }
}
