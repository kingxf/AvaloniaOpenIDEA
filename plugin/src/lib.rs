//! Avalonia UI for OpenIDEA.
//!
//! Two things live here:
//! * **Live preview** — a pane in the AXAML editor streams interactive
//!   frames from the Avalonia designer via a .NET bridge.
//! * **Project scaffolding** — a command that runs `dotnet new` with the official
//!   Avalonia templates inside the open folder and opens the result in a new window.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::host::{self, Child, Command};
use openidea_plugin::providers::{
    CompletionItem, CompletionKind, CompletionList, Document as EditorDocument, Providers,
};
use openidea_plugin::text;
use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Diagnostic, Error, Event, EventKind, FileKind, FileStat, Invocation, Location, LogLevel,
    NotificationLevel, PickItem, Plugin, Position, Project, Range, Severity, register_plugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod axaml_diagnostics;
mod xaml_events;
mod xaml_values;

fn chinese_ui() -> bool {
    host::locale().split(['-', '_']).next().is_some_and(|language| language.eq_ignore_ascii_case("zh"))
}

const PREVIEW_EDITOR_ID: &str = "preview";
const PREVIEW_IDLE_TIMER: &str = "preview-idle";
const PREVIEW_POLL_INTERVAL_SETTING: &str = "preview.pollIntervalMs";
const PREVIEW_BACKGROUND_POLL_INTERVAL_SETTING: &str = "preview.backgroundPollIntervalMs";
const PREVIEW_XAML_DEBOUNCE_SETTING: &str = "preview.xamlDebounceMs";
const PREVIEW_OUTPUT_CHECK_INTERVAL_SETTING: &str = "preview.outputCheckIntervalMs";
const PREVIEW_IDLE_TIMEOUT_SETTING: &str = "preview.idleTimeoutSeconds";
const PREVIEW_RENDER_TIMEOUT_SETTING: &str = "preview.renderTimeoutSeconds";
const EDITOR_SCAN_FILE_LIMIT_SETTING: &str = "editor.scanFileLimit";

/// The .NET bridge, compiled ahead of time and embedded into the Wasm component.
/// On first use it is written to the plugin's private directory and run with `dotnet`.
const BRIDGE_FILES: [(&str, &[u8]); 4] = [
    (
        "AvaloniaPreviewBridge.dll",
        include_bytes!("../bridge-bin/AvaloniaPreviewBridge.dll"),
    ),
    (
        "Avalonia.Remote.Protocol.dll",
        include_bytes!("../bridge-bin/Avalonia.Remote.Protocol.dll"),
    ),
    (
        "AvaloniaPreviewBridge.runtimeconfig.json",
        include_bytes!("../bridge-bin/AvaloniaPreviewBridge.runtimeconfig.json"),
    ),
    (
        "AvaloniaPreviewBridge.deps.json",
        include_bytes!("../bridge-bin/AvaloniaPreviewBridge.deps.json"),
    ),
];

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
const DECOMPILE_TIMER: &str = "decompile-poll";
const MVVM_INDEX_TIMER: &str = "mvvm-index";
const EDITOR_SCAN_FILE_LIMIT_DEFAULT: u64 = 20_000;
const EDITOR_SCAN_FILE_LIMIT_MIN: u64 = 100;
const EDITOR_SCAN_FILE_LIMIT_MAX: u64 = 100_000;
const DOCUMENTED_SOURCE_PREFIX: &str = "AvaloniaDecompiled-docs-nav-";

