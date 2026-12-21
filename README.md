# Avalonia UI for OpenIDEA

English | [简体中文](README.zh-CN.md)

An [OpenIDEA](https://openidea.sh) plugin for [Avalonia](https://avaloniaui.net) development: scaffold Avalonia projects from the official templates, **preview `.axaml` pages live** while you edit, and get lightweight **CommunityToolkit.MVVM** completion and inline validation — the OpenIDEA counterpart of Rider's AvaloniaRider previewer.

- Plugin id: `kingxf.avalonia`
- Target: OpenIDEA `0.1.62` (plugin API 1.25; manifest requires `^1.24`)
- Status: the preview bridge (`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`, including live XAML updates and error reporting) was tested on Windows 11 with .NET SDK 11 and Avalonia 12.2.2; the package passes `openidea-plugin check`. Full in-IDE use requires granting the `process:dotnet` permission in **Settings › Plugins**.

---

## Why the Rider plugin cannot simply be copied

| | AvaloniaRider for Rider | OpenIDEA plugin |
| - | - | - |
| Language | Kotlin (+ a little C# ReSharper backend) | Rust, compiled to a WebAssembly component (`wasm32-wasip2`) |
| API | IntelliJ Platform / Rider SDK (JVM) | OpenIDEA Plugin API (WIT interfaces + capability-based sandbox) |
| Packaging | `.jar` / JetBrains plugin | `.oiplugin` (zip with an Ed25519 signature) |
| Process / network / files | Direct JDK APIs | Host functions only, gated by capabilities such as `process:*`, `net:*`, `fs.*` |

Copying [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider)'s Kotlin code will not run inside OpenIDEA: the runtime is different and so are the extension points (OpenIDEA refuses zips without a `plugin.toml`).

There is one important opening, though: **Avalonia's previewer is a standalone .NET process** — `Avalonia.Designer.HostApp`, shipped inside the `Avalonia` NuGet package your project already references. The IDE plugin only talks to it over a loopback TCP + BSON protocol. That protocol is IDE-agnostic. AvaloniaRider (MIT) documents the handshake in `controlmessages/AvaloniaMessages.kt` and `AvaloniaPreviewerSession.kt`; this plugin reimplements the same handshake in Rust plus a tiny .NET bridge, without copying AvaloniaRider's code.

## How it works

```
┌────────────────────────── OpenIDEA window ──────────────────────────┐
│  .axaml editor tab, split in two:                                   │
│    left  = the normal text editor (unsaved text is previewed too)   │
│    right = "Avalonia Preview" custom editor (web/index.html)        │
│  The same page also runs in the "Avalonia Preview" tool window.     │
│        │ openidea.postMessage({"op":"poll"}) every ~220 ms          │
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
- The web page polls the plugin (`poll` every ~220 ms) instead of waiting for server push: plugin API 1.x is synchronous and has no background-to-UI push channel. Polling also keeps the plugin instance alive while the preview is open.
- Replies are routed by view id: the split editor is `preview-editor` and the tool window is `preview`. A frame is delivered to each mounted view once, and `hello` re-sends the latest frame to a page that just reloaded.
- Rendering is windowless: HostApp sends frame buffers back; no window is shown and no visible desktop is required.

## Features

- **Side-by-side preview by default** — opening any `.axaml` file splits the tab: the text editor on one side, the live Avalonia preview on the other. The tab strip has **Editor Only** / **Editor and Avalonia Preview** / **Avalonia Preview Only** buttons, and the divider can be dragged. Unsaved XAML is previewed as you type.
- **Avalonia Preview tool window** — the same page is also available as a tool window on the right stripe, and the **Avalonia: Preview Current XAML** command reveals it.
- **Current file label** — the preview toolbar shows the basename of the `.axaml` being previewed; hover it for the full path.
- **XAML error reporting** — parse/type errors appear at the bottom of the preview pane; the last good frame stays visible (dimmed) and recovers automatically once fixed.
- **Restart** — a **Restart** button in the preview pane and a toolbar button above the text editor (plus the **Avalonia: Restart Preview** command) force a fresh `dotnet build` and restart the previewer (use it after changing C# code, resources or NuGet packages).
- **Avalonia: New Project…** — creates a project inside the currently open folder with the official `dotnet new` templates (`avalonia.mvvm`, `avalonia.app`, `avalonia.xplat`) and opens it in a new window.
- **New-file templates** — seven Avalonia entries (User Control, Templated Control, Window, Resource Dictionary, Styles, Converter, Multi Converter) are contributed to **Add › File**. The `.axaml` view templates ask for the namespace to write into `x:Class`; C# converter templates infer the namespace from the nearest `.csproj`.
- **CommunityToolkit.MVVM assistance** — in C# and `.axaml`, completion offers `[ObservableProperty]`, `[RelayCommand]`, dependency attributes, generated property/command names (`Name`, `SaveCommand`, `SaveCancelCommand`), generated partial hooks (`OnNameChanged`), and command extension methods (`NotifyCanExecuteChanged()`, `Cancel()`, `ExecuteAsync()`). Inline diagnostics flag a missing `using`, a non-partial view model, unusual field names, unresolved `CanExecute`/`NotifyCanExecuteChangedFor` targets, and command bindings such as `Command="{Binding Save}"` instead of `SaveCommand`.
- Follows the IDE light/dark theme via the `--openidea-*` CSS variables.

## Requirements

- OpenIDEA `0.1.62` or newer (plugin API `^1.24`).
- The .NET SDK available as `dotnet` on `PATH` (tested with .NET SDK 11).
- An Avalonia project that restores and builds (`Avalonia` 12.2.2 tested; see [Limitations](#limitations)).
- The project must be **trusted** (not in Restricted Mode), because plugins may only start processes in trusted projects.

## Installation

### Option A — install a packaged `.oiplugin`

Build the package (see [Build from source](#build-from-source)), then in OpenIDEA open **Settings › Plugins › gear menu › Install Plugin from Package File…** and pick `dist/kingxf.avalonia-0.1.0.oiplugin` (unsigned packages install with a confirmation prompt).

### Option B — link the source folder (development)

```bash
cd plugin
openidea-plugin link
```

Open **Settings › Plugins**, find **Avalonia UI** under *Linked for development*, click **Review Permissions…** and then **Allow**.

### Permissions requested

| Capability | Risk | Why |
| - | - | - |
| `project.read` | Low | Locates the `.csproj` owning the `.axaml`, the project root, new-project scaffolding, and ViewModel files for MVVM completion/validation |
| `editor.read` | Low | Reads the active `.axaml`/C# document (including unsaved edits) for previewing and editor assistance |
| `process:dotnet` | High | Runs `dotnet build`, `dotnet new` and the Avalonia designer previewer |

`process:dotnet` is resolved to the absolute path of `dotnet` on your `PATH` and pinned by content hash; if the executable changes, OpenIDEA asks for approval again.

## Usage

### Preview a page

1. Open an Avalonia project folder in OpenIDEA (make sure `dotnet restore` succeeds, or build once).
2. Open any `.axaml` file — the preview appears beside the code automatically.
3. The first run executes `dotnet build` (seconds to tens of seconds), then starts the previewer and shows the rendered page. Edit the XAML and it refreshes automatically.
4. Use the layout buttons in the tab strip to hide the editor or the preview, or drag the divider. To use a separate pane instead, run **Avalonia: Preview Current XAML** from Find Action (`Ctrl+Shift+A` / `⌘⇧A`) or click the **Avalonia Preview** icon on the right stripe.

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
- **Go to definition / completion / control hints inside `.axaml` do not work**: those are not provided by this plugin. OpenIDEA's `axaml` language definition uses the external `axsg-lsp` language server. Install it once with `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease`, restart OpenIDEA, and make sure the project is trusted and restored. The tool must be on `PATH` as `axsg-lsp`.

### Create a project

1. Open an empty (or any) folder in OpenIDEA.
2. Run **Avalonia: New Project…**, choose a template and enter a project name.
3. The plugin creates the project in that folder and opens it in a new window (it installs `Avalonia.Templates` first if they are missing).

## Build from source

Prerequisites: Rust (with `rustup target add wasm32-wasip2`), .NET SDK 8+, and the `openidea-plugin` CLI v0.1.62.

```bash
# 1. Build the bridge and copy it into the plugin
cd bridge
dotnet publish -c Release -o out
cp out/AvaloniaPreviewBridge.dll out/Avalonia.Remote.Protocol.dll \
   out/AvaloniaPreviewBridge.runtimeconfig.json out/AvaloniaPreviewBridge.deps.json \
   ../plugin/bridge-bin/

# 2. Build the plugin
cd ../plugin
openidea-plugin build          # cargo build --release --target wasm32-wasip2 + check
# or: cargo build --release --target wasm32-wasip2

# 3. Pack an installable package (unsigned)
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.0.oiplugin
```

Installing the CLI:

```bash
cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.62 ide-host --bin openidea-plugin
```

The repository already contains the built `plugin/bridge-bin/*` files and `plugin/dist/plugin.wasm`, so `openidea-plugin check` / `pack` work without rebuilding.

## Publishing to the OpenIDEA marketplace

1. The plugin id is `kingxf.avalonia`; the publisher prefix `kingxf` must match the publisher you sign with.
2. Create your publisher key once and keep it secret:
   ```bash
   openidea-plugin keygen kingxf.key
   ```
3. Build and sign:
   ```bash
   cd plugin
   openidea-plugin build
   openidea-plugin pack . --key ../kingxf.key --publisher kingxf --out ../dist/kingxf.avalonia-0.1.0.oiplugin
   ```
4. Attach the `.oiplugin` to a GitHub Release of this repository and note its SHA-256.
5. Open a pull request against [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins): add `publishers/kingxf.toml` (public key) and `plugins/kingxf.avalonia.toml` (repository, version, package URL, sha256). After CI verifies the package, the default marketplace picks it up within about an hour.

## Repository layout

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA plugin (Rust → wasm32-wasip2)
│  ├─ plugin.toml              # manifest: id, permissions, commands, view, custom editor
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # plugin logic (preview session, polling, scaffolding, MVVM providers)
│  ├─ web/index.html           # preview pane page (single file, no external deps)
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # prebuilt .NET bridge, embedded into the wasm
│  └─ dist/plugin.wasm         # built component
├─ bridge/                     # bridge source (C# / .NET 8, Avalonia.Remote.Protocol 12.2.2)
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON handshake, PNG encoder, JSON-line stdio protocol
├─ sdk/openidea-plugin/        # Rust plugin SDK copied from OpenIDEA v0.1.62 (Apache-2.0)
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## Limitations

- Requires a local .NET SDK (`dotnet` on `PATH`) and a project that builds.
- **Tested with Avalonia 12.2.2 on Windows only.** The bridge references `Avalonia.Remote.Protocol 12.2.2`. Avalonia 11.x uses a very similar protocol but has not been verified; if the handshake fails on an older version, change the `Avalonia.Remote.Protocol` version in `bridge/AvaloniaPreviewBridge.csproj` to match the project and rebuild the bridge.
- The preview viewport is chosen by HostApp from the XAML (`d:DesignWidth` / `d:DesignHeight`, default 800×450). Dragging to resize is not supported; only Fit / 100% zoom.
- Static frames only: clicking and typing inside the preview are not supported.
- When the design-safe fallback is used (views with DI constructors), code-behind constructors and event handlers are not executed; bindings still work, but events do not fire in the preview.
- The split preview applies to every `*.axaml` file, including non-Avalonia XAML files in the same folder; those show an error explaining that no Avalonia `.csproj` owns the file. AvaloniaRider features such as theme switching, runnable-assembly selection, debug-previewer and interactive preview are not implemented.
- After changing C# code, press **Restart** (or run **Avalonia: Restart Preview**) to rebuild. Pure XAML edits need no restart.
- MVVM completion/validation is a fast text scan, not full semantic analysis. It understands the common `[ObservableProperty]`/`[RelayCommand]` conventions in this document and likely ViewModel files, but it cannot resolve arbitrary generated members from other partial files or complex expressions; Roslyn and `axsg-lsp` remain the source of truth.
- The first `dotnet build` runs synchronously inside one plugin call, bounded by the 60-second task limit. Very large first-time restores may time out — run `dotnet build` in a terminal once beforehand.

## License and acknowledgements

- This repository: MIT (see `LICENSE`).
- `sdk/openidea-plugin`: from OpenIDEA, Apache-2.0 (see `sdk/openidea-plugin/LICENSE`).
- The handshake follows [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider) (MIT) and [Avalonia](https://github.com/AvaloniaUI/Avalonia) (MIT) `Avalonia.Remote.Protocol`; the bridge consumes the protocol package from NuGet.
