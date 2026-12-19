# rust-everything

基于 Rust 从零实现的 Windows 原生极速本地文件搜索引擎，核心引擎、桌面交互与第三方生态全面对标 [Voidtools Everything 1.4 / 1.5](https://www.voidtools.com/zh-cn/support/everything/)。

## 核心特性（v1.0.0 全功能复刻版）

### 1. 直读 NTFS `$MFT` + 零轮询 USN 引擎（`ntfs-core`）
- 先锚定 `UsnJournalID / NextUsn` 游标再扫描 `$MFT`，杜绝扫描窗口丢事件。
- 解析 Record 0 `$DATA` Data Runs（支持 `$MFT` 碎片、负相对偏移、稀疏块及 `$ATTRIBUTE_LIST` 扩展段），4 MiB 对齐读取 + Rayon 并行解析。
- 完整 512B 步长 USA Multi-Sector Fixup 校验与还原、`$STANDARD_INFORMATION` 权威创建/修改时间、未命名 `$DATA` 权威大小、自动过滤 `$Extend`（`$RmMetadata`/`$Deleted`/`$Txf`）与孤儿系统元记录、保留 POSIX/Win32 多硬链接。
- `FILE_FLAG_OVERLAPPED` + `CancelIoEx` **0% 空闲 CPU** 实时 USN 监听，原地维护目录改名、硬链接回读与日志回绕自动重建。

### 2. 低内存 SoA 引擎 + 文件夹递归大小 + 全套 Everything 语法（`index-engine`）
- 紧凑 SoA 布局 + 4 MiB UTF-8 名称池 + 预排序 `(is_dir DESC, name_ci ASC)`，多卷默认空查询采用 K 路归并提前截断。
- **O(N) 文件夹总大小实时汇总（Everything 1.5 招牌能力）**：建索/冷加载后按拓扑序统计全盘每个文件夹的递归总大小，并在 USN 变更时沿祖先链增量传播，支持 `folder: size:>10gb` 与按文件夹大小毫秒级排序。
- **v2 LZ4 `.db` 快照缓存**：持久化 `ctime` / `file_attributes`，双重 CRC32 校验 + `MoveFileExW` 原子落盘，冷加载后自动追平 USN 增量。
- **完整 Everything 搜索语法 + 中文拼音**：
  - 布尔组合：空格（与）、`|`（或）、`!`（非）、`(...)` 分组。
  - 匹配模式：通配符（`*`/`?`）、正则（`regex:`）、全词（`ww:`）、精确（`exact:`）、大小写（`case:`）、路径（`path:`）、`startwith:`、`endwith:`。
  - **8 大内置筛选器 & 宏**：全部、音频（`audio:`）、压缩包（`zip:`）、文档（`doc:`）、可执行（`exe:`）、文件夹（`folder:`）、图片（`pic:`）、视频（`video:`）。
  - **20+ 高级搜索函数**：`file:`、`ext:rs;toml`、`size:`、`dm:`、`dc:`（创建时间）、`attrib:`（H/S/R/D/A/L）、`len:`、`depth:`/`parents:`、`parent:`、`child:`、`childcount:`、`empty:`、`root:`、`dupe:`、`sizedupe:`、`dmdupe:`、以及 **`content:`**（多线程流式全文内容搜索）。
  - **中文拼音 / 首字母 / 多音字搜索**：纯 ASCII 条目 1 比特跳过零开销。
  - **7 列全局并行排序**：名称、路径、大小、修改时间、创建时间、扩展名、属性。
- **完整 `.efu` 兼容与配置持久化**：读写与原版 Everything 互通的 `.efu`（CSV）文件列表（支持导出 `.efu`/`.csv`/`.txt` 及导入离线索引）；`%APPDATA%\rust-everything\config.ini` 持久化主题、热键、排除目录、监控文件夹、列显示、书签与搜索历史。

### 3. Windows 11 原生 Fluent 桌面端（`app-gui` / `rust-everything.exe`）
- **纯 `windows-rs` 原生 Win32 Fluent 界面**（无旧式白菜单栏/白列头/白底栏）：无缝暗黑/浅色主题（`DWMWA_CAPTION_COLOR` + 圆角窗口）、矢量高分图标、圆角搜索胶囊（带焦点发光边框、历史下拉、一键清空）、Owner-Drawn 零闪烁虚拟列表与关键字金黄色加粗高亮。
- **右侧原生预览窗格（`Alt+P`）**：可拖拽分割条调宽，集成 Windows Shell `IPreviewHandler`（PDF/Office/HTML），并内置暗黑/浅色 UTF-8 代码文本预览与 `IShellItemImageFactory` 高清图片缩略图及元数据卡片。
- **异步缩略图网格视图（`Ctrl+Shift+2`）**：后台 COM 线程调用 `IShellItemImageFactory` + LRU 缓存渲染真实图片/视频缩略图卡片。
- **多标签页（`Ctrl+T` / `Ctrl+W`）+ 动态 7 列（表头右键开关）+ 实时 USN 自动刷新**。
- **全套原生文件操作与对话框**：`Del` 回收站 / `Shift+Del` 永久删除（`SHFileOperationW`）、`F2` 单项重命名 & **批量正则重命名器**（支持 `$1`、`${n}`、`${stem}`、`${ext}` 与实时预览）、`Ctrl+X` 剪切（`DROPEFFECT_MOVE`）、`Ctrl+C` 复制实体文件、原生 Explorer 右键菜单（`IContextMenu`）、原生 OLE 拖拽（`DoDragDrop`）、原生选项设置窗口（`Ctrl+P`，支持 HKCU 开机自启、排除目录实时推送、添加监控目录、导入 `.efu`）、书签管理器（`Ctrl+B`）与高级搜索构造器（`Ctrl+Shift+F`）。

### 4. 后台服务、HTTP/ETP 服务器、CLI 与第三方生态兼容
- **Voidtools 官方 `WM_COPYDATA` IPC 兼容层（`EVERYTHING_TASKBAR_NOTIFICATION`）**：实现 `EVERYTHING_IPC_COPYDATAQUERYW` 与 `EVERYTHING_IPC_COPYDATA_QUERY2W`，让 **Flow Launcher / PowerToys Run / Total Commander / Listary** 无缝识别并调用 `rust-everything`。
- **`everything-svc.exe`（`app-service`）**：`LocalSystem` Windows 服务，Permissive SDDL Named Pipe 零 UAC 查询；内置 **HTTP/1.1 Web UI + JSON API**（支持 8 大筛选芯片、可选 `--http-auth user:pass` Basic 认证与 `--http-download` 文件下载）；内置 **ETP/FTP 远程索引服务器**（`--etp 127.0.0.1:2121`，兼容标准 `EVERYTHING SEARCH/SORT/OFFSET/COUNT/QUERY` 命令）。
- **`es.exe`（`app-cli`）**：毫秒级命令行搜索，支持 `--filter`、`--sort name|path|size|dm|dc|ext|attrib`、`--export <out.efu|csv|txt>`、`es efu <file.efu>`、`--etp host:port` 远程查询，以及 `verify` / `scan` / `load` / `watch` / `bench`。

## 实测表现（Windows 11 Release，真实双盘 `C:` + `D:` 269 万对象）

| 指标 | 实测结果 |
| :--- | :--- |
| Release 产物大小（3 个原生 EXE） | `rust-everything.exe` **2.47 MB** · `everything-svc.exe` **2.54 MB** · `es.exe` **2.47 MB** |
| 真实双盘索引规模（`C:` + `D:`） | **2,691,871 个真实对象**（`C:` 2,052,276 + `D:` 639,595，零 `$Extend`/`<orphan>` 垃圾） |
| 269 万对象跨盘默认查询（K 路归并） | **22.08 ms**（较全量重排提速 15×） |
| 269 万对象关键词查询 `Cargo.toml`（493 命中） | **16.36 ms** |
| 36 万个文件夹按递归总大小降序排序 | **37.22 ms**（实时精确计算 `C:` 215.25 GB、`D:` 62.35 GB） |
| 269 万对象结构查询 `child:Cargo.toml` | **54.41 ms**（命中 259 个 Rust Crate 目录） |
| 100 万条目基准单卷搜索 `notepad` / 中文 / 拼音 | **2.82 ms** / **2.89 ms** / **12.48 ms** |

## 目录结构

```text
rust-everything/
├── Cargo.toml
├── docs/ARCHITECTURE.md       # 底层原理与架构详解
└── crates/
    ├── ntfs-core/             # Raw $MFT 解析、USA Fixup、$Extend 过滤、USN V2/V3
    ├── index-engine/          # SoA 索引、文件夹递归大小、SIMD 查询 AST、20+ 函数、拼音、EFU、配置、LZ4 v2 快照
    ├── ipc-protocol/          # Named Pipe 二进制协议与 Permissive SDDL 客户端/服务端
    ├── app-service/           # everything-svc.exe (Windows Service + IPC + HTTP Auth/Download + ETP/FTP)
    ├── app-gui/               # rust-everything.exe (Fluent Win32 GUI + 预览窗格 + 缩略图 + 多标签 + 批量重命名 + Everything WM_COPYDATA IPC)
    └── app-cli/               # es.exe (IPC/ETP 命令行搜索 + filter/export/efu + verify/scan/watch/bench)
```

## 构建与部署

### 1. 编译与验证

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo build --release --workspace
```

### 2. 一键部署后台服务（管理员 PowerShell）

```powershell
# 注册开机自启的 LocalSystem 服务（同时开启本机 HTTP 网页检索与 ETP 远程协议）
.\target\release\everything-svc.exe install --http 127.0.0.1:8080 --etp 127.0.0.1:2121
.\target\release\everything-svc.exe start
.\target\release\everything-svc.exe status

# 如需开启 HTTP 认证与文件下载，可附加：
# --http-auth admin:secret --http-download
```

### 3. 普通用户权限零 UAC 日常使用

```powershell
# 启动 Fluent 原生桌面端
.\target\release\rust-everything.exe

# 命令行检索 / 筛选 / 导出 / 挂载 EFU / 查询远程 ETP
.\target\release\es.exe "ext:rs !target" -v
.\target\release\es.exe "folder:" --sort size --desc -n 15 -v
.\target\release\es.exe "dm:last7days" --filter doc --export recent_docs.efu
.\target\release\es.exe efu D:\cold_archive.efu
.\target\release\es.exe --etp 127.0.0.1:2121 "notepad.exe" -n 10
.\target\release\es.exe stats
```

## 常用 GUI 快捷键

| 快捷键 | 功能 |
| :--- | :--- |
| `Ctrl+Alt+F` | 全局呼出主窗口并聚焦搜索框 |
| `Ctrl+F` / `Ctrl+L` / `Tab` | 聚焦并全选搜索框 / 在搜索框与结果列表间切焦点 |
| `Ctrl+A` / `Ctrl+Backspace` | 全选搜索框文本或全部匹配结果（列表与缩略图均支持）/ 搜索框按词删除 |
| `Alt+Down` | 打开搜索历史下拉菜单 |
| `Ctrl+T` / `Ctrl+W` / `Ctrl+Tab` | 新建标签页 / 关闭标签页 / 切换标签页 |
| `Alt+P` | 开关右侧原生预览窗格（支持拖拽调宽） |
| `Ctrl+Shift+2` / `Ctrl+Shift+6` | 切换 详细信息列表 ↔ 异步缩略图网格视图（支持多选） |
| `Ctrl+Shift+F` | 打开高级搜索表单构造器 |
| `Ctrl+B` / `Ctrl+Shift+D` | 打开书签管理器 / 快速收藏当前搜索 |
| `Ctrl+P` | 打开选项与索引设置对话框（开机自启 / 排除列表 / 监控目录 / EFU） |
| `Ctrl+S` | 导出当前搜索结果（`.efu` / `.csv` / `.txt`） |
| `F2` | 单项重命名 / 多选批量正则重命名（实时预览） |
| `Del` / `Shift+Del` | 删除选中项到回收站 / 永久删除（内置 50,000 项安全上限护栏） |
| `Ctrl+X` / `Ctrl+C` / `Ctrl+Shift+C` | 剪切文件 / 复制文件实体 / 复制完整路径 |
| `Enter` / `Ctrl+Enter` / `Alt+Enter` | 打开文件 / 在资源管理器中定位 / 打开原生文件属性 |
| `Ctrl+D` / `F5` / `Esc` | 暗黑浅色切换 / 强制重扫索引 / 清空搜索或最小化托盘 |

## 架构文档

完整设计细节请参阅 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## License

MIT OR Apache-2.0
