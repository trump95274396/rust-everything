# rust-everything

基于 Rust 从零实现的 Windows 原生极速本地文件搜索引擎，核心原理与交互体验全面对标 [Voidtools Everything](https://www.voidtools.com/zh-cn/support/everything/)。

## 核心特性

- **直读 NTFS `$MFT` 极速建索（`ntfs-core`）**
  - 先锚定 `UsnJournalID / NextUsn` 游标再扫描 `$MFT`，杜绝扫描窗口丢事件。
  - 解析 Record 0 `$DATA` Data Runs（支持 `$MFT` 磁盘碎片、负相对偏移、稀疏块及 `$ATTRIBUTE_LIST` 扩展段），以 4 MiB 对齐块顺序读取 + Rayon 并行解析。
  - 完整实现 512B 步长 USA Multi-Sector Fixup 校验与还原、`$STANDARD_INFORMATION` 权威时间戳、未命名 `$DATA` 权威文件大小、跳过纯 DOS 8.3 短名、保留 POSIX/Win32 全部多硬链接与扩展记录归并。
- **零轮询 USN Journal 实时增量**
  - 基于 `FILE_FLAG_OVERLAPPED` + `CancelIoEx` 实现 **0% 空闲 CPU** 阻塞监听与安全退出。
  - 实时处理创建、删除、改名（含跨目录移动，目录改名原地更新天然 **O(1)** 生效）、元数据更新、`HARD_LINK_CHANGE` 单 FRN 精确回读、以及日志回绕自动重建。
- **紧凑 SoA 内存引擎 + LZ4 `.db` 缓存（`index-engine`）**
  - 仅存 basename + `parent_id`，4 MiB 分块 UTF-8 名称池 + 8 字节热表 `HotEntry` + 稠密优先 FRN 映射。
  - 预排序 `(is_dir DESC, name_ci ASC)` 布局：35 万条命中结果排序耗时 **0 ms**。
  - LZ4 帧压缩 + 双重 CRC32 校验 + `MoveFileExW` 原子落盘，冷启动 83 ms 加载百万条目并自动追平 USN 增量。
- **完整 Everything 搜索语法 + 中文拼音检索**
  - 布尔组合：空格（与）、`|`（或）、`!`（非）、`(...)` 分组。
  - 匹配模式：通配符（`*` / `?`）、正则（`regex:`）、全词（`ww:`）、精确（`exact:`）、大小写（`case:`）、路径（`path:` 或含 `/`、`\`）。
  - 过滤函数：`file:`、`folder:`、`ext:rs;toml`、`size:>10mb` / `size:1kb..5mb`、`dm:today` / `dm:last7days` / `dm:2026-01-01..2026-12-31`、`parent:`、`dupe:`（跨盘重复文件名查找）。
  - **中文拼音 / 首字母 / 多音字搜索**：纯 ASCII 条目 1 比特跳过零开销，输入 `xmgh` 直接命中“项目规划”，`cfwj` 命中“重复文件”。
  - 多列并行排序（名称 / 路径 / 大小 / 修改时间）与路径排除规则。
- **权限分离服务 + 原生 Win32 GUI + 生态工具**
  - **`everything-svc.exe`（`app-service`）**：`LocalSystem` Windows 服务，通过 Permissive SDDL Named Pipe 对普通用户开放零 UAC 查询，并内置轻量 HTTP/1.1 Web UI 与 `/api/search` JSON API。
  - **`rust-everything.exe`（`app-gui`）**：纯 `windows-rs` 原生 Win32 GUI，内嵌 `PerMonitorV2` 高 DPI 与 Common Controls v6 Manifest；Virtual ListView（`LVS_OWNERDATA`）、Windows 11 暗黑/浅色自适应、系统小图标缓存、原生资源管理器右键菜单（`IContextMenu`）、原生 OLE 拖拽（`DoDragDrop`）、`CF_HDROP` 复制文件、系统托盘与全局热键 `Ctrl+Alt+F`；支持无服务时自动降级直读 NTFS 或普通权限目录监听（`ReadDirectoryChangesW`）。
  - **`es.exe`（`app-cli`）**：对标 Voidtools `es.exe` 的毫秒级命令行检索工具，同时内置 `verify`（Raw `$MFT` vs `FSCTL_ENUM_USN_DATA` 交叉校验）、`scan`、`load`、`watch`、`bench` 命令。

## 实测性能（Release，100 万条目基准）

| 指标 | 实测结果 |
| :--- | :--- |
| Release 产物大小 | `rust-everything.exe` **2.20 MB** · `everything-svc.exe` **2.41 MB** · `es.exe` **2.37 MB** |
| 100 万条目索引内存 | **53.76 MiB**（**56.4 B/条**，进程 Working Set RSS **61.04 MiB**） |
| LZ4 `.db` 落盘 / 冷加载 | 落盘 **106.6 ms**（49.95 MiB → 24.60 MiB，2.03x）/ 冷加载 + CRC32 **83.3 ms** |
| SIMD 搜索 `notepad`（67,858 命中） | **2.82 ms** |
| SIMD 搜索中文 `项目规划`（67,857 命中） | **2.89 ms** |
| 中文拼音首字母 `xmgh`（67,857 命中） | **12.48 ms** |
| 布尔分组 `(ext:rs \| ext:toml) !test`（176,435 命中） | **4.79 ms** |
| 通配符 `note*.exe`（13,573 命中） | **1.89 ms** |
| 单字母 `a`（359,286 命中，零排序） | **3.07 ms** |
| 100 万条目全量按大小降序排序 | **31.6 ms** |

## 目录结构

```text
rust-everything/
├── Cargo.toml
├── docs/ARCHITECTURE.md       # 底层原理与架构详解
└── crates/
    ├── ntfs-core/             # Raw $MFT 解析、USA Fixup、USN V2/V3、Win32 卷驱动
    ├── index-engine/          # SoA 索引、SIMD 查询 AST、拼音、多列排序、目录监听、LZ4 快照
    ├── ipc-protocol/          # Named Pipe 二进制协议与 Permissive SDDL 客户端/服务端
    ├── app-service/           # everything-svc.exe (Windows Service + IPC + HTTP Web/JSON)
    ├── app-gui/               # rust-everything.exe (原生 Win32 GUI + Shell 集成 + 暗黑模式)
    └── app-cli/               # es.exe (IPC 命令行搜索 + verify / scan / watch / bench)
```

## 构建与使用

### 1. 编译与测试

```powershell
# 运行全仓单元测试与集成测试（无需管理员权限）
cargo test --workspace --all-targets

# 严格 Clippy 静态检查
cargo clippy --workspace --all-targets -- -D warnings

# 编译全部 3 个 Release 可执行文件
cargo build --release --workspace
```

### 2. 推荐生产部署：安装后台服务 + 免 UAC 使用 GUI & `es`

在**管理员权限** PowerShell 中执行一次：

```powershell
# 注册开机自启的 LocalSystem 服务（可选附加 --http 127.0.0.1:8080 开启网页检索）
.\target\release\everything-svc.exe install --http 127.0.0.1:8080
.\target\release\everything-svc.exe start
.\target\release\everything-svc.exe status
```

随后在**普通用户权限**下即可零 UAC、零 UIPI 限制使用：

```powershell
# 启动原生 Win32 GUI（支持 Ctrl+Alt+F 全局呼出、Ctrl+D 暗黑模式、原生右键菜单与拖拽）
.\target\release\rust-everything.exe

# 毫秒级命令行检索（与 Voidtools es.exe 习惯一致）
.\target\release\es.exe "ext:rs !target" -v
.\target\release\es.exe "xmgh" --sort size --desc -n 20
.\target\release\es.exe stats

# 浏览器访问内置 Web 搜索界面
# http://127.0.0.1:8080/
```

### 3. 前台开发调试与真盘验证

```powershell
# 前台运行服务（支持指定普通目录做非提权调试）
.\target\release\everything-svc.exe console --folder D:\Projects --http 127.0.0.1:8080

# 管理员终端验证 Raw $MFT 解析与内核 FSCTL_ENUM_USN_DATA 逐条一致性
.\target\release\es.exe verify C:

# 扫描 C 盘并落盘缓存、实时 USN 监听、百万级离线/真盘压测
.\target\release\es.exe scan C: --db C.db
.\target\release\es.exe watch C: --db C.db
.\target\release\es.exe bench --synthetic 1000000
```

## 常用 GUI 快捷键

| 快捷键 | 功能 |
| :--- | :--- |
| `Ctrl+Alt+F` | 全局呼出主窗口并聚焦搜索框 |
| `Ctrl+F` / `Ctrl+L` | 聚焦并全选搜索框 |
| `↓` / `Enter` | 跳到结果列表 / 打开首条匹配 |
| `Ctrl+Enter` | 在资源管理器中定位并选中文件 |
| `Ctrl+C` | 复制文件实体（`CF_HDROP`，可直接粘贴到桌面/微信/资源管理器） |
| `Ctrl+Shift+C` | 复制完整路径文本 |
| `Ctrl+D` | 切换暗黑 / 浅色模式 |
| `F5` | 触发重新扫描索引 |
| `Esc` | 清空搜索词 / 最小化到系统托盘 |

## 架构文档

完整设计细节请参阅 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## License

MIT License
