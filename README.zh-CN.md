# Avalonia UI for OpenIDEA

[English](README.md) | 简体中文 | [更新日志](CHANGELOG.md)

一个 [OpenIDEA](https://openidea.sh) 的 [Avalonia](https://avaloniaui.net) 开发插件：用官方模板新建 Avalonia 项目，根据右键目录自动生成带命名空间的 `.axaml`/`.axaml.cs` 文件对，在编辑 `.axaml` 页面时**实时预览**，并提供 **AXAML 行内检查**、**属性值补全**以及轻量的 **CommunityToolkit.MVVM** 补全与行内校验——相当于 Rider 里 AvaloniaRider 预览器的 OpenIDEA 版本。

- 插件 ID：`kingxf.avalonia`
- 适用版本：OpenIDEA `0.1.62`（插件 API 1.25；清单要求 `^1.24`）
- 当前状态：支持 Windows 10（22H2）/ Windows 11、Linux 和 macOS，要求 .NET SDK 10.0 或更新版本。预览桥接链路（`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`，含实时刷新、交互输入与 XAML 报错）已在 Windows 上用 .NET SDK 10.0、11.0 和 Avalonia 12.2.2 实测通过；插件包已通过 `openidea-plugin check`。在 IDE 内完整使用前，需要在 **Settings › Plugins** 里授权 `process:dotnet`。

## 0.1.29 新版本亮点

- **预览等待 XAML 有效后再刷新**：内嵌 AXAML 检查报错时（标签、属性名或属性值未输完），预览保留上一帧正常画面并显示状态提示，文档恢复有效后自动刷新；输入期间预览暂停工作，停止输入（默认 800ms）后才渲染。
- **自定义预览缩放**：工具栏缩放框支持输入 10%–800%（默认**适应窗口**），点击**适应窗口**恢复自动缩放。
- **Prism / 依赖注入应用回退**：项目的 `App.Initialize`/`CreateShell` 在设计器崩溃时，桥接程序改用设计期宿主重试，仍加载真实 `App.axaml` 样式；Windows 下 HostApp 日志按系统 OEM 代码页解码，中文路径和错误不再乱码。
- **AXAML 即时补全**：内嵌 schema 扩展为 188 个标准 Avalonia 控件（约 24700 个属性/事件）并在启动时预热；属性、事件和常见附加属性直接返回（带 `Name="$0"` 片段），自定义或带前缀控件上的标准 Avalonia 枚举/布尔值也可补全。属性名与值补全通过 `completion_list` 标记为未完成，同一单词内继续输入时跳过语言服务器往返。
- **大项目 ViewModel 索引**：后台索引只枚举一次项目 C# 文件（`editor.scanFileLimit`，默认 20000、最大 100000），用短定时器时间片扫描 ViewModel 类文件并在输入时暂停；当前视图的绑定补全按需只读取对应 ViewModel 文件。
- **事件与更深层跳转**：补全事件并通过快速修复生成、绑定后台处理方法；事件属性和限定 Setter 属性可跳转到后台代码或反编译声明；在反编译 C# 文件中继续支持类型、继承成员与构造函数的 Go to Definition。
- 保留 0.1.24 的全部能力：原生分栏预览、AXAML 行内诊断、简体中文界面、性能设置、带文档注释的反编译跳转与上游全局布局记忆。

完整的新功能、变更与升级提示见 [CHANGELOG.md](CHANGELOG.md)。

---

## 为什么不能直接复制 Rider 的插件代码

| | Rider 的 AvaloniaRider | OpenIDEA 插件 |
| - | - | - |
| 语言 | Kotlin（+ 少量 C# ReSharper 后端） | Rust，编译为 WebAssembly 组件（`wasm32-wasip2`） |
| API | IntelliJ Platform / Rider SDK（JVM） | OpenIDEA Plugin API（WIT 接口 + 能力权限沙箱） |
| 打包 | `.jar` / JetBrains 插件包 | `.oiplugin`（带 Ed25519 签名的 zip） |
| 进程 / 网络 / 文件 | 直接调用 JDK API | 只能通过宿主函数，且受 `process:*`、`net:*`、`fs.*` 等能力约束 |

把 [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider) 的 Kotlin 代码复制过来是跑不起来的：运行时不同，IDE 扩展点也完全不同（OpenIDEA 安装时会直接拒绝没有 `plugin.toml` 的 zip）。

但有一个关键点：**Avalonia 的预览器本身是一个独立的 .NET 进程**——`Avalonia.Designer.HostApp`，就在项目引用的 `Avalonia` NuGet 包里。IDE 插件只是通过本地回环 TCP + BSON 协议和它通信，这部分协议与 IDE 无关。AvaloniaRider 是 MIT 开源的，它的 `controlmessages/AvaloniaMessages.kt` 和 `AvaloniaPreviewerSession.kt` 写清了握手流程；本插件用 Rust 加一个很小的 .NET 桥接程序重新实现了同样的握手，**没有复制它的代码**。

## 实现原理

```
┌────────────────────────── OpenIDEA 窗口 ──────────────────────────┐
│  .axaml 文本编辑器标签页（未保存的内容也会被预览）                 │
│  右侧编辑器分组中的 "Avalonia Preview" 插件 Web 标签页            │
│  （web/index.html，预览嵌入当前 AXAML 编辑器）                     │
│        │ 可见时每 ~70ms 发送 openidea.postMessage({"op":"poll"})   │
│        ▼                                                          │
│  Rust 插件（WASM）读取 AXAML 并复用编译产物                         │
│        │ stdin: {"op":"update","xaml":...}                        │
│        ▼                                                          │
│  AvaloniaPreviewBridge.dll（内嵌在插件里，首次使用时释放到插件私有目录）│
│        │ 监听 127.0.0.1:<随机端口>，BSON over TCP                 │
│        ▼                                                          │
│  Avalonia.Designer.HostApp.dll（来自项目自己的 Avalonia NuGet 包， │
│  与你的 App 使用完全相同的 Avalonia 版本）                         │
│        │ RGBA 帧 → 桥接程序编码 PNG → 插件转 base64 → 页面 <img>    │
└───────────────────────────────────────────────────────────────────┘
```

设计说明：

- OpenIDEA 的 Wasm 沙箱**没有原始 TCP socket**，所以由 .NET 桥接程序负责监听端口、说 BSON 协议；插件只通过 stdin/stdout 的 JSON 行与它通信。
- 预览器通过 MSBuild 属性 `AvaloniaPreviewerNetCoreToolPath` 从项目自身解析，版本天然与项目一致，插件不需要额外分发预览器。
- 可见预览在画面静止时以 250 ms 或更长间隔轮询，渲染和交互时使用配置的较快间隔。面板不可见时暂停轮询，空闲预览进程按超时回收。
- 预览使用 OpenIDEA 文档级 `[[contributes.customEditors]]` 分栏（匹配 `*.axaml`），并在原生 AXAML 编辑器工具栏显示 **Editor Only / Editor and Preview / Preview Only**；包含上游 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) 的 OpenIDEA 版本会按插件/编辑器记住最近一次选择作为新标签页默认布局，单个标签页的显式选择仍优先（旧版 0.1.62 按编辑标签页记录）。切换到另一个 AXAML 会复用同一个预览宿主直接渲染新页面，不会重新构建。
- 预览是「无窗口」的：HostApp 把渲染结果以帧数据发回，不弹出任何窗口，也不依赖可见桌面。

