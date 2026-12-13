# PCLR 绝对目录条例（零 C 盘便携铁律）

PCLR 是严格绿色便携软件。用户将 `PCLR.exe` 放置在任意盘符的自定义目录（例如 `D:\PCLR\`）后，该根目录**有且仅有以下 3 个条目**：

```text
<用户目录>\PCLR\
├── PCLR.exe                # 启动器单文件本体
├── .minecraft\             # 全部游戏本体、共享库、资源与隔离版本（完全对齐 PCL2 规范）
│   ├── assets\             # 公共资源索引与对象（跨版本共享）
│   ├── libraries\          # 公共依赖库（跨版本共享）
│   └── versions\           # 各独立隔离版本（支持中文、空格、全角括号及 26.x 新版本号）
│       └── <版本名>\
│           ├── <版本名>.json
│           ├── <版本名>.jar
│           ├── mods\
│           ├── saves\
│           ├── shaderpacks\
│           ├── resourcepacks\
│           ├── config\
│           └── PCL\Setup.ini
└── PCLR\                   # PCLR 启动器自身的全部配置、依赖、组件与缓存
    ├── config.toml         # 全局配置（外观、种子色、首页大卡钉选、启动频次、下载源）
    ├── accounts.dat        # 加密账号凭据（绝不写入 C 盘）
    ├── cache\
    │   ├── downloads\      # 下载分片与未完成临时文件（SHA1 校验后原子移入 .minecraft）
    │   ├── manifests\      # 版本清单与 API 缓存
    │   ├── images\         # 图标与预览图 LRU 缓存
    │   └── tmp\            # 临时解压目录（启动游戏时同步传入 -Djava.io.tmpdir）
    ├── logs\               # 启动器自身运行日志
    ├── runtime\            # 由 PCLR 托管下载的便携 Java 运行时
    └── tools\              # 外部联机组件（如陶瓦/营火等后期集成）
```

## 不可违反的工程约束
1. **零 C 盘写入**：严禁向 `%APPDATA%`、`%LOCALAPPDATA%`、`%TEMP%`、`%USERPROFILE%` 或系统注册表写入任何数据或下载任何文件。
2. **根目录洁癖**：严禁在 `<PCLR_ROOT>\` 散落任何 `.log` / `.toml` / `.json` / `.tmp` / `.dll` 文件，根目录始终保持 `.minecraft\`、`PCLR\`、`PCLR.exe` 三件套。
3. **默认版本隔离**：由 PCLR 安装的新版本默认开启版本隔离并生成 `PCL\Setup.ini`（`VersionArgumentIndie:1`），确保与 PCL2 100% 文件互通。
