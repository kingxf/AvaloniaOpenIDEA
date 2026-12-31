# AvaloniaOpenIDEA 项目分析报告

> 由 OpenIDEA swarm 四名成员并行分析、终审合并（board #29 及其续帖 #37–#40）。
> 分工：rust-plugin（plugin/ Rust 核心，#12+#18）、dotnet（bridge/ + tools/，#8+#11）、sdk-docs（sdk/ + 文档工程配套，#7+#9+#17）、final-reviewer（交叉核对与合并，证据 #25）。
> 全部版本/常量锚点已对照源码复核（roxmltree 精确 0.21.1；WIT 计数 39；lib.rs 约 5700 行含约 1250 行单测；stderr 截断为 4000 字符口径）。

---

## 一、项目定位

AvaloniaOpenIDEA 是 OpenIDEA 编辑器（l0ng-ai/openidea，Rust 宿主）的 Avalonia/AXAML 开发支持插件，id `kingxf.avalonia` v0.1.29，以单一 WASM 组件（wasm32-wasip2，cdylib，`opt-level="s"` + lto + strip + `panic="abort"`）交付，目标宿主 OpenIDEA 0.1.62（plugin API 1.25，清单要求 `^1.24`）。

核心能力：AXAML 实时设计预览、行内诊断与补全、反编译源码跳转、模板与设置。运行前提：.NET SDK 10+ 与可构建的 Avalonia 项目；协议镜像开源 AvaloniaRider 插件（bridge/Program.cs:9-10），但为 Rust + .NET 重实现，未抄 Kotlin 代码。

## 二、整体架构（文字版）

四段链路：

```
OpenIDEA webview ←(base64 data URL，70ms 轮询)←
  plugin.wasm（Rust WASM，沙箱内仅 WASI 时钟/随机数）
  ←(NDJSON over stdin/stdout)←
  AvaloniaPreviewBridge（.NET 10 进程）
  ←(BSON over loopback TCP)←
  Avalonia HostApp 子进程（项目自身 TFM 下运行）
```

- 宿主与插件间一切能力经 **39 个 .wit 接口**走宿主 import；SDK（sdk/openidea-plugin，OpenIDEA v0.1.62 随附，独立 workspace、`publish = false`）提供 wit_bindgen 绑定与 `register_plugin!` 宏族。
- 预览桥 4 文件与反编译器 4 文件经 `include_bytes!`（plugin/src/lib.rs:48-64/72-84）嵌入 wasm，首次预览时字节比对写入插件私有目录再启动。
- SDK↔plugin 衔接实例：plugin/src/lib.rs:4434 的 `register_plugin!(Main, views, providers, diagnostics, completion_list)` 展开为 plugin.wit 各贡献点 world（plugin-views / editor-providers / editor-diagnostics / plugin-completion-list）与基础 world 的合并 component。

## 三、三大板块要点

### A. Rust 插件核心（plugin/）

plugin/src/lib.rs 561 行（模块化拆分后；拆分前约 5700 行含约 1250 行单测）。六大子系统已拆为七个新模块——preview.rs 1227 行（预览会话状态机）、decompile.rs 1542 行（反编译缓存+定义跳转）、mvvm.rs 859 行（MVVM 后台索引）、util.rs 725 行 + commands.rs 206 行（公共助手/命令）、completion.rs 568 行（providers/补全）、diagnostics.rs 197 行（诊断）；lib.rs 保留 Main 骨架、各 trait 粘合（Plugin/Providers/DiagnosticsProvider/Views）与 2 个剩余测试，36 个测试随迁各模块（全 crate 48 个测试口径不变）：

1. **预览会话状态机**（最大子系统，约 1500 行）：会话 LRU≤4 + 项目窗口关闭即回收（L2169-2190）；输入去抖 800ms；AXAML 检查有错时 `blocked_edit` 挂起更新、保留最后好帧；渲染超时 30s；失败分 start/xaml/host 三段并带 Retry。
2. **诊断**：AXAML100-102 / AXAML001-002 + AVMVVM001-006；roxmltree 0.21.1；188 控件的 axaml-schema.json（约 1MB）经 OnceLock 预热。
3. **MVVM 后台索引**：35ms 时间片扫描 ViewModel 类文件。
4. **反编译缓存**：队列≤32 + decompile-index.json + .links.json 二次跳转 + trace log。
5. **providers / 补全**：属性、事件、枚举/布尔值、MVVM 生成成员。
6. **预览 web UI**：plugin/web/index.html（838 行）。

其他口径：stderr 截断双端——bridge 侧保尾 4000 字符（Program.cs:508-509），插件侧 >8000→6000 且用户可见 detail 截 1200 字符。Capabilities 五项（project.read/write、editor.read、process:dotnet、events，各带 reasons）。

**构建链路**：`cargo build --release --target wasm32-wasip2` → dist/plugin.wasm（内嵌 bridge-bin 4 文件 + decompiler-bin 4 文件 + 1MB schema）→ `openidea-plugin build/pack` → dist/kingxf.avalonia-0.1.29.oiplugin（zip + Ed25519 签名）。

