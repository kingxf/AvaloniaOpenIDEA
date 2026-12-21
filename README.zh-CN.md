# Avalonia UI for OpenIDEA

[English](README.md) | 简体中文

一个 [OpenIDEA](https://openidea.sh) 的 [Avalonia](https://avaloniaui.net) 开发插件：用官方模板新建 Avalonia 项目，在编辑 `.axaml` 页面时**实时预览**，并提供轻量的 **CommunityToolkit.MVVM** 补全与行内校验——相当于 Rider 里 AvaloniaRider 预览器的 OpenIDEA 版本。

- 插件 ID：`kingxf.avalonia`
- 适用版本：OpenIDEA `0.1.62`（插件 API 1.25；清单要求 `^1.24`）
- 当前状态：预览桥接链路（`AvaloniaPreviewBridge` ↔ `Avalonia.Designer.HostApp`，含实时刷新与 XAML 报错）已在 Windows 11 + .NET SDK 11 + Avalonia 12.2.2 上实测通过；插件包已通过 `openidea-plugin check`。在 IDE 内完整使用前，需要在 **Settings › Plugins** 里授权 `process:dotnet`。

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
│  .axaml 编辑器标签页，左右分屏：                                   │
│    左 = 普通文本编辑器（未保存的内容也会被预览）                   │
│    右 = "Avalonia Preview" 自定义编辑器（web/index.html）          │
│  同一个页面也可作为右侧的 "Avalonia Preview" 工具窗口使用。        │
│        │ 每 ~220ms 发送 openidea.postMessage({"op":"poll"})        │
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
- 页面采用轮询（每 ~220ms 一次 `poll`）而不是后台推送，是因为插件 API 1.x 是同步模型，没有后台线程主动调用 UI 的通道；轮询同时起到保活插件实例的作用。
- 回复按视图 ID 路由：分屏编辑器是 `preview-editor`，工具窗口是 `preview`。一帧只发给每个已挂载的视图一次；页面刚加载时通过 `hello` 立即重发最新画面。
- 预览是「无窗口」的：HostApp 把渲染结果以帧数据发回，不弹出任何窗口，也不依赖可见桌面。

## 功能

- **默认左右分屏预览**：打开任意 `.axaml` 文件时，标签页自动分成两半——一边是文本编辑器，一边是实时预览。标签栏提供 **Editor Only** / **Editor and Avalonia Preview** / **Avalonia Preview Only** 三个切换按钮，中间分隔条可以拖动。未保存的 XAML 也会随输入刷新。
- **Avalonia Preview 工具窗口**：同一个页面也挂在右侧工具栏的工具窗口里；**Avalonia: Preview Current XAML** 命令会打开它。
- **当前文件标签**：预览工具栏会显示正在预览的 `.axaml` 文件名，鼠标悬停可看到完整路径。
- **XAML 错误提示**：语法/类型错误直接显示在预览面板底部，保留上一帧画面并变暗；修正后自动恢复。
- **Restart**：预览面板里的 **Restart** 按钮、文本编辑器上方工具栏的按钮，以及 **Avalonia: Restart Preview** 命令都会强制重新 `dotnet build` 并重启预览器（修改 C# 代码、资源或 NuGet 包后使用）。
- **Avalonia: New Project…** 命令：在当前打开的文件夹里用官方 `dotnet new` 模板创建项目（`avalonia.mvvm` / `avalonia.app` / `avalonia.xplat`），并在新窗口打开。
- **新建文件模板**：插件向「添加 › 文件」贡献 7 个 Avalonia 模板（User Control、Templated Control、Window、Resource Dictionary、Styles、Converter、Multi Converter）。`.axaml` 视图模板会询问写入 `x:Class` 的命名空间；C# 转换器模板会根据最近的 `.csproj` 自动推断命名空间。
- **CommunityToolkit.MVVM 辅助**：在 C# 和 `.axaml` 中输入 `[` 可补全 `[ObservableProperty]`、`[RelayCommand]` 和依赖属性；在 `nameof(...)` 或实现部分方法时，会提示生成的属性/命令名（`Name`、`SaveCommand`、`SaveCancelCommand`）、`OnNameChanged` 钩子，以及 `NotifyCanExecuteChanged()`、`Cancel()`、`ExecuteAsync()` 等扩展方法。行内诊断会提示缺少 `using`、ViewModel 不是 `partial`、字段名不规范、`CanExecute`/`NotifyCanExecuteChangedFor` 目标不存在，以及 `Command="{Binding Save}"` 应改为 `SaveCommand` 等绑定问题。
- 界面跟随 IDE 的明暗主题（使用 `--openidea-*` CSS 变量）。

## 环境要求

- OpenIDEA `0.1.62` 或更新版本（插件 API `^1.24`）。
- `PATH` 上有 .NET SDK（`dotnet` 命令，已用 .NET SDK 11 测试）。
- 一个能正常还原并构建的 Avalonia 项目（已测 Avalonia 12.2.2，见[已知限制](#已知限制)）。
- 项目需处于**可信**状态（非 Restricted Mode），因为插件只能在可信项目中启动进程。

## 安装

### 方式 A — 安装打包好的 `.oiplugin`

先构建安装包（见[从源码构建](#从源码构建)），然后在 OpenIDEA 打开 **Settings › Plugins › 齿轮菜单 › Install Plugin from Package File…**，选择 `dist/kingxf.avalonia-0.1.0.oiplugin`（未签名包会弹出确认提示）。

### 方式 B — 链接源码目录（开发用）

```bash
cd plugin
openidea-plugin link
```

打开 **Settings › Plugins**，在 *Linked for development* 下找到 **Avalonia UI**，点击 **Review Permissions…**，再点 **Allow**。

### 申请的权限

| 权限 | 风险 | 用途 |
| - | - | - |
| `project.read` | 低 | 找到 `.axaml` 所属的 `.csproj`、项目根目录、新建项目时定位工作目录，并读取 ViewModel 文件用于 MVVM 补全与校验 |
| `editor.read` | 低 | 读取当前 `.axaml`/C# 文档（含未保存内容），用于预览和编辑器辅助 |
| `process:dotnet` | 高 | 运行 `dotnet build`、`dotnet new` 和 Avalonia 设计器预览器 |

`process:dotnet` 会被解析为 `PATH` 上 `dotnet` 的绝对路径并按内容哈希固定；如果可执行文件发生变化，OpenIDEA 会重新请求授权。

## 使用

### 预览页面

1. 用 OpenIDEA 打开 Avalonia 项目文件夹（确保 `dotnet restore` 能成功，或先构建一次）。
2. 打开任意 `.axaml` 文件——预览会自动出现在代码旁边。
3. 首次打开会执行 `dotnet build`（几秒到几十秒），随后启动预览器并显示画面；之后编辑 XAML 会自动刷新。
4. 用标签栏的布局按钮可以隐藏编辑器或预览，也可以拖动分隔条。如果想用独立面板，从查找操作（`Ctrl+Shift+A` / `⌘⇧A`）运行 **Avalonia: Preview Current XAML**，或点击右侧工具栏的 **Avalonia Preview** 图标。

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
- **`.axaml` 里跳转到定义 / 补全 / 控件提示不工作**：这些不是本插件提供的功能。OpenIDEA 的 `axaml` 语言定义依赖外部 `axsg-lsp` 语言服务器。请先执行一次 `dotnet tool install --global XamlToCSharpGenerator.LanguageServer.Tool --prerelease`，然后重启 OpenIDEA，并确认项目可信且已还原；`axsg-lsp` 必须能在 `PATH` 中找到。

### 新建项目

1. 在 OpenIDEA 里打开一个空文件夹（或任意文件夹）。
2. 运行 **Avalonia: New Project…**，选择模板并输入项目名。
3. 插件会在该文件夹下创建项目并在新窗口打开（若本机没有 Avalonia 模板，会先自动安装 `Avalonia.Templates`）。

## 从源码构建

前置：Rust（执行过 `rustup target add wasm32-wasip2`）、.NET SDK 8+、`openidea-plugin` CLI v0.1.62。

```bash
# 1. 构建桥接程序并同步到插件里
cd bridge
dotnet publish -c Release -o out
cp out/AvaloniaPreviewBridge.dll out/Avalonia.Remote.Protocol.dll \
   out/AvaloniaPreviewBridge.runtimeconfig.json out/AvaloniaPreviewBridge.deps.json \
   ../plugin/bridge-bin/

# 2. 构建插件
cd ../plugin
openidea-plugin build          # 等价于 cargo build --release --target wasm32-wasip2 + check
# 或者：cargo build --release --target wasm32-wasip2

# 3. 打安装包（未签名）
openidea-plugin pack --out ../dist/kingxf.avalonia-0.1.0.oiplugin
```

安装 CLI：

```bash
cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.62 ide-host --bin openidea-plugin
```

仓库里已经包含构建好的 `plugin/bridge-bin/*` 和 `plugin/dist/plugin.wasm`，不重新编译也可以直接 `openidea-plugin check` / `pack`。

## 发布到 OpenIDEA 插件市场

1. 插件 ID 为 `kingxf.avalonia`，发布者前缀 `kingxf` 必须与签名时使用的发布者一致。
2. 生成发布者密钥（只做一次，妥善保管）：
   ```bash
   openidea-plugin keygen kingxf.key
   ```
3. 构建并签名打包：
   ```bash
   cd plugin
   openidea-plugin build
   openidea-plugin pack . --key ../kingxf.key --publisher kingxf --out ../dist/kingxf.avalonia-0.1.0.oiplugin
   ```
4. 把 `.oiplugin` 上传到本仓库的 GitHub Release，并记下 SHA-256。
5. 向 [l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins) 提 PR：新增 `publishers/kingxf.toml`（填公钥）和 `plugins/kingxf.avalonia.toml`（填仓库地址、版本、包下载地址、sha256）。CI 校验通过后，约一小时内同步到 IDE 的默认市场。

## 仓库结构

```
AvaloniaOpenIDEA/
├─ plugin/                     # OpenIDEA 插件（Rust → wasm32-wasip2）
│  ├─ plugin.toml              # 清单：ID、权限、命令、工具窗口、自定义编辑器
│  ├─ Cargo.toml / Cargo.lock
│  ├─ src/lib.rs               # 插件逻辑（预览会话、轮询、项目脚手架、MVVM 提供器）
│  ├─ web/index.html           # 预览面板页面（单文件，无外部依赖）
│  ├─ icons/avalonia.svg
│  ├─ bridge-bin/              # 编译好的 .NET 桥接程序（会被打进 wasm）
│  └─ dist/plugin.wasm         # 构建出的组件
├─ bridge/                     # 桥接程序源码（C# / .NET 8，Avalonia.Remote.Protocol 12.2.2）
│  ├─ AvaloniaPreviewBridge.csproj
│  └─ Program.cs               # BSON 握手、PNG 编码、JSON 行 stdio 协议
├─ sdk/openidea-plugin/        # 从 OpenIDEA v0.1.62 复制的 Rust 插件 SDK（Apache-2.0）
├─ README.md                   # English
└─ README.zh-CN.md             # 简体中文
```

## 已知限制

- 需要本机有 .NET SDK（`PATH` 上有 `dotnet`），且项目能正常构建。
- **仅在 Windows + Avalonia 12.2.2 上实测。** 桥接程序引用 `Avalonia.Remote.Protocol 12.2.2`；Avalonia 11.x 协议大体相同但未验证，如果旧版本握手失败，把 `bridge/AvaloniaPreviewBridge.csproj` 里的 `Avalonia.Remote.Protocol` 版本改成与项目一致后重新发布桥接程序即可。
- 预览视口由 HostApp 按 XAML 的 `d:DesignWidth` / `d:DesignHeight` 或默认 800×450 决定，不支持拖动改尺寸，只有 Fit / 100% 缩放切换。
- 只有静态画面，不支持在预览里点击、输入交互。
- 使用设计期回退（视图只有带依赖注入参数的构造函数）时，不会执行后台代码的构造函数和事件处理器；绑定仍然有效，但事件不会在预览里触发。
- 分屏预览会匹配所有 `*.axaml` 文件，包括同一目录下的非 Avalonia XAML 文件；这类文件会显示「找不到所属 Avalonia `.csproj`」的错误。AvaloniaRider 的主题切换、可运行程序集选择、Debug 预览器、可交互预览等功能尚未实现。
- 修改 C# 代码后需点 **Restart**（或运行 **Avalonia: Restart Preview**）重新构建；纯 XAML 修改无需重启。
- MVVM 补全与校验是快速文本扫描，不是完整语义分析。它理解当前文档以及常见 ViewModel 文件里的 `[ObservableProperty]` / `[RelayCommand]` 惯例，但无法解析其他 `partial` 文件里任意生成的成员或复杂表达式；最终结果仍以 Roslyn 和 `axsg-lsp` 为准。
- 首次预览时的 `dotnet build` 在一次插件调用里同步执行，受 60 秒任务时限约束；特别大的项目首次还原可能超时，先在终端里 `dotnet build` 一次即可。

## 许可与致谢

- 本仓库代码：MIT（见 `LICENSE`）。
- `sdk/openidea-plugin`：来自 OpenIDEA，Apache-2.0（见 `sdk/openidea-plugin/LICENSE`）。
- 协议握手流程参考了 [AvaloniaRider](https://github.com/ForNeVeR/AvaloniaRider)（MIT）和 [Avalonia](https://github.com/AvaloniaUI/Avalonia)（MIT）的 `Avalonia.Remote.Protocol`；桥接程序通过 NuGet 引用该协议包。
