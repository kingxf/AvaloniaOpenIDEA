# Changelog / 更新日志

All notable changes to **Avalonia UI for OpenIDEA** (`kingxf.avalonia`).

本文件记录 **Avalonia UI for OpenIDEA**（`kingxf.avalonia`）的重要变更。当前已发布版本以仓库 Tag 和 GitHub Release 为准。

---

## v0.1.30 — Toolbar startup-project dropdown / 工具栏启动项目下拉框

- Workspaces with several launchable projects (executable .NET Exe/WinExe projects, including stock xplat Browser heads on the WebAssembly SDK) now offer a **startup-project dropdown in the preview toolbar**, left of **Settings**: `avalonia.xplat` solutions mix a shared library holding the `.axaml` files with Desktop, Browser, Android and iOS heads, and only the Desktop head can feed the windowless designer preview. The choice is remembered per workspace; when exactly one Desktop candidate exists among the relevant projects it is auto-selected silently, and until a choice is made the pane waits with a "Choose the preview startup project in the toolbar" status instead of erroring. The live preview starts only from a Desktop-type project — selecting a Browser/Android/iOS head shows an explanatory hint in the preview pane pointing at the dropdown.
- 工作区存在多个可启动项目（Exe/WinExe 可执行项目，含 WebAssembly SDK 的 xplat Browser 头项目）时，预览工具栏 **Settings 按钮左侧**会出现启动项目下拉框：`avalonia.xplat` 解决方案把 `.axaml` 文件放在共享类库里，由 Desktop、Browser、Android、iOS 头项目共同引用，只有 Desktop 头项目能驱动无窗口设计器预览。选择结果按工作区记住；相关项目中恰好只有一个 Desktop 候选时静默自动选中，未做选择前面板显示「在工具栏选择预览启动项目」状态而不报错。实时预览只从 Desktop 类型项目启动——选择 Browser/Android/iOS 头项目时，预览面板会显示指向下拉框的说明提示。

## v0.1.29 — 2026-12-24 — AXAML editor performance / AXAML 编辑性能

- Enum and boolean suggestions are scoped to quoted values. Idle previews poll less often. Ordinary AXAML completion and diagnostics avoid starting a ViewModel scan.
- Preview now yields to editing: while completion, diagnostics or navigation observe document changes, preview polling is skipped and the page polls slower; XAML updates wait for a typing pause before rendering (default 800 ms, adjustable).
- Preview waits for valid XAML: while the embedded AXAML checks report errors (half-typed tags, attribute names or values), the last good frame stays on screen with a status hint and broken intermediate states are not rendered; the preview refreshes automatically once the document is valid again.
- Preview toolbar zoom is a percentage input (10%–800%, default Fit) with a Fit button for automatic sizing, in addition to the previous Fit / 100% behavior.
- Prism/DI apps whose `App.Initialize`/`CreateShell` crashes in the designer (for example resolving a window that needs a live top level) now preview through a design-only host shim that loads the real `App.axaml` styles without running the app shell. HostApp output on Windows is decoded with the system OEM code page, so Chinese paths and error messages are no longer garbled.
- AXAML completion is faster and less dependent on `axsg-lsp`: the embedded schema now covers 188 standard Avalonia controls (~24,700 properties/events) and is preloaded at startup; properties, events and common attached properties are suggested immediately (with `Name="$0"` snippets), and enum/boolean value rules are shared across all controls so standard Avalonia enum values also complete on custom or prefixed controls. Attribute-name and value lists are reported as incomplete to the host (`completion_list`), so typing further in the same word asks only this plugin and skips the language-server round-trip. A background ViewModel index lists up to `editor.scanFileLimit` C# files (default 20,000, max 100,000) once and scans ViewModel-like files in short timer slices, pausing while you type; focused binding completion reads only the current view's ViewModel files on demand. Event quick fixes skip parsing the whole document when the selection is not on an empty attribute, and repeated C# provider calls for the same document version reuse the cached scan.
- 枚举和布尔候选仅在引号内提供。预览静止时降低轮询频率，普通 AXAML 补全和行内诊断跳过 ViewModel 磁盘扫描。
- 预览让位于编辑：当补全、诊断或跳转观察到文档变化时，跳过预览轮询并让预览页面降低轮询频率；XAML 更新会等待停止输入一段时间后再渲染（默认 800 毫秒，可调整）。
- 预览等待 XAML 有效后再刷新：内嵌 AXAML 检查报告错误时（标签、属性名或属性值尚未输完），预览区保留上一帧正常画面并显示状态提示，不渲染半成品；文档恢复有效后自动刷新预览。
- 预览工具栏缩放改为百分比输入框（10%–800%，默认「适应窗口」），并保留「适应窗口」按钮用于恢复自动缩放。
- Prism/依赖注入应用如果在设计器里因 `App.Initialize`/`CreateShell` 崩溃（例如解析需要真实窗口的 MainWindow），现在会改用设计期宿主 shim 预览：只加载真实 `App.axaml` 样式、不执行应用外壳初始化。Windows 下 HostApp 输出按系统 OEM 代码页解码，中文路径和错误信息不再乱码。
- AXAML 补全更快、更少依赖 `axsg-lsp`：内嵌 schema 扩展为 188 个标准 Avalonia 控件（约 24700 个属性/事件），并在启动时预热；属性、事件和常见附加属性直接即时返回（可插入 `Name="$0"` 片段），枚举/布尔取值规则在所有控件间共享，因此自定义或带前缀控件上的标准 Avalonia 枚举值也能补全。属性名与属性值补全会声明 `incomplete`（`completion_list`），同一单词内继续输入时宿主只询问本插件，跳过语言服务器往返。后台 ViewModel 索引只列出一次 C# 文件（上限 `editor.scanFileLimit`，默认 20000、最大 100000），再用短定时器时间片扫描 ViewModel 类文件并在输入时暂停；当前视图的绑定补全按需只读取对应 ViewModel 文件。事件快速修复在光标不在空属性值时跳过整份文档解析；同一文档版本重复触发 C# 提供器时复用已扫描缓存。

