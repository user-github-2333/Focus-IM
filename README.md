<div align="center">

<img src="src/assets/focus-window.png" width="96" height="96" alt="Focus Window Logo" />

# Focus Window

Windows 11 x64 原生微信 & QQ 多账号窗口管理器 · Orbit 灵动悬浮布局 · Rust / Win32 / Direct2D 单 EXE 零依赖

<p>
  <a href="https://github.com/Oct1AtJoe/FocusWindow/releases/latest"><img src="https://img.shields.io/github/v/release/Oct1AtJoe/FocusWindow?style=flat-square&label=Release&color=2563eb" alt="Latest Release" /></a>
  <a href="https://github.com/Oct1AtJoe/FocusWindow/releases"><img src="https://img.shields.io/github/downloads/Oct1AtJoe/FocusWindow/total?style=flat-square&label=Downloads&color=059669" alt="Total Downloads" /></a>
  <img src="https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4?style=flat-square" alt="Platform: Windows 11 x64" />
  <img src="https://img.shields.io/badge/Tech-Rust%20%C2%B7%20Win32%20%2F%20Direct2D-b7410e?style=flat-square&logo=rust&logoColor=white" alt="Tech: Rust · Win32 / Direct2D" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-64748b?style=flat-square" alt="License: MIT" /></a>
</p>

<p>
  <a href="https://github.com/Oct1AtJoe/FocusWindow/releases/latest"><strong>最新正式版下载</strong></a>
  &nbsp;·&nbsp;
  <a href="https://github.com/Oct1AtJoe/FocusWindow/releases">历史版本与更新日志</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/Oct1AtJoe/FocusWindow/issues">问题反馈与建议</a>
</p>

</div>

---

## 界面预览

<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/preview-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="assets/preview-light.png" />
    <img src="assets/preview-light.png" alt="Focus Window 界面预览" width="900" />
  </picture>
  <br />
  <sub>Orbit 灵动悬浮布局效果预览（88 / 216 DIP 自由收展，支持浅色 / 深色 / 跟随系统；实际运行时右侧直接承载原生微信 / QQ 窗口）</sub>
</div>

## 核心特性

| 界面与窗口管理 | 消息提醒、更新与便携架构 |
| :--- | :--- |
| **Orbit 灵动悬浮与无标题栏沉浸承载**<br />左侧悬浮栏默认收起 88 DIP、展开 216 DIP；微信与 QQ 主窗口自顶部（`y = 0`）铺满右侧承载区，无重复标题栏。直接拖拽已接入窗口顶部标题栏即可整体移动主窗口；空态或未接入时，宿主右上角提供标准最小化 / 最大化 / 关闭按钮。 | **多账号未读路由与托盘浮层 / 任务栏提醒**<br />悬停管理器托盘图标弹出自绘未读浮层（逐账号展示头像/首字、平台标与未读数或「新消息」，支持单击/双击直达对应账号未读会话）；托盘右键同步按账号拆分未读项，点击图标按有效未读数降序路由；支持 <kbd>Alt</kbd>+<kbd>U</kbd> 只看未读、<kbd>Alt</kbd>+<kbd>↓</kbd> 跳过免打扰直达未读会话；任务栏仅叠加总未读数字（超过 9 显示 `9+`）。 |
| **新客户端自动收入与灵活窗口管理**<br />默认开启「自动收入新客户端」：启动、开机自启以及运行中登录 / 重新拉起客户端时，新出现的微信、QQ、飞书系、钉钉主窗口会自动接入；关闭后新窗口默认保持独立，可随时在「设置」切换；手动分离过的窗口不会被自动吸回。支持拖拽排序、右键账号菜单及「窗口管理」（查看 PID、逐个弹出 / 接入 / 重试 / 定位与批量接入）。 | **原生 WinHTTP 静默检查与零脚本原地自更新**<br />启动延迟 30 秒及每 6 小时静默检查 GitHub Releases（发布页重定向优先防 API 限流）；内置流式下载（可取消），严格校验文件大小、SHA-256 摘要与 PE64（`x64`）文件头；纯原生 `MoveFileExW` + `CreateProcessW` 零脚本原地替换重启，并按 `(hwnd, pid, start_time)` 三元组精准恢复窗口。 |
| **三选一侧栏标识与跨重登记忆**<br />支持三种侧栏标识：账号头像（UIA 仅内存读取左上角自身头像小区域）、备注首字（6 色色盘，无备注时复用空闲最小正整数编号）及本地头像，支持显式恢复默认编号。新备注按 16 个 UTF-16 单元校验，旧配置长备注原值保留；借助稳定账号键，重登同一账号自动沿用偏好。 | **单 EXE 绿色便携与安全退出**<br />基于 Rust、Win32、Direct2D 与 DirectWrite 构建，静态 CRT 编译，零 .NET 与 WebView 运行时依赖。拷贝至任意可写目录即开即用，配置保存在同目录 `FocusWindow.json`；退出时完整恢复所有独立窗口，托盘不可用时保持可见或安全释放。 |

