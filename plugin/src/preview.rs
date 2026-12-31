//! Live preview session subsystem: bridge process management, previewer
//! sessions, the preview pane's message handling, the scheduling around
//! typing, and the launchable-project selection that decides which project
//! the preview renders from (Desktop heads only).
//!
//! The selection is a dropdown in the preview toolbar (web/index.html): the
//! plugin posts `{"op":"startup-projects","show","items","selected"}` and
//! handles `{"op":"select-startup-project","csproj"}`.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openidea_plugin::host::{self, Child, Command};
use openidea_plugin::{Error, FileKind, FileStat, Invocation, LogLevel, Project, Severity};
use serde_json::{Value, json};

use crate::{
    BuildInfo, LaunchableProject, Main, ProjectKind, axaml_diagnostics, base_name, build_info,
    chinese_ui, ensure_tool_files, find_csproj, is_axaml, join, launchable_projects, norm,
    parent_dir, preview_path_key, project_key, rel_in_project, same_path, setting_integer,
    startup_candidates, tail,
};

pub(super) const PREVIEW_EDITOR_ID: &str = "preview";
pub(super) const PREVIEW_IDLE_TIMER: &str = "preview-idle";
const PREVIEW_POLL_INTERVAL_SETTING: &str = "preview.pollIntervalMs";
const PREVIEW_BACKGROUND_POLL_INTERVAL_SETTING: &str = "preview.backgroundPollIntervalMs";
const PREVIEW_XAML_DEBOUNCE_SETTING: &str = "preview.xamlDebounceMs";
const PREVIEW_OUTPUT_CHECK_INTERVAL_SETTING: &str = "preview.outputCheckIntervalMs";
const PREVIEW_IDLE_TIMEOUT_SETTING: &str = "preview.idleTimeoutSeconds";
const PREVIEW_RENDER_TIMEOUT_SETTING: &str = "preview.renderTimeoutSeconds";

/// Storage key prefix of the launchable project remembered for a workspace.
/// Host storage is plugin-global, so the project key is part of the name.
const PREVIEW_CHOICE_SETTING: &str = "preview.startupProject";

fn preview_choice_storage_key(project_key: &str) -> String {
    format!("{PREVIEW_CHOICE_SETTING}/{}", project_key.trim_start_matches('/'))
}

/// Why the preview target could not be resolved this round.
#[derive(Debug)]
enum PreviewErr {
    /// A non-Desktop launchable project was resolved: the pane explains it
    /// with a latched failure (stage "project") pointing at the toolbar
    /// dropdown.
    NotDesktop(String),
    /// A hard failure, latched with stage "start".
    Failed(Error),
}

impl From<Error> for PreviewErr {
    fn from(error: Error) -> Self {
        PreviewErr::Failed(error)
    }
}

/// The project name shown in messages: the .csproj file name without its
/// extension.
fn project_stem(csproj: &str) -> String {
    let name = base_name(csproj);
    name.rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(name)
        .to_string()
}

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

