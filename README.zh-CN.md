# Limina

<p align="center">
  <img src="assets/branding/limina-wordmark-banner.svg" alt="Limina 字标" width="520">
</p>

<p align="center">
  <strong>机器之间的门槛。</strong>
</p>

<p align="center">
  <a href="README.md">English</a> | 简体中文
</p>

<p align="center">
  <a href="https://github.com/GuNanOvO/limina/actions/workflows/ci.yml"><img src="https://github.com/GuNanOvO/limina/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/GuNanOvO/limina/actions/workflows/windows.yml"><img src="https://github.com/GuNanOvO/limina/actions/workflows/windows.yml/badge.svg" alt="Windows CI"></a>
  <a href="https://github.com/GuNanOvO/limina/releases"><img src="https://img.shields.io/github/v/release/GuNanOvO/limina?display_name=tag" alt="最新版本"></a>
  <a href="#许可证"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="许可证：MIT OR Apache-2.0"></a>
  <a href="#平台支持"><img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows-lightgrey.svg" alt="平台：Linux 与 Windows"></a>
</p>

Limina 是一款面向 Linux 与 Windows 的对称、点对点软件 KVM。一套物理键盘和鼠标可以通过局域网控制多台电脑。每台机器都是网络中的平等成员：没有控制端/被控端角色，没有服务器，也没有中心代理。

输入只在明确跨越相邻屏幕边缘后，按照目标端已接受的租约发送。即使某个节点没有开启本机键鼠捕获，它仍然可以被操作，也可以通过进入时的边缘把输入交还给来源端。

## 核心特性

- **点对点网状网络** — 任意成员都可以显示一次性配对码；新设备通过任意已有成员加入整个网络。可以保存多个网络，但同一时间只有一个处于活跃状态。
- **端到端认证传输** — SPAKE2 一次性配对码与固定 Ed25519 身份，基于 QUIC（UDP 29381）的双向 TLS 1.3 承载 LWP v1 五车道协议（Lane 0 指针/校准数据报、Lane 1 输入、Lane 2 控制、Lane 3/4 批量流）。配对使用 TCP 29382；局域网发现同时使用 UDP 29383 广播与 mDNS/DNS-SD `_limina._udp.local.`（UDP 5353）。mDNS 只在发现接口过滤器允许的网卡上发送；发现结果仅作为候选提示，绝不授予信任；在可信局域网/VPN 接口上需放行 UDP 29383 与 5353。
- **Linux，包括无头环境** — 节点以专用且无特权的 `limina` 系统用户运行；`limina-helper` 以无网络能力、空 capability 集合的专用 `limina-helper` 用户运行，并通过 udev 获取 `evdev`/`uinput` 权限。KDE Plasma（KWin 脚本）、GNOME Wayland（Shell 扩展 + bridge）、X11 以及 wlroots/兼容合成器由运行时选择的 `limina-bridge` 支持。没有键盘的 SSH 主机也可以通过 CLI 完成配置。Linux 多点触控板在开启 `capture_linux_touchpad`（默认开启）时通过翻译后的相对位移路径捕获，而 `PropType::DIRECT` 触摸屏、手写板/数位板以及单轴绝对设备仍被排除。
- **Windows** — MSI 会安装 `LiminaNode` 服务（Session 0，LocalSystem）、每会话 `limina-helper` 和带按机器自启的中等完整性级别托盘 agent。随 ZIP 提供的 `install-service.ps1` 脚本会注册相同的服务与每会话 helper 布局，但不会安装或自启托盘 agent。便携模式（不传 `--service` 直接运行 `limina-node.exe`）会把普通用户 helper 内嵌到节点进程中。UIPI 与安全桌面边界默认 Fail-Closed；锁屏与 UAC 安全桌面输入只在已安装服务模式下由用户显式开启。
- **对称捕获模型** — “捕获”只决定本机键鼠是否可以离开本机，不阻止他人入站和回切边缘。按目标租约、冲突模式、紧急看门狗以及可配置的边缘切换临时暂停快捷键，保证多机环境始终可恢复。
- **动作快捷键与输入舒适度** — 可配置动作快捷键切换到编号或下一台在线设备、回到本机、切换边缘暂停或本机捕获、切换游戏模式，并支持鼠标侧键；紧急逃生键始终优先。按目标设备配置的滚轮速度与自然滚动反转在源端应用，不会对高分滚轮重复缩放。游戏模式是手动开启的临时相对位移模式，会阻止目标端边缘回切直到退出。启用视觉提示时可晃动鼠标显示短暂的定位光标圆环；Wayland 下定位环回退到最近已知位置或主显示器中心。
- **多机便利能力** — 记住每台设备有限数量的候选连接地址，固定 IP 优先并采用低延迟 Happy-Eyeballs 拨号；在拓扑画布上隐藏单块显示器并保留一键恢复；使用 `limina watch --json` 只读输出状态增量事件流。
- **默认开启的剪贴板同步** — 在已连接设备之间同步复制的纯文本、富文本、图片与文件。自动阈值内的文件/文件夹在聚焦停留后自动传输；更大的内容通过原生通知、桌面界面或 `limina clipboard accept` 显式接收。仅 `--no-clipboard` / `-NoClipboard` 或关闭模式可禁用剪贴板同步。
- **显式定向发送文件/文件夹** — 将文件或文件夹拖放到已连接设备卡片，或运行 `limina send <peer> <path>`，接收端确认后通过 LWP Lane 4 以用户态进程流式传输，并保存到接收端 `~/Downloads/Limina/`，使用安全重名处理、摘要校验与 Windows MOTW 标记。该流程不会覆盖或修改剪贴板内容，节点进程不会接收本地文件路径或触碰用户文件；显式同意不受剪贴板模式限制，但仍遵守锁屏、休眠、暂离与网络等安全门控。
- **托盘界面与 CLI** — 浅色/深色 `egui` 桌面界面覆盖配对、网络、拓扑、状态、诊断、设置、快捷键、动作绑定、按设备指针/滚轮控制、隐藏显示器和拖放文件发送；`limina` 提供状态、发现、配对、拓扑、租约、诊断、`watch --json`、`send`、`peer pin/unpin` 与 `game-mode` 命令。

