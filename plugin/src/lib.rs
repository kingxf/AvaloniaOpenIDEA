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

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use openidea_plugin::host::{self, Child, Command};
use openidea_plugin::views::{Body, View, ViewEvent, Viewport, Views};
use openidea_plugin::{Error, Invocation, LogLevel, NotificationLevel, PickItem, Plugin, Project, register_plugin};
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
}

impl Default for Main {
    fn default() -> Self {
        Self {
            session: None,
            session_counter: 0,
            builds: HashMap::new(),
            active_view: VIEW.to_string(),
            seen_views: Vec::new(),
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

register_plugin!(Main, views);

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
}