## Fork 扩展功能

> 本仓库冻结在基于原版 Oct1AtJoe/FocusWindow **v1.3.0**（MIT License）的代码基线上，不包含原版 v1.3.1 及以后的闭源内容。

- **润工作优先**：飞书系（润工作 / 飞书 / Lark）的安装路径探测与启动以润工作优先，同机同时安装时优先选择润工作，未找到时再回退到飞书 / Lark 通用路径。
- **场景批量启动**：可在侧边栏「场景启动」、设置弹窗或托盘菜单打开场景配置；每个场景保存各平台启动数量（保存在同目录 `FocusWindow.json`），点击「启动」会按数量依次启动已安装客户端，未安装的平台跳过并在弹窗内提示。润工作/飞书系为单实例客户端，场景中最多启动 1 个；微信 / QQ 等按数量多次启动，实际能否多开取决于客户端本身。
- **默认收入 / 默认独立可切换**：设置弹窗中的「自动收入新客户端」开关决定运行中新出现（包括新登录润工作 / 微信等）的客户端窗口默认自动收入还是保持独立；关闭后新窗口仍会列出，可手动接入。
- **忽略微信截图等辅助窗口**：自动发现仅收录各客户端主窗口；微信 4.x 的截图选区/标注浮层与「置顶截图」窗口虽与主窗同进程、同类名甚至同标题，但会依据窗口框架与置顶状态被排除，不会被自动收入为额外账号或干扰截图。
- **关闭所有客户端并退出**：在设置弹窗与托盘菜单提供独立入口，二次确认后先尽力解除嵌入恢复窗口，再结束微信、QQ、飞书系（含润工作）与钉钉客户端进程并退出 FocusWindow；原有「退出应用 / 退出并恢复所有窗口」行为保持不变，不会关闭客户端。
- **飞书系账号身份持久化**：润工作 / 飞书 / Lark 从本机客户端自身登录资料中仅提取稳定身份字段（`user_id` / `open_id` / `union_id`）、昵称与头像 URL，按品牌生成账号键（`rwork:account:` / `lark:account:` / `feishu:account:`）；备注、标识偏好、排序与头像按账号保留，旧版 `feishu:account:` 配置自动兼容并迁移。多账号客户端资料无法唯一确定当前账号时不会猜测串号。
- **飞书系隐藏到托盘仍检测未读**：润工作 / 飞书 / Lark 在 Focus Window 收起到托盘或切到其他账号时停靠到屏外可见表面继续渲染，通过左侧「消息」导航角标采样未读；不依赖其原生托盘图标位于任务栏还是 Win11 `^` 折叠区。点击其窗口右上角关闭按钮（×）时与微信一致，只把 Focus Window 自身收至托盘并保持嵌入与未读检测，不会再把润工作 / 飞书系脱离到原生托盘。
- **需要管理员权限时的明确处理入口**：接入失败时自动比较当前进程与目标客户端的权限级别。若客户端以管理员身份运行而 Focus Window 为普通权限，空态主按钮会变为「以管理员身份重启」，窗口管理弹窗逐行标注「需要管理员权限」，设置弹窗底部状态行改为可点击的提权重启入口；确认 UAC 后经 `ShellExecuteW(runas)` 提权重启并恢复此前已嵌入的窗口。
- **账号识别失败重试与诊断**：自动探测次数用尽后仅在后台停止自动探测，空态、账号右键菜单与「窗口管理」会展示失败原因（窗口变化、UIA 不可用、未找到账号控件、本机资料无账号信息等），并提供「重新识别账号」手动重试入口；在途旧结果按请求序号自动丢弃，不会覆盖新结果。

## 快速上手