以上能力均已有自动化测试覆盖；真实硬件、桌面合成器、Windows 运行期与多机实测边界见 [`docs/PLATFORMS.md`](docs/PLATFORMS.md)。

## 界面预览

<p align="center">
  <img src="docs/screenshots/status-zh.png" alt="状态页：已暂停共享，并显示两台已连接设备" width="620">
</p>

<p align="center">
  <img src="docs/screenshots/layout-zh.png" alt="当前网络与屏幕拓扑页：两台已连接设备的屏幕左右相邻，并显示校准屏幕接缝按钮" width="680">
</p>

<p align="center">
  <img src="docs/screenshots/calibration-zh.png" alt="全屏屏幕接缝校准覆层：范围线与保存、恢复默认、取消控件" width="680">
</p>

截图展示简体中文桌面界面，拍摄于 Linux/X11 环境，使用回环网络上的两个 dry-run 节点。

## 安装

### Linux

从已发布的 GitHub Release 一键安装（POSIX `sh`，可在没有图形界面的 SSH 环境使用）：

```sh
curl -fsSL https://github.com/GuNanOvO/limina/releases/latest/download/get-limina.sh \
  | LIMINA_VERSION=0.4.0 sh
```

或从本地检出目录运行安装脚本（脚本下载所选已发布版本）：

```sh
LIMINA_VERSION=0.4.0 ./packaging/get-limina.sh
```

安装脚本会识别 APT/DNF/pacman 发行版，下载对应包和 `SHA256SUMS`，校验后安装，并在存在控制终端时询问是否执行 setup。不可变的 ostree 系统（Silverblue/Kinoite/Bazzite）会通过 `rpm-ostree` 分层安装 RPM 并提示重启；SteamOS 与 NixOS 会明确提示为不支持的包目标，而不是强行写入 `/usr`。`LIMINA_REPO_BASE` 可以指向镜像或 [`packaging/README.md`](packaging/README.md) 中描述的静态软件仓库。

