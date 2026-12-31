//! Helpers shared across the plugin: small path utilities, text truncation,
//! the language-server bootstrap, embedded-tool extraction and the csproj /
//! build-information lookup used by the preview, the decompiler and the
//! file-creation commands.

use openidea_plugin::host;
use openidea_plugin::host::Command;
use openidea_plugin::{Error, FileKind, Invocation, LogLevel, NotificationLevel, Project};
use serde_json::Value;

pub(super) fn chinese_ui() -> bool {
    host::locale().split(['-', '_']).next().is_some_and(|language| language.eq_ignore_ascii_case("zh"))
}

// ---------------------------------------------------------------------------
// Small path helpers (paths may come with either separator)
// ---------------------------------------------------------------------------

pub(super) fn norm(path: &str) -> String {
    path.replace('\\', "/")
}

fn trim_dir(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

pub(super) fn parent_dir(path: &str) -> &str {
    let p = trim_dir(path);
    match p.rfind(['/', '\\']) {
        Some(i) => &p[..i],
        None => "",
    }
}

pub(super) fn join(dir: &str, name: &str) -> String {
    format!("{}/{}", trim_dir(dir), name.trim_start_matches(['/', '\\']))
}

pub(super) fn is_axaml(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".axaml") || lower.ends_with(".xaml")
}

/// Project-relative path of `path`, prefixed with `/`, as Avalonia's previewer expects.
pub(super) fn rel_in_project(project_dir: &str, path: &str) -> String {
    let dir = format!("{}/", norm(project_dir).trim_end_matches('/'));
    let p = norm(path);
    if p.len() > dir.len() && p.get(..dir.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(&dir)) {
        format!("/{}", &p[dir.len()..])
    } else {
        format!("/{}", p.rsplit('/').next().unwrap_or(&p))
    }
}

pub(super) fn base_name(path: &str) -> &str {
    path.rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(path)
}

/// Candidate ViewModel file for the background MVVM index. Files with an
/// explicit `x:DataType` or a view-matching name are also found on demand.
pub(super) fn is_viewmodel_candidate(path: &str) -> bool {
    let name = base_name(path).to_ascii_lowercase();
    name.contains("viewmodel") || name.ends_with("vm.cs")
}

/// Compares two paths from different host APIs, ignoring separator style and case.
pub(super) fn same_path(a: &str, b: &str) -> bool {
    norm(a).eq_ignore_ascii_case(&norm(b))
}

pub(super) fn preview_path_key(path: &str) -> String {
    norm(path).to_ascii_lowercase()
}

/// Identifies the project window a previewer session belongs to.
pub(super) fn project_key(project: &Project) -> String {
    project
        .root()
        .map(|root| norm(&root).to_ascii_lowercase())
        .unwrap_or_default()
}

