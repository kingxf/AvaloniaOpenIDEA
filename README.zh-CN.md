# Avalonia UI for OpenIDEA

[English](README.md) | 简体中文

一个 [OpenIDEA](https://openidea.sh) 的 [Avalonia](https://avaloniaui.net) 开发插件：用官方模板新建 Avalonia 项目，根据右键目录自动生成带命名空间的 `.axaml`/`.axaml.cs` 文件对，在编辑 `.axaml` 页面时**实时预览**，并提供轻量的 **CommunityToolkit.MVVM** 补全与行内校验——相当于 Rider 里 AvaloniaRider 预览器的 OpenIDEA 版本。

- 插件 ID：`kingxf.avalonia`
- 适用版本：OpenIDEA `0.1.62`（插件 API 1.25；清单要求 `^1.24`）
- 当前状态：支持 Windows 10（22H2）/ Windows 11、Linux 和 macOS，要求 .NET SDK 10.0 或更新版本。预览桥接链路（`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`，含实时刷新、交互输入与 XAML 报错）已在 Windows 上用 .NET SDK 10.0、11.0 和 Avalonia 12.2.2 实测通过；插件包已通过 `openidea-plugin check`。在 IDE 内完整使用前，需要在 **Settings › Plugins** 里授权 `process:dotnet`。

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
│  （web/index.html，布局偏好全局记录在插件目录）                    │
│        │ 可见时每 ~70ms 发送 openidea.postMessage({"op":"poll"})   │
│        ▼                                                          │
│  Rust 插件 (WASM) —— 读取编辑器里的 .axaml、执行 dotnet build、管理进程 │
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
- 页面可见时采用轮询（每 ~70ms 一次 `poll`），因为插件 API 1.x 是同步模型，没有后台线程主动调用 UI 的通道；轮询同时起到保活插件实例的作用，不可见时暂停轮询。
- 预览是插件自己管理的 Web 标签页（`[[contributes.webTabs]]`）：插件根据当前聚焦的 `.axaml` 编辑器、**Enable live preview** 开关和保存的布局（插件目录下的 `preview-layout.txt`）打开、移动或关闭它；消息和画面通过 `post-tab-message` 发送，页面刚加载时用 `hello` 立即重发最新画面。
- 预览是「无窗口」的：HostApp 把渲染结果以帧数据发回，不弹出任何窗口，也不依赖可见桌面。

## 功能

- **预览标签页 + 全局布局记忆**：打开或聚焦任意 `.axaml` 文件时，自动在右侧编辑器分组打开 **Avalonia Preview** 插件标签页，未保存的 XAML 也会随输入刷新。预览工具栏提供 **Editor / Split / Preview** 三个按钮（也可运行 **Avalonia: Preview Layout…**），每次切换都会立即保存到插件目录：新标签、其它项目、新窗口、重启程序后都按最后一次布局显示。选择 **Editor** 会关闭预览标签页，右侧区域完全消失。
- **当前文件标签**：预览工具栏会显示正在预览的 `.axaml` 文件名，鼠标悬停可看到完整路径。
- **XAML 错误提示**：语法/类型错误直接显示在预览面板底部，保留上一帧画面并变暗；修正后自动恢复。
- **预览开关**：在 **Settings › Plugins › Avalonia UI** 中关闭 **Enable live preview**，或运行 **Avalonia: Preview Settings…**，或点击预览工具栏的 **Settings**。关闭后会立即关闭预览标签页（右侧不再显示任何预览区域），停止所有预览器进程和 `dotnet build`，不显示预览或 XAML 报错；补全、诊断、Ctrl+左键跳转、新建文件、新建项目和 `axsg-lsp` 继续正常工作。重新打开开关后，聚焦一个 `.axaml` 文件或运行 **Avalonia: Preview Current XAML** 即可按保存的布局重新打开预览。
- **可交互预览**：在预览中点击、拖动、滚轮、输入文字、输入法组合和键盘导航都会转发到 Avalonia 的远程输入管线（`PointerMoved/Pressed/Released`、`Scroll`、`Key`、`TextInput`），按钮、输入框、列表和命令的响应与程序实际运行时一致。点击预览区域即可获得键盘焦点，聚焦时画面外框会高亮。
- **自动切换页面**：打开或切换到另一个 `.axaml` 标签页时，会立即渲染当前页面（包括在第二个项目窗口中），无需点击 **Restart**。后台或隐藏的预览页面不再轮询插件，不会把预览器从当前活动页面抢走。
- **Restart**：预览工具栏里的 **Restart** 按钮，以及 **Avalonia: Restart Preview** 命令都会强制重新 `dotnet build` 并重启预览器（修改 C# 代码、资源或 NuGet 包后使用）。
- **Avalonia: New Project…** 命令：在当前打开的文件夹里用官方 `dotnet new` 模板创建项目（`avalonia.mvvm` / `avalonia.app` / `avalonia.xplat`），并在新窗口打开。在 .NET 10 SDK 下会显式传入 `-f net10.0`（Avalonia 12 模板默认是 `net11.0`），保证生成的项目能用最低要求的 .NET 10 构建；更高版本 SDK 下沿用模板默认值。
- **Avalonia 菜单**：在 Project 视图里右键，打开 **Avalonia** 子菜单即可使用所有 Avalonia 功能：**New User Control**、**New Window**、**Preview Current XAML**、**Preview Layout…**、**Restart Preview**、**Preview Settings…** 和 **New Project…**。
- **成对生成视图文件**：选择 **Avalonia › New User Control** 或 **Avalonia › New Window**。插件会同时生成 `Name.axaml` 和 `Name.axaml.cs`，命名空间由最近的 `.csproj` 的 `RootNamespace` 加上文件夹路径推断，不需要手填，并会自动打开 XAML 文件。
- **新建文件模板**：插件向「添加 › 文件」贡献 5 个单文件模板（Templated Control、Resource Dictionary、Styles、Converter、Multi Converter）；C# 模板会根据最近的 `.csproj` 自动推断命名空间。
- **自动安装 XAML 语言服务器**：启动时检查 `XamlToCSharpGenerator.LanguageServer.Tool`，缺失时执行 `dotnet tool install --global … --prerelease`，完成后提示重启 OpenIDEA 以发现 `axsg-lsp`。
- **CommunityToolkit.MVVM 辅助**：在 C# 和 `.axaml` 中输入 `[` 可补全 `[ObservableProperty]`、`[RelayCommand]` 和依赖属性；在 `nameof(...)` 或实现部分方法时，会提示生成的属性/命令名（`Name`、`SaveCommand`、`SaveCancelCommand`）、`OnNameChanged` 钩子，以及 `NotifyCanExecuteChanged()`、`Cancel()`、`ExecuteAsync()` 等扩展方法。行内诊断会提示缺少 `using`、ViewModel 不是 `partial`、字段名不规范、`CanExecute`/`NotifyCanExecuteChangedFor` 目标不存在，以及 `Command="{Binding Save}"` 应改为 `SaveCommand` 等绑定问题。
- **`.axaml` 和 C# 补全不区分大小写**：插件激活时会在 Avalonia 项目的 `.openidea/settings.toml` 中写入 `[editor.completion] matchCase = false`（保留已有注释和其他键）。OpenIDEA 会立即生效，因此 Roslyn、`axsg-lsp` 和本插件的提示都不区分大小写：输入 `open` 提示 `OpenWebUrlCommand`，输入 `but` 提示 `Button`，C# 中输入 `string` 也会提示 `String`。
- **`.axaml` 中 Ctrl+左键跳转（含反编译源码）**：在绑定成员（生成的或手写的 ViewModel 属性/命令）、事件处理器、`x:Class`/`x:DataType` 类型、`StaticResource`/`x:Name` 引用上按 Ctrl+左键，会跳转到对应的 C# 声明。Avalonia 控件标签和属性（`Button`、`Command`、`Click`、`Grid.Row` 等）会像 Rider 一样，用 ILSpy 的 `ICSharpCode.Decompiler` 从项目实际引用的程序集**反编译出真实 C# 源码**并定位到对应类型/成员。首次点击某个类型时会立即打开签名存根，同时在后台排队反编译，完成后自动打开反编译源码文件并缓存到插件目录；之后再点击会直接跳进反编译源码。没有构建输出时仍回退到元数据签名存根。
- 界面跟随 IDE 的明暗主题（使用 `--openidea-*` CSS 变量）。

## 环境要求

- OpenIDEA `0.1.62` 或更新版本（插件 API `^1.24`）。
- **.NET SDK 10.0 或更新版本**，`PATH` 上有 `dotnet` 命令（已用 .NET SDK 10.0.203 和 11.0.100 测试）。内置桥接程序目标框架为 `net10.0`，可前滚到更新的 .NET 运行时。
- **操作系统**：Windows 10（22H2）或 Windows 11、Linux（x64 / arm64）、macOS（Intel / Apple Silicon）。
- 一个能正常还原并构建的 Avalonia 项目（已测 Avalonia 12.2.2，见[已知限制](#已知限制)）。
- 项目需处于**可信**状态（非 Restricted Mode），因为插件只能在可信项目中启动进程。

## 安装

### 方式 A — 安装打包好的 `.oiplugin`

先构建安装包（见[从源码构建](#从源码构建)），然后在 OpenIDEA 打开 **Settings › Plugins › 齿轮菜单 › Install Plugin from Package File…**，选择 `dist/kingxf.avalonia-0.1.9.oiplugin`（未签名包会弹出确认提示）。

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
| `process:dotnet` | 高 | 运行 `dotnet build`、`dotnet new`、Avalonia 设计器预览器，并自动安装 `axsg-lsp` |
| `events` | 低 | 跟随聚焦/打开的 `.axaml` 编辑器以打开和更新预览标签页，并响应 **Enable live preview** 设置变化 |

OpenIDEA 只在安装插件包或允许链接的开发副本时询问一次这些权限。授权会被记住：后续更新只要能力列表没有新增，就会沿用授权而不再弹窗；链接的开发副本原地重新构建、重新加载也会保留按文件夹记录的授权。未来版本新增能力时（本版本新增了 `events`，OpenIDEA 会请求一次授权），或解析到的 `dotnet` 可执行文件发生变化时，会再次请求授权——`process:dotnet` 会被解析为 `PATH` 上 `dotnet` 的绝对路径并按内容哈希固定。插件清单无法给自己授权，因此 OpenIDEA 始终会对 `process:dotnet`、`project.write` 这类高风险能力请求用户明确同意。

## 使用

### 预览页面

1. 用 OpenIDEA 打开 Avalonia 项目文件夹（确保 `dotnet restore` 能成功，或先构建一次）。
2. 打开任意 `.axaml` 文件——预览会自动出现在代码旁边。
3. 首次打开会执行 `dotnet build`（几秒到几十秒），随后启动预览器并显示画面；之后编辑 XAML 会自动刷新。
4. 用预览工具栏的 **Editor / Split / Preview** 按钮（或 **Avalonia: Preview Layout…**）关闭预览标签页、保持右侧分栏或在编辑器分组中显示预览；选择会被全局记住。点 **Editor** 关闭标签页后，可用 **Avalonia: Preview Current XAML** 或 **Avalonia: Preview Layout…** 再次打开；关闭 **Enable live preview** 开关也会关闭预览标签页并停止预览器。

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
- **提示 "No .csproj file contains …"**：请把包含 Avalonia `.csproj` 的文件夹作为项目根目录打开，而不是上层未索引到它的目录。
- **提示 "does not look like an Avalonia project"**：请引用 `Avalonia` NuGet 包并还原项目；预览器路径来自该包的 MSBuild 属性。
- **提示 `Error during IL verification: Stack underflow at 0000: newobj`**：该页面的 `x:Class` 类型没有无参构造函数（依赖注入创建的视图常见这种情况）。Avalonia 运行时 XAML 编译器需要无参构造函数。桥接程序会自动去掉 `x:Class` 和事件处理器属性后重试，页面仍能渲染，但回退模式下不会执行后台代码；也可以自行给视图加一个设计期无参构造函数。
- **`.axaml` 里补全 / 跳转仍有缺失**：控件、属性等 XAML 元数据由外部 `axsg-lsp` 语言服务器提供，插件会在启动时有 `dotnet` 的情况下自动安装；如果安装失败，请执行 `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease`，重启 OpenIDEA，并确认项目可信且已还原。绑定到 ViewModel 成员（包括 `[ObservableProperty]`/`[RelayCommand]` 生成的成员）、事件处理器、`x:Class`/`x:DataType` 类型以及 `StaticResource`/`x:Name` 引用由本插件直接解析。控件类型和属性（如 `Button`、`Command`、`Grid.Row`）由插件内嵌的 Avalonia 元数据索引（根据项目引用的 Avalonia 程序集生成）在插件私有目录生成 `AvaloniaMetadata-*.cs` 存根源码并跳转；如果 OpenIDEA 弹出包含两个目标的候选列表，选择生成的存根文件即可。插件还会在项目的 `.openidea/settings.toml` 中写入 `[editor.completion] matchCase = false`，让所有来源的补全都不区分大小写；如需恢复区分大小写，可在设置中改回。

### 新建视图文件

1. 在 Project 视图里右键目标文件夹。
2. 选择 **Avalonia › New User Control** 或 **Avalonia › New Window**。
3. 只需输入类名（例如 `LoginView`）。插件会在该文件夹生成 `LoginView.axaml` 和 `LoginView.axaml.cs`，命名空间由最近的 `.csproj` 的 `RootNamespace` 加上相对文件夹路径推断，随后打开 XAML 文件。

> 本版本新增了 `project.write` 能力（用于成对生成 `.axaml`/`.axaml.cs`），因此安装此版本后 OpenIDEA 会再询问一次，点击 **Allow** 即可；以后同能力列表的更新会沿用这次授权，不再重复询问。

### 新建项目

1. 在 OpenIDEA 里打开一个空文件夹（或任意文件夹）。
2. 运行 **Avalonia: New Project…**，选择模板并输入项目名。
3. 插件会在该文件夹下创建项目并在新窗口打开（若本机没有 Avalonia 模板，会先自动安装 `Avalonia.Templates`）。

## 从源码构建

前置：Rust（执行过 `rustup target add wasm32-wasip2`）、.NET SDK 10.0+、`openidea-plugin` CLI v0.1.62。

```bash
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
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.9.oiplugin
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

1. 插件 ID 为 `kingxf.avalonia`，发布者前缀 `kingxf` 必须与签名时使用的发布者一致。
2. 生成发布者密钥（只做一次，妥善保管）：
   ```bash
   openidea-plugin keygen kingxf.key
   ```
3. 自动升版本、构建并签名打包（在仓库根目录运行，`kingxf.key` 放在仓库根目录）：
   ```bash
   scripts/release.sh --key ../kingxf.key --publisher kingxf
   ```
   脚本会自动把补丁版本号加 1，并输出 `dist/kingxf.avalonia-<新版本>.oiplugin`。
4. 把 `.oiplugin` 上传到本仓库的 GitHub Release，并记下 SHA-256。
5. 向 [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) 提 PR：新增 `publishers/kingxf.toml`（填公钥）和 `plugins/kingxf.avalonia.toml`（填仓库地址、版本、包下载地址、sha256）。CI 校验通过后，约一小时内同步到 IDE 的默认市场。

## 更新 Avalonia 元数据索引

`plugin/src/avalonia_metadata.json` 会编译进 Wasm，并随每个 `.oiplugin` 安装包一起发布。**用户不需要任何额外操作**：升级插件时新的索引会随插件代码一起更新，不需要安装人员运行生成器。

该索引目前从已构建项目的 Avalonia 程序集生成（Avalonia 12.2.2，共 2,104 个公开类型）。Avalonia 更新公开 API 后，维护者重新生成索引并发布新版本插件即可：

```bash
# 先构建任意 Avalonia 程序，然后把输出目录（或 NuGet 的 lib/netX.Y 目录）传进去
scripts/generate-avalonia-metadata.sh path/to/MyApp/bin/Release/net10.0
scripts/release.sh
```

版本说明：

- 随包发布的索引是 Avalonia 公开 API 的快照/超集。使用 Avalonia 11.x 或其他 12.x 版本的项目，只要类型和成员没变就能继续跳转；Avalonia 后来新增的控件或属性在重新生成索引并发布新插件前不会出现在存根里。
- 生成存根中的成员签名反映生成时的快照（12.2.2），不一定与项目精确的 Avalonia 版本一致；跳转定位仍按类型/成员名匹配。
- 索引只在插件发布时重新生成。如果将来需要严格按项目实际 Avalonia 版本生成，可以在插件激活时调用 `tools/AvaloniaMetadataGenerator` 按项目生成并缓存；当前采用发布期快照，保证启动和 Ctrl+左键响应接近零开销。

## 仓库结构

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA 插件（Rust → wasm32-wasip2）
│  ├─ plugin.toml              # 清单：ID、权限、命令、设置、Web 标签页
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # 插件逻辑（预览会话、轮询、项目脚手架、MVVM 提供器、定义跳转）
│  ├─ src/avalonia_metadata.json # Avalonia API 元数据索引，用于元数据存根源码跳转
│  ├─ web/index.html           # 预览面板页面（单文件，无外部依赖）
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # 编译好的 .NET 桥接程序（会被打进 wasm）
│  ├─ decompiler-bin/          # 编译好的类型反编译辅助程序（ICSharpCode.Decompiler，会被打进 wasm）
│  └─ dist/plugin.wasm         # 构建出的组件
├─ bridge/                     # 桥接程序源码（C# / .NET 10，Avalonia.Remote.Protocol 12.2.2）
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON 握手、PNG 编码、JSON 行 stdio 协议
├─ sdk/openidea-plugin/        # 从 OpenIDEA v0.1.62 复制的 Rust 插件 SDK（Apache-2.0）
├─ scripts/release.sh          # 版本号加 1 + 测试 + 构建 + 打包
├─ scripts/generate-avalonia-metadata.sh # 重新生成内嵌 Avalonia API 索引
├─ tools/AvaloniaMetadataGenerator/      # 生成元数据 JSON 的 .NET 反射工具
├─ tools/AvaloniaDecompiler/             # 用于「跳转到反编译源码」的 ICSharpCode.Decompiler 辅助程序
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## 已知限制

- 需要 **.NET SDK 10.0+**（`PATH` 上有 `dotnet`，内置桥接程序需要 .NET 10 运行时），且项目能正常构建。
- **跨平台**：支持 Windows 10（22H2）/ Windows 11、Linux 和 macOS。来自 MSBuild 的路径会统一转换成 Unix 分隔符；启动 HostApp 时直接使用当前 `dotnet` 可执行文件的绝对路径，不依赖图形界面进程的 `PATH`；Unix 下对控制台编码设置做了保护。当前已在 Windows 上用 .NET SDK 10.0、11.0 实测；Linux/macOS 使用同一份平台无关的桥接程序与 Avalonia 跨平台的 `Avalonia.Designer.HostApp`。
- **已用 Avalonia 12.2.2 实测。** 桥接程序引用 `Avalonia.Remote.Protocol 12.2.2`；Avalonia 11.x 协议大体相同但未验证，如果旧版本握手失败，把 `bridge/AvaloniaPreviewBridge.csproj` 里的 `Avalonia.Remote.Protocol` 版本改成与项目一致后重新发布桥接程序即可。
- 预览视口由 HostApp 按 XAML 的 `d:DesignWidth` / `d:DesignHeight` 或默认 800×450 决定，不支持拖动改尺寸，只有 Fit / 100% 缩放切换。
- 使用设计期回退（视图只有带依赖注入参数的构造函数）时，不会执行后台代码的构造函数和事件处理器；绑定仍然有效，但事件不会在预览里触发。
- 预览标签页会自动为所有 `.axaml` 文件打开，包括同一目录下的非 Avalonia XAML 文件；这类文件会显示「找不到所属 Avalonia `.csproj`」的错误。AvaloniaRider 的主题切换、可运行程序集选择、Debug 预览器等功能尚未实现。
- **Preview Only** 会把预览标签页打开并聚焦在活动编辑器分组中；文本编辑器标签仍作为同组标签保留（OpenIDEA 没有隐藏编辑器标签的插件 API）。
- 预览标签页依赖 OpenIDEA 的 `editor-focused` / `file-opened` 事件跟随当前 `.axaml`。如果插件/宿主重载后没有预览，点击一下 `.axaml` 标签或运行 **Avalonia: Preview Current XAML** 即可打开。
- 修改 C# 代码后需点 **Restart**（或运行 **Avalonia: Restart Preview**）重新构建；纯 XAML 修改无需重启。
- MVVM 补全与校验是快速文本扫描，不是完整语义分析。它理解当前文档以及常见 ViewModel 文件里的 `[ObservableProperty]` / `[RelayCommand]` 惯例，但无法解析其他 `partial` 文件里任意生成的成员或复杂表达式；最终结果仍以 Roslyn 和 `axsg-lsp` 为准。
- 首次预览时的 `dotnet build` 在一次插件调用里同步执行，受 60 秒任务时限约束；特别大的项目首次还原可能超时，先在终端里 `dotnet build` 一次即可。

## 许可与致谢

- 本仓库代码：MIT（见 `LICENSE`）。
- `sdk/openidea-plugin`：来自 OpenIDEA，Apache-2.0（见 `sdk/openidea-plugin/LICENSE`）。
- 协议握手流程参考了 [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider)（MIT）和 [Avalonia](https://github.com/AvaloniaUI/Avalonia)（MIT）的 `Avalonia.Remote.Protocol`；桥接程序通过 NuGet 引用该协议包。
