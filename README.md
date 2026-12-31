# Avalonia UI for OpenIDEA

English | [简体中文](README.zh-CN.md) | [Changelog](CHANGELOG.md)

An [OpenIDEA](https://openidea.sh) plugin for [Avalonia](https://avaloniaui.net) development: scaffold Avalonia projects from the official templates, create paired `.axaml`/`.axaml.cs` files with inferred namespaces, **preview `.axaml` pages live** while you edit, and get inline **AXAML checks**, **attribute-value completion** and lightweight **CommunityToolkit.MVVM** completion and validation — the OpenIDEA counterpart of Rider's AvaloniaRider previewer.

- Plugin id: `kingxf.avalonia`
- Target: OpenIDEA `0.1.62` (plugin API 1.25; manifest requires `^1.24`)
- Status: supports Windows 10 (22H2) / Windows 11, Linux and macOS with .NET SDK 10.0 or newer. The preview bridge (`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`, including live XAML updates, interactive input and error reporting) was tested with .NET SDK 10.0 and 11.0 and Avalonia 12.2.2 on Windows; the package passes `openidea-plugin check`. Full in-IDE use requires granting the `process:dotnet` permission in **Settings › Plugins**.

## What's new in 0.1.29

- **Preview waits for valid XAML** — while the embedded AXAML checks report errors (half-typed tags, attribute names or values), the preview keeps the last good frame and shows a status hint; it refreshes automatically once the document is valid. Preview work also pauses while you type and waits for a typing pause (default 800 ms) before rendering.
- **Custom preview zoom** — the toolbar zoom input accepts 10%–800% (default **Fit**); click **Fit** to return to automatic sizing.
- **Prism / DI app fallback** — when the project's `App.Initialize`/`CreateShell` crashes in the designer, the bridge retries with a design-only host that still loads the real `App.axaml` styles. Windows HostApp logs are decoded with the system OEM code page, so Chinese paths and errors are no longer garbled.
- **Instant AXAML completion** — the embedded schema now covers 188 standard Avalonia controls (about 24,700 properties/events) and is preloaded at startup; properties, events and common attached properties are suggested directly with `Name="$0"` snippets, and standard enum/boolean values also complete on custom or prefixed controls. Attribute-name and value lists use `completion_list` so typing on in the same word skips the language-server round-trip.
- **Large-project ViewModel index** — a background index lists up to `editor.scanFileLimit` C# files (default 20,000, max 100,000) once and scans ViewModel-like files in short timer slices while pausing for typing; focused binding completion reads only the current view's ViewModel files on demand.
- **Events and deeper navigation** — event attribute completion and quick fixes generate and bind code-behind handlers; event attributes and qualified Setter properties navigate to code-behind or decompiled declarations; Go to Definition keeps following types, inherited members and constructors inside decompiled C# files.
- Keeps everything from 0.1.24: native split-pane preview, inline AXAML checks, Simplified Chinese UI, performance settings, documented decompiled Go to Definition and upstream layout memory.

See [CHANGELOG.md](CHANGELOG.md) for the complete bilingual list of new features, changes and upgrade notes.

---

## Why the Rider plugin cannot simply be copied

|                           | AvaloniaRider for Rider                  | OpenIDEA plugin                                                                 |
| ------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------- |
| Language                  | Kotlin (+ a little C# ReSharper backend) | Rust, compiled to a WebAssembly component (`wasm32-wasip2`)                     |
| API                       | IntelliJ Platform / Rider SDK (JVM)      | OpenIDEA Plugin API (WIT interfaces + capability-based sandbox)                 |
| Packaging                 | `.jar` / JetBrains plugin                | `.oiplugin` (zip with an Ed25519 signature)                                     |
| Process / network / files | Direct JDK APIs                          | Host functions only, gated by capabilities such as `process:*`, `net:*`, `fs.*` |

Copying [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider)'s Kotlin code will not run inside OpenIDEA: the runtime is different and so are the extension points (OpenIDEA refuses zips without a `plugin.toml`).

There is one important opening, though: **Avalonia's previewer is a standalone .NET process** — `Avalonia.Designer.HostApp`, shipped inside the `Avalonia` NuGet package your project already references. The IDE plugin only talks to it over a loopback TCP + BSON protocol. That protocol is IDE-agnostic. AvaloniaRider (MIT) documents the handshake in `controlmessages/AvaloniaMessages.kt` and `AvaloniaPreviewerSession.kt`; this plugin reimplements the same handshake in Rust plus a tiny .NET bridge, without copying AvaloniaRider's code.

## How it works

```
┌────────────────────────── OpenIDEA window ──────────────────────────┐
│  .axaml text editor tab (unsaved text is previewed too)             │
│  Native AXAML editor preview (web/index.html, in the same tab)      │
│        │ openidea.postMessage({"op":"poll"}) every ~70 ms           │
│        ▼                                                            │
│  Rust plugin (WASM) — reads AXAML and uses compiled output          │
│                      owns the bridge process                        │
│        │ stdin: {"op":"update","xaml":...}                          │
│        ▼                                                            │
│  AvaloniaPreviewBridge.dll (embedded in the plugin, extracted to    │
│  the plugin's private directory on first use)                       │
│        │ listens on 127.0.0.1:<random port>, BSON over TCP          │
│        ▼                                                            │
│  Avalonia.Designer.HostApp.dll (from the project's own Avalonia     │
│  NuGet package — the exact same version your app uses)              │
│        │ RGBA frame → bridge encodes PNG → plugin base64 → <img>    │
└─────────────────────────────────────────────────────────────────────┘
```

Design notes:

- The OpenIDEA Wasm sandbox has **no raw TCP sockets**, so the .NET bridge owns the TCP listener and speaks BSON; the plugin only exchanges JSON lines over stdin/stdout with it.
- The previewer is resolved from the project itself via the MSBuild property `AvaloniaPreviewerNetCoreToolPath`, so it always matches the Avalonia version of the project — nothing extra to ship.
- The visible preview polls every 250 ms while static and uses the configured faster interval during rendering and interaction. Hidden panes stop polling and release the previewer after the idle timeout.
- The preview is a document-bound `[[contributes.customEditors]]` split pane for `*.axaml`. OpenIDEA supplies the native **Editor Only / Editor and Preview / Preview Only** controls in the AXAML editor header and, on releases with upstream [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444), remembers the last choice per plugin/editor as the default for new tabs; explicit per-tab choices stay in effect (older 0.1.62 builds store the choice per tab). Switching AXAML files reuses one previewer host and renders the new page without rebuilding.
- Rendering is windowless: HostApp sends frame buffers back; no window is shown and no visible desktop is required.

## Features

- **AXAML events and property values** — event completion offers a quick fix to create a handler in the paired code-behind. Enum and boolean suggestions appear inside attribute quotes. Basic Completion shows choices in empty quotes.

- **Native, document-bound preview** — the `.axaml` tab uses the IDE's built-in three-state editor switch. Other file tabs keep their own state and never replace or retarget an unrelated preview tab.
- **Current file label** — the preview toolbar shows the basename of the `.axaml` being previewed; hover it for the full path.
- **XAML error reporting** — parse/type errors appear in the preview pane and pause updates. Fix the problem and click **Retry** to render again; crashed preview hosts are not relaunched repeatedly in the background.
- **Chained decompiled navigation** — generated decompiled C# files keep the Go to Definition provider active, so clicking a referenced type or member opens the next decompiled source and can continue through multiple layers.
- **Inline AXAML checks** — unsaved edits get error underlines for XML syntax (`AVXAML100`), unknown properties/events on standard Avalonia controls (`AVXAML101`; 188 controls, about 24,700 members from the embedded schema, preloaded at startup), and invalid enum, boolean, numeric and attached-property literals (`AVXAML102`). Toolkit command bindings are checked too (`AVXAML001`/`AVXAML002`, e.g. `Command="{Binding Save}"` should be `SaveCommand`). These checks work with preview disabled, need no build, and their messages follow the interface language. Custom controls, custom attached properties and project-specific bindings still use `axsg-lsp` and the project compiler.
- **Design-time fallbacks** — `Design.DataContext` whose type has no public parameterless constructor is omitted from the preview copy only (source untouched) and reported in the status bar. When the designer encounters the `Stack underflow … newobj` error, the bridge can render a design-only copy without running the view's code-behind.
- **Interface language** — plugin settings, preview controls, placeholders and AXAML diagnostics follow the OpenIDEA language (Simplified Chinese or English). Exception details from the Avalonia designer are preserved as reported.
- **AXAML-only preview** — switching away from an AXAML editor stops its preview session and idle previewers are reclaimed after a timeout; C# and other file tabs show no Avalonia pane. Up to four recent project sessions are kept.
- **Class library previews** — if the AXAML belongs to a class library, open a workspace with a single Avalonia desktop executable that directly references the library. The plugin starts the executable in design mode and renders the library's AXAML; a missing candidate produces a clear message, and several candidates surface the startup-project dropdown (next bullet).
- **Toolbar startup-project dropdown** — Avalonia templates produce different shapes: `avalonia.app` and `avalonia.mvvm` are single Desktop projects, while `avalonia.xplat` mixes a shared library (where the `.axaml` files live) with Desktop, Browser, Android and iOS head projects that all reference it. When a workspace offers several launchable projects relevant to the previewed `.axaml` (executable .NET Exe/WinExe projects, including stock xplat Browser heads on the WebAssembly SDK), a dropdown appears in the preview toolbar left of **Settings** to pick the startup project; the choice is remembered per workspace, one Desktop candidate among them is auto-selected silently, and until you choose the pane waits with the status "Choose the preview startup project in the toolbar" instead of erroring. Only a Desktop-type launchable project can feed the windowless designer preview — picking a Browser/Android/iOS head shows an explanatory hint in the preview pane pointing at the dropdown.
- **Preview on/off switch** — in **Settings › Plugins › Avalonia UI**, turning **Enable live preview** off stops rendering, preview processes and cached outputs without disabling editor assistance; the pane shows a "Preview is disabled" card with an **Open Preview Settings** button. Use **Editor Only** in the AXAML editor header to hide the pane.
- **Interactive preview with zoom** — clicks, dragging, mouse wheel, typing, IME composition and keyboard navigation inside the preview are forwarded to Avalonia's remote input pipeline (`PointerMoved/Pressed/Released`, `Scroll`, `Key`, `TextInput`), so buttons, text boxes, lists and commands respond exactly as in the running app. Click inside the preview to give it keyboard focus; the frame outline highlights while it is focused. The toolbar zoom input accepts any percentage from 10% to 800% (default **Fit**, which scales the page to the pane; click **Fit** to return to automatic sizing).
- **Preview waits for valid XAML** — while the embedded AXAML checks report errors (half-typed tags, attribute names or values), the preview keeps the last good frame and shows a status hint instead of rendering the broken intermediate state; it refreshes automatically once the document is valid again.
- **Automatic page switching** — opening or switching to another `.axaml` tab immediately renders that page in the panes that show it (including in a second project window), without pressing **Restart**, reusing one previewer host. Background or hidden preview pages do not poll the plugin, so they cannot take the previewer away from the active page. The last rendered frame is cached per file and shown immediately as "Showing last preview".
- **Build output and Retry** — Preview never builds the project (it only evaluates MSBuild properties with `dotnet msbuild -getProperty`). If there is no Debug output, build the startup project in OpenIDEA; a **Waiting for build output** placeholder appears and preview starts automatically when the DLL, `.runtimeconfig.json` and `.deps.json` exist. Replaced build output is detected and restarts the preview with the new build. Errors are latched per AXAML file and pause retries until you click **Retry**; messages include line/column, previewer stderr and a configurable render timeout. On Windows, the designer uses an isolated private copy of the output so it does not lock the original DLLs.
- **Performance settings** — under **Settings › Plugins › Avalonia UI**, tune `preview.pollIntervalMs` (70), `preview.backgroundPollIntervalMs` (750), `preview.xamlDebounceMs` (800, 100–3000), `preview.outputCheckIntervalMs` (700), `preview.idleTimeoutSeconds` (5), `preview.renderTimeoutSeconds` (30) and `editor.scanFileLimit` (20000, 100–100000). OpenIDEA's separate 500 ms editor-provider deadline is enforced by the host. `preview.xamlDebounceMs` is the pause after typing stops before the preview updates; while you are editing, preview work and polling are paused so completion, diagnostics and Go to Definition stay responsive. After startup the plugin builds a background ViewModel index (chunked and paused while typing): it lists up to `editor.scanFileLimit` C# files once and scans ViewModel-like files over a few timer slices, so binding completion works in projects with thousands of files. Raise the limit for even larger solutions.
- **Format AXAML on save** — OpenIDEA uses `axsg-lsp` to format AXAML. In Settings, find **Actions on Save**, enable **Reformat code**, and click **Apply**. This is an IDE-wide option in that settings scope, not an AXAML-only switch.
- **Avalonia: New Project…** — opens a template picker (`avalonia.mvvm`, `avalonia.app`, `avalonia.xplat`), prompts for a project name, installs `Avalonia.Templates` if missing, creates the project inside the currently open folder and opens it in a new window. On a .NET 10 SDK it passes `-f net10.0` so the template does not default to `net11.0`; on newer SDKs the template's own default is used.
- **Avalonia menu** — right-click in the Project view and open the **Avalonia** submenu to reach every Avalonia action: **New User Control**, **New Window**, **Preview Current XAML**, **Restart Preview**, **Preview Settings…** and **New Project…**.
- **Paired view files** — choose **Avalonia › New User Control** or **Avalonia › New Window**. The plugin prompts for the class name, creates both `Name.axaml` and `Name.axaml.cs`, infers the namespace from the nearest `.csproj` `RootNamespace` plus the folder path, and opens the XAML file. No namespace prompt is needed.
- **New-file templates** — five single-file entries (Templated Control, Resource Dictionary, Styles, Converter, Multi Converter) are contributed to **Add › File**. C# templates infer the namespace from the nearest `.csproj`.
- **Auto-installed XAML language server** — on startup the plugin checks for `XamlToCSharpGenerator.LanguageServer.Tool` and installs it with `dotnet tool install --global … --prerelease` when needed, then asks you to restart OpenIDEA so `axsg-lsp` is discovered.
- **CommunityToolkit.MVVM assistance** — in C# and `.axaml`, completion offers `[ObservableProperty]`, `[RelayCommand]`, dependency attributes, generated property/command names (`Name`, `SaveCommand`, `SaveCancelCommand`), generated partial hooks (`OnNameChanged`), and command extension methods (`NotifyCanExecuteChanged()`, `Cancel()`, `ExecuteAsync()`). Inline diagnostics flag a missing `using`, a non-partial view model, unusual field names, unresolved `CanExecute`/`NotifyCanExecuteChangedFor` targets, and command bindings such as `Command="{Binding Save}"` instead of `SaveCommand`.
- **Case-insensitive completion in `.axaml` and C#** — on activation for an Avalonia project, the plugin adds `[editor.completion] matchCase = false` to the project's `.openidea/settings.toml` (preserving existing comments and keys). OpenIDEA applies it immediately, so Roslyn, `axsg-lsp` and plugin suggestions all match regardless of letter case: `open` suggests `OpenWebUrlCommand`, `but` suggests `Button`, and `string` suggests `String` in C#.
- **Instant AXAML attribute and value completion** — properties, events and common attached properties of standard Avalonia controls (188 controls, about 24,700 members from the embedded schema, preloaded at startup) are suggested directly without waiting for `axsg-lsp` (properties insert `Name="$0"` snippets; runtime-only state is hidden). Inside an attribute value, Basic Completion (usually `Ctrl+Space`) chooses from common enums and booleans (`HorizontalAlignment`, `VerticalAlignment`, `Orientation`, `DockPanel.Dock`, `FlowDirection`, `ScrollBarVisibility`, `TextAlignment`, `TextWrapping`, `Stretch`, `StretchDirection`, `WindowState`, attached properties, `x:CompileBindings` and common boolean flags). Type `cen` to filter to `Center`; matching is case-insensitive and replaces the whole value without touching quotes. The built-in list works without building the project; bindings, markup extensions, comments and text content are ignored. Automatic popup inside quotes is available with the OpenIDEA editor patch (`host-patches/openidea-axaml-auto-popup.patch`); without it, press `Ctrl+Space`.
- **Decompiled API documentation** — generated `AvaloniaDecompiled-docs-nav-*.cs` files include XML documentation comments when the library ships them. After an upgrade, jump from AXAML again to generate a navigable copy. Failures are logged to `decompile-trace.log` in the plugin data directory and surfaced as notifications.
- **Ctrl+click navigation in `.axaml`** — Go to Definition on a binding member (generated or handwritten ViewModel properties/commands), an event handler, `x:Class`/`x:DataType` types, or a `StaticResource`/`x:Name` reference jumps to its C# declaration. Avalonia control tags and attributes (`Button`, `Command`, `Click`, `Grid.Row`,…) are **decompiled to real C# source** with ILSpy's `ICSharpCode.Decompiler`, exactly like Rider's decompiled navigation. The click parses the tag/attribute first and queues the background decompilation before any slower local lookups; the helper resolves the type/member from the project's built assemblies or, after a NuGet `restore`, from `obj/project.assets.json` package folders; the declaring type is decompiled and opened at the member, then cached in the plugin directory so later clicks jump there instantly. No plugin-generated metadata stub is produced.
- **Global layout memory (upstream)** — on OpenIDEA builds that include [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444), the last **Editor Only / Editor and Preview / Preview Only** choice for `kingxf.avalonia/preview` is remembered per plugin/editor and used for newly opened `.axaml` files; a tab with its own explicit choice keeps it, and the declared `layout = "split"` applies until a choice is made. The earlier optional `host-patches/` patch has been retired. On older 0.1.62 builds the layout remains per tab.
- **Schema tooling** — `tools/AvaloniaSchemaExporter` (and the `scripts/export-axaml-schema.ps1` wrapper) regenerates `plugin/src/axaml-schema.json` from an Avalonia build output directory; the schema powers instant completion and inline diagnostics.
- Follows the IDE light/dark theme via the `--openidea-*` CSS variables.

## Requirements

- OpenIDEA `0.1.62` or newer (plugin API `^1.24`).
- **.NET SDK 10.0 or newer**, available as `dotnet` on `PATH` (tested with .NET SDK 10.0.203 and 11.0.100). The bundled bridge targets `net10.0` and rolls forward to newer .NET runtimes.
- **OS**: Windows 10 (22H2) or Windows 11, Linux (x64 / arm64), or macOS (Intel / Apple Silicon).
- An Avalonia project that restores and builds (`Avalonia` 12.2.2 tested; see [Limitations](#limitations)).
- The project must be **trusted** (not in Restricted Mode), because plugins may only start processes in trusted projects.

## Installation

### Option A — install a packaged `.oiplugin`

Build the package (see [Build from source](#build-from-source)), then in OpenIDEA open **Settings › Plugins › gear menu › Install Plugin from Package File…** and pick `dist/kingxf.avalonia-0.1.29.oiplugin` (unsigned packages install with a confirmation prompt).

The [OpenIDEA editor patch](host-patches/openidea-axaml-auto-popup.patch) triggers value suggestions when an opening quote is typed or when accepting a completion moves the caret into empty quotes. Apply the patch to the OpenIDEA source tree and rebuild the IDE.

### Option B — link the source folder (development)

```bash
cd plugin
openidea-plugin link
```

Open **Settings › Plugins**, find **Avalonia UI** under *Linked for development*, click **Review Permissions…** and then **Allow**.

### Permissions requested

| Capability       | Risk | Why                                                                                                          |
| ---------------- | ---- | ------------------------------------------------------------------------------------------------------------ |
| `project.read`   | Low  | Locates the `.csproj` owning the `.axaml`, the project root, ViewModel files, and the namespace of new files |
| `project.write`  | High | Creates the paired `.axaml`/`.axaml.cs` files from the Project view                                          |
| `editor.read`    | Low  | Reads the active `.axaml`/C# document (including unsaved edits) for previewing and editor assistance         |
| `process:dotnet` | High | Evaluates MSBuild properties, runs `dotnet new`, the Avalonia designer previewer, and installs `axsg-lsp`                  |
| `events`         | Low  | Releases idle preview processes and reacts when preview settings change |

OpenIDEA asks for these capabilities once, when you install the package or allow a linked development copy. The approval is remembered: later updates that keep the same capability list reuse it without prompting, and rebuilding/reloading a linked copy in place keeps its per-folder grant. Since 0.1.8 the capability list is `project.read`, `project.write`, `editor.read`, `process:dotnet` and `events`; 0.1.24 does not add capabilities, so upgrading keeps your grant. Approval is requested again when a future version adds a capability, or when the resolved `dotnet` executable changes — `process:dotnet` is resolved to the absolute path of `dotnet` on your `PATH` and pinned by content hash. A plugin manifest cannot grant itself capabilities, so OpenIDEA always asks for explicit consent to high-risk capabilities such as `process:dotnet` and `project.write`.

## Usage

### Preview a page

1. Open an Avalonia project folder in OpenIDEA (make sure `dotnet restore` succeeds, or build once).
2. Open any `.axaml` file — the preview appears beside the code automatically. When the workspace offers several launchable projects relevant to the page (for example an `avalonia.xplat` solution whose shared library holds the AXAML), a dropdown appears in the preview toolbar left of **Settings** asking which project to preview from; the choice is remembered per workspace, and a single Desktop candidate is selected automatically. Until you choose, the pane shows the status "Choose the preview startup project in the toolbar" (「在工具栏选择预览启动项目」).
3. The preview starts only from a Desktop-type launchable project. If a Browser/Android/iOS head is selected, the pane explains why it cannot preview — pick a Desktop project from the toolbar dropdown to continue.
4. Preview starts from existing Debug output. If output is missing, a **Waiting for build output** placeholder appears and preview starts automatically after you build the startup project. Editing the open AXAML sends the unsaved text to the running previewer without compiling the project; replacing build output restarts the preview with the new build.
5. Use **Editor Only / Editor and Preview / Preview Only** in the AXAML editor header. Switching AXAML files reuses one previewer host and renders the other page without closing the pane. On OpenIDEA builds with upstream [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) the last layout you choose for `kingxf.avalonia/preview` is remembered per plugin/editor and used for newly opened files (explicit per-tab choices still win); on older 0.1.62 builds the choice is stored per editor tab.

### Get MVVM completion and inline checks

Open a view model that uses `CommunityToolkit.Mvvm`:

```csharp
public partial class MainViewModel : ObservableObject
{
    [ObservableProperty]
    private string? name;

    [RelayCommand]
    private async Task SaveAsync() { }
}
```

Typing `[` offers the Toolkit attributes and their common variants. Inside `nameof(...)`, or when implementing a hook, completion offers `Name`, `OnNameChanged`, `SaveCommand`, and the `CanExecute` members declared in the file. In `.axaml`, `Command="{Binding …}"` offers generated commands from the project's ViewModels, and a bare `Save` is flagged with a warning suggesting `SaveCommand`.


The provider is intentionally text-based and cached so it stays inside OpenIDEA's editor-provider budget; it does not replace the C# Roslyn language server or `axsg-lsp`.

### Troubleshooting

- **No preview at all / "plugin is waiting for your permission"**: after linking or installing, open **Settings › Plugins › Avalonia UI › Review Permissions…** and click **Allow**, then reload the window. Until the capabilities are granted, plugin code (including the preview) does not run.
- **"No .csproj file contains …"**: open the folder that contains the Avalonia `.csproj` as the project root, not a parent solution folder that does not index it.
- **"does not look like an Avalonia project"**: reference the `Avalonia` NuGet package and restore the project; the previewer path comes from an MSBuild property of that package.
- **"Error during IL verification: Stack underflow at 0000: newobj"**: this can occur when the designer tries to instantiate a view with only a dependency-injected constructor. The bridge can try one design-only render for this specific error: it drops `x:Class` regardless of prefix, and can substitute a constructible base for a custom root. The status bar reports the fallback; code-behind does not run and source files are unchanged. If the markup still cannot render, the error is shown and further attempts require **Retry**.
- **"Preview renders from a Desktop launchable project — … is Browser. Choose a Desktop project in the toolbar dropdown."**: only a Desktop-type launchable project can feed the windowless designer preview — Browser, Android and iOS heads have no designer host output the pane can render. Pick the Desktop project from the toolbar dropdown; the choice is remembered per workspace.
- **"Live · Design.DataContext skipped…"**: the design-time data context has no public parameterless constructor; the preview omits that element from the preview copy only. Source and runtime `DataContext` are unchanged; provide a design-time ViewModel with a parameterless constructor if you want sample data visible.
- **Prism / DI apps: the previewer host exits with `ContainerResolutionException` or `App.Initialize` errors**: when the project's `App.Initialize` crashes during designer startup (for example `CreateShell()` resolving a window whose constructor needs a live top-level window or runtime services), the bridge automatically retries once with a design-only host application. It loads the real `App.axaml` styles and resources without running the app shell or DI container, and the preview status shows "design-only preview: code-behind not run". Invalid `MainWindow` constructors can still run outside the preview; guard them with `Design.IsDesignMode` if needed.
- **`.axaml` completion / navigation still misses some items**: controls, properties and other XAML metadata come from the external `axsg-lsp` language server; the plugin installs it automatically at startup when `dotnet` is available. If installation failed, run `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease` manually, restart OpenIDEA, and make sure the project is trusted and restored. Bindings to ViewModel members (including `[ObservableProperty]`/`[RelayCommand]` output), event handlers, `x:Class`/`x:DataType` types and `StaticResource`/`x:Name` references are resolved by this plugin directly. Control tags and attributes are resolved and decompiled into `AvaloniaDecompiled-docs-*.cs` files under the plugin's private data directory (cached in `decompile-index.json`), using the built assemblies or the NuGet packages listed in `obj/project.assets.json` after a restore; the first click on a type may take a moment while the decompiler prepares it, and subsequent clicks are immediate. The plugin also sets `[editor.completion] matchCase = false` in the project's `.openidea/settings.toml` so completion from every source ignores case; if you prefer case-sensitive completion, set it back to `true` in Settings. `decompile-trace.log` in that data directory records the decompiler steps if a jump fails.

### Create Avalonia view files

1. In the Project view, right-click the folder where the view should live.
2. Choose **Avalonia › New User Control** or **Avalonia › New Window**.
3. Enter only the class name (for example `LoginView`). The plugin generates `LoginView.axaml` and `LoginView.axaml.cs` in that folder, using the nearest `.csproj` `RootNamespace` plus the folder path as the namespace, then opens the XAML file.

Both files are created with the `project.write` capability, which is part of the plugin's capability set and was approved when you installed or linked it; no extra prompt appears for these commands.

### Create a project

1. Open an empty (or any) folder in OpenIDEA.
2. Run **Avalonia: New Project…**, choose a template and enter a project name.
3. The plugin creates the project in that folder and opens it in a new window (it installs `Avalonia.Templates` first if they are missing).

## Build from source

Prerequisites: Rust (with `rustup target add wasm32-wasip2`), .NET SDK 10.0+, and the `openidea-plugin` CLI v0.1.62.

```bash
# 0. Build the design-only host shim, embedded into the bridge as a fallback for apps whose App.Initialize crashes in the designer
cd tools/AvaloniaDesignHostShim
dotnet publish -c Release -o out
cp out/AvaloniaDesignHostShim.dll ../../bridge/
cd ../..

# 1. Build the bridge (targets net10.0) and copy it into the plugin
cd bridge
dotnet publish -c Release -o out
cp out/AvaloniaPreviewBridge.dll out/Avalonia.Remote.Protocol.dll \
   out/AvaloniaPreviewBridge.runtimeconfig.json out/AvaloniaPreviewBridge.deps.json \
   ../plugin/bridge-bin/

# 1b. Build the decompiler helper (ICSharpCode.Decompiler) and copy it into the plugin
cd ../tools/AvaloniaDecompiler
dotnet publish -c Release -o out
cp out/AvaloniaDecompiler.dll out/ICSharpCode.Decompiler.dll \
   out/AvaloniaDecompiler.runtimeconfig.json out/AvaloniaDecompiler.deps.json \
   ../../plugin/decompiler-bin/
cd ../..

# 2. Build the plugin
cd ../plugin
openidea-plugin build          # cargo build --release --target wasm32-wasip2 + check
# or: cargo build --release --target wasm32-wasip2

# 3. Pack an installable package (unsigned)
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.29.oiplugin
```

To cut a release with an automatically incremented patch version, run from the repository root:

```bash
scripts/release.sh
# signed for publishing:
scripts/release.sh --key ../kingxf.key --publisher kingxf
```

The script increments the patch version (`0.1.0` → `0.1.1` → …) in `plugin/plugin.toml`, `plugin/Cargo.toml` and `plugin/Cargo.lock`, updates package names in the READMEs, runs the tests, builds the Wasm component and writes `dist/kingxf.avalonia-<version>.oiplugin`. If a step fails, the version files are restored.

Installing the CLI:

```bash
cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.62 ide-host --bin openidea-plugin
```

The repository already contains the built `plugin/bridge-bin/*`, `plugin/decompiler-bin/*` and `plugin/dist/plugin.wasm` files, so `openidea-plugin check` / `pack` work without rebuilding.

## Publishing to the OpenIDEA marketplace

The plugin id is `kingxf.avalonia`; the publisher `kingxf` is already registered in [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) (`publishers/kingxf.toml` holds its public key, added in PR #975). To publish an update:

1. Create the publisher key once and keep it secret (already present for this repository as `kingxf.key`):
   ```bash
   openidea-plugin keygen kingxf.key
   ```
2. Bump the version, build and sign (from the repository root; `kingxf.key` is expected at the repository root):
   ```bash
   scripts/release.sh --key ../kingxf.key --publisher kingxf
   ```
   The script increments the patch version automatically and writes `dist/kingxf.avalonia-<version>.oiplugin`.
3. Attach the `.oiplugin` to a GitHub Release of this repository and note its SHA-256.
4. Open a pull request against [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) appending a new `[[versions]]` block (version, package URL, sha256) to `plugins/kingxf.avalonia.toml`. After CI verifies the package, the default marketplace picks it up within about an hour.


## Repository layout

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA plugin (Rust → wasm32-wasip2)
│  ├─ plugin.toml              # manifest: id, permissions, commands, settings, custom editor
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # plugin logic (preview lifecycle, scaffolding, MVVM providers, definition)
│  ├─ src/axaml_diagnostics.rs # inline AXAML checks (AVXAML100/101/102)
│  ├─ src/axaml-schema.json    # embedded control/property/value schema used by diagnostics
│  ├─ src/xaml_values.rs       # attribute-value completion for common enums and booleans
│  ├─ web/index.html           # preview pane page (single file, no external deps)
│  ├─ locales/zh-CN.json       # Simplified Chinese strings for settings and commands
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # prebuilt .NET bridge, embedded into the wasm
│  ├─ decompiler-bin/          # prebuilt type decompiler helper (ICSharpCode.Decompiler), embedded into the wasm
│  └─ dist/plugin.wasm         # built component
├─ bridge/                     # bridge source (C# / .NET 10, Avalonia.Remote.Protocol 12.2.2)
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON handshake, PNG encoder, JSON-line stdio protocol, design fallbacks
├─ sdk/openidea-plugin/        # Rust plugin SDK copied from OpenIDEA v0.1.62 (Apache-2.0)
├─ scripts/release.sh          # bump patch version + test + build + pack
├─ scripts/export-axaml-schema.ps1 # regenerate plugin/src/axaml-schema.json from an Avalonia output folder
├─ tools/AvaloniaDecompiler/   # ICSharpCode.Decompiler helper for Go to Decompiled Source
├─ tools/AvaloniaDesignHostShim/ # design-only Application fallback embedded in the bridge (App.Initialize crash)
├─ tools/AvaloniaSchemaExporter/ # exports the embedded AXAML control schema from an Avalonia output directory
├─ CHANGELOG.md                # bilingual release notes
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## Limitations

- Requires **.NET SDK 10.0+** (`dotnet` on `PATH`, including the .NET 10 runtime for the bundled bridge) and a restored Avalonia project. Live preview needs Debug build output; Go to Definition can resolve types from NuGet packages listed in `obj/project.assets.json` after a restore.
- **Cross-platform**: Windows 10 (22H2) / Windows 11, Linux and macOS are supported. Paths from MSBuild are normalized for Unix separators, `dotnet` is located for the host launch independently of the GUI PATH, and console encodings are guarded on Unix. Verified here with .NET SDK 10.0 and 11.0 on Windows; Linux/macOS use the same platform-neutral bridge and Avalonia's platform-independent `Avalonia.Designer.HostApp`.
- **Tested with Avalonia 12.2.2.** The bridge references `Avalonia.Remote.Protocol 12.2.2`. Avalonia 11.x uses a very similar protocol but has not been verified; if the handshake fails on an older version, change the `Avalonia.Remote.Protocol` version in `bridge/AvaloniaPreviewBridge.csproj` to match the project and rebuild the bridge.
- The preview viewport is chosen by HostApp from the XAML (`d:DesignWidth` / `d:DesignHeight`, default 800×450). Dragging to resize is not supported; use the toolbar zoom percentage (10–800%, default Fit) instead.
- When the design-safe fallback is used (views with DI constructors), code-behind constructors and event handlers are not executed; bindings still work, but events do not fire in the preview.
- Layout is remembered globally per plugin/editor on OpenIDEA builds that include upstream [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) (issue [#12414](https://github.com/l0ng-ai/openidea/issues/12414)); on older 0.1.62 builds the native layout is stored per tab, so selecting Editor Only does not change the default for new AXAML tabs.
- Preview automatically skips a matching `Design.DataContext` whose type lacks a public parameterless constructor. This only affects sample data; source files and runtime data contexts are unchanged.
- Inline AXAML diagnostics and attribute completion use an embedded schema of 188 standard Avalonia controls (about 24,700 properties/events) plus a small list of common attached properties; custom controls, third-party controls, custom attached properties and project types are covered by `axsg-lsp` and the compiler, not by the built-in schema.
- Unsaved AXAML edits are sent directly to the running designer. Changes to C#, compiled resources, or NuGet references still require updated binaries. The preview detects changes to the active Debug build output.
- MVVM completion/validation is a fast text scan, not full semantic analysis. It understands the common `[ObservableProperty]`/`[RelayCommand]` conventions in this document and likely ViewModel files, but it cannot resolve arbitrary generated members from other partial files or complex expressions; Roslyn and `axsg-lsp` remain the source of truth.

## License and acknowledgements

- This repository: MIT (see `LICENSE`).
- `sdk/openidea-plugin`: from OpenIDEA, Apache-2.0 (see `sdk/openidea-plugin/LICENSE`).
- The handshake follows [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider) (MIT) and [Avalonia](https://github.com/AvaloniaUI/Avalonia) (MIT) `Avalonia.Remote.Protocol`; the bridge consumes the protocol package from NuGet.