pub(super) fn tail(text: &str, max_chars: usize) -> String {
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

pub(super) fn target_dir_from(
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
pub(super) fn namespace_for_dir(project: &Project, dir: &str) -> Result<String, Error> {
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

pub(super) fn validate_class_name(name: &str) -> Result<(), Error> {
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

pub(super) fn paired_file_contents(kind: &str, name: &str, namespace: &str) -> (String, String) {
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
pub(super) fn dotnet_sdk_major(project: &Project) -> Option<u32> {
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
pub(super) fn ensure_axsg_lsp() {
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

pub(super) fn ensure_tool_files(dir: &str, files: &[(&str, &[u8])], what: &str) -> Result<(), Error> {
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

// ---------------------------------------------------------------------------
// csproj lookup and build information
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(super) struct BuildInfo {
    pub(super) target_path: String,
    pub(super) host_app: String,
    pub(super) executable: bool,
}

pub(super) fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    let value = xml[start..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

pub(super) fn find_csproj(project: &Project, xaml_path: &str) -> Result<String, Error> {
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

pub(super) fn build_info(project: &Project, csproj: &str) -> Result<BuildInfo, Error> {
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

// ---------------------------------------------------------------------------
// Project classification for the launchable-project selection box
// ---------------------------------------------------------------------------

/// What a .csproj builds for, from pure XML heuristics on the template
/// properties (no MSBuild round-trip). Cross-platform Avalonia templates put
/// the platform in `<RuntimeIdentifier>` or, since Avalonia 12, in the
/// target framework moniker (`net11.0-android`), the WebAssembly SDK, or
/// `<AndroidApplication>` / `<BrowserAssemblyName>`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ProjectKind {
    Desktop,
    Browser,
    Android,
    Ios,
    MacCatalyst,
    Other,
}

impl ProjectKind {
    pub(super) fn label(&self) -> &'static str {
        match self {
            ProjectKind::Desktop => "Desktop",
            ProjectKind::Browser => "Browser",
            ProjectKind::Android => "Android",
            ProjectKind::Ios => "iOS",
            ProjectKind::MacCatalyst => "Mac Catalyst",
            ProjectKind::Other => "Other",
        }
    }
}

fn executable_output(xml: &str) -> bool {
    xml_tag_text(xml, "OutputType").is_some_and(|kind| {
        kind.eq_ignore_ascii_case("Exe") || kind.eq_ignore_ascii_case("WinExe")
    })
}

pub(super) fn classify_csproj(xml: &str) -> ProjectKind {
    // RuntimeIdentifier is the explicit platform signal; the target framework
    // moniker (net11.0-browser, net11.0-android, net11.0-ios, ...) carries it
    // in the Avalonia 12 xplat templates, which set no RuntimeIdentifier.
    let platform = [
        xml_tag_text(xml, "RuntimeIdentifier"),
        xml_tag_text(xml, "TargetFramework"),
    ]
    .into_iter()
    .flatten()
    .map(|value| value.to_ascii_lowercase())
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    let has = |needle: &str| platform.contains(needle);
    let lower = xml.to_ascii_lowercase();

    if has("browser")
        || xml_tag_text(xml, "BrowserAssemblyName").is_some()
        || lower.contains("microsoft.net.sdk.webassembly")
    {
        return ProjectKind::Browser;
    }
    if has("android")
        || xml_tag_text(xml, "AndroidApplication")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return ProjectKind::Android;
    }
    if has("ios") {
        return ProjectKind::Ios;
    }
    if has("maccatalyst") {
        return ProjectKind::MacCatalyst;
    }
    if executable_output(xml) {
        ProjectKind::Desktop
    } else {
        ProjectKind::Other
    }
}

/// A workspace .csproj the user may pick as the project to launch or preview.
#[derive(Clone)]
pub(super) struct LaunchableProject {
    pub csproj: String,
    pub kind: ProjectKind,
}

/// Every *.csproj in the workspace the user may launch: Exe/WinExe projects,
/// plus Browser heads of the stock xplat template whose `Microsoft.NET.Sdk.WebAssembly`
/// SDK implies an executable output without an `<OutputType>`. Ordered by
/// (lowercased) path so the selection box is deterministic.
pub(super) fn launchable_projects(project: &Project) -> Result<Vec<LaunchableProject>, Error> {
    let mut found = Vec::new();
    for path in project.find_files("**/*.csproj", 500)? {
        let Ok(xml) = project.read_file(&path) else { continue };
        let kind = classify_csproj(&xml);
        if executable_output(&xml) || matches!(kind, ProjectKind::Browser) {
            found.push(LaunchableProject { csproj: path, kind });
        }
    }
    found.sort_by(|a, b| a.csproj.to_ascii_lowercase().cmp(&b.csproj.to_ascii_lowercase()));
    Ok(found)
}

/// Launchable projects that directly reference `library` via a
/// `<ProjectReference>`, Desktop ones first, then others by path. The caller
/// decides what an empty list means; only workspace-wide failures are errors.
pub(super) fn startup_candidates(
    project: &Project,
    library: &str,
) -> Result<Vec<LaunchableProject>, Error> {
    let mut candidates: Vec<LaunchableProject> = launchable_projects(project)?
        .into_iter()
        .filter(|candidate| {
            !same_path(&candidate.csproj, library)
                && project.read_file(&candidate.csproj).is_ok_and(|xml| {
                    reference_includes(&xml).any(|reference| {
                        same_path(&normalized_reference(&candidate.csproj, reference), library)
                    })
                })
        })
        .collect();
    candidates.sort_by(|a, b| {
        let a_desktop = matches!(a.kind, ProjectKind::Desktop);
        let b_desktop = matches!(b.kind, ProjectKind::Desktop);
        b_desktop
            .cmp(&a_desktop)
            .then_with(|| a.csproj.to_ascii_lowercase().cmp(&b.csproj.to_ascii_lowercase()))
    });
    Ok(candidates)
}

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

    #[test]
    fn classifies_real_template_heads() {
        // avalonia.app / avalonia.mvvm desktop template.
        let desktop = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>WinExe</OutputType><TargetFramework>net9.0</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(desktop), ProjectKind::Desktop);
        let mvvm = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net9.0</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(mvvm), ProjectKind::Desktop);

        // Real avalonia.xplat Demo.Desktop head: WinExe, plain framework moniker.
        let xplat_desktop = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>WinExe</OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(xplat_desktop), ProjectKind::Desktop);

        // Real Demo.Browser head: WebAssembly SDK + browser TFM, no OutputType.
        let browser_head = r#"<Project Sdk="Microsoft.NET.Sdk.WebAssembly"><PropertyGroup><TargetFramework>net11.0-browser</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(browser_head), ProjectKind::Browser);
        let browser_rid = r#"<Project><PropertyGroup><OutputType>Exe</OutputType><RuntimeIdentifier>browser-wasm</RuntimeIdentifier><BrowserAssemblyName>Demo.Browser</BrowserAssemblyName></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(browser_rid), ProjectKind::Browser);

        // Real Demo.Android / Demo.iOS heads: platform only in the target
        // framework moniker; AndroidApplication also accepted.
        let android_head = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0-android</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(android_head), ProjectKind::Android);
        let android_flag = r#"<Project><PropertyGroup><OutputType>Exe</OutputType><AndroidApplication>true</AndroidApplication></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(android_flag), ProjectKind::Android);
        let ios_head = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0-ios</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(ios_head), ProjectKind::Ios);
        let catalyst = r#"<Project><PropertyGroup><OutputType>Exe</OutputType><RuntimeIdentifier>maccatalyst-arm64</RuntimeIdentifier></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(catalyst), ProjectKind::MacCatalyst);

        // Real Demo.csproj shared library: no OutputType, not launchable.
        let library = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#;
        assert_eq!(classify_csproj(library), ProjectKind::Other);
        assert!(!executable_output(library));
    }

    #[test]
    fn labels_project_kinds() {
        assert_eq!(ProjectKind::Desktop.label(), "Desktop");
        assert_eq!(ProjectKind::Browser.label(), "Browser");
        assert_eq!(ProjectKind::Android.label(), "Android");
        assert_eq!(ProjectKind::Ios.label(), "iOS");
        assert_eq!(ProjectKind::MacCatalyst.label(), "Mac Catalyst");
        assert_eq!(ProjectKind::Other.label(), "Other");
    }

    #[test]
    fn launchable_projects_keep_only_executables_sorted_by_path() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        host.add_file(
            "/project/Demo/Demo.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#,
        );
        host.add_file(
            "/project/Demo.Desktop/Demo.Desktop.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>WinExe</OutputType><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#,
        );
        host.add_file(
            "/project/Demo.Browser/Demo.Browser.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk.WebAssembly"><PropertyGroup><TargetFramework>net11.0-browser</TargetFramework></PropertyGroup></Project>"#,
        );
        host.add_file(
            "/project/Demo.Android/Demo.Android.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0-android</TargetFramework></PropertyGroup></Project>"#,
        );
        host.add_file(
            "/project/Root.csproj",
            r#"<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup></Project>"#,
        );
        let project = host.invocation().project().unwrap();
        let found = launchable_projects(&project).unwrap();
        let paths: Vec<&str> = found.iter().map(|item| item.csproj.as_str()).collect();
        // The shared library is not launchable; the stock template's browser
        // head counts as launchable despite having no OutputType (the
        // WebAssembly SDK implies it). The rest are sorted by path.
        assert_eq!(
            paths,
            [
                "/project/Demo.Android/Demo.Android.csproj",
                "/project/Demo.Browser/Demo.Browser.csproj",
                "/project/Demo.Desktop/Demo.Desktop.csproj",
                "/project/Root.csproj",
            ]
        );
        assert_eq!(found[0].kind, ProjectKind::Android);
        assert_eq!(found[1].kind, ProjectKind::Browser);
        assert_eq!(found[2].kind, ProjectKind::Desktop);
        assert_eq!(found[3].kind, ProjectKind::Desktop);
    }

    #[test]
    fn startup_candidates_order_desktop_first_and_match_references() {
        use openidea_plugin::mock::MockHost;
        let host = MockHost::install();
        let library = "/project/Demo/Demo.csproj";
        host.add_file(
            library,
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#,
        );
        // Android head with a single-quoted, backslash relative reference.
        host.add_file(
            "/project/Demo.Android/Demo.Android.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net11.0-android</TargetFramework></PropertyGroup><ItemGroup><ProjectReference Include='..\Demo\Demo.csproj' /></ItemGroup></Project>"#,
        );
        // Desktop head with a double-quoted forward-slash reference.
        host.add_file(
            "/project/Demo.Desktop/Demo.Desktop.csproj",
            r#"<Project><PropertyGroup><OutputType>WinExe</OutputType></PropertyGroup><ItemGroup><ProjectReference Include="../Demo/Demo.csproj" /></ItemGroup></Project>"#,
        );
        // An executable that references something else is not a candidate.
        host.add_file(
            "/project/Tools/Tools.csproj",
            r#"<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup><ItemGroup><ProjectReference Include="../Demo/Other.csproj" /></ItemGroup></Project>"#,
        );
        let project = host.invocation().project().unwrap();
        let candidates = startup_candidates(&project, library).unwrap();
        let paths: Vec<&str> = candidates.iter().map(|item| item.csproj.as_str()).collect();
        // Desktop first, then the other kind; the unrelated exe is excluded.
        assert_eq!(
            paths,
            [
                "/project/Demo.Desktop/Demo.Desktop.csproj",
                "/project/Demo.Android/Demo.Android.csproj",
            ]
        );
        assert_eq!(candidates[0].kind, ProjectKind::Desktop);
        assert_eq!(candidates[1].kind, ProjectKind::Android);
        // A library nothing references yields an empty list, not an error.
        host.add_file(
            "/project/Alone/Alone.csproj",
            r#"<Project><PropertyGroup><TargetFramework>net11.0</TargetFramework></PropertyGroup></Project>"#,
        );
        assert!(startup_candidates(&project, "/project/Alone/Alone.csproj").unwrap().is_empty());
    }
}