## 功能

- **AXAML 事件与属性值补全**：事件补全可通过快速修复生成后台方法。枚举和布尔候选在属性引号内提供。在空引号内可以用基本补全显示候选。

- **原生编辑器分栏预览**：仅 AXAML 文件提供预览；切换其他文件时预览不会另开或覆盖编辑器标签，切回时显示该 AXAML 自己的预览。最多保留最近 4 个项目窗口的会话，并按空闲超时回收预览进程。
- **设计时回退**：示例 ViewModel 缺少公开无参构造函数时，插件只在预览副本中跳过匹配的 `Design.DataContext`，并在状态栏提示，不修改源文件或运行时 `DataContext`。设计器遇到 `Stack underflow … newobj` 时，可以用不执行视图后台代码的预览副本渲染。
- **XAML 错误提示**：语法/类型错误显示在预览面板底部，保留上一帧并变暗；错误信息包含行列位置、预览进程 stderr 尾部，修复后点击 **Retry** 继续渲染，不会反复自动重启。
- **AXAML 行内诊断**：编辑时用红色波浪线标记 XML 语法错误（`AVXAML100`）、标准 Avalonia 控件上不存在的属性/事件（`AVXAML101`；内嵌 schema 含 188 个控件、约 24700 个成员，启动时预热）、无效的枚举/布尔/数字/附加属性值（`AVXAML102`），以及 Toolkit 命令绑定问题（`AVXAML001`/`AVXAML002`）。无需保存、构建或开启预览，提示文字随界面语言切换。自定义控件、自定义附加属性和项目绑定的完整检查仍由 `axsg-lsp` 和编译器提供。
- **界面语言**：插件设置、预览控件、占位提示和 AXAML 诊断跟随 OpenIDEA 界面语言，支持简体中文和英文。Avalonia 设计器返回的原始异常详情会保留。
- **渲染失败后手动重试**：XAML 解析/加载错误或预览宿主崩溃后，预览会按 `.axaml` 文件分别暂停，不会在后台循环重启，也不会影响其他页面；修复问题后点击预览工具栏的 **Retry**（或运行 **Avalonia: Restart Preview**）重试。切换到另一个 `.axaml` 页面仍会自动预览。
- **仅在 AXAML 编辑时显示预览**：离开 AXAML 后停止宿主；空闲的隐藏预览进程也会自动释放，减少内存占用。
- **类库预览**：AXAML 属于类库时，请打开同时包含该类库和一个直接引用它的 Avalonia 桌面启动项目的工作区。插件用桌面项目启动设计器，并加载类库的 AXAML；缺少候选启动项目时会给出明确提示，有多个候选时预览工具栏会出现启动项目下拉框（见下一条）。
- **工具栏启动项目下拉框**：Avalonia 模板会产生不同形态——`avalonia.app` 和 `avalonia.mvvm` 是单个 Desktop 项目，而 `avalonia.xplat` 是一个共享类库（`.axaml` 文件在这里）加 Desktop、Browser、Android、iOS 头项目，全部引用该类库。当工作区里有多个与被预览 `.axaml` 相关的可启动项目（Exe/WinExe 可执行项目，含 WebAssembly SDK 的 xplat Browser 头项目）时，预览工具栏 **Settings 按钮左侧**会出现下拉框让你挑选启动项目；选择结果按工作区记住，候选中恰好只有一个 Desktop 项目时会静默自动选中，未做选择前面板显示「在工具栏选择预览启动项目」状态而不报错。只有 Desktop 类型的可启动项目才能驱动无窗口设计器预览——选择 Browser/Android/iOS 头项目时，预览面板会显示指向下拉框的说明提示。
- **预览开关**：在 **Settings › Plugins › Avalonia UI** 中关闭 **Enable live preview** 会停止渲染、预览进程并清理缓存，不影响补全、诊断和跳转；原生面板仍保留并显示「预览已关闭」卡片和「打开预览设置」按钮。需要隐藏面板时选择原生编辑器的 **Editor Only**。
- **可交互预览与缩放**：在预览中点击、拖动、滚轮、输入文字、输入法组合和键盘导航都会转发到 Avalonia 的远程输入管线（`PointerMoved/Pressed/Released`、`Scroll`、`Key`、`TextInput`），按钮、输入框、列表和命令的响应与程序实际运行时一致。点击预览区域即可获得键盘焦点，聚焦时画面外框会高亮；工具栏缩放框可输入 10%–800% 的任意比例（默认**适应窗口**，自动缩放到面板大小；点击**适应窗口**恢复自动缩放）。
- **预览等待 XAML 有效后再刷新**：内嵌 AXAML 检查报告错误时（标签、属性名或属性值尚未输完），预览区保留上一帧正常画面并显示状态提示，不会渲染半成品；文档恢复有效后自动刷新预览。
- **自动切换页面**：打开或切换到另一个 `.axaml` 标签页时，会复用同一个预览宿主立即渲染当前页面（包括在第二个项目窗口中），无需点击 **Restart**。后台或隐藏的预览页面不再轮询插件，不会把预览器从当前活动页面抢走；每个文件会缓存最后一帧，切回时先显示「上次预览」。
- **避免 Debug DLL 占用**：Windows 预览器使用会话目录里的构建输出隔离副本，不锁住 Debug 构建需要替换的原 DLL。
- **构建产物与重试**：预览和 **Retry** 都不会执行构建，只用 `dotnet msbuild -getProperty` 评估项目属性。没有 Debug 产物时显示「等待构建产物」占位提示，启动项目的 DLL、`.runtimeconfig.json` 和 `.deps.json` 就绪后自动开始渲染；检测到构建产物被替换时会用新产物重启预览。若编译绑定找不到成员，请检查绑定和 `x:DataType`；如果改了 C#，在 OpenIDEA 手动构建后点 **Retry**。
- **性能参数**：在 **Settings › Plugins › Avalonia UI** 可调整 `preview.pollIntervalMs`（70）、`preview.backgroundPollIntervalMs`（750）、`preview.xamlDebounceMs`（800，范围 100–3000）、`preview.outputCheckIntervalMs`（700）、`preview.idleTimeoutSeconds`（5）、`preview.renderTimeoutSeconds`（30）和 `editor.scanFileLimit`（20000，范围 100–100000）。OpenIDEA 的 500 ms 编辑器请求硬上限由宿主控制。`preview.xamlDebounceMs` 表示停止输入多久后才更新预览；输入过程中会暂停预览工作和轮询，保证补全、错误检查和跳转到定义始终流畅。插件启动后会在后台建立 ViewModel 索引（分片执行，输入期间自动暂停）：只调用一次文件列表（最多 `editor.scanFileLimit` 个 C# 文件），再利用若干定时器时间片扫描 ViewModel 文件，因此数千文件的项目里绑定补全也能保持流畅。更大的解决方案可调高该上限。
- **保存时格式化 AXAML**：OpenIDEA 使用内置 AXAML 集成的 `axsg-lsp`。在 Settings 搜索并打开 **Actions on Save**，勾选 **Reformat code** 后点击 **Apply**。这是 IDE 的通用开关，也可能格式化其他已配置格式化器的语言；插件不会替你更改全局设置。
- **Avalonia: New Project…** 命令：先选择模板（`avalonia.mvvm` / `avalonia.app` / `avalonia.xplat`）并输入项目名，在当前打开的文件夹里用官方 `dotnet new` 创建项目（缺少 `Avalonia.Templates` 时自动安装），并在新窗口打开。在 .NET 10 SDK 下会显式传入 `-f net10.0`（Avalonia 12 模板默认是 `net11.0`），保证生成的项目能用最低要求的 .NET 10 构建；更高版本 SDK 下沿用模板默认值。
- **Avalonia 菜单**：在 Project 视图里右键，打开 **Avalonia** 子菜单即可使用 **New User Control**、**New Window**、**Preview Current XAML**、**Restart Preview**、**Preview Settings…** 和 **New Project…**。
- **成对生成视图文件**：选择 **Avalonia › New User Control** 或 **Avalonia › New Window**，按提示输入类名后，插件会同时生成 `Name.axaml` 和 `Name.axaml.cs`，命名空间由最近的 `.csproj` 的 `RootNamespace` 加上文件夹路径推断，不需要手填，并会自动打开 XAML 文件。
- **新建文件模板**：插件向「添加 › 文件」贡献 5 个单文件模板（Templated Control、Resource Dictionary、Styles、Converter、Multi Converter）；C# 模板会根据最近的 `.csproj` 自动推断命名空间。
- **自动安装 XAML 语言服务器**：启动时检查 `XamlToCSharpGenerator.LanguageServer.Tool`，缺失时执行 `dotnet tool install --global … --prerelease`，完成后提示重启 OpenIDEA 以发现 `axsg-lsp`。
- **CommunityToolkit.MVVM 辅助**：在 C# 和 `.axaml` 中输入 `[` 可补全 `[ObservableProperty]`、`[RelayCommand]` 和依赖属性；在 `nameof(...)` 或实现部分方法时，会提示生成的属性/命令名（`Name`、`SaveCommand`、`SaveCancelCommand`）、`OnNameChanged` 钩子，以及 `NotifyCanExecuteChanged()`、`Cancel()`、`ExecuteAsync()` 等扩展方法。行内诊断会提示缺少 `using`、ViewModel 不是 `partial`、字段名不规范、`CanExecute`/`NotifyCanExecuteChangedFor` 目标不存在，以及 `Command="{Binding Save}"` 应改为 `SaveCommand` 等绑定问题。
- **`.axaml` 和 C# 补全不区分大小写**：插件激活时会在 Avalonia 项目的 `.openidea/settings.toml` 中写入 `[editor.completion] matchCase = false`（保留已有注释和其他键）。OpenIDEA 会立即生效，因此 Roslyn、`axsg-lsp` 和本插件的提示都不区分大小写：输入 `open` 提示 `OpenWebUrlCommand`，输入 `but` 提示 `Button`，C# 中输入 `string` 也会提示 `String`。
- **AXAML 属性名与属性值即时补全**：标准 Avalonia 控件（内嵌 schema 含 188 个控件、约 24700 个成员，启动时预热）的属性、事件和常见附加属性直接由插件即时返回，不必等待 `axsg-lsp`（属性会插入 `Name="$0"` 片段，并隐去只读运行状态）。在属性值引号内触发「基本补全」（通常是 `Ctrl+Space`）即可选择常见枚举和布尔值：`HorizontalAlignment`、`VerticalAlignment`、`Orientation`、`DockPanel.Dock`、`FlowDirection`、`ScrollBarVisibility`、`TextAlignment`、`TextWrapping`、`Stretch`、`StretchDirection`、`WindowState`、常见布尔属性、附加属性以及 `x:CompileBindings`。匹配不区分大小写（输入 `cen` 可插入 `Center`），替换整个值并保留引号；不会干扰绑定、标记扩展、注释和文本内容，也无需构建项目。应用 OpenIDEA 编辑器补丁（`host-patches/openidea-axaml-auto-popup.patch`）后输入开引号会自动弹出候选；未打补丁时按 `Ctrl+Space` 触发。
- **反编译源码的 API 说明和多层跳转**：生成的 `AvaloniaDecompiled-docs-nav-*.cs` 文件保留程序集随附的 XML 文档。在反编译源码中继续 Ctrl+左键，可以跳到引用的类型或成员定义，也可以跳到当前文件里的变量声明。升级后，从 AXAML 重新跳转一次以生成可导航的副本。失败信息会写入插件数据目录的 `decompile-trace.log` 并弹出通知。
- **`.axaml` 中 Ctrl+左键跳转（纯反编译，无签名存根）**：在绑定成员（生成的或手写的 ViewModel 属性/命令）、事件处理器、`x:Class`/`x:DataType` 类型、`StaticResource`/`x:Name` 引用上按 Ctrl+左键，会跳转到对应的 C# 声明。Avalonia 控件标签和属性（`Button`、`Command`、`Click`、`Grid.Row` 等）完全走 Rider 风格的反编译跳转：点击后先解析标签/属性并排队，再用 ILSpy 的 `ICSharpCode.Decompiler` 从项目构建输出（或 `restore` 后 `obj/project.assets.json` 中记录的 NuGet 包目录）解析类型/成员、反编译声明类型并打开对应成员位置，最后把位置缓存到插件目录，后续点击立即跳转。不再生成插件自解析的元数据存根。
- **全局布局记忆（上游已支持）**：在包含 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) 的 OpenIDEA 版本中，`kingxf.avalonia/preview` 最近一次选择的 **Editor Only / Editor and Preview / Preview Only** 会按插件/编辑器记住，并用于新打开的 `.axaml` 文件；已有显式选择的标签页保持原样，未选择过时仍使用声明的 `layout = "split"`。之前的可选 `host-patches/` 补丁已移除。旧版 0.1.62 仍按标签页记录布局。
- **Schema 工具**：`tools/AvaloniaSchemaExporter`（以及 `scripts/export-axaml-schema.ps1` 包装脚本）可从 Avalonia 构建输出目录重新导出 `plugin/src/axaml-schema.json`，用于即时补全与行内诊断。
- 界面跟随 IDE 的明暗主题（使用 `--openidea-*` CSS 变量）。

