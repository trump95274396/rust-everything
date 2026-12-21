# rust-everything 技术架构文档

本文档记录 `rust-everything` 对标 Voidtools Everything 的底层实现原理、内存布局设计与工程取舍。

## 1. 总体 7-Crate 分层架构

```mermaid
flowchart TD
    subgraph Kernel["Windows NTFS / 目录层"]
        MFT["Raw $MFT (Record 0 Data Runs + 4MiB 对齐块)"]
        USN["USN Journal (FSCTL_READ_USN_JOURNAL Overlapped)"]
        RDC["ReadDirectoryChangesW (非 NTFS / 自定义目录)"]
    end

    subgraph Engine["ntfs-core & index-engine 内存引擎"]
        PARSE["ntfs-core (紧凑索引表 / USA Fixup / Hardlinks / 扩展记录)"]
        SOA["SoA 索引 (4MiB UTF-8 池 + 8B 热表 + SparsePinyinMasks)"]
        SNAP[".db 快照缓存 (LZ4 帧压缩 + 双 CRC32 + 64KiB BufWriter)"]
        QUERY["结构化 QuerySpec / AST (布尔/通配/正则/拼音/Size/DM/Scoped Dupe + ContentIoPolicy)"]
    end

    subgraph Runtime["index-runtime 共享运行时"]
        RT["IndexRuntime (NTFS 追平 + 持久 UsnNormalizer + 增量目录更新 + 锁降级快照)"]
        DACL["受限 DACL (ProgramData / SYSTEM + Administrators)"]
    end

    subgraph Protocol["ipc-protocol 通信层"]
        WIRE["v2 线协议 (QuerySpec 标志位 / Sources CRUD / 零拷贝 Framed 视图)"]
        PIPE["Named Pipe IPC (客户端模拟令牌 ClientImpersonationToken)"]
    end

    subgraph Service["app-service (everything-svc.exe)"]
        SCM["Windows Service (LocalSystem / WorkerPool)"]
        HTTP["轻量 HTTP/1.1 Web UI + JSON API"]
        ETP["ETP/FTP 服务端"]
    end

    subgraph Clients["普通权限客户端 (免 UAC / 无 UIPI 阻断)"]
        GUI["app-gui (rust-everything.exe Win32 原生 GUI)"]
        CLI["app-cli (es.exe / 可选 --no-default-features 纯 IPC)"]
    end

    MFT --> PARSE --> SOA
    USN --> RT
    RDC --> RT
    RT <--> SOA
    RT --> DACL
    SNAP <--> SOA
    SOA --> QUERY
    RT --> SCM
    RT --> GUI
    SCM --> PIPE
    SCM --> HTTP
    SCM --> ETP
    WIRE <--> PIPE
    PIPE <--> GUI
    PIPE <--> CLI
```

| Crate | 职责 |
|---|---|
| `ntfs-core` | Raw `$MFT` 解析（紧凑 `base_records` + `dense_pos: Vec<u32>` + `sparse_pos`）、USN 读取与归一化、`to_wide_null` / `strip_verbatim_prefix` 公共工具 |
| `index-engine` | `NameArena`、SoA `VolumeIndex`、`SparsePinyinMasks`、单遍预排序构建、流式 `.efu` CSV、读锁/降级安全快照、结构化 `QuerySpec` 与 `ContentIoPolicy` |
| `index-runtime` | 共享 `IndexRuntime`：NTFS 扫描/追平/热监控（持久 `UsnNormalizer` + FRN 大小查询）、增量 `FolderChange` 监控、后台检查点（`RwLockWriteGuard::downgrade`）、受限 DACL、动态源增删（支持取消子监控句柄） |
| `ipc-protocol` | v2 Named Pipe 协议（兼容 v1 请求）、`IPC_MATCH_*` 标志位、`GetSources` / `RemoveFolder` / `UnloadEfu`、零拷贝视图帧编码及 `ClientImpersonationToken` 线程级模拟守卫 |
| `app-service` | `LocalSystem` 常驻服务、`WorkerPool`、`content:` 客户端身份模拟（Fail-Closed）、HTTP/ETP 禁用未授权 `content:` |
| `app-gui` | 原生 Win32 Fluent GUI；`AppState` 拆分为 `GdiResources` / `ChromeLayout` / `WorkspaceTabs`，DPI 感知系统大/小图标切换，Options 弹窗完整管理监控目录与 EFU 增删 |
| `app-cli` | 模块化 `es.exe`（`args` / `ipc_query` / `etp_client` / `offline_diag` / `render`）；默认启用 `offline-tools`（含 `ntfs-core`），支持 `--no-default-features` 编译纯 IPC 瘦客户端 |