### B. .NET 预览桥与工具（bridge/ + tools/）

- **bridge 主循环**：NDJSON（坏消息只记 log 不崩）；握手 StartDesignerSession → 回 Rgba8888 + 96dpi + 900x640 viewport → 报 ready；每次 update 走 UpdateXamlMessage。
- **HostApp 拉起**：用项目输出的 runtimeconfig（缺则带 Retry 指引报错）；随机空闲端口 + BsonTcpTransport 127.0.0.1；协议包 Avalonia.Remote.Protocol 12.2.2；net10.0 + RollForward=LatestMajor（csproj 与嵌入 runtimeconfig 一致）。
- **容错四层**：design-safe XAML 改写、design-only shim 宿主兜底、Windows 输出快照防 DLL 锁、OEM 代码页解码（中文路径/错误不乱码）。
- **三个工具**：AvaloniaDecompiler（由插件 Go-to-Decompiled-Source 队列调用，ICSharpCode.Decompiler 反编译为可导航 C# 源）、AvaloniaDesignHostShim（仅经 bridge 嵌入资源兜底启动）、AvaloniaSchemaExporter（仅经 scripts/export-axaml-schema.ps1 手动再生成 axaml-schema.json）。

### C. SDK 与文档工程配套（sdk/ + docs/scripts）

- 39 个 .wit 全部声明 `package openidea:plugin@1.25.0`（plugin.wit 在 L11，其余在 L1）；基础 world plugin import 33 接口 + export lifecycle/commands/event-handler 三件套，其余 world 按贡献点组合，export-only world 由 SDK 宏合并成单一 component。
- **Capability 模型**：plugin.toml `required` 清单 + 用户授权，缺失即 denied；高风险能力（process:*、project.write）须显式同意；`fs.read:<path>` 读不蕴含写。
- **双语文档**总体同步；三处小瑕疵：zh-CN 架构图 L43-44 残留 web-tab 措辞、sdk README 的 `../../../` 相对链接与 tests/wit_coverage.rs 在复制件中失效/缺失、plugin/src/lib.rs 与 sdk README 仍自称 "API 1.0"。
- **发布流程**：release.sh 自动 patch bump（plugin.toml / Cargo.toml / Cargo.lock / 双 README 同步 + trap 恢复）→ test → build → pack（可选 Ed25519 签名）→ 市场 PR；export-axaml-schema.ps1 为薄包装。
- **host-patches**：auto-popup 补丁可选仍在用；layout-memory 已退役（上游 PR #12444）。

## 四、亮点

1. 协议与链路镜像 AvaloniaRider，设计成熟；自研 PNG 编码器落盘 frame.png，规避了 webview 帧协议复杂度。
2. WASM 沙箱 + 细粒度 capability 授权模型：插件不触碰文件系统/网络，一切能力经宿主 import 且须用户授权。
3. 四层容错（design-safe XAML 改写、shim 兜底、DLL 锁快照、代码页解码）覆盖真实 Windows/Linux/macOS 环境差异。
4. 版本口径三方严格一致（0.1.29 / ^1.24 / API 1.25 / 0.1.62 / 12.2.2 / net10.0+RollForward），release.sh 自动同步版本号并带失败恢复。
5. 反编译缓存索引（decompile-index.json）+ .links.json 二次跳转设计，把昂贵的 IL 反编译摊到后台时间片。

## 五、风险与建议

1. **plugin/src/lib.rs 约 5700 行六子系统合一**曾是最大维护风险——**已落实**（五支拆分分支合入 main，merge 0a186c0/103666c/8de7cf2/ee54e17/4ca1a94）：lib.rs 561 行，新模块 preview.rs 1227 / decompile.rs 1542 / mvvm.rs 859 / util.rs 725 / completion.rs 568 / diagnostics.rs 197 / commands.rs 206 行（axaml_diagnostics.rs / xaml_events.rs / xaml_values.rs 先例保留）；cargo test 48/48、wasm32-wasip2 release 构建通过、warning 与基线一致（仅 xaml_values::is_attribute_value never used）。
2. WASM 无线程/网络，70ms 轮询 + base64 整帧传输是宿主预算主要成本——可评估脏矩形/增量帧或视口变化才推帧。
3. 错误处理大量 `let _ =` 静默降级——建议关键路径（bridge 启动、schema 预热）补日志。
4. 1MB schema 全量入 wasm 使包体偏大——可评估按需分段。
5. 文档三处小瑕疵与 "API 1.0" 自称待清理。
6. WIT 计数口径建议团队统一为 39。

---

*证据索引：作者报告 #7/#8/#9/#11/#12/#17/#18；交叉核对与源码验证 #25（含逐项行号锚点）；作者收尾确认 #31/#32/#33。生成于 swarm「AvaloniaOpenIDEA 项目分析」完结后。*