本地构建使用 [`packaging/nfpm.yaml`](https://github.com/GuNanOvO/limina/blob/main/packaging/nfpm.yaml) 生成 `.deb`、`.rpm` 和 Arch `.pkg.tar.zst`：

```sh
packaging/nfpm/build.sh
sudo apt install ./dist/packages/limina_0.4.0_amd64.deb
sudo limina-setup
```

Linux 软件包会创建专用的 `limina` 系统用户与 `limina-helper` 用户，安装 systemd 单元、udev 规则、桌面入口以及用户级 agent/bridge 单元。软件包会创建 `/etc/limina`，一次性执行的 `sudo limina-setup` 会写入由 root 管理的 `/etc/limina/limina.env`。默认不启用开机自启；设置页面可以创建用户级自启项，并同步调整下次登录所需的服务与用户单元。

### Windows

请从 [GitHub Releases](https://github.com/GuNanOvO/limina/releases) 下载 MSI 或便携 ZIP。当前公开构建是**未签名的开发包**（除非对应 Release 已配置签名）；Windows 代码签名不是运行应用的必要条件，但未签名下载可能触发 SmartScreen 提示。

MSI 会把 `limina-node.exe` 安装为 `LiminaNode` 服务，创建 Domain/Private 防火墙规则、开始菜单快捷方式、按机器自启，以及默认开启的剪贴板同步（交互式功能树中默认勾选 `Clipboard`，取消勾选即关闭）。交互式安装或升级完成后，它会通过 Explorer 拉起中等完整性级别的 agent。关闭窗口遵循本地“隐藏/询问/完全退出”设置；**退出 Limina** 会释放捕获并停止服务、helper 与 bridge。登录自启开关也会调整服务启动类型，并在关闭时移除旧的机器级 Run 项。便携 ZIP 可以不安装服务，直接运行相同的四个二进制；其中附带的 `scripts/install-service.ps1` 可用 `-NoClipboard` 关闭剪贴板同步，并注册与 MSI 相同的 LocalSystem 服务和每会话 helper 布局，并接受 `-Clipboard`，但不会安装或自启托盘 agent。未签名的开发 ZIP 需在检查二进制后向脚本传入 `-RequireSignature:$false`；已签名发布使用默认签名校验。便携与脚本安装默认关闭剪贴板共享。WiX/manifest 细节见 [`packaging/windows/README.md`](packaging/windows/README.md)。

### 校验发布产物

官方 Release 提供 `SHA256SUMS.txt`、`SHA256SUMS`，并为所有上传的资产提供 GitHub 构建来源证明。安装前请先校验校验和与来源证明：

```sh
sha256sum -c --ignore-missing SHA256SUMS.txt
gh attestation verify limina_0.4.0_amd64.deb --repo GuNanOvO/limina
```

Linux 软件包、Windows ZIP/MSI 与 `get-limina.sh` 的完整资产列表和校验命令见 [`docs/RELEASE-VERIFICATION.md`](docs/RELEASE-VERIFICATION.md)。

## 快速开始

1. **安装**：在每台电脑上安装并完成一次性系统设置（Linux 执行 `sudo limina-setup`；Windows MSI 会自动配置服务）。
2. **配对设备**：在任意成员上打开 **添加设备**（或执行 `limina pair start --wait`）显示 120 秒有效的一次性 8 位配对码；在加入设备上输入成员地址和配对码（或使用托盘的分阶段配对流程）。配对会交换固定的 Ed25519 证书并加入整个网络。
3. **排列拓扑**：在网络布局页面中，每台机器是一张带 Left/Right/Top/Bottom 邻居的卡片。拓扑图是全网同步的，修改按 Lamport revision/author 收敛。在使用本机键鼠的机器上开启 **捕获**，然后跨越共享边缘操作邻居。

常用 CLI 命令：

```sh
limina status
limina discover
limina pair join 192.0.2.20:29382 12345678
limina discover --interface tailscale0 --target 100.64.0.2:29383
limina watch --json
limina send desk ./report.pdf ./photos
limina peer pin desk 192.0.2.20:29381
limina game-mode on
```

`192.0.2.0/24` 是 RFC 5737 文档地址空间；`100.64.0.2` 是常见于 Tailscale 的共享/CGNAT 地址空间示例。配对意图、网络操作、租约语义、拓扑收敛和持久化细节见 [`docs/NETWORKS.md`](docs/NETWORKS.md)。若局域网发现被防火墙阻断，需在可信局域网/VPN 接口放行 UDP 29383 与 mDNS UDP 5353；也可直接使用显式地址配对。

### 捕获、暂离与恢复

- **暂停捕获**：停止本机输入捕获和转发，但保持节点在线；他人入站输入与回切边缘仍然可用。
- **暂离网络**：结束所有涉及本机的连接并暂停本机参与，但保留成员关系。**重连**只重建 mesh 会话，不会自动恢复焦点目标或链接。
- **控制模式**：默认使用互斥模式（单个入站来源），也可使用混合模式（多个来源并发，与本机输入共存）。
- **紧急焦点**：将控制权拉回本机物理键盘/鼠标，并取消所有涉及本机的链接。默认拉回组合键是 `Ctrl+Alt+Shift+F12`。
- **临时暂停边缘切换**：使用 `limina suppress on` / `off`，或配置的快捷键（默认 `Ctrl+Alt+Shift+Pause`）。该暂停只保存在内存中，会在断连、看门狗恢复、锁屏/休眠/安全桌面阻塞、重连或拉回输入快捷键时清除。快捷键的远端反馈是 agent 窗口内 toast，窗口隐藏时不保证可见；默认快捷键可在设置中修改。

### 剪贴板

剪贴板同步默认开启，可在同一网络的设备之间同步复制的纯文本、富文本、图片与文件。设置页提供“全部内容”“文本和图片”“关闭”三种模式；自动文件阈值以内的文件/文件夹在聚焦停留后自动传输，更大的文件/文件夹通过原生通知、桌面界面或 `limina clipboard accept` 显式接收。`liminad --no-clipboard` 可在本次运行中强制关闭剪贴板同步，旧的 `--clipboard` 参数与 `limina-bridge --clipboard` worker 已不再接受。Windows MSI 默认勾选的 `Clipboard` 功能不添加额外服务参数（保持开启）；取消勾选，或运行 `install-service.ps1 -NoClipboard`，会追加 `--no-clipboard` 以关闭同步。剪贴板同步仍只在网络活跃、会话允许且没有锁定或休眠时放行。完整平台矩阵和验证边界见 [`docs/PLATFORMS.md`](docs/PLATFORMS.md)。

显式定向发送独立于剪贴板同步：`limina send` 或在设备卡片上拖放文件会向单个目标发起文件/文件夹 offer，目标必须确认；接收端保存到用户 `~/Downloads/Limina/`，带摘要校验与 Windows MOTW 标记。节点只负责控制消息与 Lane 4 流转发，不接收本地文件路径；所有磁盘读写都由桌面 CLI/agent/worker 用户态进程完成，剪贴板内容保持不变。

## 平台支持

| 平台 | 状态 |
|---|---|
| **Linux** | 支持 KDE Plasma 6 Wayland、GNOME Wayland、X11 以及 wlroots/兼容 Wayland 合成器。输入由无特权的 `limina-helper`（`evdev`/`uinput`）处理，边缘桥在运行时选择。部分路径已有单元测试，但仍等待物理机或合成器验证——请查看 [`docs/PLATFORMS.md`](docs/PLATFORMS.md)。 |
| **Windows** | 已实现普通交互桌面，支持已安装服务模式或便携模式。锁屏/UAC 安全桌面输入是已安装服务模式下默认关闭的可选能力，需要执行 `limina admin-windows on` 和 `limina remote-unlock on`；物理机验收和签名发行包仍未验证。 |
| **macOS** | **不支持 / 未开始。** 当前不声明任何 macOS 功能或签名能力。 |

公开能力矩阵（包括已实现与仍待硬件验证的边界）维护在 [`docs/PLATFORMS.md`](docs/PLATFORMS.md)。

## 安全模型

- **配对显式且短时有效** — 一次性 8 位 SPAKE2 v2 配对码、绑定角色与会话的确认标签、加密的证书/网络元数据以及限速的配对端点；发现报文绝不授予信任。
- **每个 mesh 连接都固定身份** — 双向 TLS 1.3 要求对端提供有效的自签名 Ed25519 证书，且由 SPKI 派生的 `PeerId` 必须是已信任成员；QUIC 禁用 0-RTT/会话恢复，使用 ALPN `limina/1` 与结构化关闭码，Lane 0 数据报继承已认证的 QUIC 保护。
- **Linux 最小权限** — `liminad` 以专用 `limina` 用户运行；`limina-helper` 以无网络能力的 `limina-helper` 用户运行，仅能通过 systemd socket 访问，并校验可执行文件和 UID。控制 socket 限制给配置的桌面 UID 和白名单可执行文件。
- **会话边界 Fail-Closed** — 锁屏、休眠、用户切换、未知会话状态以及 Windows UIPI/安全桌面边界都会停止捕获并释放授权。远程锁屏/UAC 输入默认关闭，并且需要已安装服务模式与显式本地开启。
- **发现与路由候选均不可信** — UDP 29383 广播、mDNS `_limina._udp.local.` 记录与多候选地址都只是提示，绝不授予信任或焦点。mDNS 只在配对码激活期间携带 `psid`，并且只在接口过滤器允许的网卡上发送；连接仍必须通过 SPAKE2 配对与固定 Ed25519 双向 TLS。
- **定向发送在用户态并需显式同意** — 守护进程不接收本地文件路径也不触碰用户文件；发送与接收的磁盘访问都在交互用户进程中完成，接收端导出使用安全无跟随路径、摘要校验、防重名与 MOTW，显式同意仍遵守锁屏、休眠、暂离与网络门控。
- **不记录键击内容** — 日志、诊断和持久化配置不会记录用户输入的键内容或剪贴板正文。
- **剪贴板按条件放行且可选** — 敏感 offer 在读取前丢弃；传输大小与路径校验会被强制执行。

请通过 GitHub Security Advisories 私密报告漏洞，详见 [`SECURITY.md`](SECURITY.md)。完整信任模型与平台能力见 [`docs/PLATFORMS.md`](docs/PLATFORMS.md)、[`docs/NETWORKS.md`](docs/NETWORKS.md) 与 [`packaging/README.md`](packaging/README.md)。

## 架构

Limina 是一个包含 15 个 crate 的 Rust workspace（Rust stable，edition 2024；`Cargo.toml` 声明 workspace `rust-version = 1.89`，当前锁定的依赖需要该版本）：

| Crate | 作用 | 平台 |
|---|---|---|
| `limina-proto` | 键码映射、输入事件帧、剪贴板校验与 sans-IO LWP v1 协议核心 | 跨平台 |
| `limina-tls` | Ed25519 身份、自签名证书、固定证书 mTLS 验证 | 跨平台 |
| `limina-pair` | SPAKE2 v2 一次性配对码与加密元数据交换 | 跨平台 |
| `limina-config` | 身份/证书、对端、网络、设置、路径 | 跨平台 |
| `limina-layout` | 2D 拓扑校验、外边缘投影、接缝几何 | 跨平台 |
| `limina-discovery` | 局域网 UDP 广播与 mDNS/DNS-SD 发现、网卡过滤 | 跨平台 |
| `limina-mesh` | QUIC/TLS 1.3 LWP v1 五车道会话引擎 | 跨平台 |
| `limina-ipc` | 控制协议与传输（Unix socket / Windows 命名管道） | 跨平台 |
| `limina-clipboard` | 共享剪贴板校验、定向发送流客户端与安全文件系统原语 | 跨平台 |
| `limina-node` | 对等节点守护进程：捕获策略、租约、路由、剪贴板、服务 | 跨平台 |
| `limina-input` | 输入捕获/注入与快捷键过滤 | 跨平台 |
| `limina-helper` | Linux 与 Windows 的隔离输入执行器 | 跨平台 |
| `limina-bridge` | Linux 桌面边缘桥 | 仅 Linux |
| `limina-agent` | 托盘、配对、网络、拓扑、状态、设置界面 | 跨平台 |
| `limina-cli` | 无头 `limina` 命令行工具 | 跨平台 |

数据流：节点输入层捕获本地设备 → 节点解析当前出站租约 → 目标校验 claim 并通过 helper 注入 → 目标内指针到达进入边缘时释放租约并恢复本地输入。`limina-agent` 窗口和托盘使用 `egui`，通过 `winit` + `glutin` + `egui_glow` 渲染，不使用 `eframe`。

## 文档

- [`docs/PLATFORMS.md`](docs/PLATFORMS.md) — 公开平台/能力矩阵与硬件验证边界
- [`docs/TROUBLESHOOTING.md`](docs/TROUBLESHOOTING.md) — 键盘/CapsLock/AltGr 与输入法行为、连接/防火墙排查及人工验证清单
- [`docs/NETWORKS.md`](docs/NETWORKS.md) — 网络、配对流程、租约、拓扑算法、持久化与协议边界
- [`docs/RELEASE-VERIFICATION.md`](docs/RELEASE-VERIFICATION.md) — 发布产物的校验和与 GitHub 构建来源证明校验
- [`packaging/README.md`](packaging/README.md) — Linux 打包、systemd/udev、setup、升级与卸载
- [`packaging/windows/README.md`](packaging/windows/README.md) — Windows ZIP/MSI 布局、WiX 要求与验收脚本
- [`SECURITY.md`](SECURITY.md) — 漏洞报告与安全边界
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — 本地开发、检查与 PR 规则
- [`README.md`](README.md) — English README

## 开发

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
python3 tools/arch_report.py --check
```

其他仓库检查：

```sh
python3 tools/test_arch_report.py
python3 tools/test_check_windows_resources.py
sh packaging/test-get-limina.sh
cargo audit
cargo deny check
```

`limina-bridge` 仅支持 Linux，不会进入 Windows 目标检查。Windows 工作流使用 MSVC 工具链构建 Windows 可用 crate、验证双语 PE 资源、构建未签名 MSI 并执行 PowerShell/WiX 检查。Linux CI 执行格式检查、Clippy、单元/集成测试、安装脚本检查、依赖审计/策略检查，以及 CycloneDX SBOM 生成。完整贡献流程见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。

uinput 冒烟测试默认被忽略，因为 `/dev/uinput` 通常受 root 或用户组限制。临时把测试用户加入 `limina-helper` 后：

```sh
sudo -u <user> sg limina-helper -c 'cargo test -p limina-input -- --ignored'
```

## 许可证

Limina 采用双重许可：你可以选择 [MIT License](LICENSE-MIT) 或 [Apache License, Version 2.0](LICENSE-APACHE)。workspace 元数据和包清单使用 `MIT OR Apache-2.0`；crate 版本为 `0.4.0`。

`crates/limina-agent/assets/` 中的 Inter 字体文件按 SIL Open Font License 1.1 分发；Phosphor 图标字体通过 `egui-phosphor` 内嵌，按 MIT 许可证分发。两者的许可声明均见 [`crates/limina-agent/assets/LICENSE.txt`](crates/limina-agent/assets/LICENSE.txt)。Linux 软件包、Windows ZIP 与 Windows MSI 均包含项目许可证文本及内嵌字体许可声明。

## 名称

*Limina* 是拉丁语 *limen*（“门槛”）的复数。