#[derive(Clone)]
enum DecompileKind {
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
struct SymbolTarget {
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
struct DecompileRequest {
    /// Cache key in `decompile-index.json` (e.g. `T|Button`, `M|Button|Content`).
    key: String,
    kind: DecompileKind,
    doc_path: String,
}

/// A verified jump target in a decompiled C# file, persisted between sessions.
#[derive(Clone, Serialize, Deserialize)]
struct CachedLocation {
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

#[derive(Clone)]
struct BuildInfo {
    target_path: String,
    host_app: String,
    executable: bool,
}

#[derive(Clone)]
struct PreviewTarget {
    startup: BuildInfo,
    xaml_assembly: String,
    startup_project: String,
}

impl PreviewTarget {
    fn outputs(&self, project: &Project) -> Option<[FileStat; 4]> {
        let stem = self.startup.target_path.strip_suffix(".dll")?;
        let info = |path: &str| project.stat(path).ok().filter(|stat| stat.kind == FileKind::File && stat.size > 0);
        Some([
            info(&self.startup.target_path)?,
            info(&self.xaml_assembly)?,
            info(&format!("{stem}.runtimeconfig.json"))?,
            info(&format!("{stem}.deps.json"))?,
        ])
    }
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

/// Cache of generated MVVM members across the project. Refreshed when the
/// project generation changes or when a C# provider/diagnostic sees newer text.
#[derive(Default)]
struct MvvmIndex {
    generation: Option<u64>,
    files: HashMap<String, MvvmSymbols>,
    /// Document path -> version whose text produced `files[path]`.
    versions: HashMap<String, u64>,
    /// Per-document keys (`dataType|stem`) whose focused ViewModel scan ran.
    prepared: HashSet<String>,
    scanned: bool,
    /// Project root the file list and background candidates belong to.
    root: String,
    /// All project `.cs` paths from the last `find_files` sweep.
    cs_files: Vec<String>,
    cs_files_loaded: bool,
    /// ViewModel-like files waiting for the incremental background scan.
    candidates: Vec<String>,
    next_candidate: usize,
    timer_active: bool,
}

impl MvvmIndex {
    fn reset(&mut self) {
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

    fn reset_documents(&mut self) {
        self.prepared.clear();
        self.cs_files_loaded = false;
        self.candidates.clear();
        self.next_candidate = 0;
    }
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

struct CachedPreviewFrame {
    frame: Frame,
    design_context_skipped: bool,
    design_safe: bool,
}

struct Session {
    xaml_path: String,
    csproj: String,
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
    pending_edit: Option<(u64, Instant)>,
    /// (path key, version) currently withheld from the previewer because the
    /// embedded AXAML checks report errors while the user is still editing.
    blocked_edit: Option<(String, u64)>,
    waiting_since: Option<Instant>,
    outputs: [FileStat; 4],
    output_check: Instant,
    output_change: Option<[FileStat; 4]>,
    design_context_skipped: bool,
    design_safe: bool,
    design_fallbacks: HashMap<String, String>,
    last_poll: Instant,
    /// Monotonic counter used to keep the most recently used sessions when
    /// several project windows are open.
    last_used: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.close_stdin();
        let _ = self.child.wait(300);
    }
}

#[derive(Default)]
struct WindowState {
    active_xaml: Option<String>,
    preview_failures: HashMap<String, Value>,
    frames: Vec<(String, CachedPreviewFrame)>,
}

impl WindowState {
    fn remember_frame(&mut self, path: &str, frame: Frame, design_context_skipped: bool, design_safe: bool) {
        let key = preview_path_key(path);
        self.frames.retain(|(path, _)| path != &key);
        if frame.data.len() > 2 * 1024 * 1024 { return; }
        if self.frames.len() == 4 { self.frames.remove(0); }
        self.frames.push((key, CachedPreviewFrame { frame, design_context_skipped, design_safe }));
    }
}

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

/// Minimum pause after the last edit before preview updates are sent, and the
/// polling floor while the user is actively editing. Preview is the lowest
/// priority: completion, diagnostics and Go to Definition must stay responsive.
const PREVIEW_XAML_QUIET_DEFAULT_MS: u64 = 800;
const PREVIEW_XAML_QUIET_MIN_MS: u64 = 100;
const PREVIEW_XAML_QUIET_MAX_MS: u64 = 3000;
const PREVIEW_EDITING_POLL_MS: u64 = 500;

fn preview_quiet_ms() -> u64 {
    setting_integer(
        PREVIEW_XAML_DEBOUNCE_SETTING,
        PREVIEW_XAML_QUIET_DEFAULT_MS,
        PREVIEW_XAML_QUIET_MIN_MS,
        PREVIEW_XAML_QUIET_MAX_MS,
    )
}

fn preview_editing_poll_ms(poll_ms: u64) -> u64 {
    poll_ms.max(PREVIEW_EDITING_POLL_MS)
}

/// Plugin setting (Settings › Plugins › Avalonia UI) that turns the live preview
/// and all previewer processes off while keeping every other feature available.
const PREVIEW_ENABLED_SETTING: &str = "preview.enabled";
fn preview_enabled() -> bool {
    host::setting_bool(PREVIEW_ENABLED_SETTING).unwrap_or(true)
}

fn setting_integer(key: &str, default: u64, minimum: u64, maximum: u64) -> u64 {
    host::setting_number(key)
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(minimum as f64, maximum as f64) as u64)
        .unwrap_or(default)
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
    if p.len() > dir.len() && p.get(..dir.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(&dir)) {
        format!("/{}", &p[dir.len()..])
    } else {
        format!("/{}", p.rsplit('/').next().unwrap_or(&p))
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(path)
}

/// Candidate ViewModel file for the background MVVM index. Files with an
/// explicit `x:DataType` or a view-matching name are also found on demand.
fn is_viewmodel_candidate(path: &str) -> bool {
    let name = base_name(path).to_ascii_lowercase();
    name.contains("viewmodel") || name.ends_with("vm.cs")
}

/// Compares two paths from different host APIs, ignoring separator style and case.
fn same_path(a: &str, b: &str) -> bool {
    norm(a).eq_ignore_ascii_case(&norm(b))
}

fn preview_path_key(path: &str) -> String {
    norm(path).to_ascii_lowercase()
}

/// Identifies the project window a previewer session belongs to.
fn project_key(project: &Project) -> String {
    project
        .root()
        .map(|root| norm(&root).to_ascii_lowercase())
        .unwrap_or_default()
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

fn focused_axaml(ctx: &Invocation) -> Option<String> {
    match ctx.editor() {
        Some(editor) => Some(editor.path()).filter(|path| is_axaml(path)),
        None => active_axaml_from_editors(),
    }
}

fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

/// True when the embedded AXAML checks report errors for `text` (XML syntax,
/// unknown property or invalid literal). Preview updates are withheld until
/// the document is valid again, keeping the last good picture on screen while
/// the user is still typing.
fn preview_xaml_has_errors(text: &str) -> bool {
    axaml_diagnostics::check(text, false)
        .into_iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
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
        if let Some(path) = value
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        {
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

fn target_dir_from(
    ctx: &Invocation,
    arg: Option<&str>,
    project: &Project,
) -> Result<String, Error> {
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
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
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
    if !(first.is_alphabetic() || first == '_') || !chars.all(|c| c.is_alphanumeric() || c == '_') {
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
    let out = host::run_command(
        &Command::new("dotnet").args(["--version"]),
        Some(project),
        None,
    )
    .ok()?;
    if out.status != Some(0) {
        return None;
    }
    out.stdout.trim().split('.').next()?.parse().ok()
}

/// Installs the XAML language server once. Everything is best-effort: no
// permission or .NET SDK means no failure of the plugin itself.
fn ensure_axsg_lsp() {
    let list = match host::run_command(
        &Command::new("dotnet").args(["tool", "list", "--global"]),
        None,
        None,
    ) {
        Ok(output) => output,
        Err(e) => {
            host::log(
                LogLevel::Debug,
                &format!("Cannot check global .NET tools: {e}"),
            );
            return;
        }
    };
    if list.status != Some(0) {
        host::log(
            LogLevel::Debug,
            &format!("dotnet tool list failed: {}", tail(&list.stderr, 1000)),
        );
        return;
    }
    if list
        .stdout
        .to_ascii_lowercase()
        .contains("xamltocsharpgenerator.languageserver.tool")
    {
        return;
    }
    let output = match host::run_command(
        &Command::new("dotnet").args(["tool", "install", "--global", LSP_PACKAGE, "--prerelease"]),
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

fn type_declaration(raw: &str) -> Option<(String, u32)> {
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
        let Some(label_char) = label_chars.next() else {
            return None;
        };
        if label_char.to_lowercase().ne(typed_char.to_lowercase()) {
            return None;
        }
    }
    let rest: String = label.chars().skip(typed.chars().count()).collect();
    Some(format!("{typed}{rest}"))
}

fn xaml_data_type(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(i) = line.find("x:DataType=") else {
            continue;
        };
        let rest = &line[i + "x:DataType=".len()..];
        let Some(quote) = rest.chars().next() else {
            continue;
        };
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
    after_prefix
        .rsplit('.')
        .next()
        .unwrap_or(after_prefix)
        .to_string()
}

const AVALONIA_XMLNS: &str = "https://github.com/avaloniaui";
const XAML_XMLNS: &str = "http://schemas.microsoft.com/winfx/2006/xaml";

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

fn is_xaml_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|ch| ch == '_' || ch.is_alphabetic()) && chars.all(is_cs_ident_char)
}

fn qualified_xaml_target(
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

struct PreviewPage<'a>(&'a str);

impl PreviewPage<'_> {
    fn post(&self, mut payload: Value) {
        payload["client"] = json!(self.0);
        let _ = host::post_view_message(PREVIEW_EDITOR_ID, &payload.to_string());
    }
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
    if lower.contains("microsoft.netcore.app") || lower.contains("you must install or update .net")
    {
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
        let up_to_date = host::fs::read_bytes(&path)
            .map(|b| b.as_slice() == *bytes)
            .unwrap_or(false);
        if !up_to_date {
            host::fs::write_bytes(&path, bytes).map_err(|e| {
                Error::Failed(format!("Cannot write the embedded {what} file {path}: {e}"))
            })?;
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

fn decompile_index_path() -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    Some(join(&dir, "decompile-index.json"))
}

fn load_decompile_index() -> HashMap<String, CachedLocation> {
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

fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    let value = xml[start..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn find_csproj(project: &Project, xaml_path: &str) -> Result<String, Error> {
    let root = norm(&project.root()?);
    let root_prefix = format!("{}/", root.trim_end_matches('/'));
    let path = norm(xaml_path);
    let relative = path.get(..root_prefix.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(&root_prefix))
        .and_then(|_| path.get(root_prefix.len()..))
        .filter(|relative| !relative.is_empty() && !relative.split('/').any(|part| matches!(part, "" | "." | "..")))
        .ok_or_else(|| Error::Failed(format!("{xaml_path} is not inside the open workspace {root}. Open the folder containing the Avalonia project and this file.")))?;

    let mut dir = parent_dir(relative);
    loop {
        let absolute_dir = if dir.is_empty() {
            root.trim_end_matches('/').to_string()
        } else {
            join(&root, dir)
        };
        let dir_name = base_name(&absolute_dir);
        if !dir_name.is_empty() && !dir_name.ends_with(':') {
            let candidate = join(&absolute_dir, &format!("{dir_name}.csproj"));
            if project.stat(&candidate).is_ok_and(|stat| stat.kind == FileKind::File) {
                return Ok(candidate);
            }
        }

        let glob_dir = dir.replace('[', "[[]").replace('?', "[?]").replace('*', "[*]")
            .replace('{', "[{]").replace('}', "[}]");
        let glob = if dir.is_empty() { "*.csproj".into() } else { format!("{glob_dir}/*.csproj") };
        let mut matches = project.find_files(&glob, 64)?.into_iter()
            .filter(|candidate| same_path(parent_dir(candidate), &absolute_dir));
        if let Some(first) = matches.next() {
            if let Some(second) = matches.next() {
                return Err(Error::Failed(format!("Multiple .csproj files can own {xaml_path}: {} and {}. The preview cannot select one safely.", base_name(&first), base_name(&second))));
            }
            return Ok(first);
        }
        if dir.is_empty() { break; }
        dir = parent_dir(dir);
    }
    Err(Error::Failed(format!("No .csproj was found from {xaml_path} up to workspace {root}. Open the folder containing the Avalonia .csproj, and check that it is visible to the workspace.")))
}

/// Parses the JSON printed by property-only MSBuild evaluation.
fn parse_props(stdout: &str, csproj: &str) -> Result<BuildInfo, String> {
    let start = stdout.find('{').ok_or("no JSON in the MSBuild output")?;
    let end = stdout.rfind('}').ok_or("no JSON in the MSBuild output")?;
    let value: Value = serde_json::from_str(&stdout[start..=end]).map_err(|e| e.to_string())?;
    let props = value
        .get("Properties")
        .ok_or("the MSBuild output has no Properties object")?;
    let get = |key: &str| {
        props
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let target_path = get("TargetPath").ok_or_else(|| format!("TargetPath is empty for {csproj}"))?;
    let host_app = get("AvaloniaPreviewerNetCoreToolPath").unwrap_or_default();
    Ok(BuildInfo {
        target_path,
        host_app,
        executable: get("OutputType").is_some_and(|kind| matches!(kind.as_str(), "Exe" | "WinExe")),
    })
}

fn build_info(project: &Project, csproj: &str) -> Result<BuildInfo, Error> {
    let out = host::run_command(
        &Command::new("dotnet").args([
            "msbuild",
            csproj,
            "-nologo",
            "-p:Configuration=Debug",
            "-getProperty:TargetPath,AvaloniaPreviewerNetCoreToolPath,OutputType",
        ]),
        Some(project),
        None,
    )?;
    parse_props(&out.stdout, csproj).map_err(|e| {
        Error::Failed(format!(
            "{e}\n{}",
            tail(&format!("{}{}", out.stdout, out.stderr), 3000)
        ))
    })
}

fn reference_includes(project_xml: &str) -> impl Iterator<Item = &str> {
    project_xml.split("<ProjectReference").skip(1).filter_map(|node| {
        let tag = node.split_once('>')?.0;
        let include = tag.split_once("Include")?.1.trim_start().strip_prefix('=')?.trim_start();
        let quote = include.chars().next().filter(|quote| matches!(quote, '\'' | '"'))?;
        Some(include[1..].split_once(quote)?.0)
    })
}

fn normalized_reference(project_file: &str, reference: &str) -> String {
    let reference = norm(reference);
    let path = if reference.starts_with('/') || reference.as_bytes().get(1) == Some(&b':') {
        reference
    } else {
        join(parent_dir(project_file), &reference)
    };
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => { parts.pop(); }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

fn preview_startup_project(project: &Project, library: &str) -> Result<String, Error> {
    let mut candidates: Vec<String> = project.find_files("**/*.csproj", 500)?.into_iter().filter(|path| {
        !same_path(path, library) && project.read_file(path).is_ok_and(|xml| {
            xml_tag_text(&xml, "OutputType").is_some_and(|kind| matches!(kind.as_str(), "Exe" | "WinExe"))
                && reference_includes(&xml).any(|reference| same_path(&normalized_reference(path, reference), library))
        })
    }).collect();
    if candidates.len() == 1 {
        return Ok(candidates.pop().unwrap());
    }
    Err(Error::Failed(if candidates.is_empty() {
        format!("{} is a class library. Open a workspace containing an Avalonia desktop executable that directly references it, then click Retry.", base_name(library))
    } else {
        format!("Multiple executable projects reference {}: {}. Open a workspace containing just the intended Avalonia startup project and its library, then click Retry.", base_name(library), candidates.join(", "))
    }))
}

fn send_update(session: &mut Session, text: &str, rel: &str, skip_design_context: Option<&str>) -> Result<(), Error> {
    let message = json!({ "op": "update", "xaml": text, "xamlRel": rel,
        "skipDesignContext": skip_design_context });
    session.child.write(&format!("{message}\n"))?;
    session.waiting_since = Some(Instant::now());
    Ok(())
}

fn is_unresolved_compiled_binding(message: &str) -> bool {
    message.contains("Unable to resolve property or method of name") && message.contains(" on type ")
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
        let chinese = chinese_ui();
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

    /// Stops every previewer process and build cache while the preview setting is off.
    fn enter_preview_disabled(&mut self) {
        if !self.sessions.is_empty() {
            self.sessions.clear();
        }
        if !self.preview_disabled {
            self.preview_disabled = true;
            self.builds.clear();
            self.preview_targets.clear();
            self.preview_projects.clear();
            for window in self.windows.values_mut() {
                window.frames.clear();
            }
        }
    }

    fn start_session(
        &mut self,
        project: &Project,
        key: &str,
        xaml_path: &str,
        csproj: &str,
        target: &PreviewTarget,
        outputs: [FileStat; 4],
    ) -> Result<(), Error> {
        let dir = bridge_dir()?;
        ensure_bridge(&dir)?;

        self.session_counter += 1;
        self.touch_counter += 1;
        let session_dir = join(
            &host::fs::plugin_dir()?,
            &format!("session-{}", self.session_counter),
        );
        let project_dir = parent_dir(csproj).to_string();
        let rel = rel_in_project(&project_dir, xaml_path);
        let bridge = join(&dir, "AvaloniaPreviewBridge.dll");
        let cmd = Command::new("dotnet").args([
            bridge.as_str(),
            "--host-app",
            target.startup.host_app.as_str(),
            "--app",
            target.startup.target_path.as_str(),
            "--xaml-assembly",
            target.xaml_assembly.as_str(),
            "--xaml",
            xaml_path,
            "--project-dir",
            project_dir.as_str(),
            "--xaml-rel",
            rel.as_str(),
            "--session-dir",
            session_dir.as_str(),
        ]);
        let child = host::start(&cmd, Some(project))?;
        let session = Session {
            xaml_path: xaml_path.to_string(),
            csproj: csproj.to_string(),
            project_dir,
            session_dir,
            child,
            buf: String::new(),
            stderr_tail: String::new(),
            version: None,
            pending_edit: None,
            blocked_edit: None,
            waiting_since: None,
            outputs,
            output_check: Instant::now(),
            output_change: None,
            design_context_skipped: false,
            design_safe: false,
            design_fallbacks: HashMap::new(),
            last_poll: Instant::now(),
            last_used: self.touch_counter,
        };
        // Drop previewers of project windows that have been closed, then keep at
        // most four recently used project sessions alive.
        if let Ok(projects) = host::projects() {
            let open: HashSet<String> = projects
                .iter()
                .filter_map(|project| project.root().ok())
                .map(|root| norm(&root).to_ascii_lowercase())
                .collect();
            self.sessions
                .retain(|session_key, _| open.contains(session_key));
        }
        while self.sessions.len() >= 4 {
            let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.sessions.remove(&oldest);
        }
        self.sessions.insert(key.to_string(), session);
        Ok(())
    }

    fn preview_project(&mut self, project: &Project, path: &str) -> Result<String, Error> {
        let path_key = preview_path_key(path);
        if let Some(csproj) = self.preview_projects.get(&path_key) {
            return Ok(csproj.clone());
        }
        let csproj = find_csproj(project, path)?;
        self.preview_projects.insert(path_key, csproj.clone());
        Ok(csproj)
    }

    fn preview_target(&mut self, project: &Project, csproj: &str) -> Result<PreviewTarget, Error> {
        if let Some(target) = self.preview_targets.get(csproj) {
            return Ok(target.clone());
        }
        let info = self.preview_build(project, csproj)?;
        let startup_project = if info.executable { csproj.to_string() } else { preview_startup_project(project, csproj)? };
        let startup = self.preview_build(project, &startup_project)?;
        let target = PreviewTarget {
            xaml_assembly: join(parent_dir(&startup.target_path), base_name(&info.target_path)),
            startup,
            startup_project,
        };
        self.preview_targets.insert(csproj.to_string(), target.clone());
        Ok(target)
    }

    fn preview_build(&mut self, project: &Project, csproj: &str) -> Result<BuildInfo, Error> {
        if let Some(info) = self.builds.get(csproj) {
            return Ok(info.clone());
        }
        let info = build_info(project, csproj)?;
        self.builds.insert(csproj.to_string(), info.clone());
        Ok(info)
    }

    fn on_active_editor(&mut self, project: &Project, path: &str) {
        self.windows.entry(project_key(project)).or_default().active_xaml = Some(path.to_string());
        self.arm_decompile_timer();
    }

    fn on_non_axaml_editor(&mut self, project: &Project) {
        let key = project_key(project);
        self.windows.entry(key).or_default().active_xaml = None;
        self.arm_preview_idle_timer();
    }

    /// Records the newest version seen for a document. A version change after
    /// the file was already known means the user edited it, which marks editor
    /// activity so preview work yields until the typing pause.
    fn observe_document_version(&mut self, path: &str, version: u64) {
        if let Some((previous, _)) = self.recent_documents.get(path).copied() {
            if previous == version {
                return;
            }
        }
        let changed = self.recent_documents.contains_key(path);
        let now = Instant::now();
        self.recent_documents.insert(path.to_string(), (version, now));
        if changed {
            self.last_editor_activity = Some(now);
        }
    }

    /// True while the editor was recently modified through the provider path.
    /// Preview polling is skipped during this window, so completion and
    /// diagnostics always run first.
    fn editor_is_editing(&self, quiet_ms: u64) -> bool {
        self.last_editor_activity
            .is_some_and(|at| at.elapsed() < Duration::from_millis(quiet_ms))
    }

    fn arm_preview_idle_timer(&mut self) {
        if !self.preview_idle_timer_active && !self.sessions.is_empty() {
            self.preview_idle_timer_active = host::schedule(PREVIEW_IDLE_TIMER, 1000).is_ok();
        }
    }

    fn reap_idle_previewers(&mut self) {
        self.preview_idle_timer_active = false;
        let idle_timeout = setting_integer(PREVIEW_IDLE_TIMEOUT_SETTING, 5, 1, 120);
        self.sessions.retain(|_, session| session.last_poll.elapsed() < Duration::from_secs(idle_timeout));
        self.arm_preview_idle_timer();
    }

    /// Reads any open project document (including unsaved edits) for `path`.
    fn read_document(project: &Project, path: &str) -> Result<(u64, String), Error> {
        let root = project.root()?;
        let rel = rel_in_project(&root, path);
        let rel = rel.trim_start_matches('/');
        let doc = project.document(rel)?;
        Ok((doc.version, doc.text))
    }

    fn preview_failure(&self, key: &str, path: &str) -> Option<&Value> {
        self.windows.get(key)?.preview_failures.get(&preview_path_key(path))
    }

    fn fail_preview(&mut self, key: &str, path: &str, error: Value) {
        self.windows.entry(key.to_string()).or_default().preview_failures.insert(preview_path_key(path), error);
    }

    fn reset_preview(&mut self, key: &str, path: &str) {
        let path_key = preview_path_key(path);
        let window = self.windows.entry(key.to_string()).or_default();
        let failure = window.preview_failures.remove(&path_key);
        let failed_xaml = failure.as_ref().is_some_and(|error| error["stage"] == "xaml");
        if failure.as_ref().is_some_and(|error| error["stage"] == "start") {
            if let Some(csproj) = self.preview_projects.remove(&path_key) {
                self.builds.remove(&csproj);
                if let Some(target) = self.preview_targets.remove(&csproj) {
                    self.builds.remove(&target.startup_project);
                }
            }
        }
        if self.sessions.get(key).is_some_and(|session| same_path(&session.xaml_path, path) || failed_xaml) {
            self.stop_session(key);
        }
    }

    fn prepare_preview(&mut self, key: &str, project: &Project, path: &str, page: &PreviewPage) -> Result<bool, Error> {
        let csproj = self.preview_project(project, path)?;
        let mut target = self.preview_target(project, &csproj)?;
        if self.sessions.get(key).is_some_and(|session| !same_path(&session.csproj, &csproj)) {
            self.stop_session(key);
        }
        if let Some(session) = self.sessions.get_mut(key) {
            let output_check_ms = setting_integer(PREVIEW_OUTPUT_CHECK_INTERVAL_SETTING, 700, 100, 5000);
            if session.output_check.elapsed() >= Duration::from_millis(output_check_ms) {
                session.output_check = Instant::now();
                let change = target.outputs(project).filter(|output| *output != session.outputs);
                if change.is_some() && change == session.output_change {
                    self.stop_session(key);
                } else {
                    session.output_change = change;
                }
            }
        }
        if self.sessions.contains_key(key) {
            return Ok(true);
        }
        let Some(outputs) = target.outputs(project) else {
            page.post(json!({ "op": "waiting-build", "project": base_name(&target.startup_project) }));
            return Ok(false);
        };
        if target.startup.host_app.is_empty() {
            self.preview_targets.remove(&csproj);
            self.builds.remove(&target.startup_project);
            target = self.preview_target(project, &csproj)?;
            if target.startup.host_app.is_empty() {
                return Err(Error::Failed(format!("{} does not provide the Avalonia designer host. Check the Avalonia package reference and restore the startup project.", base_name(&target.startup_project))));
            }
        }
        page.post(json!({ "op": "status", "text": "Starting preview from compiled output…", "zh": "正在使用构建产物启动预览…" }));
        self.start_session(project, key, path, &csproj, &target, outputs)?;
        Ok(true)
    }

    fn poll_preview(&mut self, ctx: &Invocation, key: &str, project: &Project, path: &str, page: &PreviewPage) {
        if self.preview_failure(key, path).is_some() { return; }
        match self.prepare_preview(key, project, path, page) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                self.fail_preview(key, path, json!({ "op": "failed", "stage": "start", "message": error.to_string() }));
                return;
            }
        }
        let (version, text) = match ctx.editor().filter(|editor| same_path(&editor.path(), path))
            .map(|editor| editor.document().map(|doc| (doc.version, doc.text)))
            .unwrap_or_else(|| Self::read_document(project, path)) {
            Ok(doc) => doc,
            Err(error) => {
                self.fail_preview(key, path, json!({ "op": "failed", "stage": "start", "message": error.to_string() }));
                return;
            }
        };
        self.observe_document_version(path, version);
        let observed_at = self.recent_documents.get(path).map(|(_, at)| *at);
        let quiet_ms = preview_quiet_ms();
        let rendered_path = self.sessions[key].xaml_path.clone();
        let page_switch = !same_path(&rendered_path, path);
        let path_key = preview_path_key(path);
        let rendered_key = preview_path_key(&rendered_path);
        let stamp = {
            self.touch_counter += 1;
            self.touch_counter
        };
        let mut died: Option<String> = None;
        let mut render_error = None;
        if let Some(session) = self.sessions.get_mut(key) {
            session.last_used = stamp;

            // Drain what the bridge printed since the last poll.
            let mut events: Vec<Value> = Vec::new();
            for _ in 0..2 {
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
                                    events.push(serde_json::from_str(&line).unwrap_or_else(
                                        |_| json!({ "type": "log", "message": line }),
                                    ));
                                }
                            }
                            if session.buf.len() > 2_000_000 {
                                session.buf.clear();
                            }
                        }
                        if let Some(code) = chunk.status {
                            died = Some(previewer_exited_message(
                                i64::from(code),
                                &session.stderr_tail,
                            ));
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

            let mut latest_frame: Option<(u32, u32, u32)> = None;
            for ev in events {
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "frame" if !page_switch => {
                        let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let width = ev.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let height = ev.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                        latest_frame = Some((seq, width, height));
                    }
                    "viewport" => {}
                    "error" => {
                        let exception = ev.get("exception");
                        let line = exception
                            .and_then(|e| e.get("line"))
                            .and_then(Value::as_u64);
                        let position = exception
                            .and_then(|e| e.get("position"))
                            .and_then(Value::as_u64);
                        session.waiting_since = None;
                        let message = ev.get("message").and_then(Value::as_str).unwrap_or("XAML error");
                        render_error = Some(json!({
                            "op": "failed",
                            "stage": "xaml",
                            "message": message,
                            "checkCompiledBinding": is_unresolved_compiled_binding(message),
                            "line": line,
                            "position": position,
                        }));
                    }
                    "ok" => {
                        let design_context_type = ev["designContextType"].as_str();
                        session.design_context_skipped = design_context_type.is_some();
                        session.design_safe = ev["designSafe"].as_bool().unwrap_or(false);
                        if let Some(type_name) = design_context_type {
                            session.design_fallbacks.insert(rendered_key.clone(), type_name.to_string());
                        } else {
                            session.design_fallbacks.remove(&rendered_key);
                        }
                        session.waiting_since = None;
                    }
                    "ready" => page.post(json!({ "op": "status", "text": "Previewer ready", "zh": "预览已就绪" })),
                    "fatal" => {
                        let message = ev
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("Previewer failed to start")
                            .to_string();
                        died = Some(message);
                    }
                    "host-exited" => {
                        if died.is_none() {
                            let code = ev.get("code").and_then(Value::as_i64).unwrap_or(-1);
                            let detail = ev.get("detail").and_then(Value::as_str).unwrap_or("");
                            let mut message =
                                format!("The Avalonia previewer host exited (code {code}).");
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

            let render_timeout_seconds = setting_integer(PREVIEW_RENDER_TIMEOUT_SETTING, 30, 5, 180);
            if died.is_none() && session.waiting_since.is_some_and(|started| started.elapsed() >= Duration::from_secs(render_timeout_seconds)) {
                let detail = session.stderr_tail.trim();
                let mut message = format!("The Avalonia previewer did not report a render result within {render_timeout_seconds} seconds.");
                if !detail.is_empty() {
                    message.push('\n');
                    message.push_str(&tail(detail, 1200));
                }
                died = Some(message);
            }
            if let Some((seq, width, height)) = latest_frame.filter(|_| died.is_none() && render_error.is_none()) {
                let frame_path = join(&session.session_dir, "frame.png");
                if let Ok(bytes) = host::fs::read_bytes(&frame_path) {
                    session.waiting_since = None;
                    let data = format!("data:image/png;base64,{}", STANDARD.encode(&bytes));
                    let frame = Frame {
                        seq,
                        width,
                        height,
                        data,
                    };
                    page.post(json!({
                        "op": "frame",
                        "designContextSkipped": session.design_context_skipped,
                        "designSafe": session.design_safe,
                        "seq": frame.seq,
                        "width": frame.width,
                        "height": frame.height,
                        "data": frame.data,
                    }));
                    self.windows.entry(key.to_string()).or_default().remember_frame(path, frame, session.design_context_skipped, session.design_safe);
                }
            }

            let blocked = session
                .blocked_edit
                .as_ref()
                .is_some_and(|(blocked_path, blocked_version)| *blocked_path == path_key && *blocked_version == version);
            let should_update = if blocked {
                false
            } else if page_switch || session.version.is_none() {
                true
            } else if session.version == Some(version) {
                false
            } else if let Some((_, since)) = session.pending_edit.filter(|(pending, _)| *pending == version) {
                since.elapsed() >= Duration::from_millis(quiet_ms)
            } else {
                // Start the quiet window at the last observed edit rather than
                // at this poll, so a pause that already lasted long enough
                // renders on the first check after the pause.
                let since = observed_at.unwrap_or_else(Instant::now);
                session.pending_edit = Some((version, since));
                since.elapsed() >= Duration::from_millis(quiet_ms)
            };
            if should_update && session.waiting_since.is_none() && died.is_none() && (page_switch || render_error.is_none()) {
                // Preview has the lowest priority: while the embedded AXAML
                // checks report errors (for example half-typed tags, attribute
                // names or values), keep the last good preview instead of
                // rendering the broken intermediate state.
                if preview_xaml_has_errors(&text) {
                    session.blocked_edit = Some((path_key.clone(), version));
                    session.pending_edit = None;
                    page.post(json!({
                        "op": "status",
                        "text": "Fix XAML errors to refresh the preview",
                        "zh": "修复 XAML 错误后刷新预览",
                    }));
                } else {
                    let rel = rel_in_project(&session.project_dir, path);
                    let skip_design_context = session.design_fallbacks.get(&path_key).cloned();
                    match send_update(session, &text, &rel, skip_design_context.as_deref()) {
                        Ok(()) => {
                            session.design_context_skipped = false;
                            session.design_safe = false;
                            session.xaml_path = path.to_string();
                            session.version = Some(version);
                            session.pending_edit = None;
                            session.blocked_edit = None;
                        }
                        Err(error) => died = Some(format!("Cannot send XAML to the previewer: {error}")),
                    }
                }
            }
        }

        if let Some(message) = died {
            self.sessions.remove(key);
            self.fail_preview(key, &rendered_path, json!({ "op": "failed", "stage": "host", "message": message }));
        } else if let Some(error) = render_error {
            self.fail_preview(key, &rendered_path, error);
        }
    }

    fn send_preview_snapshot(&self, key: &str, path: &str, page: &PreviewPage, include_frame: bool) {
        if let Some(error) = self.preview_failure(key, path) {
            page.post(error.clone());
            return;
        }
        if !include_frame { return; }
        let path_key = preview_path_key(path);
        if let Some((_, cached)) = self.windows.get(key).and_then(|window| window.frames.iter().find(|(path, _)| path == &path_key)) {
            let frame = &cached.frame;
            page.post(json!({ "op": "frame", "seq": frame.seq, "width": frame.width,
                "height": frame.height, "data": frame.data, "cached": true,
                "designContextSkipped": cached.design_context_skipped, "designSafe": cached.design_safe }));
        }
    }

    fn handle_preview_message(&mut self, text: &str, ctx: &Invocation) {
        let Ok(message) = serde_json::from_str::<Value>(text) else { return };
        let Some(client) = message["client"].as_str().filter(|id| !id.is_empty() && id.len() <= 64) else { return };
        let (Some(project), Some(editor)) = (ctx.project(), ctx.editor()) else { return };
        let path = editor.path();
        if !is_axaml(&path) { return; }
        let page = PreviewPage(client);
        let op = message["op"].as_str().unwrap_or_default();
        if op == "open-settings" {
            let _ = host::open_settings(None);
            return;
        }
        if op == "hello" || message["snapshot"].as_bool() == Some(true) {
            page.post(json!({ "op": "locale", "chinese": chinese_ui() }));
        }
        if !preview_enabled() {
            self.enter_preview_disabled();
            page.post(json!({ "op": "disabled" }));
            page.post(json!({
                "op": "pong",
                "backgroundPollIntervalMs": setting_integer(PREVIEW_BACKGROUND_POLL_INTERVAL_SETTING, 750, 250, 5000),
            }));
            return;
        }
        self.preview_disabled = false;
        let key = project_key(&project);
        let snapshot = op == "hello" || message["snapshot"].as_bool() == Some(true);
        if snapshot {
            page.post(json!({ "op": "file", "name": base_name(&path), "path": path }));
            if self.preview_failure(&key, &path).is_none() {
                self.send_preview_snapshot(&key, &path, &page, true);
            }
        }
        match op {
            "hello" | "poll" | "restart" => {
                if op == "restart" { self.reset_preview(&key, &path); }
                let quiet_ms = preview_quiet_ms();
                let editing = self.editor_is_editing(quiet_ms);
                // Preview has the lowest priority: while the user is editing
                // (completion/diagnostics observe document changes), skip all
                // previewer work and drain it again after the typing pause.
                if op == "restart" || !editing {
                    self.poll_preview(ctx, &key, &project, &path, &page);
                }
                self.send_preview_snapshot(&key, &path, &page, false);
                if let Some(session) = self.sessions.get_mut(&key) {
                    // Keep the previewer alive through long typing sessions; it
                    // resumes rendering after the pause.
                    session.last_poll = Instant::now();
                }
                self.arm_preview_idle_timer();
                // poll_preview may have observed a fresh edit while starting the
                // quiet window, so recompute the state for this reply.
                let editing = self.editor_is_editing(quiet_ms);
                let waiting = self.sessions.get(&key).is_some_and(|session| {
                    session.waiting_since.is_some() || session.pending_edit.is_some()
                });
                let rendering = waiting && !editing;
                let poll_ms = setting_integer(PREVIEW_POLL_INTERVAL_SETTING, 70, 50, 1000);
                let poll_interval_ms = if editing { preview_editing_poll_ms(poll_ms) } else { poll_ms };
                page.post(json!({
                    "op": "pong",
                    "rendering": rendering,
                    "pollIntervalMs": poll_interval_ms,
                    "backgroundPollIntervalMs": setting_integer(PREVIEW_BACKGROUND_POLL_INTERVAL_SETTING, 750, 250, 5000),
                }));
            }
            "input" => {
                let failed = self.preview_failure(&key, &path).is_some();
                if let Some(session) = self.sessions.get_mut(&key).filter(|session| !failed && same_path(&session.xaml_path, &path)) {
                    if let Ok(input) = forward_input_message(&message) {
                        let _ = session.child.write(&format!("{input}\n"));
                    }
                }
            }
            _ => {}
        }
    }

    /// Keeps the project-wide cache in sync with the C# text we are already
    /// looking at. Providers and diagnostics both receive unsaved text.
    fn update_mvvm_cache(&mut self, doc: &EditorDocument) -> MvvmSymbols {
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
    fn ensure_mvvm_cache(&mut self, doc: &EditorDocument) -> Option<Project> {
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
    fn kick_mvvm_index(&mut self, project: &Project) {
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
    fn on_mvvm_index_timer(&mut self, ctx: &Invocation) {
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

    fn cached_mvvm_members(&self) -> impl Iterator<Item = &MvvmMember> {
        self.mvvm.files.values().flat_map(|symbols| {
            symbols.commands.iter()
                .chain(&symbols.properties)
                .chain(symbols.declarations.iter().filter(|member| !member.detail.starts_with("Method ")))
        })
    }

    fn csharp_completion(&mut self, doc: &EditorDocument, at: Position) -> Vec<CompletionItem> {
        let Some(offset) = text::offset(&doc.text, at) else {
            return Vec::new();
        };
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        let inside_attribute = line_prefix
            .rfind('[')
            .is_some_and(|i| !line_prefix[i + 1..].contains(']'));
        let after_nameof = line_prefix
            .rfind("nameof(")
            .is_some_and(|i| !line_prefix[i..].contains(')'));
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
                let insert_text = if wrap {
                    format!("[{insert}]")
                } else {
                    insert.to_string()
                };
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
        let Some(offset) = text::offset(&doc.text, at) else {
            return Vec::new();
        };
        if let Some(items) = xaml_values::complete(&doc.text, offset) {
            return items;
        }
        let attribute_items = xaml_values::complete_attributes(&doc.text, offset);
        if !attribute_items.is_empty() {
            return attribute_items;
        }
        let (start, prefix) = word_prefix(&doc.text, offset);
        let replace = range_for(&doc.text, start, offset);
        let line_start = doc.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_prefix = &doc.text[line_start..offset];
        let lower_prefix = prefix.to_ascii_lowercase();
        let line_lower = line_prefix.to_ascii_lowercase();
        let binding_start = [
            "{binding",
            "{compiledbinding",
            "{reflectionbinding",
            "{x:bind",
        ]
        .iter()
        .filter_map(|marker| line_lower.rfind(marker))
        .max();
        let in_binding = binding_start.is_some_and(|i| !line_prefix[i..].contains('}'));
        let command_attribute = line_lower.contains("command=") || lower_prefix.starts_with("command");
        let button_snippet = doc.text[..start].ends_with('<')
            && "button".starts_with(&lower_prefix);
        if !in_binding && !command_attribute && !button_snippet {
            return Vec::new();
        }
        if in_binding || command_attribute {
            self.ensure_mvvm_cache(doc);
        }
        let mut members = self.cached_mvvm_members();
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if in_binding {
            for member in members.filter(|member| {
                member.name.to_ascii_lowercase().starts_with(&lower_prefix)
            }).take(100) {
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
            if command_attribute {
                for member in self.cached_mvvm_members().filter(|member| member.is_command).take(100) {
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
            if button_snippet {
                let default_command = members
                    .find(|m| m.is_command)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "SaveCommand".to_string());
                let insert =
                    format!("<Button Content=\"$2\" Command=\"{{Binding {default_command}}}\" />");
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
        let chinese = chinese_ui();
        let mut out = axaml_diagnostics::check(&doc.text, chinese);
        if out.iter().any(|item| item.severity == Severity::Error) {
            return out;
        }
        if !doc.text.contains("Command=") {
            return out;
        }
        let members = self.cached_mvvm_members();
        let known: HashSet<&str> = members.map(|member| member.name.as_str()).collect();
        if known.is_empty() {
            return Vec::new();
        }
        let mut running = 0usize;
        for line_with_end in doc.text.split_inclusive('\n') {
            let line = line_with_end.trim_end_matches(['\n', '\r']);
            let line_start = running;
            running += line_with_end.len();
            let Some(cmd) = line.find("Command=") else {
                continue;
            };
            let rest = &line[cmd + "Command=".len()..];
            let Some(bind) = rest.find("{Binding") else {
                continue;
            };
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
            let expr_start =
                line_start + cmd + "Command=".len() + bind + "{Binding".len() + leading;
            let range = range_for(&doc.text, expr_start, expr_start + expr.len());
            if let Some(base) = expr.strip_suffix("Command") {
                if base.is_empty() || known.contains(expr) {
                    continue;
                }
                if known.contains(format!("{base}Command").as_str()) {
                    out.push(
                        Diagnostic::new(
                            range,
                            Severity::Warning,
                            if chinese { format!("未找到命令 `{expr}`，请绑定到 `{base}Command`。") } else { format!("No command named `{expr}` was found; bind to `{base}Command` instead.") },
                        )
                        .code("AVXAML001"),
                    );
                }
            } else if known.contains(format!("{expr}Command").as_str()) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        if chinese { format!("未找到命令 `{expr}`，Toolkit 生成的名称是 `{expr}Command`。") } else { format!("No command named `{expr}` was found; the Toolkit generates `{expr}Command`.") },
                    )
                    .code("AVXAML001"),
                );
            } else if !known.contains(expr) {
                out.push(
                    Diagnostic::new(
                        range,
                        Severity::Warning,
                        if chinese { format!("项目的 ViewModel 中未找到声明或生成的命令 `{expr}`。") } else { format!("No generated or declared command named `{expr}` was found in the project's ViewModels.") },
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
        let default_name = if kind == "Window" {
            "Window1"
        } else {
            "UserControl1"
        };
        let Some(input) = host::input(&format!("Avalonia: new {kind} name"), Some(default_name))?
        else {
            return Ok(None);
        };
        let mut name = input.trim();
        if let Some(stem) = name
            .strip_suffix(".axaml.cs")
            .or_else(|| name.strip_suffix(".axaml"))
        {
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
                PickItem::new("avalonia.app", "Avalonia App")
                    .description("Minimal code-behind application"),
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
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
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

        let list = host::run_command(
            &Command::new("dotnet").args(["new", "list", "avalonia"]),
            Some(&project),
            None,
        );
        let installed = list
            .map(|o| o.stdout.to_ascii_lowercase().contains("avalonia.app"))
            .unwrap_or(false);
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
        let mut command = Command::new("dotnet").args([
            "new",
            &template,
            "-o",
            &name,
            "-n",
            &name,
            "--no-restore",
        ]);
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
            &format!(
                "{new_dir}\nOpen the new window and edit any .axaml file: the Avalonia Preview opens beside it."
            ),
        );
        let _ = host::open_project(&new_dir, true);
        Ok(None)
    }

    /// Go to Definition for `.axaml`: bindings to ViewModel members (including
    /// generator-produced ones), event handlers and types in code-behind,
    /// `StaticResource`/element-name references in the same document, and
    /// documented Avalonia types/members decompiled from the project's built
    /// assemblies (queued before the slower local lookups, see
    /// `decompiled_xaml_target`).
    fn axaml_definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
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

    fn decompiled_definition(&mut self, doc: &EditorDocument, at: Position) -> Option<Location> {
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
    fn arm_decompile_timer(&mut self) -> String {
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
    fn kick_decompile_queue(&mut self) {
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

    fn on_decompile_timer(&mut self, ctx: &Invocation) {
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

fn csharp_diagnostics(doc: &EditorDocument) -> Vec<Diagnostic> {
    let symbols = scan_mvvm(&doc.text);
    let mut out = Vec::new();

    if symbols.observable_attribute
        && !symbols.uses_component_model
        && !doc
            .text
            .contains("CommunityToolkit.Mvvm.ComponentModel.ObservableProperty")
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
        && !doc
            .text
            .contains("CommunityToolkit.Mvvm.Input.RelayCommand")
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
    for member in symbols
        .properties
        .iter()
        .chain(symbols.commands.iter())
        .chain(symbols.hooks.iter())
    {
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
                    format!(
                        "`{can_execute}` is used as CanExecute but is not declared in this file."
                    ),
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
    fn completion(
        &mut self,
        doc: &EditorDocument,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        self.observe_document_version(&doc.path, doc.version);
        match doc.language.as_str() {
            "csharp" | "cs" => self.csharp_completion(doc, at),
            "axaml" | "xaml" => self.axaml_completion(doc, at),
            _ => Vec::new(),
        }
    }

    fn completion_list(
        &mut self,
        doc: &EditorDocument,
        at: Position,
        trigger: Option<&str>,
    ) -> CompletionList {
        let items = self.completion(doc, at, trigger);
        // Attribute names and enum/boolean values are provided completely by
        // this plugin. Saying so lets the host skip the slower language-server
        // round-trip for the following keystrokes in the same word.
        let dynamic = matches!(doc.language.as_str(), "axaml" | "xaml")
            && !items.is_empty()
            && text::offset(&doc.text, at).is_some_and(|offset| {
                xaml_values::complete(&doc.text, offset).is_some()
                    || xaml_values::is_attribute_name(&doc.text, offset)
            });
        CompletionList { items, incomplete: dynamic }
    }

    fn code_actions(&mut self, doc: &EditorDocument, selection: Range) -> Vec<openidea_plugin::providers::CodeAction> {
        self.observe_document_version(&doc.path, doc.version);
        if !matches!(doc.language.as_str(), "axaml" | "xaml") {
            return Vec::new();
        }
        xaml_events::action(doc, selection).into_iter().collect()
    }

    fn resolve_code_action(
        &mut self, doc: &EditorDocument, action: openidea_plugin::providers::CodeAction,
    ) -> Result<openidea_plugin::providers::CodeAction, Error> {
        self.observe_document_version(&doc.path, doc.version);
        xaml_events::resolve(doc, action)
    }

    fn definition(&mut self, doc: &EditorDocument, at: Position) -> Vec<Location> {
        self.observe_document_version(&doc.path, doc.version);
        match doc.language.as_str() {
            "axaml" | "xaml" => self.axaml_definition(doc, at),
            "csharp" | "cs" => self.decompiled_definition(doc, at).into_iter().collect(),
            _ => Vec::new(),
        }
    }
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
        match id {
            "preview" | "restart-preview" => {
                if !preview_enabled() {
                    self.enter_preview_disabled();
                    host::notify(NotificationLevel::Info, "Avalonia", preview_disabled_notice());
                    let _ = host::open_settings(None);
                } else if let (Some(project), Some(path)) = (ctx.project(), focused_axaml(ctx)) {
                    if id == "restart-preview" {
                        self.reset_preview(&project_key(&project), &path);
                    } else {
                        host::notify(NotificationLevel::Info, "Avalonia", "Choose Editor and Preview or Preview Only in the AXAML editor header.");
                    }
                } else {
                    host::notify(NotificationLevel::Info, "Avalonia", "Open an .axaml file to preview it.");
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

/// Builds the bridge stdin message for an input event. Only known fields are
/// copied, so the web page cannot inject other bridge operations.
fn forward_input_message(message: &Value) -> Result<String, Error> {
    let Some(kind) = message.get("kind").and_then(Value::as_str) else {
        return Err(Error::Failed("input event without kind".into()));
    };
    let allowed = [
        "x",
        "y",
        "dx",
        "dy",
        "button",
        "key",
        "physicalKey",
        "keySymbol",
        "text",
        "modifiers",
    ];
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

register_plugin!(Main, views, providers, diagnostics, completion_list);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_xaml_paths_use_forward_slashes() {
        assert_eq!(
            rel_in_project(r"D:\src\App", r"D:\src\App\Views\MainWindow.axaml"),
            "/Views/MainWindow.axaml"
        );
        assert_eq!(
            rel_in_project("/home/me/App", "/home/me/App/Views/Main.axaml"),
            "/Views/Main.axaml"
        );
        assert_eq!(rel_in_project("/src/A", "/中文/Main.axaml"), "/Main.axaml");
    }

    #[test]
    fn numeric_settings_use_defaults_and_clamp_to_supported_ranges() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        assert_eq!(
            setting_integer("preview.xamlDebounceMs", 800, 100, 3000),
            800
        );
        host.set_setting("preview.xamlDebounceMs", "25");
        assert_eq!(
            setting_integer("preview.xamlDebounceMs", 800, 100, 3000),
            100
        );
        host.set_setting("preview.xamlDebounceMs", "250");
        assert_eq!(
            setting_integer("preview.xamlDebounceMs", 800, 100, 3000),
            250
        );
        host.set_setting("preview.xamlDebounceMs", "5000");
        assert_eq!(
            setting_integer("preview.xamlDebounceMs", 800, 100, 3000),
            3000
        );
    }

    #[test]
    fn preview_yields_to_editor_typing_until_a_pause() {
        use openidea_plugin::{ProcessOutput, mock::MockHost};
        let host = MockHost::install()
            .with_capabilities(&["project.read", "editor.read", "process:dotnet"]);
        host.set_project_root(Some("/project"));
        host.add_file("/project/App.csproj", "<Project/>");
        let path = "/project/Views/Example.axaml";
        host.open_editor(path, "axaml", "<Window/>", &[]);
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild");
            Ok(ProcessOutput {
                status: Some(0),
                stdout: json!({ "Properties": {
                    "TargetPath": "/project/bin/Debug/net10.0/App.dll",
                    "AvaloniaPreviewerNetCoreToolPath": "/packages/Avalonia.Designer.HostApp.dll",
                    "OutputType": "Exe"
                }})
                .to_string(),
                stderr: String::new(),
            })
        });
        let invocation = host.invocation();
        let mut main = Main::default();

        // Seeing a document for the first time is opening a file, not typing.
        let doc = EditorDocument {
            path: path.into(),
            language: "axaml".into(),
            version: 1,
            text: "<Window/>".into(),
        };
        main.diagnostics(&doc);
        assert!(!main.editor_is_editing(preview_quiet_ms()));

        // A new document version marks editor activity.
        let edited = EditorDocument {
            version: 2,
            text: "<Window Width=\"10\"/>".into(),
            ..doc
        };
        main.diagnostics(&edited);
        assert!(main.editor_is_editing(preview_quiet_ms()));

        // Polling while editing skips previewer work and slows the page down.
        let poll = || ViewEvent::Message(r#"{"client":"test","op":"poll"}"#.into());
        main.handle(PREVIEW_EDITOR_ID, poll(), &invocation).unwrap();
        let messages = host.view_messages();
        let pong: Value = serde_json::from_str(&messages.last().unwrap().1).unwrap();
        assert_eq!(pong["op"], "pong");
        assert!(pong["pollIntervalMs"].as_u64().unwrap() >= PREVIEW_EDITING_POLL_MS);
        assert!(!pong["rendering"].as_bool().unwrap());
        assert!(host.process_runs().is_empty(), "no preview work while typing");
        assert!(!messages
            .iter()
            .any(|(_, text)| text.contains("waiting-build") || text.contains("\"failed\"")));

        // Once the typing pause passes, preview setup runs again.
        main.last_editor_activity = Some(Instant::now() - Duration::from_secs(5));
        main.handle(PREVIEW_EDITOR_ID, poll(), &invocation).unwrap();
        assert_eq!(host.process_runs().len(), 1);
        assert!(host.view_messages().iter().any(|(_, text)| {
            serde_json::from_str::<Value>(text).is_ok_and(|m| m["op"] == "waiting-build")
        }));
    }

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
    fn resolves_nearest_csproj_in_large_windows_workspace() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        let root = "E:/workspace/示例";
        host.set_project_root(Some(root));
        host.add_file("Workspace.csproj", "<Project />");
        for number in 0..510 {
            host.add_file(&format!("A{number:03}/Other.csproj"), "<Project />");
        }
        host.add_file("Z模块/桌面/Shell.App.csproj", "<Project />");
        host.add_file("Z模块/桌面/Views/Child/Child.csproj", "<Project />");
        let project = host.invocation().project().unwrap();
        let path = r"e:/workspace/示例/Z模块/桌面/Views\ArchiveAddView.axaml";
        assert_eq!(find_csproj(&project, path).unwrap(), "E:/workspace/示例/Z模块/桌面/Shell.App.csproj");
        assert!(find_csproj(&project, "E:/workspace/示例-other/Main.axaml").is_err());
    }

    #[test]
    fn prefers_project_named_after_its_folder_and_rejects_ambiguous_siblings() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.add_file("Module/Alpha.csproj", "<Project />");
        host.add_file("Module/Beta.csproj", "<Project />");
        let project = host.invocation().project().unwrap();
        let path = "/project/Module/Views/Main.axaml";
        assert!(find_csproj(&project, path).unwrap_err().to_string().contains("Multiple .csproj"));
        host.add_file("Module/Module.csproj", "<Project />");
        assert_eq!(find_csproj(&project, path).unwrap(), "/project/Module/Module.csproj");
    }

    #[test]
    fn parses_msbuild_properties() {
        let json = r#"{
          "Properties": {
            "TargetPath": "D:\\src\\App\\bin\\Debug\\net11.0\\App.dll",
            "AvaloniaPreviewerNetCoreToolPath": "D:\\nuget\\avalonia\\12.2.2\\tools\\net8.0\\designer\\Avalonia.Designer.HostApp.dll",
            "OutputType": "WinExe"
          }
        }"#;
        let info = parse_props(json, r"D:\src\App\App.csproj").expect("properties");
        assert!(info.target_path.ends_with("App.dll"));
        assert!(info.host_app.ends_with("Avalonia.Designer.HostApp.dll"));
        assert!(info.executable);
    }

    #[test]
    fn recognizes_desktop_startup_project_for_referenced_library() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let library = "/project/Library/Views.csproj";
        let startup = "/project/Sample/Desktop.csproj";
        host.add_file(library, "<Project />");
        host.add_file(startup, r#"<Project><PropertyGroup><OutputType>WinExe</OutputType></PropertyGroup><ItemGroup><ProjectReference Include='..\Library\Views.csproj' /></ItemGroup></Project>"#);
        host.add_file("/project/Other/Other.csproj", r#"<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup><ItemGroup><ProjectReference Include="../Library/Other.csproj" /></ItemGroup></Project>"#);
        assert_eq!(preview_startup_project(&project, library).unwrap(), startup);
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
    fn parses_project_view_command_paths() {
        assert_eq!(command_path(Some(r"/p/Views")), Some("/p/Views".into()));
        assert_eq!(
            command_path(Some(
                r#"{"path":"/p/Views/UserControl1.axaml","paths":["/p/Views/UserControl1.axaml"]}"#
            )),
            Some("/p/Views/UserControl1.axaml".into())
        );
        assert_eq!(
            command_path(Some(r#"{"paths":["/p/Views","/p/Other"]}"#)),
            Some("/p/Views".into())
        );
        assert_eq!(command_path(Some(r#""/p/Views""#)), Some("/p/Views".into()));
        assert_eq!(
            command_path(Some(r#"["/p/Views"]"#)),
            Some("/p/Views".into())
        );
    }

    #[test]
    fn infers_namespace_segments() {
        assert_eq!(
            extract_root_namespace(
                "<Project>\n  <RootNamespace>My.App</RootNamespace>\n</Project>"
            ),
            Some("My.App".into())
        );
        assert_eq!(
            extract_root_namespace(
                "<Project>\n  <RootNamespace>\n    My.App\n  </RootNamespace>\n</Project>"
            ),
            Some("My.App".into())
        );
        assert_eq!(
            expand_root_namespace("$(MSBuildProjectName).Views", "Demo"),
            "Demo.Views"
        );
        assert_eq!(sanitize_namespace_segment("View Models"), "View_Models");
        assert_eq!(sanitize_namespace_segment("2d"), "_2d");
        assert_eq!(sanitize_namespace_segment("视图"), "视图");
        assert_eq!(
            relative_dir(r"D:\src\App", r"D:\src\App\Views\Shared"),
            "Views/Shared"
        );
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
    fn provider_completes_axaml_literal_values() {
        let source = "<StackPanel HorizontalAlignment=\"cen\" />";
        let doc = EditorDocument {
            path: "/project/Example.axaml".into(),
            language: "axaml".into(),
            version: 1,
            text: source.into(),
        };
        let at = text::position(source, source.find("cen").unwrap() + "cen".len());
        let items = Main::default().completion(&doc, at, None);
        let center = items.iter().find(|item| item.label == "Center").unwrap();
        assert_eq!(center.filter_text.as_deref(), Some("center"));
        assert_eq!(center.insert_text, "Center");
    }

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

        let on =
            with_case_insensitive_completion("[editor.completion]\nmatchCase = true\n").unwrap();
        assert!(on.contains("matchCase = false"), "{on}");
        assert!(!on.contains("matchCase = true"), "{on}");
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

    fn host_project(path: &str) -> openidea_plugin::Project {
        // Test helper: obtain the mock project handle through a command-like lookup.
        let project = openidea_plugin::host::project_of(path).expect("mock project");
        project
    }

    #[test]
    fn compares_paths_across_separator_styles_and_case() {
        assert!(same_path(
            r"D:\src\App\Views\Main.axaml",
            "d:/src/app/views/main.axaml"
        ));
        assert!(!same_path(
            "D:/src/App/Views/A.axaml",
            "D:/src/App/Views/B.axaml"
        ));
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
        let forwarded: Value =
            serde_json::from_str(&forward_input_message(&message).unwrap()).unwrap();
        assert_eq!(forwarded["op"], "input");
        assert_eq!(forwarded["kind"], "pointerDown");
        assert_eq!(forwarded["x"], 12.5);
        assert_eq!(forwarded["button"], "left");
        assert_eq!(forwarded["modifiers"][0], "LeftMouseButton");
        assert!(forwarded.get("evil").is_none());
        assert!(forward_input_message(&json!({ "op": "input" })).is_err());
    }

    #[test]
    fn preview_failure_pauses_builds_until_retry() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.set_project_root(Some("/project"));
        let path = "/project/Views/Example.axaml";
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let mut main = Main::default();
        let key = project_key(&project);
        let other = "/project/Views/Other.axaml";
        main.fail_preview(&key, other, json!({ "op": "failed", "stage": "xaml", "message": "unrelated failure" }));
        main.fail_preview(&key, path, json!({ "op": "failed", "stage": "host", "message": "test failure" }));
        let page = PreviewPage("test");
        main.poll_preview(&invocation, &key, &project, path, &page);
        main.poll_preview(&invocation, &key, &project, path, &page);
        assert!(host.process_runs().is_empty(), "polling must not retry a failed preview");
        main.reset_preview(&key, path);
        assert!(main.preview_failure(&key, path).is_none(), "Retry clears the failure latch");
        assert!(main.preview_failure(&key, other).is_some(), "Retry must not clear an error in another AXAML file");
    }

    #[test]
    fn unresolved_compiled_binding_retry_uses_existing_output_only() {
        use openidea_plugin::{ProcessOutput, mock::MockHost};
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet"]);
        let path = "/project/Views/Example.axaml";
        host.add_file("/project/App.csproj", "<Project />");
        host.open_editor(path, "axaml", "<Window/>", &[]);
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild", "Retry must only evaluate project properties");
            Ok(ProcessOutput { status: Some(0), stdout: r#"{"Properties":{"TargetPath":"/project/bin/Debug/App.dll","AvaloniaPreviewerNetCoreToolPath":"/packages/Host.dll","OutputType":"Exe"}}"#.into(), stderr: String::new() })
        });
        let invocation = host.invocation();
        let key = project_key(&invocation.project().unwrap());
        let mut main = Main::default();
        main.fail_preview(&key, path, json!({ "op": "failed", "stage": "xaml", "message":
            "Unable to resolve property or method of name 'Items' on type 'Demo.ViewModel'. Line 276, position 63." }));

        let poll = r#"{"client":"test","op":"poll"}"#;
        main.handle_preview_message(poll, &invocation);
        main.handle_preview_message(r#"{"client":"test","op":"build"}"#, &invocation);
        assert!(host.process_runs().is_empty());

        for file in ["App.dll", "App.runtimeconfig.json", "App.deps.json"] {
            host.add_file(&format!("/project/bin/Debug/{file}"), "built output");
        }
        main.handle_preview_message(r#"{"client":"test","op":"restart"}"#, &invocation);
        assert!(main.preview_failure(&key, path).is_none());
        assert!(main.sessions[&key].waiting_since.is_some());
        main.handle_preview_message(poll, &invocation);
        assert_eq!(host.process_runs().len(), 1);
    }

    #[test]
    fn preview_detects_external_build_and_reuses_one_host_when_switching_pages() {
        use openidea_plugin::{ProcessOutput, mock::MockHost};
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet"]);
        host.set_project_root(Some("/project"));
        host.add_file("/project/Demo.csproj", "<Project/>");
        let first = "/project/Views/First.axaml";
        let second = "/project/Views/Second.axaml";
        host.open_editor(first, "axaml", "<Window Width=\"180\"/>", &[]);
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild", "opening or switching views must never compile C#");
            Ok(ProcessOutput { status: Some(0), stdout: json!({ "Properties": {
                "TargetPath": "/project/bin/Debug/net10.0/Demo.dll",
                "AvaloniaPreviewerNetCoreToolPath": "/packages/Avalonia.Designer.HostApp.dll",
                "OutputType": "Exe"
            }}).to_string(), stderr: String::new() })
        });
        let mut main = Main::default();
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let page = PreviewPage("test");
        main.poll_preview(&invocation, &key, &project, first, &page);
        assert!(!main.sessions.contains_key(&key));
        assert!(main.preview_failure(&key, first).is_none());
        for file in ["Demo.dll", "Demo.runtimeconfig.json", "Demo.deps.json"] {
            host.add_file(&format!("/project/bin/Debug/net10.0/{file}"), "built output");
        }
        main.poll_preview(&invocation, &key, &project, first, &page);
        let session = main.sessions.get_mut(&key).expect("automatically starts after the build");
        let session_dir = session.session_dir.clone();
        assert!(session.waiting_since.is_some());
        let skipped_type = "Demo:Demo.ViewModels.ArchiveAddViewModel";
        session.buf.push_str(&format!("{}\n", json!({ "type": "ok", "designContextType": skipped_type, "designSafe": true })));
        main.poll_preview(&host.invocation(), &key, &project, first, &page);
        assert!(main.sessions[&key].design_safe);
        host.open_editor(second, "axaml", "<Window Width=\"260\"/>", &[]);
        main.poll_preview(&host.invocation(), &key, &project, second, &page);
        assert_eq!(main.sessions[&key].session_dir, session_dir);
        assert_eq!(main.sessions[&key].xaml_path, second);
        assert!(!main.sessions[&key].design_safe);
        assert_eq!(main.sessions[&key].design_fallbacks[&preview_path_key(first)], skipped_type);
        assert!(!main.sessions[&key].design_fallbacks.contains_key(&preview_path_key(second)));
        let session = main.sessions.get_mut(&key).unwrap();
        assert!(session.child.poll(10_000).unwrap().stdout.contains("\"skipDesignContext\":null"));
        session.buf.push_str("{\"type\":\"ok\",\"designContextType\":null}\n");
        session.child.write("\n").unwrap();
        host.open_editor(first, "axaml", "<Window Width=\"200\"/>", &[]);
        main.poll_preview(&host.invocation(), &key, &project, first, &page);
        let update = main.sessions[&key].child.poll(10_000).unwrap().stdout;
        assert!(update.contains(&format!("\"skipDesignContext\":\"{skipped_type}\"")), "{update}");
        assert_eq!(host.process_runs().len(), 1, "only evaluate project properties once");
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

    #[test]
    fn preview_holds_last_frame_while_xaml_has_errors() {
        use openidea_plugin::{ProcessOutput, TextEdit, mock::MockHost};
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "editor.write", "process:dotnet"]);
        host.set_project_root(Some("/project"));
        host.add_file("/project/App.csproj", "<Project/>");
        let path = "/project/Views/Example.axaml";
        let valid = "<Window xmlns=\"https://github.com/avaloniaui\" Width=\"100\"/>";
        let invalid = "<Window xmlns=\"https://github.com/avaloniaui\" Width=\"wide\"/>";
        let fixed = "<Window xmlns=\"https://github.com/avaloniaui\" Width=\"120\"/>";
        host.open_editor(path, "axaml", valid, &[]);
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild");
            Ok(ProcessOutput {
                status: Some(0),
                stdout: json!({ "Properties": {
                    "TargetPath": "/project/bin/Debug/net10.0/App.dll",
                    "AvaloniaPreviewerNetCoreToolPath": "/packages/Host.dll",
                    "OutputType": "Exe"
                }})
                .to_string(),
                stderr: String::new(),
            })
        });
        for file in ["App.dll", "App.runtimeconfig.json", "App.deps.json"] {
            host.add_file(&format!("/project/bin/Debug/net10.0/{file}"), "built");
        }
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        let page = PreviewPage("test");
        main.poll_preview(&invocation, &key, &project, path, &page);
        let session = main.sessions.get_mut(&key).expect("session started");
        assert_eq!(session.version, Some(1));
        session.waiting_since = None;

        let editor = invocation.editor().unwrap();
        let range = Range::new(Position::new(0, 0), text::position(valid, valid.len()));
        editor
            .apply_edits(1, &[TextEdit { range, text: invalid.into() }])
            .unwrap();
        main.recent_documents
            .insert(path.to_string(), (2, Instant::now() - Duration::from_secs(5)));
        main.last_editor_activity = Some(Instant::now() - Duration::from_secs(5));
        main.sessions.get_mut(&key).unwrap().pending_edit = Some((2, Instant::now() - Duration::from_secs(5)));
        main.poll_preview(&host.invocation(), &key, &project, path, &page);
        let session = main.sessions.get(&key).unwrap();
        assert_eq!(session.version, Some(1), "invalid XAML must not reach the previewer");
        assert!(session.blocked_edit.is_some());
        assert!(host.view_messages().iter().any(|(_, text)| {
            serde_json::from_str::<Value>(text).is_ok_and(|message| {
                message["op"] == "status" && message["text"].as_str().is_some_and(|text| text.contains("Fix XAML errors"))
            })
        }));

        let invalid_range = Range::new(Position::new(0, 0), text::position(invalid, invalid.len()));
        editor
            .apply_edits(2, &[TextEdit { range: invalid_range, text: fixed.into() }])
            .unwrap();
        main.recent_documents
            .insert(path.to_string(), (3, Instant::now() - Duration::from_secs(5)));
        main.last_editor_activity = Some(Instant::now() - Duration::from_secs(5));
        main.sessions.get_mut(&key).unwrap().pending_edit = Some((3, Instant::now() - Duration::from_secs(5)));
        main.poll_preview(&host.invocation(), &key, &project, path, &page);
        let session = main.sessions.get(&key).unwrap();
        assert_eq!(session.version, Some(3), "valid XAML renders again automatically");
        assert!(session.blocked_edit.is_none());
    }

    #[test]
    fn constructor_fallback_warning_stays_with_cached_axaml_frame() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        let path = "/project/Views/Example.axaml";
        let other_path = "/project/Views/Other.axaml";
        let key = "/project";
        let mut main = Main::default();
        let window = main.windows.entry(key.into()).or_default();
        window.remember_frame(path, Frame { seq: 1, width: 20, height: 16, data: "frame".into() }, false, true);
        window.remember_frame(other_path, Frame { seq: 2, width: 20, height: 16, data: "frame".into() }, false, false);
        let page = PreviewPage("test");
        main.send_preview_snapshot(key, path, &page, true);
        main.send_preview_snapshot(key, other_path, &page, true);
        let messages: Vec<Value> = host.view_messages().iter().map(|(_, text)| serde_json::from_str(text).unwrap()).collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["designSafe"], true);
        assert_eq!(messages[1]["designSafe"], false);
    }

    #[test]
    fn native_preview_routes_failures_only_to_the_invoking_axaml_editor() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.set_project_root(Some("/project"));
        let path = "/project/Views/Example.axaml";
        host.open_editor(path, "axaml", "<Window/>", &[]);
        let invocation = host.invocation();
        let key = project_key(&invocation.project().unwrap());
        let mut main = Main::default();
        main.fail_preview(&key, path, json!({ "op": "failed", "stage": "xaml", "message": "test failure" }));
        let hello = || ViewEvent::Message(r#"{"client":"axaml-editor","op":"hello"}"#.into());
        main.handle(PREVIEW_EDITOR_ID, hello(), &invocation).unwrap();
        assert!(host.web_tabs().is_empty());
        assert!(host.view_messages().iter().any(|(view, text)| {
            let message: Value = serde_json::from_str(text).unwrap();
            view == PREVIEW_EDITOR_ID && message["client"] == "axaml-editor" && message["op"] == "failed"
        }));
        host.open_editor("/project/Program.cs", "csharp", "", &[]);
        let count = host.view_messages().len();
        main.handle(PREVIEW_EDITOR_ID, hello(), &host.invocation()).unwrap();
        assert_eq!(host.view_messages().len(), count);
        assert!(host.process_runs().is_empty());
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
