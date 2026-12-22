# Avalonia UI for OpenIDEA

English | [简体中文](README.zh-CN.md)

An [OpenIDEA](https://openidea.sh) plugin for [Avalonia](https://avaloniaui.net) development: scaffold Avalonia projects from the official templates, create paired `.axaml`/`.axaml.cs` files with inferred namespaces, **preview `.axaml` pages live** while you edit, and get lightweight **CommunityToolkit.MVVM** completion and inline validation — the OpenIDEA counterpart of Rider's AvaloniaRider previewer.

- Plugin id: `kingxf.avalonia`
- Target: OpenIDEA `0.1.62` (plugin API 1.25; manifest requires `^1.24`)
- Status: supports Windows 10 (22H2) / Windows 11, Linux and macOS with .NET SDK 10.0 or newer. The preview bridge (`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`, including live XAML updates, interactive input and error reporting) was tested with .NET SDK 10.0 and 11.0 and Avalonia 12.2.2 on Windows; the package passes `openidea-plugin check`. Full in-IDE use requires granting the `process:dotnet` permission in **Settings › Plugins**.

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
│  "Avalonia Preview" plugin web tab (web/index.html), opened beside  │
│  it in the right editor group (layout remembered globally)          │
│        │ openidea.postMessage({"op":"poll"}) every ~70 ms           │
│        ▼                                                            │
│  Rust plugin (WASM) — reads the editor's .axaml, runs dotnet build, │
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
- The web page polls the plugin (`poll` every ~70 ms while visible) instead of waiting for server push: plugin API 1.x is synchronous and has no background-to-UI push channel. Polling also keeps the plugin instance alive while the preview tab is visible.
- The preview is a plugin-managed web tab (`[[contributes.webTabs]]`): the plugin opens, relocates and closes it based on the focused `.axaml` editor, the **Enable live preview** setting and the saved layout (`preview-layout.txt` in the plugin directory). Messages and frames use `post-tab-message`; `hello` re-sends the latest frame to a page that just loaded.
- Rendering is windowless: HostApp sends frame buffers back; no window is shown and no visible desktop is required.

## Features

- **Preview tab with global layout memory** — opening or focusing any `.axaml` file opens an **Avalonia Preview** plugin tab in the editor group to the right automatically; unsaved XAML is previewed as you type. The preview toolbar has **Editor** / **Split** / **Preview** buttons (also **Avalonia: Preview Layout…**), and every choice is saved globally in the plugin directory: new tabs, other projects, new windows and restarts all use the last layout. **Editor** closes the preview tab so the right area disappears completely.
- **Current file label** — the preview toolbar shows the basename of the `.axaml` being previewed; hover it for the full path.
- **XAML error reporting** — parse/type errors appear at the bottom of the preview pane; the last good frame stays visible (dimmed) and recovers automatically once fixed.
- **Preview on/off switch** — in **Settings › Plugins › Avalonia UI** turn **Enable live preview** off, or run **Avalonia: Preview Settings…**, or click **Settings** in the preview toolbar. The preview tab closes immediately (no preview area remains on the right), all previewer processes and `dotnet build` stop, and no preview or XAML errors are shown; completion, diagnostics, Go to Definition, new files, new projects and `axsg-lsp` keep working. Turn the switch back on, then focus an `.axaml` file or run **Avalonia: Preview Current XAML** to reopen the preview in the saved layout.
- **Interactive preview** — clicks, dragging, mouse wheel, typing, IME composition and keyboard navigation inside the preview are forwarded to Avalonia's remote input pipeline (`PointerMoved/Pressed/Released`, `Scroll`, `Key`, `TextInput`), so buttons, text boxes, lists and commands respond exactly as in the running app. Click inside the preview to give it keyboard focus; the frame outline highlights while it is focused.
- **Automatic page switching** — opening or switching to another `.axaml` tab immediately renders that page in the panes that show it (including in a second project window), without pressing **Restart**. Background or hidden preview pages no longer poll the plugin, so they cannot take the previewer away from the active page.
- **Restart** — the **Restart** button in the preview toolbar (plus the **Avalonia: Restart Preview** command) forces a fresh `dotnet build` and restart the previewer (use it after changing C# code, resources or NuGet packages).
- **Avalonia: New Project…** — creates a project inside the currently open folder with the official `dotnet new` templates (`avalonia.mvvm`, `avalonia.app`, `avalonia.xplat`) and opens it in a new window. On a .NET 10 SDK it passes `-f net10.0` so the template does not default to `net11.0`; on newer SDKs the template's own default is used.
- **Avalonia menu** — right-click in the Project view and open the **Avalonia** submenu to reach every Avalonia action: **New User Control**, **New Window**, **Preview Current XAML**, **Preview Layout…**, **Restart Preview**, **Preview Settings…** and **New Project…**.
- **Paired view files** — choose **Avalonia › New User Control** or **Avalonia › New Window**. The plugin creates both `Name.axaml` and `Name.axaml.cs`, infers the namespace from the nearest `.csproj` `RootNamespace` plus the folder path, and opens the XAML file. No namespace prompt is needed.
- **New-file templates** — five single-file entries (Templated Control, Resource Dictionary, Styles, Converter, Multi Converter) are contributed to **Add › File**. C# templates infer the namespace from the nearest `.csproj`.
- **Auto-installed XAML language server** — on startup the plugin checks for `XamlToCSharpGenerator.LanguageServer.Tool` and installs it with `dotnet tool install --global … --prerelease` when needed, then asks you to restart OpenIDEA so `axsg-lsp` is discovered.
- **CommunityToolkit.MVVM assistance** — in C# and `.axaml`, completion offers `[ObservableProperty]`, `[RelayCommand]`, dependency attributes, generated property/command names (`Name`, `SaveCommand`, `SaveCancelCommand`), generated partial hooks (`OnNameChanged`), and command extension methods (`NotifyCanExecuteChanged()`, `Cancel()`, `ExecuteAsync()`). Inline diagnostics flag a missing `using`, a non-partial view model, unusual field names, unresolved `CanExecute`/`NotifyCanExecuteChangedFor` targets, and command bindings such as `Command="{Binding Save}"` instead of `SaveCommand`.
- **Case-insensitive completion in `.axaml` and C#** — on activation for an Avalonia project, the plugin adds `[editor.completion] matchCase = false` to the project's `.openidea/settings.toml` (preserving existing comments and keys). OpenIDEA applies it immediately, so Roslyn, `axsg-lsp` and plugin suggestions all match regardless of letter case: `open` suggests `OpenWebUrlCommand`, `but` suggests `Button`, and `string` suggests `String` in C#.
- **Ctrl+click navigation in `.axaml`** — Go to Definition on a binding member (generated or handwritten ViewModel properties/commands), an event handler, `x:Class`/`x:DataType` types, or a `StaticResource`/`x:Name` reference jumps to its C# declaration. Avalonia control tags and attributes (`Button`, `Command`, `Click`, `Grid.Row`,…) are **decompiled to real C# source** from the project's referenced assemblies with ILSpy's `ICSharpCode.Decompiler` and opened at the clicked type/member — like Rider's decompiled navigation. The first click on a type opens the generated signature stub immediately and queues the decompilation in the background; the decompiled file opens automatically a moment later and is cached in the plugin directory, so later clicks jump straight to the real decompiled source. The metadata-as-source stub remains the fallback when no build output is available.
- Follows the IDE light/dark theme via the `--openidea-*` CSS variables.

## Requirements

- OpenIDEA `0.1.62` or newer (plugin API `^1.24`).
- **.NET SDK 10.0 or newer**, available as `dotnet` on `PATH` (tested with .NET SDK 10.0.203 and 11.0.100). The bundled bridge targets `net10.0` and rolls forward to newer .NET runtimes.
- **OS**: Windows 10 (22H2) or Windows 11, Linux (x64 / arm64), or macOS (Intel / Apple Silicon).
- An Avalonia project that restores and builds (`Avalonia` 12.2.2 tested; see [Limitations](#limitations)).
- The project must be **trusted** (not in Restricted Mode), because plugins may only start processes in trusted projects.

## Installation

### Option A — install a packaged `.oiplugin`

Build the package (see [Build from source](#build-from-source)), then in OpenIDEA open **Settings › Plugins › gear menu › Install Plugin from Package File…** and pick `dist/kingxf.avalonia-0.1.9.oiplugin` (unsigned packages install with a confirmation prompt).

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
| `process:dotnet` | High | Runs `dotnet build`, `dotnet new`, the Avalonia designer previewer, and installs `axsg-lsp`                  |
| `events`         | Low  | Follows the focused/opened `.axaml` editor to open and update the preview tab, and reacts to the **Enable live preview** setting |

OpenIDEA asks for these capabilities once, when you install the package or allow a linked development copy. The approval is remembered: later updates that keep the same capability list reuse it without prompting, and rebuilding/reloading a linked copy in place keeps its per-folder grant. Approval is requested again when a future version adds a capability (this release adds `events`, so OpenIDEA asks once), or when the resolved `dotnet` executable changes — `process:dotnet` is resolved to the absolute path of `dotnet` on your `PATH` and pinned by content hash. A plugin manifest cannot grant itself capabilities, so OpenIDEA always asks for explicit consent to high-risk capabilities such as `process:dotnet` and `project.write`.

## Usage

### Preview a page

1. Open an Avalonia project folder in OpenIDEA (make sure `dotnet restore` succeeds, or build once).
2. Open any `.axaml` file — the preview appears beside the code automatically.
3. The first run executes `dotnet build` (seconds to tens of seconds), then starts the previewer and shows the rendered page. Edit the XAML and it refreshes automatically.
4. Use the **Editor / Split / Preview** buttons in the preview toolbar (or **Avalonia: Preview Layout…**) to hide the preview tab, keep it beside the editor, or show it in the editor group. The choice is remembered globally. After **Editor** closed the tab, run **Avalonia: Preview Current XAML** or **Avalonia: Preview Layout…** to bring it back; turning off **Enable live preview** also closes the tab and stops the previewer.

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
- **"Error during IL verification: Stack underflow at 0000: newobj"**: the `x:Class` type of that view has no parameterless constructor (typical for DI-created views). Avalonia's runtime XAML compiler needs one. The bridge automatically retries with a design-safe copy of the XAML (without `x:Class` and event-handler attributes), so the page still renders; code-behind handlers are not executed in that fallback. You can also add a design-time parameterless constructor to the view yourself.
- **`.axaml` completion / navigation still misses some items**: controls, properties and other XAML metadata come from the external `axsg-lsp` language server; the plugin installs it automatically at startup when `dotnet` is available. If installation failed, run `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease` manually, restart OpenIDEA, and make sure the project is trusted and restored. Bindings to ViewModel members (including `[ObservableProperty]`/`[RelayCommand]` output), event handlers, `x:Class`/`x:DataType` types and `StaticResource`/`x:Name` references are resolved by this plugin directly. Control types/attributes are served from the plugin's embedded Avalonia metadata index (generated from the referenced Avalonia assemblies) as `AvaloniaMetadata-*.cs` files under the plugin's private data directory; if OpenIDEA shows a chooser with two targets, pick the generated file. The plugin also sets `[editor.completion] matchCase = false` in the project's `.openidea/settings.toml` so completion from every source ignores case; if you prefer case-sensitive completion, set it back to `true` in Settings.

### Create Avalonia view files

1. In the Project view, right-click the folder where the view should live.
2. Choose **Avalonia › New User Control** or **Avalonia › New Window**.
3. Enter only the class name (for example `LoginView`). The plugin generates `LoginView.axaml` and `LoginView.axaml.cs` in that folder, using the nearest `.csproj` `RootNamespace` plus the folder path as the namespace, then opens the XAML file.

Because this release adds `project.write`, OpenIDEA will ask for approval once after you install it. Click **Allow** and reload the window; later updates with the same capability list reuse that grant.

### Create a project

1. Open an empty (or any) folder in OpenIDEA.
2. Run **Avalonia: New Project…**, choose a template and enter a project name.
3. The plugin creates the project in that folder and opens it in a new window (it installs `Avalonia.Templates` first if they are missing).

## Build from source

Prerequisites: Rust (with `rustup target add wasm32-wasip2`), .NET SDK 10.0+, and the `openidea-plugin` CLI v0.1.62.

```bash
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
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.9.oiplugin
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

1. The plugin id is `kingxf.avalonia`; the publisher prefix `kingxf` must match the publisher you sign with.
2. Create your publisher key once and keep it secret:
   ```bash
   openidea-plugin keygen kingxf.key
   ```
3. Bump the version, build and sign (from the repository root; `kingxf.key` is expected at the repository root):
   ```bash
   scripts/release.sh --key ../kingxf.key --publisher kingxf
   ```
   The script increments the patch version automatically and writes `dist/kingxf.avalonia-<version>.oiplugin`.
4. Attach the `.oiplugin` to a GitHub Release of this repository and note its SHA-256.
5. Open a pull request against [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins): add `publishers/kingxf.toml` (public key) and `plugins/kingxf.avalonia.toml` (repository, version, package URL, sha256). After CI verifies the package, the default marketplace picks it up within about an hour.

## Updating the Avalonia metadata index

`plugin/src/avalonia_metadata.json` is baked into the Wasm and ships inside every `.oiplugin` release. **Users never run a generator or install anything by hand**: updating the plugin delivers the new index together with the plugin code.

The index is generated from the Avalonia assemblies referenced by a built project (currently Avalonia 12.2.2, 2,104 public types). When Avalonia changes its public API, regenerate it and cut a new plugin release:

```bash
# Build any Avalonia program once, then point to its output (or a NuGet lib/netX.Y folder)
scripts/generate-avalonia-metadata.sh path/to/MyApp/bin/Release/net10.0
scripts/release.sh
```

Version notes:

- The shipped index is a snapshot/superset of the public Avalonia API. Projects using Avalonia 11.x or another 12.x build keep working for unchanged types and members; a newly added control or property is absent until the index is regenerated and a new plugin release is published.
- Member signatures in the generated stubs reflect the snapshot (12.2.2), not necessarily the project's exact Avalonia version; navigation still targets the matching type/member name.
- Regeneration is done at plugin release time only. If exact per-project Avalonia versions become necessary, a future version can call `tools/AvaloniaMetadataGenerator` per project at activation and cache the result, but the current release-time snapshot keeps startup and click latency near zero.

## Repository layout

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA plugin (Rust → wasm32-wasip2)
│  ├─ plugin.toml              # manifest: id, permissions, commands, settings, web tab
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # plugin logic (preview session, polling, scaffolding, MVVM providers, definition)
│  ├─ src/avalonia_metadata.json # Avalonia API metadata index for metadata-as-source navigation
│  ├─ web/index.html           # preview pane page (single file, no external deps)
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # prebuilt .NET bridge, embedded into the wasm
│  ├─ decompiler-bin/          # prebuilt type decompiler helper (ICSharpCode.Decompiler), embedded into the wasm
│  └─ dist/plugin.wasm         # built component
├─ bridge/                     # bridge source (C# / .NET 10, Avalonia.Remote.Protocol 12.2.2)
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON handshake, PNG encoder, JSON-line stdio protocol
├─ sdk/openidea-plugin/        # Rust plugin SDK copied from OpenIDEA v0.1.62 (Apache-2.0)
├─ scripts/release.sh          # bump patch version + test + build + pack
├─ scripts/generate-avalonia-metadata.sh # rebuild the embedded Avalonia API index
├─ tools/AvaloniaMetadataGenerator/      # .NET reflection generator for the metadata JSON
├─ tools/AvaloniaDecompiler/             # ICSharpCode.Decompiler helper for Go to Decompiled Source
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## Limitations

- Requires **.NET SDK 10.0+** (`dotnet` on `PATH`, including the .NET 10 runtime for the bundled bridge) and a project that builds.
- **Cross-platform**: Windows 10 (22H2) / Windows 11, Linux and macOS are supported. Paths from MSBuild are normalized for Unix separators, `dotnet` is located for the host launch independently of the GUI PATH, and console encodings are guarded on Unix. Verified here with .NET SDK 10.0 and 11.0 on Windows; Linux/macOS use the same platform-neutral bridge and Avalonia's platform-independent `Avalonia.Designer.HostApp`.
- **Tested with Avalonia 12.2.2.** The bridge references `Avalonia.Remote.Protocol 12.2.2`. Avalonia 11.x uses a very similar protocol but has not been verified; if the handshake fails on an older version, change the `Avalonia.Remote.Protocol` version in `bridge/AvaloniaPreviewBridge.csproj` to match the project and rebuild the bridge.
- The preview viewport is chosen by HostApp from the XAML (`d:DesignWidth` / `d:DesignHeight`, default 800×450). Dragging to resize is not supported; only Fit / 100% zoom.
- When the design-safe fallback is used (views with DI constructors), code-behind constructors and event handlers are not executed; bindings still work, but events do not fire in the preview.
- The preview tab opens automatically for `.axaml` files, including non-Avalonia XAML files in the same folder; those show an error explaining that no Avalonia `.csproj` owns the file. AvaloniaRider features such as theme switching, runnable-assembly selection and debug-previewer are not implemented.
- **Preview Only** shows the preview tab in the active editor group with focus; the text editor tab stays available as another tab in that group (OpenIDEA has no plugin API to hide editor tabs).
- The preview tab opens when OpenIDEA reports the focused `.axaml` editor (`editor-focused` / `file-opened` events). If the preview is closed after a plugin/host reload, click the `.axaml` tab or run **Avalonia: Preview Current XAML**.
- After changing C# code, press **Restart** (or run **Avalonia: Restart Preview**) to rebuild. Pure XAML edits need no restart.
- MVVM completion/validation is a fast text scan, not full semantic analysis. It understands the common `[ObservableProperty]`/`[RelayCommand]` conventions in this document and likely ViewModel files, but it cannot resolve arbitrary generated members from other partial files or complex expressions; Roslyn and `axsg-lsp` remain the source of truth.
- The first `dotnet build` runs synchronously inside one plugin call, bounded by the 60-second task limit. Very large first-time restores may time out — run `dotnet build` in a terminal once beforehand.

## License and acknowledgements

- This repository: MIT (see `LICENSE`).
- `sdk/openidea-plugin`: from OpenIDEA, Apache-2.0 (see `sdk/openidea-plugin/LICENSE`).
- The handshake follows [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider) (MIT) and [Avalonia](https://github.com/AvaloniaUI/Avalonia) (MIT) `Avalonia.Remote.Protocol`; the bridge consumes the protocol package from NuGet.