## 环境要求

- OpenIDEA `0.1.62` 或更新版本（插件 API `^1.24`）。
- **.NET SDK 10.0 或更新版本**，`PATH` 上有 `dotnet` 命令（已用 .NET SDK 10.0.203 和 11.0.100 测试）。内置桥接程序目标框架为 `net10.0`，可前滚到更新的 .NET 运行时。
- **操作系统**：Windows 10（22H2）或 Windows 11、Linux（x64 / arm64）、macOS（Intel / Apple Silicon）。
- 一个能正常还原并构建的 Avalonia 项目（已测 Avalonia 12.2.2，见[已知限制](#已知限制)）。
- 项目需处于**可信**状态（非 Restricted Mode），因为插件只能在可信项目中启动进程。

## 安装

### 方式 A — 安装打包好的 `.oiplugin`

先构建安装包（见[从源码构建](#从源码构建)），然后在 OpenIDEA 打开 **Settings › Plugins › 齿轮菜单 › Install Plugin from Package File…**，选择 `dist/kingxf.avalonia-0.1.29.oiplugin`（未签名包会弹出确认提示）。

如需输入开引号时自动弹出候选，或在按回车确认补全后光标进入空引号时自动弹出，请把[编辑器补丁](host-patches/openidea-axaml-auto-popup.patch)应用到 OpenIDEA 源码并重新构建 IDE。

### 方式 B — 链接源码目录（开发用）

```bash
cd plugin
openidea-plugin link
```

打开 **Settings › Plugins**，在 *Linked for development* 下找到 **Avalonia UI**，点击 **Review Permissions…**，再点 **Allow**。

### 申请的权限

| 权限 | 风险 | 用途 |
| - | - | - |
| `project.read` | 低 | 找到 `.axaml` 所属的 `.csproj`、项目根目录、新建项目时定位工作目录、读取 ViewModel 文件用于 MVVM 补全与校验，并推断新建视图文件的命名空间 |
| `project.write` | 高 | 在 Project 视图新建 User Control / Window 时创建成对的 `.axaml` 和 `.axaml.cs` 文件 |
| `editor.read` | 低 | 读取当前 `.axaml`/C# 文档（含未保存内容），用于预览和编辑器辅助 |
| `process:dotnet` | 高 | 读取 MSBuild 项目属性，运行 `dotnet new`、Avalonia 设计器预览器，并自动安装 `axsg-lsp` |
| `events` | 低 | 响应预览开关变化并清理空闲预览进程 |

OpenIDEA 只在安装插件包或允许链接的开发副本时询问一次这些权限。授权会被记住：后续更新只要能力列表没有新增，就会沿用授权而不再弹窗；链接的开发副本原地重新构建、重新加载也会保留按文件夹记录的授权。自 0.1.8 起能力列表为 `project.read`、`project.write`、`editor.read`、`process:dotnet` 和 `events`，0.1.24 没有新增能力，升级会沿用已有授权。未来版本新增能力时，或解析到的 `dotnet` 可执行文件发生变化时会再次请求授权——`process:dotnet` 会被解析为 `PATH` 上 `dotnet` 的绝对路径并按内容哈希固定。插件清单无法给自己授权，因此 OpenIDEA 始终会对 `process:dotnet`、`project.write` 这类高风险能力请求用户明确同意。

## 使用

### 预览页面

1. 用 OpenIDEA 打开 Avalonia 项目文件夹（确保 `dotnet restore` 能成功，或先构建一次）。
2. 打开任意 `.axaml` 文件——预览会自动出现在代码旁边。当工作区里有多个与该页面相关的可启动项目时（例如 `.axaml` 位于共享类库、由多个头项目引用的 `avalonia.xplat` 解决方案），预览工具栏 **Settings 按钮左侧**会出现下拉框让你挑选预览所用的启动项目；选择结果按工作区记住，候选中只有一个 Desktop 项目时会自动选中。未做选择前面板显示「在工具栏选择预览启动项目」状态（"Choose the preview startup project in the toolbar"）。
3. 预览只从 Desktop 类型的可启动项目启动。选择 Browser/Android/iOS 头项目时，预览面板会说明原因——在工具栏下拉框中改选 Desktop 项目即可继续。
4. 已有 Debug 编译产物时直接渲染；没有时会显示「等待构建产物」占位提示，在 OpenIDEA 手动构建启动项目后自动开始渲染。当前 AXAML 的未保存改动会直接发给预览器，无需重新构建；检测到构建产物被替换时会用新产物重启预览。
5. 用 AXAML 编辑器原生工具栏的 **Editor Only / Editor and Preview / Preview Only** 切换显示。切换 AXAML 文件会复用同一个预览宿主渲染新页面，不会关闭或另开预览标签。包含上游 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444) 的 OpenIDEA 版本会按插件/编辑器记住 `kingxf.avalonia/preview` 最近一次选择，用于新打开的文件（显式选择的标签页仍优先）；旧版 0.1.62 按编辑标签页保存。

### 获取 MVVM 补全与行内检查

打开使用 `CommunityToolkit.Mvvm` 的 ViewModel：

```csharp
public partial class MainViewModel : ObservableObject
{
    [ObservableProperty]
    private string? name;

    [RelayCommand]
    private async Task SaveAsync() { }
}
```

输入 `[` 会出现 Toolkit 特性及常用变体；在 `nameof(...)` 中或实现钩子方法时，会提示 `Name`、`OnNameChanged`、`SaveCommand` 以及本文件声明的 `CanExecute` 成员。在 `.axaml` 的 `Command="{Binding …}"` 中，会提示项目里 ViewModel 生成的命令；如果只写了 `Save`，会给出建议改为 `SaveCommand` 的警告。

该补全采用轻量文本扫描并做缓存，以满足 OpenIDEA 编辑器提供器的响应时间要求；它不会替代 C# 的 Roslyn 语言服务，也不会替代 `axsg-lsp`。

### 常见问题

- **完全没有预览 / 提示 "plugin is waiting for your permission"**：链接或安装插件后，打开 **Settings › Plugins › Avalonia UI › Review Permissions…** 点 **Allow**，然后重新加载窗口。能力未授权前插件代码（包括预览）不会运行。
- **预览找不到 `.csproj`**：插件从 AXAML 所在目录向上查找到工作区根目录。请确保打开的工作区同时包含该 AXAML 和它所属的 `.csproj`；若仍找不到，可以直接打开包含 `.csproj` 的目录（类库还需包含引用它的桌面启动项目）。
- **提示 "does not look like an Avalonia project"**：请引用 `Avalonia` NuGet 包并还原项目；预览器路径来自该包的 MSBuild 属性。
- **提示 `Error during IL verification: Stack underflow at 0000: newobj`**：设计器尝试构造仅有依赖注入构造函数的视图时，可能出现此错误。桥接器仅针对这个错误尝试一次设计期回退：按命名空间识别并去掉 `x:Class`，必要时将自定义根控件换成可构造的基类。回退成功后状态栏会提示；不会执行页面后台代码，也不会修改源文件。仍无法渲染时会显示错误，须手动点 **重试**。
- **提示「预览需要 Desktop 类型的可启动项目 — … 是 Browser。请在工具栏的下拉框中选择 Desktop 项目。」**：只有 Desktop 类型的可启动项目才能驱动无窗口设计器预览——Browser、Android、iOS 头项目没有预览面板可渲染的设计器宿主输出。在工具栏下拉框中改选 Desktop 项目即可；选择结果按工作区记住。
- **状态栏提示 `Live · Design.DataContext skipped…`**：该设计期数据上下文的类型没有公开无参构造函数，预览只在预览副本中省略该元素；源文件和运行时 `DataContext` 不受影响。需要显示示例数据时，请提供带无参构造函数的设计期 ViewModel。
- **Prism / 依赖注入应用：预览宿主因 `ContainerResolutionException` 或 `App.Initialize` 异常退出**：项目里的 `App.Initialize` 在设计器启动时崩溃（例如 `CreateShell()` 解析的窗口构造函数需要真实顶层窗口或运行时服务）时，桥接程序会自动用「设计期宿主」重试一次：只加载真实 `App.axaml` 的样式和资源，不执行应用外壳与依赖注入容器，预览状态栏会显示「仅预览：未执行后台代码」。有问题的 `MainWindow` 构造函数仍可能在非预览环境中运行，必要时可用 `Design.IsDesignMode` 判断。
- **`.axaml` 里补全 / 跳转仍有缺失**：控件、属性等 XAML 元数据由外部 `axsg-lsp` 语言服务器提供，插件会在启动时有 `dotnet` 的情况下自动安装；如果安装失败，请执行 `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease`，重启 OpenIDEA，并确认项目可信且已还原。绑定到 ViewModel 成员（包括 `[ObservableProperty]`/`[RelayCommand]` 生成的成员）、事件处理器、`x:Class`/`x:DataType` 类型以及 `StaticResource`/`x:Name` 引用由本插件直接解析。控件标签和属性（如 `Button`、`Command`、`Grid.Row`）会反编译到插件私有目录的 `AvaloniaDecompiled-docs-*.cs`（位置缓存在 `decompile-index.json`），解析来源为项目构建产物或 `restore` 后 `obj/project.assets.json` 中记录的 NuGet 包；首次点击某个类型需要等待后台反编译，之后立即跳转。插件还会在项目的 `.openidea/settings.toml` 中写入 `[editor.completion] matchCase = false`，让所有来源的补全都不区分大小写；如需恢复区分大小写，可在设置中改回。跳转失败时，插件数据目录里的 `decompile-trace.log` 会记录反编译步骤。

### 新建视图文件

1. 在 Project 视图里右键目标文件夹。
2. 选择 **Avalonia › New User Control** 或 **Avalonia › New Window**。
3. 只需输入类名（例如 `LoginView`）。插件会在该文件夹生成 `LoginView.axaml` 和 `LoginView.axaml.cs`，命名空间由最近的 `.csproj` 的 `RootNamespace` 加上相对文件夹路径推断，随后打开 XAML 文件。

> 成对文件使用 `project.write` 能力创建；该能力已包含在插件能力列表中（安装或链接时授权过），执行这些命令时不会再次弹窗。

### 新建项目

1. 在 OpenIDEA 里打开一个空文件夹（或任意文件夹）。
2. 运行 **Avalonia: New Project…**，选择模板并输入项目名。
3. 插件会在该文件夹下创建项目并在新窗口打开（若本机没有 Avalonia 模板，会先自动安装 `Avalonia.Templates`）。

## 从源码构建

前置：Rust（执行过 `rustup target add wasm32-wasip2`）、.NET SDK 10.0+、`openidea-plugin` CLI v0.1.62。

```bash
# 0. 构建设计期宿主 shim（嵌入桥接程序，作为 App.Initialize 在设计器崩溃时的回退）
cd tools/AvaloniaDesignHostShim
dotnet publish -c Release -o out
cp out/AvaloniaDesignHostShim.dll ../../bridge/
cd ../..

# 1. 构建桥接程序（目标框架 net10.0）并同步到插件里
cd bridge
dotnet publish -c Release -o out
cp out/AvaloniaPreviewBridge.dll out/Avalonia.Remote.Protocol.dll \
   out/AvaloniaPreviewBridge.runtimeconfig.json out/AvaloniaPreviewBridge.deps.json \
   ../plugin/bridge-bin/

# 1b. 构建反编译辅助程序（ICSharpCode.Decompiler）并同步到插件
cd ../tools/AvaloniaDecompiler
dotnet publish -c Release -o out
cp out/AvaloniaDecompiler.dll out/ICSharpCode.Decompiler.dll \
   out/AvaloniaDecompiler.runtimeconfig.json out/AvaloniaDecompiler.deps.json \
   ../../plugin/decompiler-bin/
cd ../..

# 2. 构建插件
cd ../plugin
openidea-plugin build          # 等价于 cargo build --release --target wasm32-wasip2 + check
# 或者：cargo build --release --target wasm32-wasip2

# 3. 打安装包（未签名）
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.29.oiplugin
```

需要发布新版本时，在仓库根目录运行：

```bash
scripts/release.sh
# 签名发布：
scripts/release.sh --key ../kingxf.key --publisher kingxf
```

脚本会自动把 `plugin/plugin.toml`、`plugin/Cargo.toml` 和 `plugin/Cargo.lock` 中的补丁版本号加 1（`0.1.0` → `0.1.1` → …），同步更新 README 里的安装包文件名，然后运行测试、构建 Wasm 并生成 `dist/kingxf.avalonia-<新版本>.oiplugin`；中途失败会恢复版本文件。

安装 CLI：

```bash
cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.62 ide-host --bin openidea-plugin
```

仓库里已经包含构建好的 `plugin/bridge-bin/*`、`plugin/decompiler-bin/*` 和 `plugin/dist/plugin.wasm`，不重新编译也可以直接 `openidea-plugin check` / `pack`。

## 发布到 OpenIDEA 插件市场

插件 ID 为 `kingxf.avalonia`，发布者 `kingxf` 已在 [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) 注册（`publishers/kingxf.toml` 保存公钥，已在 PR #975 合并）。发布新版本的步骤：

1. 发布者密钥只生成一次并妥善保管（本仓库根目录已有 `kingxf.key`）：
   ```bash
   openidea-plugin keygen kingxf.key
   ```
2. 自动升版本、构建并签名打包（在仓库根目录运行，`kingxf.key` 放在仓库根目录）：
   ```bash
   scripts/release.sh --key ../kingxf.key --publisher kingxf
   ```
   脚本会自动把补丁版本号加 1，并输出 `dist/kingxf.avalonia-<新版本>.oiplugin`。
3. 把 `.oiplugin` 上传到本仓库的 GitHub Release，并记下 SHA-256。
4. 向 [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) 提 PR：在 `plugins/kingxf.avalonia.toml` 末尾追加新的 `[[versions]]`（版本号、包下载地址、sha256）。CI 校验通过后，约一小时内同步到 IDE 的默认市场。


## 仓库结构

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA 插件（Rust → wasm32-wasip2）
│  ├─ plugin.toml              # 清单：ID、权限、命令、设置、自定义编辑器
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # 插件逻辑（预览生命周期、项目脚手架、MVVM 提供器、定义跳转）
│  ├─ src/axaml_diagnostics.rs # AXAML 行内诊断（AVXAML100/101/102）
│  ├─ src/axaml-schema.json    # 内嵌的控件/属性/取值 schema（供行内诊断使用）
│  ├─ src/xaml_values.rs       # 属性值补全（常见枚举与布尔值）
│  ├─ web/index.html           # 预览面板页面（单文件，无外部依赖）
│  ├─ locales/zh-CN.json       # 设置与命令的简体中文文案
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # 编译好的 .NET 桥接程序（会被打进 wasm）
│  ├─ decompiler-bin/          # 编译好的类型反编译辅助程序（ICSharpCode.Decompiler，会被打进 wasm）
│  └─ dist/plugin.wasm         # 构建出的组件
├─ bridge/                     # 桥接程序源码（C# / .NET 10，Avalonia.Remote.Protocol 12.2.2）
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON 握手、PNG 编码、JSON 行 stdio 协议、设计期回退
├─ sdk/openidea-plugin/        # 从 OpenIDEA v0.1.62 复制的 Rust 插件 SDK（Apache-2.0）
├─ scripts/release.sh          # 版本号加 1 + 测试 + 构建 + 打包
├─ scripts/export-axaml-schema.ps1 # 从 Avalonia 输出目录重新导出 plugin/src/axaml-schema.json
├─ tools/AvaloniaDecompiler/   # 用于「跳转到反编译源码」的 ICSharpCode.Decompiler 辅助程序
├─ tools/AvaloniaDesignHostShim/ # 嵌入桥接程序的设计期 Application 回退（App.Initialize 崩溃时使用）
├─ tools/AvaloniaSchemaExporter/ # 从 Avalonia 输出目录导出内嵌 AXAML 控件 schema
├─ CHANGELOG.md                # 中英文更新日志
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## 已知限制

- 需要 **.NET SDK 10.0+**（`PATH` 上有 `dotnet`，内置桥接程序需要 .NET 10 运行时），且 Avalonia 项目已完成还原；实时预览需要 Debug 构建产物，跳转到定义只需 `restore` 后即可通过 `obj/project.assets.json` 中的 NuGet 包解析类型。
- **跨平台**：支持 Windows 10（22H2）/ Windows 11、Linux 和 macOS。来自 MSBuild 的路径会统一转换成 Unix 分隔符；启动 HostApp 时直接使用当前 `dotnet` 可执行文件的绝对路径，不依赖图形界面进程的 `PATH`；Unix 下对控制台编码设置做了保护。当前已在 Windows 上用 .NET SDK 10.0、11.0 实测；Linux/macOS 使用同一份平台无关的桥接程序与 Avalonia 跨平台的 `Avalonia.Designer.HostApp`。
- **已用 Avalonia 12.2.2 实测。** 桥接程序引用 `Avalonia.Remote.Protocol 12.2.2`；Avalonia 11.x 协议大体相同但未验证，如果旧版本握手失败，把 `bridge/AvaloniaPreviewBridge.csproj` 里的 `Avalonia.Remote.Protocol` 版本改成与项目一致后重新发布桥接程序即可。
- 预览视口由 HostApp 按 XAML 的 `d:DesignWidth` / `d:DesignHeight` 或默认 800×450 决定，不支持拖动改尺寸；可用工具栏缩放框输入 10%–800%（默认「适应窗口」）。
- 使用设计期回退（视图只有带依赖注入参数的构造函数）时，不会执行后台代码的构造函数和事件处理器；绑定仍然有效，但事件不会在预览里触发。
- 布局全局记忆需要包含上游 [PR #12444](https://github.com/l0ng-ai/openidea/pull/12444)（issue [#12414](https://github.com/l0ng-ai/openidea/issues/12414)）的 OpenIDEA 版本；旧版 0.1.62 的原生布局按标签记录，「仅编辑器」不会改变新标签的默认模式。
- 带有类型的设计时 ViewModel 如果无法实例化，预览会回退到不含该设计时数据的页面。需要显示实际示例数据时，可使用具有公开无参构造函数的专用 design-time ViewModel；运行时 `DataContext` 不受影响。
- AXAML 行内诊断与属性补全使用内嵌的 188 个标准 Avalonia 控件 schema（约 24700 个属性/事件）以及少量常见附加属性；自定义控件、第三方控件、自定义附加属性和项目类型由 `axsg-lsp` 与编译器检查，不在内置 schema 范围内。
- 未保存的 AXAML 编辑直接发给设计器。修改 C#、编译资源或依赖仍需生成新的程序集；预览会检测当前 Debug 产物的变化。
- MVVM 补全与校验是快速文本扫描，不是完整语义分析。它理解当前文档以及常见 ViewModel 文件里的 `[ObservableProperty]` / `[RelayCommand]` 惯例，但无法解析其他 `partial` 文件里任意生成的成员或复杂表达式；最终结果仍以 Roslyn 和 `axsg-lsp` 为准。

## 许可与致谢

- 本仓库代码：MIT（见 `LICENSE`）。
- `sdk/openidea-plugin`：来自 OpenIDEA，Apache-2.0（见 `sdk/openidea-plugin/LICENSE`）。
- 协议握手流程参考了 [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider)（MIT）和 [Avalonia](https://github.com/AvaloniaUI/Avalonia)（MIT）的 `Avalonia.Remote.Protocol`；桥接程序通过 NuGet 引用该协议包。
