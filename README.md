<div align="center">
  <img src="docs/assets/logo.jpg" alt="PCLR Logo" width="132" />
  <h1>PCLR — Plain Craft Launcher Rust</h1>
  <p>
    <strong>纯 Rust + Slint 打造的 Material Design 3 Minecraft 启动器</strong><br/>
    极致轻量 · 零 C 盘污染 · 100% 兼容 PCL2 文件与版本隔离习惯
  </p>
  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.0-red.svg" alt="License: MITNC-1.0" /></a>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-orange.svg" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/GUI-Slint%201.19%20%2B%20Material%203-6750A4.svg" alt="Slint Material 3" />
    <img src="https://img.shields.io/badge/Platform-Windows%20x64-0078D6.svg" alt="Windows x64" />
  </p>
</div>

<div align="center">
  <img src="docs/assets/preview.jpg" alt="PCLR Material Design 3 Preview" width="880" />
</div>

---

## 核心特性

- **极致轻量与秒开体验**：纯 Rust 原生 GUI（基于 [Slint](https://slint.dev/)，默认 `winit-software` 渲染后端），无 JVM / .NET / WebView 运行时与 GC 开销。Windows 实测冷启动约 **8.6 ms**，内存占用约 **28.8 MB Working Set（7.77 MB Private Bytes）**。
- **Material Design 3 精致交互**：
  - Unibody 顶栏 + 自适应侧栏（84px 精简导轨 ↔ 224px 完整抽屉，展开时主网格整体平滑右挤而不破坏方块比例）。
  - 主页 1+6 统一等高平齐正方形启动矩阵（`320×320` 常用主卡 + 6 张 `152×152` 快捷卡，按钉选与启动频次自动排序）。
  - 内置 4 套 Material You HCT 主题种子色 × 浅色/深色双模式。
- **绝对目录条例（零 C 盘污染）**：严格绿色便携软件，**绝不写入** `%APPDATA%`、`%LOCALAPPDATA%`、`%TEMP%` 或注册表；启动游戏自动注入 `-Djava.io.tmpdir=<PCLR_ROOT>\PCLR\cache\tmp`。详见 [docs/directory-charter.md](docs/directory-charter.md)。
- **零门槛迁移 PCL2 资产**：
  - 原生兼容 PCL2 版本隔离结构与无损 `PCL/Setup.ini`（`Key:Value`）读写。
  - 完整支持中文、空格、全角括号及 `26.x` 新式版本号（如 `1.20.1-OptiFine_I6（Patrix）`、`26.2-Fabric 0.19.5`）。
  - 启动前自动检测并 24 并发补全缺失的 `assets` 索引/语言字体资源与 OptiFine 依赖库。
- **免配置一键微软正版登录**：采用设备码（Device Code）一键授权，自动复制代码并跳转授权页，凭据使用 Windows DPAPI 加密存储在 `PCLR\accounts.dat`；同时支持离线模式。
- **全生态下载中心**：内置 BMCLAPI 镜像加速（失败自动回退官方源）+ SHA1 完整性校验，支持：
  - 游戏核心与加载器自动装配：**原版 / Fabric / NeoForge / Forge / OptiFine**
  - **Modrinth** 模组（Mods）、光影（Shaderpacks）、资源包（Resourcepacks）搜索与版本匹配一键安装

---

## 便携目录结构

将 `PCLR.exe` 放入任意盘符的目录（如 `D:\PCLR\`）后，根目录始终**有且仅有 3 个条目**：

```text
D:\PCLR\
├── PCLR.exe                # 启动器单文件本体
├── .minecraft\             # 全部游戏本体、共享库、资源与隔离版本（与 PCL2 100% 互通）
│   ├── assets\             # 公共资源索引与对象
│   ├── libraries\          # 公共依赖库
│   └── versions\           # 各独立隔离版本（mods / saves / shaderpacks / resourcepacks / PCL\Setup.ini）
└── PCLR\                   # 启动器自身全部配置、凭据、缓存、日志与托管运行时
    ├── config.toml         # 外观、内存、镜像、钉选版本、启动频次
    ├── accounts.dat        # DPAPI 加密账号凭据
    ├── cache\              # downloads / manifests / images / tmp
    ├── logs\               # 启动器与游戏实时日志（latest-game.log）
    ├── runtime\            # 便携 Java 运行时
    └── tools\              # 外部联机组件预留目录
```

---

## 工程架构

采用多 Crate Rust Workspace 分层设计，操作系统相关能力集中隔离在 `pclr-platform`，为后续扩展 Linux / macOS 打下基础：

| Crate | 职责 |
| :--- | :--- |
| [`app`](app/) | Slint Material Design 3 界面、应用状态编排与 `PCLR.exe` 入口 |
| [`crates/pclr-core`](crates/pclr-core/) | 领域模型、绝对便携路径契约与 `config.toml` 配置持久化 |
| [`crates/pclr-platform`](crates/pclr-platform/) | Windows 平台适配（Java 零启动探测、DPAPI 加密、内存统计、GBK/UTF-8 控制台解码） |
| [`crates/pclr-compat-pcl`](crates/pclr-compat-pcl/) | 无损 `PCL\Setup.ini` 解析器与版本目录扫描 |
| [`crates/pclr-download`](crates/pclr-download/) | 异步并发下载器、BMCLAPI / 官方源切换、SHA1 校验与原子落盘 |
| [`crates/pclr-auth`](crates/pclr-auth/) | 微软 OAuth2 Device Code → Xbox Live → XSTS → Minecraft 认证链与离线模式 |
| [`crates/pclr-minecraft`](crates/pclr-minecraft/) | 版本清单、原版/Fabric/NeoForge/Forge/OptiFine 装配、资源自愈与游戏进程启动 |
| [`crates/pclr-resources`](crates/pclr-resources/) | Modrinth v2 API 搜索与模组/光影/资源包下载 |

此外，仓库内还保留了前期用于可视化拖拽敲定首页布局的设计工具与蓝图：[tools/m3-studio.html](tools/m3-studio.html) 与 [docs/design/pclr-layout_main.json](docs/design/pclr-layout_main.json)。

---

## 本地构建与运行

环境要求：Windows 10/11 x64，Rust stable（支持 Edition 2024）。

```powershell
# 运行单元测试
cargo test --workspace

# 编译 Release 单文件（输出位于 target\release\PCLR.exe）
cargo build --release -p pclr

# 运行冷启动与内存占用基准测试
.\target\release\PCLR.exe --bench-startup
```

> 默认使用低内存软件渲染后端（`winit-software`）；如需切换 GPU 渲染测试，可设置环境变量 `SLINT_BACKEND=winit-femtovg`。

---

## 开发路线图

- [x] 纯 Rust + Slint Material Design 3 界面与自定义 1+6 首页布局
- [x] 零 C 盘绝对便携目录体系与 PCL2 `PCL\Setup.ini` 无损兼容
- [x] 免配置微软正版一键登录（DPAPI 加密）与离线账号
- [x] 游戏启动、实时日志流（GBK/UTF-8 自适应）、缺失资源与 OptiFine 自动修复
- [x] 四合一生态下载中心（Fabric / NeoForge / Forge / OptiFine + Modrinth 模组/光影/资源包）
- [ ] 单版本详情页：模组启用/禁用（`.jar` ↔ `.jar.disabled`）、版本独立设置编辑
- [ ] 整合包（`.mrpack`）导入与拖拽安装
- [ ] 崩溃日志自动诊断分析器（规则驱动）
- [ ] 局域网端口探测与外部联机工具集成（陶瓦 Terracotta / 营火）
- [ ] Linux 与 macOS 平台适配

---

## 开源协议与致谢

- 本项目源代码采用 **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)** 许可协议。
- 图形界面基于 [Slint](https://slint.dev/)，桌面端依据 Slint Royalty-Free Desktop License v2.0 使用，并在软件「设置」页保留 `AboutSlint` 署名展示。
- 致敬 [PCL2](https://github.com/Meloong-Git/PCL) 在 Minecraft 启动器文件组织与用户体验上的行业标杆设计；感谢 [BMCLAPI](https://bmclapidoc.bangbang93.com/) 与 [Modrinth](https://modrinth.com/) 提供的生态基础设施。