#[derive(Clone)]
pub(super) struct PreviewTarget {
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

pub(super) struct Session {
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
pub(super) struct WindowState {
    pub(super) active_xaml: Option<String>,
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
pub(super) fn preview_enabled() -> bool {
    host::setting_bool(PREVIEW_ENABLED_SETTING).unwrap_or(true)
}

pub(super) fn preview_disabled_notice() -> &'static str {
    "Live preview is disabled. Enable \"Enable live preview\" in Settings › Plugins › Avalonia UI to use the previewer again."
}

/// True when `path` belongs to an open editor that is not the focused one.
/// OpenIDEA keeps recently used tabs mounted: their preview pages keep polling
/// the plugin after the user switches to another `.axaml` tab. Those background
/// polls must not take the previewer away from the active page.
/// The focused `.axaml` editor reported by the host, when it can tell.
pub(super) fn active_axaml_from_editors() -> Option<String> {
    host::open_editors()
        .ok()?
        .into_iter()
        .find(|editor| editor.active && is_axaml(&editor.path))
        .map(|editor| editor.path)
}

pub(super) fn focused_axaml(ctx: &Invocation) -> Option<String> {
    match ctx.editor() {
        Some(editor) => Some(editor.path()).filter(|path| is_axaml(path)),
        None => active_axaml_from_editors(),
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

/// The pane message latched when the resolved startup project is not a
/// Desktop head (stage "project").
fn not_desktop_message(name: &str, kind: ProjectKind) -> String {
    if chinese_ui() {
        format!("预览需要 Desktop 类型的可启动项目 — {name} 是 {}。请在工具栏的下拉框中选择 Desktop 项目。", kind.label())
    } else {
        format!("Preview renders from a Desktop launchable project — {name} is {}. Choose a Desktop project in the toolbar dropdown.", kind.label())
    }
}

/// The plugin's private directory is created by the host, but `write_bytes`
/// cannot create intermediate directories. Keep the bridge files directly in
/// it instead of a `bridge/` subfolder.
fn bridge_dir() -> Result<String, Error> {
    host::fs::plugin_dir()
}

fn ensure_bridge(dir: &str) -> Result<(), Error> {
    ensure_tool_files(dir, &BRIDGE_FILES, "bridge")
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

impl Main {
    fn stop_session(&mut self, key: &str) {
        self.sessions.remove(key);
    }

    /// Stops every previewer process and build cache while the preview setting is off.
    pub(super) fn enter_preview_disabled(&mut self) {
        if !self.sessions.is_empty() {
            self.sessions.clear();
        }
        if !self.preview_disabled {
            self.preview_disabled = true;
            self.builds.clear();
            self.preview_targets.clear();
            self.preview_projects.clear();
            self.preview_candidates.clear();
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

    fn preview_project(&mut self, project: &Project, path: &str) -> Result<String, PreviewErr> {
        let path_key = preview_path_key(path);
        if let Some(csproj) = self.preview_projects.get(&path_key) {
            return Ok(csproj.clone());
        }
        let csproj = find_csproj(project, path).map_err(PreviewErr::Failed)?;
        self.preview_projects.insert(path_key, csproj.clone());
        Ok(csproj)
    }

    /// The only Desktop candidate of `candidates`, when there is exactly one.
    fn single_desktop(candidates: &[LaunchableProject]) -> Option<&LaunchableProject> {
        let mut desktops = candidates.iter().filter(|candidate| candidate.kind == ProjectKind::Desktop);
        desktops.next().filter(|_| desktops.next().is_none())
    }

    /// The candidate launchable projects for `csproj`'s preview, enumerated
    /// once per candidate set and cached in `Main` (no find_files/read_file
    /// per poll): the heads referencing the library — or every launchable
    /// project of the workspace when the library has none, or when `csproj`
    /// is itself launchable. Desktop entries first, ties by path.
    fn preview_candidate_set(
        &mut self,
        project: &Project,
        csproj: &str,
        info: &BuildInfo,
    ) -> Result<Vec<LaunchableProject>, PreviewErr> {
        if let Some(cached) = self.preview_candidates.get(csproj) {
            return Ok(cached.clone());
        }
        let mut candidates = if info.executable {
            launchable_projects(project)?
        } else {
            let heads = startup_candidates(project, csproj)?;
            if heads.is_empty() {
                // No head references the library: fall back to every
                // launchable project so the dropdown still offers a choice.
                launchable_projects(project)?
            } else {
                heads
            }
        };
        // The previewed project counts as launchable when the MSBuild
        // evaluation says so, even when its OutputType lives in an imported
        // props file the .csproj XML does not show.
        if info.executable && !candidates.iter().any(|c| same_path(&c.csproj, csproj)) {
            candidates.insert(0, LaunchableProject { csproj: csproj.to_string(), kind: ProjectKind::Desktop });
        }
        candidates.sort_by(|a, b| {
            let desktop = |candidate: &LaunchableProject| matches!(candidate.kind, ProjectKind::Desktop);
            desktop(b)
                .cmp(&desktop(a))
                .then_with(|| a.csproj.to_ascii_lowercase().cmp(&b.csproj.to_ascii_lowercase()))
        });
        self.preview_candidates.insert(csproj.to_string(), candidates.clone());
        Ok(candidates)
    }

    /// Posts the toolbar dropdown state: the candidate launchable projects
    /// with `selected` preselected — null while the choice is awaited.
    /// `show` is false when there is nothing to choose. A resolved choice
    /// leads the list (coordinator ruling #123), so the page's
    /// selected-else-first-item fallback always displays the right selection;
    /// without one, Desktop entries come first.
    fn post_startup_projects(&self, page: &PreviewPage, items: &[LaunchableProject], show: bool, selected: Option<&str>) {
        let mut ordered: Vec<&LaunchableProject> = items.iter().collect();
        if let Some(selected) = selected
            && let Some(position) = ordered.iter().position(|candidate| same_path(&candidate.csproj, selected))
        {
            let chosen = ordered.remove(position);
            ordered.insert(0, chosen);
        }
        page.post(json!({
            "op": "startup-projects",
            "show": show,
            "items": ordered
                .iter()
                .map(|candidate| json!({
                    "csproj": candidate.csproj,
                    "name": project_stem(&candidate.csproj),
                    "kind": candidate.kind.label(),
                }))
                .collect::<Vec<_>>(),
            "selected": selected,
        }));
    }

    /// Re-posts the dropdown state for a reopened preview page from the
    /// cached candidate set only — it never enumerates or evaluates MSBuild.
    fn sync_startup_projects(&self, project: &Project, path: &str, page: &PreviewPage) {
        let Some(csproj) = self.preview_projects.get(&preview_path_key(path)) else { return };
        let Some(candidates) = self.preview_candidates.get(csproj) else { return };
        let show = candidates.len() >= 2;
        let selected = if !show {
            None
        } else {
            let storage_key = preview_choice_storage_key(&project_key(project));
            let saved = host::storage::get(&storage_key)
                .ok()
                .flatten()
                .and_then(|saved| candidates.iter().find(|candidate| same_path(&candidate.csproj, &saved)).map(|candidate| candidate.csproj.clone()));
            saved.or_else(|| Self::single_desktop(candidates).map(|candidate| candidate.csproj.clone()))
        };
        self.post_startup_projects(page, candidates, show, selected.as_deref());
    }

    /// Resolves the preview target for the .csproj owning `path`'s XAML and
    /// keeps the toolbar dropdown in sync: `startup-projects` is posted when
    /// the candidate set is first enumerated and after every resolved
    /// selection. While the choice is ambiguous (several candidates, no
    /// single Desktop head, nothing remembered) the pane asks for the
    /// dropdown instead of latching an error — `Ok(None)` then waits for the
    /// page's `select-startup-project` message.
    fn preview_target(
        &mut self,
        project: &Project,
        csproj: &str,
        page: &PreviewPage,
    ) -> Result<Option<PreviewTarget>, PreviewErr> {
        if let Some(target) = self.preview_targets.get(csproj) {
            return Ok(Some(target.clone()));
        }
        let info = self.preview_build(project, csproj)?;
        let fresh = !self.preview_candidates.contains_key(csproj);
        let candidates = self.preview_candidate_set(project, csproj, &info)?;

        // A single launchable project in scope — today's silent behaviour;
        // the dropdown stays hidden and the gate below explains a lone
        // non-Desktop head.
        if candidates.len() == 1 {
            if fresh {
                self.post_startup_projects(page, &[], false, None);
            }
            let chosen = candidates.into_iter().next().unwrap();
            return self.desktop_preview_target(project, csproj, &info, &chosen).map(Some);
        }
        if candidates.is_empty() {
            if fresh {
                self.post_startup_projects(page, &[], false, None);
            }
            return Err(PreviewErr::Failed(Error::Failed(format!(
                "{} is a class library. Open a workspace containing an Avalonia desktop executable that directly references it, then click Retry.",
                base_name(csproj)
            ))));
        }

        // The remembered choice while the workspace still offers it, else the
        // single Desktop candidate (remembered too). Ambiguous otherwise.
        let storage_key = preview_choice_storage_key(&project_key(project));
        let saved = host::storage::get(&storage_key)
            .ok()
            .flatten()
            .and_then(|saved| candidates.iter().find(|candidate| same_path(&candidate.csproj, &saved)).cloned());
        let chosen = match saved.clone() {
            Some(choice) => Some(choice),
            None => Self::single_desktop(&candidates).cloned(),
        };
        // Remember the silently selected Desktop head.
        if saved.is_none() && let Some(choice) = &chosen {
            let _ = host::storage::set(&storage_key, &choice.csproj);
        }
        // Keep the dropdown in sync whenever the candidate set is new or a
        // choice resolved; while it stays ambiguous the page keeps the list
        // it already has.
        if fresh || chosen.is_some() {
            self.post_startup_projects(page, &candidates, true, chosen.as_ref().map(|choice| choice.csproj.as_str()));
        }
        let Some(chosen) = chosen else {
            if fresh {
                page.post(json!({
                    "op": "status",
                    "text": "Choose the preview startup project in the toolbar.",
                    "zh": "在工具栏选择预览启动项目。",
                }));
            }
            return Ok(None);
        };
        // Only a Desktop head can feed the windowless designer preview; the
        // pane explains any other choice with a latched failure (stage
        // "project") pointing at the toolbar dropdown.
        if chosen.kind != ProjectKind::Desktop {
            return Err(PreviewErr::NotDesktop(not_desktop_message(&project_stem(&chosen.csproj), chosen.kind)));
        }
        Ok(Some(self.desktop_preview_target(project, csproj, &info, &chosen)?))
    }

    fn desktop_preview_target(
        &mut self,
        project: &Project,
        csproj: &str,
        info: &BuildInfo,
        chosen: &LaunchableProject,
    ) -> Result<PreviewTarget, PreviewErr> {
        let startup = self.preview_build(project, &chosen.csproj)?;
        let target = PreviewTarget {
            xaml_assembly: join(parent_dir(&startup.target_path), base_name(&info.target_path)),
            startup,
            startup_project: chosen.csproj.clone(),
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

    /// The dropdown's `select-startup-project` message: remembers the chosen
    /// project for the workspace, evicts the preview caches of `path` so the
    /// new startup project is re-evaluated, clears the gate failure, and
    /// restarts the previewer from it. A stale csproj changes nothing.
    fn select_startup_project(
        &mut self,
        ctx: &Invocation,
        project: &Project,
        path: &str,
        chosen: &str,
        page: &PreviewPage,
    ) {
        let Ok(csproj) = self.preview_project(project, path) else { return };
        let Ok(info) = self.preview_build(project, &csproj) else { return };
        let Ok(candidates) = self.preview_candidate_set(project, &csproj, &info) else { return };
        let Some(found) = candidates.iter().find(|candidate| same_path(&candidate.csproj, chosen)).cloned() else { return };
        let key = project_key(project);
        let _ = host::storage::set(&preview_choice_storage_key(&key), &found.csproj);
        let path_key = preview_path_key(path);
        if let Some(csproj) = self.preview_projects.remove(&path_key) {
            self.builds.remove(&csproj);
            if let Some(target) = self.preview_targets.remove(&csproj) {
                self.builds.remove(&target.startup_project);
            }
        }
        self.windows.entry(key.clone()).or_default().preview_failures.remove(&path_key);
        self.stop_session(&key);
        // The re-resolution inside poll_preview re-posts the dropdown with
        // the new selection and restarts the previewer from it.
        self.poll_preview(ctx, &key, project, path, page);
    }

    pub(super) fn on_active_editor(&mut self, project: &Project, path: &str) {
        self.windows.entry(project_key(project)).or_default().active_xaml = Some(path.to_string());
        self.arm_decompile_timer();
    }

    pub(super) fn on_non_axaml_editor(&mut self, project: &Project) {
        let key = project_key(project);
        self.windows.entry(key).or_default().active_xaml = None;
        self.arm_preview_idle_timer();
    }

    /// Records the newest version seen for a document. A version change after
    /// the file was already known means the user edited it, which marks editor
    /// activity so preview work yields until the typing pause.
    pub(super) fn observe_document_version(&mut self, path: &str, version: u64) {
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
    pub(super) fn editor_is_editing(&self, quiet_ms: u64) -> bool {
        self.last_editor_activity
            .is_some_and(|at| at.elapsed() < Duration::from_millis(quiet_ms))
    }

    fn arm_preview_idle_timer(&mut self) {
        if !self.preview_idle_timer_active && !self.sessions.is_empty() {
            self.preview_idle_timer_active = host::schedule(PREVIEW_IDLE_TIMER, 1000).is_ok();
        }
    }

    pub(super) fn reap_idle_previewers(&mut self) {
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

    pub(super) fn reset_preview(&mut self, key: &str, path: &str) {
        let path_key = preview_path_key(path);
        let window = self.windows.entry(key.to_string()).or_default();
        let failure = window.preview_failures.remove(&path_key);
        let stage = failure
            .as_ref()
            .and_then(|error| error.get("stage"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let failed_xaml = stage == "xaml";
        if stage == "start" || stage == "project" {
            if stage == "project" {
                // Retry after a non-Desktop choice: forget the startup
                // project remembered for the workspace and re-evaluate the
                // preview caches, so the dropdown resolution runs again.
                let _ = host::storage::delete(&preview_choice_storage_key(key));
            }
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

    fn prepare_preview(&mut self, key: &str, project: &Project, path: &str, page: &PreviewPage) -> Result<bool, PreviewErr> {
        let csproj = self.preview_project(project, path)?;
        let Some(mut target) = self.preview_target(project, &csproj, page)? else {
            // Awaiting the toolbar dropdown selection: no preview this round.
            return Ok(false);
        };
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
            let Some(retried) = self.preview_target(project, &csproj, page)? else {
                return Ok(false);
            };
            target = retried;
            if target.startup.host_app.is_empty() {
                return Err(PreviewErr::Failed(Error::Failed(format!("{} does not provide the Avalonia designer host. Check the Avalonia package reference and restore the startup project.", base_name(&target.startup_project)))));
            }
        }
        page.post(json!({ "op": "status", "text": "Starting preview from compiled output…", "zh": "正在使用构建产物启动预览…" }));
        self.start_session(project, key, path, &csproj, &target, outputs).map_err(PreviewErr::Failed)?;
        Ok(true)
    }

    fn poll_preview(&mut self, ctx: &Invocation, key: &str, project: &Project, path: &str, page: &PreviewPage) {
        if self.preview_failure(key, path).is_some() { return; }
        match self.prepare_preview(key, project, path, page) {
            Ok(true) => {}
            Ok(false) => return,
            Err(PreviewErr::NotDesktop(message)) => {
                self.fail_preview(key, path, json!({ "op": "failed", "stage": "project", "message": message }));
                return;
            }
            Err(PreviewErr::Failed(error)) => {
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

    pub(super) fn handle_preview_message(&mut self, text: &str, ctx: &Invocation) {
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
            self.sync_startup_projects(&project, &path, &page);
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
            "select-startup-project" => {
                if let Some(chosen) = message["csproj"].as_str().filter(|chosen| !chosen.is_empty()) {
                    self.select_startup_project(ctx, &project, &path, chosen, &page);
                }
            }
            _ => {}
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::ProcessOutput;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::diagnostics::DiagnosticsProvider;
    use openidea_plugin::providers::Document as EditorDocument;
    use openidea_plugin::text;
    use openidea_plugin::views::{ViewEvent, Views};
    use openidea_plugin::{Position, Range};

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

    // -----------------------------------------------------------------
    // Launchable-project selection box (Desktop-only preview gate)
    // -----------------------------------------------------------------

    /// An `avalonia.xplat`-style mock workspace: a shared library plus one
    /// head per `(directory, runtime-identifier)` pair. Every head directly
    /// references the library, so all of them are startup candidates.
    fn add_library_and_heads(host: &MockHost, heads: &[(&str, Option<&str>)]) {
        host.add_file(
            "/project/Shared/Views.csproj",
            "<Project><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>",
        );
        for (dir, rid) in heads {
            let rid_group = rid.map(|rid| format!("<RuntimeIdentifier>{rid}</RuntimeIdentifier>")).unwrap_or_default();
            host.add_file(
                &format!("/project/{dir}/{dir}.csproj"),
                &format!(r#"<Project><PropertyGroup><OutputType>Exe</OutputType>{rid_group}</PropertyGroup><ItemGroup><ProjectReference Include="../Shared/Views.csproj" /></ItemGroup></Project>"#),
            );
        }
    }

    /// Property-only MSBuild evaluation for the mock workspace: the library
    /// is not executable and every head reports its own TargetPath.
    fn mock_xplat_msbuild(host: &MockHost) {
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild");
            let csproj = args.get(1).map(String::as_str).unwrap_or("");
            let name = base_name(csproj).trim_end_matches(".csproj");
            let target_path = format!("{}/bin/Debug/net10.0/{name}.dll", parent_dir(csproj));
            let executable = !same_path(csproj, "/project/Shared/Views.csproj");
            Ok(ProcessOutput {
                status: Some(0),
                stdout: json!({ "Properties": {
                    "TargetPath": target_path,
                    "AvaloniaPreviewerNetCoreToolPath": "/packages/Avalonia.Designer.HostApp.dll",
                    "OutputType": if executable { "Exe" } else { "Library" },
                }})
                .to_string(),
                stderr: String::new(),
            })
        });
    }

    /// Built outputs of one head plus the library assembly beside them, so a
    /// previewer session can start from that head.
    fn add_head_outputs(host: &MockHost, dir: &str) {
        for name in [
            format!("{dir}.dll"),
            format!("{dir}.runtimeconfig.json"),
            format!("{dir}.deps.json"),
            "Views.dll".to_string(),
        ] {
            host.add_file(&format!("/project/{dir}/bin/Debug/net10.0/{name}"), "built");
        }
    }

    const SHARED_LIBRARY: &str = "/project/Shared/Views.csproj";
    const SHARED_AXAML: &str = "/project/Shared/Views/Example.axaml";

    /// The storage key of the remembered startup project (project `/project`).
    const CHOICE_KEY: &str = "preview.startupProject/project";

    /// The `startup-projects` dropdown ops the page received, in order.
    fn startup_ops(host: &MockHost) -> Vec<Value> {
        host.view_messages()
            .iter()
            .filter_map(|(_, text)| serde_json::from_str::<Value>(text).ok())
            .filter(|message| message["op"] == "startup-projects")
            .collect()
    }

    fn item_names(op: &Value) -> Vec<String> {
        op["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn single_desktop_head_is_auto_selected_and_remembered() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let mut main = Main::default();
        let page = PreviewPage("test");
        let target = main
            .preview_target(&project, SHARED_LIBRARY, &page)
            .expect("the resolution succeeds")
            .expect("the single Desktop head is selected silently");
        assert_eq!(target.startup_project, "/project/Desktop/Desktop.csproj");
        assert!(target.xaml_assembly.ends_with("/Desktop/bin/Debug/net10.0/Views.dll"));
        assert_eq!(
            host.storage().get(CHOICE_KEY).map(String::as_str),
            Some("/project/Desktop/Desktop.csproj"),
            "the silent choice is remembered per workspace"
        );
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["show"], true);
        assert_eq!(ops[0]["selected"], "/project/Desktop/Desktop.csproj");
        assert_eq!(
            ops[0]["items"][0]["csproj"],
            "/project/Desktop/Desktop.csproj",
            "the resolved choice leads the items"
        );
        assert_eq!(item_names(&ops[0]), vec!["Desktop", "Browser"], "Desktop entries come first");
        assert_eq!(ops[0]["items"][0]["kind"], "Desktop");
        assert_eq!(ops[0]["items"][1]["kind"], "Browser");
    }

    #[test]
    fn ambiguous_choice_posts_the_dropdown_and_waits() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Desktop2", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let mut main = Main::default();
        let page = PreviewPage("test");
        let target = main.preview_target(&project, SHARED_LIBRARY, &page).unwrap();
        assert!(target.is_none(), "an ambiguous choice waits for the dropdown");
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["show"], true);
        assert!(ops[0]["selected"].is_null(), "nothing is preselected while the choice is awaited");
        assert_eq!(item_names(&ops[0]), vec!["Desktop", "Desktop2", "Browser"]);
        assert_eq!(ops[0]["items"][1]["csproj"], "/project/Desktop2/Desktop2.csproj");
        assert_eq!(ops[0]["items"][2]["kind"], "Browser");
        assert!(
            host.view_messages().iter().any(|(_, text)| {
                serde_json::from_str::<Value>(text).is_ok_and(|message| {
                    message["op"] == "status"
                        && message["text"] == "Choose the preview startup project in the toolbar."
                        && message["zh"] == "在工具栏选择预览启动项目。"
                })
            }),
            "the pane asks for the toolbar dropdown"
        );
        assert!(!host.storage().contains_key(CHOICE_KEY), "waiting remembers nothing");
    }

    #[test]
    fn dropdown_selection_starts_preview_and_ignores_stale_csproj() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Desktop2", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        host.open_editor(SHARED_AXAML, "axaml", "<Window/>", &[]);
        add_head_outputs(&host, "Desktop2");
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        let poll = r#"{"client":"test","op":"poll"}"#;
        main.handle_preview_message(poll, &invocation);
        assert_eq!(startup_ops(&host).len(), 1, "the first poll posts the candidate list");
        assert!(main.sessions.is_empty(), "the preview waits for the dropdown");
        assert!(main.preview_failure(&key, SHARED_AXAML).is_none());

        main.handle_preview_message(
            r#"{"client":"test","op":"select-startup-project","csproj":"/project/Desktop2/Desktop2.csproj"}"#,
            &invocation,
        );
        assert!(main.sessions.contains_key(&key), "the dropdown selection restarts the previewer");
        assert_eq!(
            host.storage().get(CHOICE_KEY).map(String::as_str),
            Some("/project/Desktop2/Desktop2.csproj"),
            "the dropdown choice is remembered"
        );
        assert_eq!(main.preview_targets[SHARED_LIBRARY].startup_project, "/project/Desktop2/Desktop2.csproj");
        let ops = startup_ops(&host);
        assert!(ops.len() >= 2);
        assert_eq!(
            ops[ops.len() - 1]["selected"],
            "/project/Desktop2/Desktop2.csproj",
            "the dropdown re-posts with the new selection"
        );
        assert_eq!(
            ops[ops.len() - 1]["items"][0]["csproj"],
            "/project/Desktop2/Desktop2.csproj",
            "the resolved choice leads the items"
        );

        main.handle_preview_message(
            r#"{"client":"test","op":"select-startup-project","csproj":"/project/Gone/Gone.csproj"}"#,
            &invocation,
        );
        assert_eq!(startup_ops(&host).len(), ops.len(), "a stale csproj changes nothing");
        assert_eq!(main.sessions.len(), 1);
    }

    #[test]
    fn non_desktop_selection_latches_and_retry_forgets_the_choice() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Desktop2", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        host.open_editor(SHARED_AXAML, "axaml", "<Window/>", &[]);
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        main.handle_preview_message(r#"{"client":"test","op":"poll"}"#, &invocation);
        main.handle_preview_message(
            r#"{"client":"test","op":"select-startup-project","csproj":"/project/Browser/Browser.csproj"}"#,
            &invocation,
        );
        assert!(main.sessions.is_empty(), "no previewer bridge starts for a non-Desktop head");
        let failure = main.preview_failure(&key, SHARED_AXAML).expect("the choice latches a failure").clone();
        assert_eq!(failure["stage"], "project");
        let message = failure["message"].as_str().unwrap();
        assert!(message.contains("Browser is Browser"), "{message}");
        assert!(message.contains("toolbar dropdown"), "{message}");
        assert_eq!(
            host.storage().get(CHOICE_KEY).map(String::as_str),
            Some("/project/Browser/Browser.csproj")
        );

        main.reset_preview(&key, SHARED_AXAML);
        assert!(main.preview_failure(&key, SHARED_AXAML).is_none());
        assert!(!host.storage().contains_key(CHOICE_KEY), "Retry forgets the remembered choice");
        main.handle_preview_message(r#"{"client":"test","op":"poll"}"#, &invocation);
        assert!(
            main.preview_failure(&key, SHARED_AXAML).is_none(),
            "the retry re-asks via the dropdown instead of latching again"
        );
        assert!(main.sessions.is_empty());
        assert!(!main.preview_targets.contains_key(SHARED_LIBRARY));

        add_head_outputs(&host, "Desktop");
        main.handle_preview_message(
            r#"{"client":"test","op":"select-startup-project","csproj":"/project/Desktop/Desktop.csproj"}"#,
            &invocation,
        );
        assert!(main.sessions.contains_key(&key));
        assert_eq!(main.preview_targets[SHARED_LIBRARY].startup_project, "/project/Desktop/Desktop.csproj");
    }

    #[test]
    fn remembered_choice_is_reused_without_asking_and_retry_falls_back() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        host.open_editor(SHARED_AXAML, "axaml", "<Window/>", &[]);
        host::storage::set(CHOICE_KEY, "/project/Browser/Browser.csproj").unwrap();
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        main.handle_preview_message(r#"{"client":"test","op":"poll"}"#, &invocation);
        // The remembered Browser head is reused: the dropdown preselects it
        // and the gate explains it — without re-asking.
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["selected"], "/project/Browser/Browser.csproj");
        assert_eq!(
            ops[0]["items"][0]["csproj"],
            "/project/Browser/Browser.csproj",
            "the remembered choice leads the items even when it is not Desktop"
        );
        assert_eq!(main.preview_failure(&key, SHARED_AXAML).unwrap()["stage"], "project");
        assert!(main.sessions.is_empty(), "the remembered non-Desktop head never starts a bridge");

        main.reset_preview(&key, SHARED_AXAML);
        add_head_outputs(&host, "Desktop");
        main.handle_preview_message(r#"{"client":"test","op":"poll"}"#, &invocation);
        assert_eq!(
            host.storage().get(CHOICE_KEY).map(String::as_str),
            Some("/project/Desktop/Desktop.csproj"),
            "after Retry the single Desktop head is selected silently and remembered"
        );
        assert!(main.sessions.contains_key(&key));
        assert_eq!(main.preview_targets[SHARED_LIBRARY].startup_project, "/project/Desktop/Desktop.csproj");
        let ops = startup_ops(&host);
        assert_eq!(ops[ops.len() - 1]["selected"], "/project/Desktop/Desktop.csproj");
        assert_eq!(ops[ops.len() - 1]["items"][0]["csproj"], "/project/Desktop/Desktop.csproj");
    }

    #[test]
    fn ambiguous_choice_latches_nothing_across_polls() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Desktop2", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        let page = PreviewPage("test");
        main.poll_preview(&invocation, &key, &project, SHARED_AXAML, &page);
        main.poll_preview(&invocation, &key, &project, SHARED_AXAML, &page);
        assert!(main.preview_failure(&key, SHARED_AXAML).is_none(), "waiting latches no failure");
        assert!(main.sessions.is_empty());
        assert!(!host.storage().contains_key(CHOICE_KEY));
        assert_eq!(startup_ops(&host).len(), 1, "the cached candidate list is not re-posted every poll");
        assert_eq!(host.process_runs().len(), 1, "the library is evaluated once");
    }

    #[test]
    fn single_executable_workspace_preview_is_unchanged() {
        use openidea_plugin::{ProcessOutput, mock::MockHost};
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        host.add_file(
            "/project/App/App.csproj",
            "<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup></Project>",
        );
        host.on_process("dotnet", |args, _| {
            assert_eq!(args[0], "msbuild");
            Ok(ProcessOutput {
                status: Some(0),
                stdout: json!({ "Properties": {
                    "TargetPath": "/project/App/bin/Debug/net10.0/App.dll",
                    "AvaloniaPreviewerNetCoreToolPath": "/packages/Host.dll",
                    "OutputType": "Exe",
                }})
                .to_string(),
                stderr: String::new(),
            })
        });
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let mut main = Main::default();
        let page = PreviewPage("test");
        let target = main
            .preview_target(&project, "/project/App/App.csproj", &page)
            .unwrap()
            .expect("the only launchable project previews from itself");
        assert_eq!(target.startup_project, "/project/App/App.csproj");
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["show"], false, "the dropdown stays hidden for a single launchable project");
        assert!(host.storage().is_empty(), "a single-project workspace remembers nothing");
    }

    #[test]
    fn hello_reposts_the_cached_dropdown_state() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Desktop2", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        host.open_editor(SHARED_AXAML, "axaml", "<Window/>", &[]);
        let invocation = host.invocation();
        let mut main = Main::default();
        main.handle_preview_message(r#"{"client":"test","op":"poll"}"#, &invocation);
        assert_eq!(startup_ops(&host).len(), 1);

        // A reopened page (hello/snapshot) re-receives the dropdown state.
        main.handle_preview_message(r#"{"client":"test","op":"hello"}"#, &invocation);
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 2, "hello re-posts the dropdown for the reopened page");
        assert!(ops[1]["selected"].is_null());
        assert_eq!(item_names(&ops[1]), vec!["Desktop", "Desktop2", "Browser"]);

        host::storage::set(CHOICE_KEY, "/project/Desktop/Desktop.csproj").unwrap();
        main.handle_preview_message(r#"{"client":"test","op":"hello"}"#, &invocation);
        let ops = startup_ops(&host);
        assert!(ops.len() >= 3);
        assert_eq!(ops[ops.len() - 1]["show"], true);
        assert_eq!(ops[ops.len() - 1]["selected"], "/project/Desktop/Desktop.csproj");
    }

    #[test]
    fn candidate_sets_are_enumerated_once_per_workspace() {
        use openidea_plugin::{Event, Plugin, mock::MockHost};
        let host = MockHost::install().with_capabilities(&["project.read", "editor.read", "process:dotnet", "storage"]);
        host.set_project_root(Some("/project"));
        add_library_and_heads(&host, &[("Desktop", None), ("Browser", Some("browser-wasm"))]);
        mock_xplat_msbuild(&host);
        let invocation = host.invocation();
        let project = invocation.project().unwrap();
        let key = project_key(&project);
        let mut main = Main::default();
        let page = PreviewPage("test");
        main.poll_preview(&invocation, &key, &project, SHARED_AXAML, &page);
        let ops = startup_ops(&host);
        assert_eq!(ops.len(), 1);
        assert_eq!(item_names(&ops[0]), vec!["Desktop", "Browser"]);

        // A new head appears: the cached candidate set is reused.
        host.add_file(
            "/project/Extra/Extra.csproj",
            r#"<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup><ItemGroup><ProjectReference Include="../Shared/Views.csproj" /></ItemGroup></Project>"#,
        );
        main.poll_preview(&invocation, &key, &project, SHARED_AXAML, &page);
        assert_eq!(
            main.preview_candidates.get(SHARED_LIBRARY).unwrap().len(),
            2,
            "the cached candidate set ignores new files"
        );
        let ops = startup_ops(&host);
        assert_eq!(item_names(ops.last().unwrap()), vec!["Desktop", "Browser"]);

        // Closing the workspace invalidates the cached candidate set.
        main.handle_events(&[Event::ProjectClosed("/project".into())], &invocation);
        assert!(
            main.preview_candidates.is_empty(),
            "closing the workspace invalidates the cached candidate set"
        );
        let info = main.preview_build(&project, SHARED_LIBRARY).unwrap();
        let candidates = main.preview_candidate_set(&project, SHARED_LIBRARY, &info).unwrap();
        let names: Vec<String> = candidates.iter().map(|candidate| project_stem(&candidate.csproj)).collect();
        assert_eq!(
            names,
            vec!["Desktop", "Extra", "Browser"],
            "the reopened workspace re-enumerates the candidates"
        );
    }
}