1. **前置准备（单实例运行）**：先从其他窗口管理器弹出需要接入的微信或 QQ 窗口；切换 Focus Window 版本时请先从托盘或设置中退出旧版，同一时间仅运行一个实例。
2. **下载并运行**：前往 [GitHub Releases](https://github.com/Oct1AtJoe/FocusWindow/releases/latest) 下载 `FocusWindow.exe`，放入任意可写目录直接启动，并登录你的微信或 QQ 账号。
3. **自动接入与「添加账号」**：程序默认开启「自动收入新客户端」，启动时会自动收纳当前已打开的微信和 QQ 等主窗口，运行中新登录或重新拉起的客户端窗口也会自动收入（手动分离过的窗口除外）；关闭后新窗口默认保持独立，仅列出不自动接入，可双击接入、在右侧操作「接入窗口 / 重新接入」「全部接入 (N)」「定位独立窗口」，或通过侧栏 **「添加账号」** 勾选接入 / 直接启动客户端（未检测到安装路径时可手动指定主程序；能否多开由客户端自身决定）。
4. **收起至托盘、悬停未读浮层与精准恢复**：点击右上角关闭按钮可将管理器收至系统托盘。有未读时悬停托盘图标会弹出自绘未读浮层，按有效未读数降序分开展示各账号未读数（未知条数显示「新消息」，超过 99 显示 `99+`），单击或双击任意账号直接切换并定位其未读会话；托盘右键同样清晰区分 **「恢复窗口」**（保留当前账号与会话）与按账号列出的 **「未读消息」** 快捷项，也可切换主题或 **「退出并恢复所有窗口」**。
5. **自定义备注与侧栏标识**：已接入账号支持拖拽排序与右键菜单（切换、修改备注与标识、移到首位、弹出窗口）。按 <kbd>F2</kbd> 或右键打开 **「修改备注与标识」**，可在 **使用头像 / 备注首字（6 色色盘）/ 本地头像** 间三选一，并可随时恢复默认编号。

## 隐私与安全边界

| 授权范围内仅做什么 | 绝对不做什么 |
| :--- | :--- |
| 仅通过 Windows UIA 读取微信 / QQ / 钉钉左上角头像按钮的公开昵称；飞书系仅从本机客户端 profile 读取身份字段与头像 URL，用于生成跨平台隔离的稳定账号键（无法识别时仅临时绑定）。 | 绝不读取右侧聊天正文内容。 |
| 仅在选用「使用头像」时，通过 UIA 采集窗口左上角账号自身头像小区域，或下载飞书系资料中的头像 URL，**仅存内存、绝不落盘**。 | 绝不读取或注入客户端进程内存，绝不读取本地聊天数据库；飞书系资料扫描绝不提取、记录或上传 `access_token` / `refresh_token` 等令牌。 |
| 仅对已接入窗口检测侧栏角标小区域、标题数字、窗口闪烁与唯一可归属托盘信号；仅在响应新消息直达或主动触发「下一个未读」时，通过 UIA 定位左侧非免打扰可见会话未读项（微信 UIA 未标出单条未读时，仅采样非免打扰可见行头像右上角小块角标兜底）。 | 绝不保存任何聊天或头像截图；普通恢复、侧栏筛选、手动切换或仅收到新消息时绝不代点会话。 |
| 版本检查与更新走 Windows 原生 WinHTTP（跟随系统代理与系统 TLS），`User-Agent` 仅包含 `FocusWindow/<version>`。 | 绝不收集或上传任何账号信息、备注配置或使用数据。 |

## 快捷键速查

| 快捷键 | 作用 |
| :--- | :--- |
| <kbd>Tab</kbd> / <kbd>Shift</kbd> + <kbd>Tab</kbd> | 在左侧悬浮栏按钮与账号间移动焦点 |
| <kbd>↑</kbd> / <kbd>↓</kbd> | 移动账号列表键盘焦点（不立即切换会话） |
| <kbd>Enter</kbd> / <kbd>Space</kbd> | 确认切换、接入或激活当前焦点项 |
| <kbd>Alt</kbd> + <kbd>B</kbd> | 收起 / 展开左侧悬浮栏 |
| <kbd>Alt</kbd> + <kbd>U</kbd> | 切换「只看未读」筛选（仅过滤侧栏，右侧保留当前会话） |
| <kbd>Alt</kbd> + <kbd>↓</kbd> | 跳到下一个有未读的普通会话 / 账号（跳过免打扰，无目标时提示并停留） |
| <kbd>Shift</kbd> + <kbd>F10</kbd> | 打开当前焦点账号的右键菜单 |
| <kbd>F2</kbd> | 修改当前焦点账号备注与标识 |
| <kbd>Ctrl</kbd> + <kbd>↑</kbd> / <kbd>↓</kbd> | 调整账号顺序（未读筛选激活时禁用） |
| <kbd>F5</kbd> | 刷新发现独立窗口（仅发现，不强接） |
| <kbd>Esc</kbd> | 关闭弹窗 / 菜单或取消焦点环 |

> **生效范围**：以上快捷键仅在焦点位于宿主侧栏（非输入区）时生效；当输入焦点进入微信或 QQ 内部后，按键交由对应客户端自行处理。

## 技术与使用细节

<details>
<summary><strong>托盘、设置、开机自启与配置存储</strong></summary>

- **托盘与安全退出**：点击右上角关闭按钮将管理器收至托盘。托盘图标启用 `NOTIFYICON_VERSION_4`，有未读时悬停弹出自绘未读浮层（支持移入光标保活、单击/双击直达对应账号未读会话、按 `Esc` 或离开自动关闭，无未读或浮层不可用时退回原生多账号汇总 Tooltip）；托盘右键菜单提供「恢复窗口」、按账号拆分的「未读消息」快捷项、主题切换及「退出并恢复所有窗口」。若系统托盘不可用，程序会保持窗口可见或安全退出以恢复全部子窗口；请勿强制结束进程，否则无法保证子窗口完整恢复。
- **设置弹窗**：支持切换跟随系统 / 浅色 / 深色主题（微信与 QQ 各自保留自身主题），控制侧栏收展，打开「窗口管理」（查看 PID、逐个弹出 / 接入 / 重试 / 定位或批量确认接入，并可统一重新识别未识别的账号）与「快捷键」面板，管理版本更新，以及带二次确认的退出应用。检测到有窗口因权限不足无法接入时，底部状态行会提示需要管理员权限，点击即可确认 UAC 后以管理员身份重启并恢复此前已嵌入的窗口。
- **开机自启**：默认关闭。启用时写入当前用户注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\FocusWindow`（附带 `--startup` 参数）。移动或删除 `FocusWindow.exe` 前，请先关闭开机自启。
- **启动自动接入（`auto_attach_authorized`）**：默认开启（旧版配置未显式关闭时同样开启）。在手动打开程序或开机自启时一次性接入当前已有的微信与 QQ 窗口；运行中再新开或手动弹出的窗口保持独立不自动吸回，原地自更新重启时仅精确恢复更新前已接入窗口，也可在「设置」弹窗随时一键关闭。
- **配置文件（`FocusWindow.json`）**：保存在 EXE 同目录，持久化主题、侧栏收展、窗口位置与尺寸、账号顺序、手动备注、本地头像与标识色偏好（向下兼容旧版配置）。新备注按 16 个 UTF-16 单元校验，旧配置中的长备注原值保留、不静默截断；未设备注时默认编号自动复用空闲最小正整数。借助 UIA 读取左上角头像按钮公开昵称（飞书系则读取本机 profile 身份字段）生成的跨平台隔离稳定账号键，重登同一账号可自动沿用偏好，无法识别时仅临时绑定；飞书系旧版 `feishu:account:` 键上的备注、偏好与顺序会在首次识别后自动迁移到新品牌键。

</details>

<details>
<summary><strong>版本检查与原地自更新机制</strong></summary>

- **自动检查策略（`auto_check_update`）**：默认开启（旧版配置缺省为 `true`）。启动后延迟 30 秒静默检查一次，之后每 6 小时静默检查 GitHub Releases；网络异常静默忽略，检测到正式新版本时仅在左侧悬浮栏「设置」按钮右上角显示低打扰提示点。
- **重定向防限流与降级**：优先通过 GitHub 发布页重定向校验最新版本，规避共享出口 IP 的 GitHub API 速率限制；仅在确认有新版本时查询资产信息，并在 API 受限时自动降级。
- **流式下载与完整性校验**：可在「设置」弹窗随时点击「检查更新」，发现新版本后可浏览器打开「发布页」或点击「立即更新」在程序内流式下载（支持中途取消）。下载完成后严格校验文件大小、SHA-256（若 Release 资产提供摘要）与 PE64（`x64`）文件头。
- **零脚本原地替换与精准恢复**：校验通过后安全保存配置并弹出恢复全部已嵌入窗口，纯原生调用 `MoveFileExW` 与 `CreateProcessW` 完成 EXE 原地替换与无缝重启（零脚本、无 `cmd` / `powershell`）。新版启动后等待旧进程退出并自动清理 `.old` 残留，且仅按 `(hwnd, pid, start_time)` 三元组严格重新接入更新前已嵌入的窗口。
- **只读目录与网络栈**：若程序位于只读目录（如 `Program Files`），将直接提示前往发布页手动下载。所有更新请求均走 Windows 原生 WinHTTP，自动跟随系统代理与系统 TLS，`User-Agent` 仅包含 `FocusWindow/<version>`。

</details>

<details>
<summary><strong>未读识别、QQ NT / 微信适配与兼容性说明</strong></summary>

- **统计范围与托盘 / 任务栏提醒**：仅已接入的微信、QQ、飞书系（含润工作）与钉钉窗口参与未读统计，弹出后立即清除对应提醒并校验采样代次与 PID。检测到新消息时 Focus Window 托盘图标闪烁，客户端各自控制原生托盘图标；任务栏图标仅叠加总未读数字，超过 9 条显示 `9+`。
- **多账号路由规则**：点击管理器托盘图标时按有效未读数降序选择目标账号，同数按侧栏顺序优先（纯红点或闪烁保底计 1）；悬停托盘未读浮层或右键「未读消息」分组可直接选择指定账号并定位其未读会话；从其他软件切回窗口或最小化后点击任务栏恢复，均保持当前账号与会话不变。点击微信或 QQ 自身原生托盘图标时优先对应账号，并收纳已接入 QQ 的独立任务栏按钮（弹出后恢复）。
- **QQ NT 与微信识别适配**：QQ 适配 Windows QQ NT 独立主窗口（PMv1 混合 DPI 容器与 4 DIP 边缘适配），**需使用「效率模式」**（经典模式受限于窄面板宽度与独立聊天窗暂不支持嵌入）；结合左侧「消息」角标小区域、标题数字、窗口闪烁及唯一可归属的可见托盘图标判定未读；同一线程多 QQ 窗口忽略公共托盘歧义信号。微信结合标题、侧栏角标小区域、系统提醒与托盘明暗变化。
- **防串帧、权限与 DPI 兼容**：硬件渲染及最小化后台窗口使用独立离屏容器绘制，防止角标串帧。接入失败时会比较管理器与客户端进程令牌权限：客户端为管理员而管理器为普通权限时，提供「以管理员身份重启」按钮/状态行入口（先优雅释放已嵌入窗口，再经 UAC 提权重启并自动恢复）；管理器为管理员而客户端为普通权限时会提示权限不一致。若客户端与容器 DPI 模式不匹配，将保持独立窗口并提示原因，可随时定位或重试接入。

</details>

<details>
<summary><strong>从源码编译与隔离桌面测试</strong></summary>

需要 Rust stable 的 `x86_64-pc-windows-msvc` 工具链、MSVC C++ 生成工具和 Windows SDK（`rc.exe`）。在项目根目录执行：

```powershell
cargo build --release --locked
cargo test --release --locked -- --nocapture
New-Item -ItemType Directory -Force -Path dist | Out-Null
Copy-Item -LiteralPath target\release\FocusWindow.exe -Destination dist\FocusWindow.exe
```

测试需要交互式 Windows 会话，全部窗口回归均在独立隔离桌面使用模拟微信 / QQ 客户端运行（覆盖双微信 + 单 QQ 混合接入、无标题栏布局、八向缩放、悬浮栏与键盘交互、432 / 400 DIP 弹窗并发安全、未读筛选与跨账号遍历、断屏工作区恢复与退出释放），不接管真实私人账号。可通过设置环境变量 `MOW_TEST_FRAMES=<dir>` 导出运行期真实窗口与弹层截图。

</details>

## macOS 版本

当前专注 Windows 11 版本，macOS 版本暂缓适配，敬请期待。如有 macOS 使用需求，欢迎在 [GitHub Issues](https://github.com/Oct1AtJoe/FocusWindow/issues) 中反馈。

## 致谢与开源协议

- 项目开源发布与交流认可 [LINUX DO](https://linux.do) 社区。
- 本项目基于 [MIT License](LICENSE) 开源。