## 2. Raw `$MFT` 解析与索引构建优化

1. **先锚定 USN 再扫 `$MFT`**：扫描前调用 `FSCTL_QUERY_USN_JOURNAL` 记下 `(UsnJournalID, NextUsn)`，扫描结束后从该游标幂等追平窗口内事件。
2. **紧凑扩展记录归并**：使用 `base_records: Vec<ParsedMftRecord>` + `dense_pos: Vec<u32>`（`4 B/slot`，`u32::MAX` 哨兵）+ `sparse_pos: HashMap<u64, u32>`，替代原 `Vec<Option<ParsedMftRecord>>`（`72 B/slot`），按升序 `record_index` 确定性产出。
3. **处理 `$MFT` 磁盘碎片与 USA Fixup**：解析 Record 0 `$DATA (0x80)` Data Runs（必要时含 `$ATTRIBUTE_LIST (0x20)`），4 MiB 对齐块顺序读取并 Rayon 并行解析，校验还原 512B 扇区尾 USN 签名。
4. **单遍预排序构建**：`VolumeIndex::from_mft_entries` 先预计算 `(is_dir, has_cased_unicode, orig_idx)` 并并行排序置换数组，再一次性写入 `NameArena`、SoA 列与 `SparsePinyinMasks`，避免构建后二次重排与拷贝。
5. **增量目录与 USN 大小补齐**：`Create` / `Rename`（回退插入）均触发 `size_lookup`（优先 `FSCTL_GET_NTFS_FILE_RECORD` + 序列号校验，回退 `std::fs::metadata`）；文件夹监控通过 `apply_folder_changes` 增量更新，仅在需要重扫时回退全量遍历。

## 3. SoA 内存布局与性能预算

- **绝不冗余存全路径**：只存 basename 与 `parent_id: u32`，全路径仅在渲染可见行、`path:` 过滤或 IPC 帧编码（父路径去重）时按需拼装。
- **4 MiB 分块 UTF-8 名称池（`NameArena`）**：`NameLoc(u32)` 高 10 位块号 + 低 22 位块内偏移，最大支持 4 GiB 名称池。
- **8 字节热表（`HotEntry`）**：`name_loc: u32` + `meta_pack: u32`（`name_len` + `is_dir / is_ascii / has_cased_unicode / deleted / hidden / system / readonly / reparse` + `volume_id 8b`）。
- **稀疏拼音掩码（`SparsePinyinMasks`）**：用 Rank-Select 位图 + `HashMap<u32, u64>` 替代每条固定 8B 的稠密掩码数组，显著降低纯 ASCII 卷的内存占用。
- **多卷查询优化**：`volume_epochs` 混入 `volume_id << 48` 避免删卷后命中旧缓存；超过 4 卷时 K-way 归并自动切换 `BinaryHeap`；`SortColumn::Path` 并行归并唯一父路径排名。
- **快照写盘零抖动**：后台检查点使用 `RwLockWriteGuard::downgrade` 在降级为读锁后序列化，配合 `64 KiB BufWriter` 与分块小端写盘。

## 4. 结构化查询与安全边界

- **统一 `QuerySpec` 与 `MatchFlags`**：GUI、CLI、Named Pipe v2、HTTP、ETP 统一携带 `text`、`filter`、`dupe_mode`、`match_case`、`whole_word`、`match_path`、`regex`，彻底消除字符串前缀拼接造成的括号/修饰符语义错位。
- **作用域化查重**：`dupe:` / `sizedupe:` / `dmdupe:` 支持在布尔 AST 内部按卷求值，避免全局重排掩盖 `|` / `!` 语义。
- **`content:` 全文检索安全隔离**：
  - Named Pipe 服务端强制通过 `ClientImpersonationToken` + `ContentIoPolicy::WithThreadGuard` 在 Rayon Worker 线程（`par_chunks(32)`）内临时模拟调用方身份读文件；令牌获取或模拟失败时 Fail-Closed。
  - HTTP 未开启 `allow_download` 时拒绝 `content:`（返回 `403`）且强制 `ContentIoPolicy::Deny`。
  - ETP 服务端直接拒绝 `content:`（返回 `550`）。
- **受限权限存储与动态源管理**：`%PROGRAMDATA%\rust-everything\cache` 与状态文件使用受限 DACL（`SY` / `BA` 完全控制）；Named Pipe 校验本地授权用户后放行 `Search` / `GetStats` / `GetSources` / `AddFolder` / `RemoveFolder` / `LoadEfu` / `UnloadEfu`。