## v0.1.28 — AXAML completion / AXAML 补全

- Lists Avalonia events and offers a quick fix to generate and bind a code-behind handler. Enum and boolean choices can be selected while completing the property name or in its empty value.
- 补全 Avalonia 事件，并通过快速修复生成和绑定后台处理方法。布尔和枚举值可在补全属性名时直接选取，也可在属性值为空时补全。

## v0.1.27 — AXAML navigation / AXAML 定义跳转

- Navigate from event attributes to code-behind handlers and from qualified Setter properties to ILSpy-decompiled declarations.
- 支持从事件属性跳到后台处理方法，也支持按 XML 命名空间定位 Setter 附加属性并打开 ILSpy 反编译源码。

## v0.1.26 — Decompiled C# navigation / 反编译 C# 多层跳转

- Go to Definition now remains active inside generated decompiled C# files. Types, inherited members, constructors and object references can continue resolving through additional decompiled source files until no target can be found.
- 反编译 C# 文件现在继续支持 Go to Definition。类、继承成员、构造函数和对象引用可以继续跳转到下一层反编译源码，直到没有可解析目标。

## v0.1.25 — Preview fix / 预览修复

- Recover from the XamlX constructor stack-underflow error using a preview-only copy, including aliased `x:Class` and custom root controls with a constructible base. The status bar identifies a fallback; other errors still pause until manual Retry.
- 修复 XamlX 构造函数栈下溢导致的预览失败，支持别名形式的 `x:Class`，以及有可构造基类的自定义根控件。回退成功时在状态栏标注；其他错误仍暂停，等待手动重试。

## v0.1.24 — 2026-12-23

[English](#english--whats-new-in-0124) · [简体中文](#简体中文--0124-更新内容与新功能)

### English — What's new in 0.1.24

0.1.24 is a large update over 0.1.10. The live preview returns to the native AXAML editor split pane (the temporary plugin web-tab preview from 0.1.8–0.1.10 is removed), and adds reliable preview lifecycle handling, design-time fallbacks, inline AXAML checks, attribute-value completion, a Simplified Chinese interface, new performance settings, and documented decompiled navigation.

#### New features

- **Native split-pane preview for `.axaml` files** — the preview is again a document-bound `customEditors` split pane in the AXAML editor. Use OpenIDEA's own **Editor Only / Editor and Preview / Preview Only** buttons in the editor header. The preview toolbar shows the active file name and live status, plus **Settings**, **Fit / 100% zoom**, and **Restart / Retry**. Unsaved AXAML edits are sent straight to Avalonia's designer, switching AXAML tabs re-renders automatically with one reused previewer host, hidden panes stop polling, and pointer, wheel, keyboard and IME input drive the running controls.
- **Reliable preview lifecycle** — preview never compiles the project: it evaluates MSBuild properties only and renders from existing Debug output. Without output it shows a **Waiting for build output** placeholder and starts automatically once the DLL, `.runtimeconfig.json` and `.deps.json` exist. Replaced build output is detected and the preview restarts with the new build; failures are tracked per AXAML file and pause automatic retries until you click **Retry**; errors include line/column details, previewer stderr tails, a configurable render timeout, and a .NET runtime hint when the previewer process exits.
- **Design-time fallbacks**
  - A `Design.DataContext` whose type has no public parameterless constructor is omitted from the preview copy only (source code is untouched); the status bar reports the skipped type.
  - If a view with a DI constructor triggers `Error during IL verification: Stack underflow at 0000: newobj` when Avalonia's runtime XAML compiler instantiates `x:Class`, clicking **Retry** loads a design-safe copy without `x:Class` and event-handler attributes so the page still renders.
  - AXAML inside a **class library** is previewed by locating the single desktop executable project that directly references it; missing or ambiguous startup projects produce actionable messages.
  - On Windows the preview runs from an **isolated copy** of the build output so it no longer locks DLLs that the next build needs to replace.
- **Inline AXAML diagnostics** (no build required) — error squiggles and messages for XML syntax errors (`AVXAML100`), unknown properties/events on about 40 common Avalonia controls (`AVXAML101`, backed by an embedded control schema), and invalid enum, boolean, numeric and attached-property values (`AVXAML102`, e.g. `HorizontalAlignment`, `Grid.Row`, `Width="Auto"`). Toolkit command bindings are also checked (`AVXAML001`/`AVXAML002`, such as `Command="{Binding Save}"` → `SaveCommand`). Messages follow the IDE language (English or Simplified Chinese).
- **Attribute-value completion in `.axaml`** — inside quotes, Basic Completion (usually `Ctrl+Space`) offers values for common enums and booleans: `HorizontalAlignment`, `VerticalAlignment`, `Orientation`, `DockPanel.Dock`, `FlowDirection`, `ScrollBarVisibility`, `TextAlignment`, `TextWrapping`, `Stretch`, `StretchDirection`, `WindowState`, common boolean properties, attached properties, and `x:CompileBindings`. Matching is case-insensitive (`cen` → `Center`) and replaces the whole value without touching the quotes; bindings, markup extensions, comments and text content are ignored.
- **Simplified Chinese UI** — plugin settings, preview toolbar, status messages, placeholders and AXAML diagnostics follow the OpenIDEA interface language (new `plugin/locales/zh-CN.json`).
- **Performance and resource settings** — new settings under **Settings › Plugins › Avalonia UI**:
  - `preview.pollIntervalMs` (default 70, 50–1000)
  - `preview.backgroundPollIntervalMs` (default 750, 250–5000)
  - `preview.xamlDebounceMs` (default 180, 50–1000)
  - `preview.outputCheckIntervalMs` (default 700, 100–5000)
  - `preview.idleTimeoutSeconds` (default 5, 1–120) — idle previewers are stopped and restarted from existing output on demand
  - `preview.renderTimeoutSeconds` (default 30, 5–180)
  - `editor.scanFileLimit` (default 300, 50–2000)
- **Go to Definition with API documentation** — decompiled C# files are now named `AvaloniaDecompiled-docs-<Type>.cs` and include XML documentation comments when the library ships them. Older undocumented cache files are discarded and regenerated automatically. The decompiler helper also reads `obj/project.assets.json` and NuGet package folders, so Avalonia types can resolve after `restore` even without a build output (build output is still preferred). Background decompilation now runs in a host task, exposes failures as notifications, and writes a diagnostic trace to `decompile-trace.log` in the plugin data directory.
- **Global layout memory (upstream)** — the temporary `host-patches/` patch has been retired: OpenIDEA merged the generic implementation in [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) (issue [#12414](https://github.com/l0ng-ai/openidea/issues/12414)). Builds with that change remember the last Editor Only / Split / Preview Only choice per plugin/editor and use it as the default layout for newly opened files; explicit per-tab choices stay in effect.
- **Scaffolding polish** — **Avalonia: New Project…** now offers a template picker (`avalonia.mvvm`, `avalonia.app`, `avalonia.xplat`), prompts for the project name, installs `Avalonia.Templates` when missing, and passes `-f net10.0` on .NET 10 SDKs. `scripts/export-axaml-schema.ps1` regenerates the embedded AXAML control schema from an Avalonia build output.

#### Changes and fixes

- Removed the temporary plugin **web-tab preview** (`[[contributes.webTabs]]`) and the `Avalonia: Preview Layout…` command introduced in 0.1.8–0.1.10; preview is once again the native AXAML editor split pane.
- Turning **Enable live preview** off now stops rendering, previewer processes and caches; the native pane stays available and shows a "Preview is disabled" card with an **Open Preview Settings** button. Use **Editor Only** to hide the pane.
- Preview and **Retry** never run `dotnet build`; they only evaluate MSBuild properties. Build the startup project in OpenIDEA when output is missing.
- Preview tabs now reuse one previewer host when switching AXAML pages, stop sessions when moving to a non-AXAML editor, reap idle previewers, and cache the last frame per file.
- Fixed Go to Definition first-click queueing (queue is now created before slow local lookups and the timer is re-armed from events/polls), made failures visible, and invalidated old decompiled caches so documentation is included.
- Cleaned up preview saving/locking behavior on Windows with an isolated output copy.
- Added `roxmltree 0.21.1` for AXAML diagnostics.

#### Upgrade notes

- **Preview moved back to the native split pane.** Layout choice (Editor Only / Split / Preview Only) is stored per editor tab by OpenIDEA 0.1.62; releases that include upstream [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) remember it per plugin/editor for new tabs (the temporary `host-patches/` patch has been removed).
- **Permissions** are unchanged from 0.1.8–0.1.10 (`project.read`, `project.write`, `editor.read`, `process:dotnet`, `events`); upgrading keeps your existing grant.
- **Requirements** are unchanged: OpenIDEA `0.1.62` (plugin API `^1.24`), .NET SDK 10.0+, Windows 10 (22H2)/11, Linux or macOS, and a trusted, restored Avalonia project.
- Go to Definition now needs a `restore` (or built output) rather than a successful build; the first Ctrl+Click on a type may take a moment while its decompiled file is generated, then opens instantly from cache.

---

### 简体中文 — 0.1.24 更新内容与新功能

0.1.24 是相对 0.1.10 的一次大幅更新：实时预览回到 **AXAML 编辑器原生分栏**（移除 0.1.8–0.1.10 的临时 Web 标签页预览方案），并新增可靠的预览生命周期管理、设计期回退、AXAML 行内诊断、属性值补全、简体中文界面、性能设置，以及带 API 文档注释的反编译跳转。

#### 新功能

- **`.axaml` 原生分栏预览** — 预览重新作为文档绑定的 `customEditors` 分栏显示在 AXAML 编辑器中，直接使用 OpenIDEA 编辑器标题栏自带的 **Editor Only / Editor and Preview / Preview Only** 按钮切换。预览工具栏显示当前文件名与实时状态，并提供 **设置**、**适应窗口 / 100% 缩放**、**重新启动 / 重试**。未保存的 AXAML 改动直接发给 Avalonia 设计器；切换 AXAML 标签页时复用同一个预览宿主自动重绘；不可见的面板停止轮询；鼠标、滚轮、键盘和输入法输入都会驱动运行中的控件。
- **可靠的预览生命周期** — 预览**不再编译项目**，只通过 `dotnet msbuild -getProperty` 评估项目属性并复用已有 Debug 输出。没有输出时显示「等待构建产物」占位提示，DLL、`.runtimeconfig.json` 和 `.deps.json` 就绪后自动开始渲染。检测到构建产物被替换时会用新产物重启预览；错误按 AXAML 文件独立记录，出错后暂停自动重试，修复后点击 **Retry** 再试；错误信息包含行列位置、预览进程 stderr 尾部、可配置的渲染超时，以及预览进程退出时的 .NET 运行时提示。
- **设计期回退**
  - `Design.DataContext` 的类型没有公开无参构造函数时，只在预览副本中省略该设计期数据上下文（不修改源文件），状态栏会提示被跳过的类型。
  - 使用依赖注入构造函数的视图触发 `Error during IL verification: Stack underflow at 0000: newobj` 时，点击 **重试** 会用去掉 `x:Class` 和事件处理器属性的设计安全副本渲染，页面仍可显示。
  - **类库**中的 AXAML：自动查找唯一一个直接引用该类库的桌面可执行项目并作为预览宿主；缺少或有多个候选时会给出明确提示。
  - Windows 下预览使用构建输出的**隔离副本**，不再占用 `bin` 中的 DLL，后续重新构建不会被锁文件阻塞。
- **AXAML 行内诊断**（无需构建）— 标记 XML 语法错误（`AVXAML100`）、约 40 个常见 Avalonia 控件上不存在的属性/事件（`AVXAML101`，使用内嵌控件 schema）、无效的枚举/布尔/数字/附加属性值（`AVXAML102`，如 `HorizontalAlignment`、`Grid.Row`、`Width="Auto"`）。同时检查 Toolkit 命令绑定（`AVXAML001`/`AVXAML002`，例如 `Command="{Binding Save}"` 应改为 `SaveCommand`）。提示文字跟随 IDE 语言（英文或简体中文）。
- **`.axaml` 属性值补全** — 在引号内触发基本补全（通常 `Ctrl+Space`）即可选择常见枚举和布尔值：`HorizontalAlignment`、`VerticalAlignment`、`Orientation`、`DockPanel.Dock`、`FlowDirection`、`ScrollBarVisibility`、`TextAlignment`、`TextWrapping`、`Stretch`、`StretchDirection`、`WindowState`、常见布尔属性、附加属性以及 `x:CompileBindings`。匹配不区分大小写（输入 `cen` 可插入 `Center`），替换整个值并保留引号；不会干扰绑定、标记扩展、注释和文本内容。
- **简体中文界面** — 插件设置、预览工具栏、状态提示、占位文字和 AXAML 诊断都跟随 OpenIDEA 界面语言（新增 `plugin/locales/zh-CN.json`）。
- **性能与资源设置** — 在 **设置 › 插件 › Avalonia UI** 中新增：
  - `preview.pollIntervalMs`（默认 70，范围 50–1000）
  - `preview.backgroundPollIntervalMs`（默认 750，范围 250–5000）
  - `preview.xamlDebounceMs`（默认 180，范围 50–1000）
  - `preview.outputCheckIntervalMs`（默认 700，范围 100–5000）
  - `preview.idleTimeoutSeconds`（默认 5，范围 1–120）— 空闲预览进程自动停止，再次使用时从已有产物重新启动
  - `preview.renderTimeoutSeconds`（默认 30，范围 5–180）
  - `editor.scanFileLimit`（默认 300，范围 50–2000）
- **带 API 文档注释的跳转到定义** — 反编译文件改名 `AvaloniaDecompiled-docs-<类型>.cs`，库带有 XML 文档时反编译结果会保留文档注释；旧版无注释的缓存会被自动丢弃并重新生成。反编译辅助程序还会读取 `obj/project.assets.json` 与 NuGet 包目录，项目只要 `restore` 过（即使尚未构建出产物）也能解析 Avalonia 类型（仍优先使用构建输出）。后台反编译在宿主任务中执行，失败会弹出通知，并在插件数据目录的 `decompile-trace.log` 记录诊断轨迹。
- **全局布局记忆（上游已支持）** — 临时 `host-patches/` 补丁已移除：OpenIDEA 已在 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) 合并通用实现（issue [#12414](https://github.com/l0ng-ai/openidea/issues/12414)）。包含该改动的版本会按插件/编辑器记住最近一次 Editor Only / Split / Preview Only 选择，并作为新打开文件的默认布局；单个标签页的显式选择仍优先。
- **脚手架完善** — **Avalonia: 新建项目…** 支持模板选择（`avalonia.mvvm`、`avalonia.app`、`avalonia.xplat`）、提示项目名、缺少 `Avalonia.Templates` 时自动安装，并在 .NET 10 SDK 下传入 `-f net10.0`。新增 `scripts/export-axaml-schema.ps1`，可从 Avalonia 构建输出重新导出内嵌的控件诊断 schema。

#### 变更与修复

- 移除 0.1.8–0.1.10 引入的临时**插件 Web 标签页预览**（`[[contributes.webTabs]]`）以及 `Avalonia: Preview Layout…` 命令；预览恢复为 AXAML 编辑器的原生分栏。
- 关闭 **Enable live preview / 启用实时预览** 后停止渲染、停止预览进程并清理缓存；原生面板仍保留，显示「预览已关闭」卡片和「打开预览设置」按钮。需要隐藏面板时选择 **仅编辑器（Editor Only）**。
- 预览和 **重试** 都不会执行 `dotnet build`，只评估 MSBuild 属性；缺少构建产物时请在 OpenIDEA 中手动构建启动项目。
- 切换 AXAML 页面时复用同一个预览宿主；切到非 AXAML 编辑器时停止预览会话；空闲预览自动回收；每个文件缓存最后一帧画面。
- 修复跳转定义首次点击无法入队的问题（现在在慢速本地查找之前先入队，并由事件/轮询补挂定时器），失败信息可见，并自动淘汰旧反编译缓存以生成带文档注释的源码。
- 修复 Windows 下预览占用待替换构建产物的问题。
- 新增依赖 `roxmltree 0.21.1` 用于 AXAML 行内诊断。

#### 升级提示

- **预览回到原生分栏**：布局选择（仅编辑器 / 分栏 / 仅预览）在 OpenIDEA 0.1.62 中按编辑器标签页保存；包含上游 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) 的版本会按插件/编辑器记住选择并用于新标签页（临时 `host-patches/` 补丁已移除）。
- **权限**与 0.1.8–0.1.10 相同（`project.read`、`project.write`、`editor.read`、`process:dotnet`、`events`），升级后会沿用已有授权。
- **环境要求**不变：OpenIDEA `0.1.62`（插件 API `^1.24`）、.NET SDK 10.0+、Windows 10（22H2）/11、Linux 或 macOS，以及处于可信状态且已还原依赖的 Avalonia 项目。
- 跳转到定义现在只需执行过 `restore`（或已有构建输出）即可使用；首次 Ctrl+点击某个类型时可能出现短暂等待（后台生成反编译文件），之后直接命中缓存立即打开。

---

## Earlier releases / 早期版本

- **v0.1.10** — Go to Definition resolves Avalonia types/members by decompiling the project's built assemblies with ICSharpCode.Decompiler; removed plugin-generated metadata-as-source stubs. / 跳转到定义改为用 ICSharpCode.Decompiler 反编译项目构建程序集；移除插件自解析的元数据存根。
- **v0.1.9** — Introduced decompiled Go to Definition and the interactive preview. / 引入反编译跳转与可交互预览。
- **v0.1.8** — Signed publisher key and first OpenIDEA marketplace listing; preview briefly moved to a plugin web tab (reverted in 0.1.24). / 首次签名并上架 OpenIDEA 插件市场；预览曾短暂改为插件 Web 标签页（0.1.24 已改回原生分栏）。
- **v0.1.1 – v0.1.6** — CommunityToolkit.MVVM assistance, `.NET 10 / Windows 10 / Linux / macOS` support, preview on/off switch, new-file templates and scaffolding. / CommunityToolkit.MVVM 辅助、.NET 10 / Windows 10 / Linux / macOS 支持、预览开关、文件模板与脚手架。
