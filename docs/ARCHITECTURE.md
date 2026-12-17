# rust-everything 技术架构文档

本文档记录 `rust-everything` 对标 Voidtools Everything 的底层实现原理、内存布局设计与工程取舍。

## 1. 总体分层架构

```mermaid
flowchart TD
    subgraph Kernel["Windows NTFS / 目录层"]
        MFT["Raw $MFT (Record 0 Data Runs + 4MiB 对齐块)"]
        USN["USN Journal (FSCTL_READ_USN_JOURNAL Overlapped)"]
        RDC["ReadDirectoryChangesW (非 NTFS / 自定义目录)"]
    end

    subgraph Engine["index-engine 内存引擎"]
        PARSE["ntfs-core (USA Fixup / Hardlinks / 扩展记录)"]
        SOA["SoA 索引 (4MiB UTF-8 池 + 8B 热表 + 稠密 FRN 表)"]
        SNAP[".db 快照缓存 (LZ4 帧压缩 + 双 CRC32 + 原子替换)"]
        QUERY["查询 AST (布尔/通配符/正则/拼音/Size/DM/Dupe + Rayon)"]
    end

    subgraph Service["app-service (everything-svc.exe)"]
        SCM["Windows Service (LocalSystem)"]
        PIPE["Named Pipe IPC (Permissive SDDL)"]
        HTTP["轻量 HTTP/1.1 Web UI + JSON API"]
    end

    subgraph Clients["普通权限客户端 (免 UAC / 无 UIPI 阻断)"]
        GUI["app-gui (rust-everything.exe Win32 原生 GUI)"]
        CLI["app-cli (es.exe 毫秒级命令行工具)"]
    end

    MFT --> PARSE --> SOA
    USN --> SOA
    RDC --> SOA
    SNAP <--> SOA
    SOA --> QUERY
    QUERY --> SCM
    SCM --> PIPE
    SCM --> HTTP
    PIPE <--> GUI
    PIPE <--> CLI
```

## 2. Raw `$MFT` 解析关键细节

1. **先锚定 USN 再扫 `$MFT`**：扫描前调用 `FSCTL_QUERY_USN_JOURNAL` 记下 `(UsnJournalID, NextUsn)`，扫描结束后从该游标幂等追平窗口内的新增/改名/删除，彻底杜绝扫描窗口漏事件。
2. **处理 `$MFT` 磁盘碎片**：读取位于 `MftStartLcn * BytesPerCluster` 的 Record 0（`$MFT` 自身），解析其未命名 `$DATA (0x80)` 的 Data Runs 映射对（若 Record 0 极端碎片化，同时解析 `$ATTRIBUTE_LIST (0x20)` 并通过 `FSCTL_GET_NTFS_FILE_RECORD` 读取扩展段），按真实物理片段以 4 MiB 对齐块顺序读取并用 Rayon 并行解析。
3. **USA Multi-Sector Fixup**：NTFS 按固定 512 字节步长（即使在 4Kn 磁盘上也是 512B）在每扇区末尾写入 2 字节 USN 签名。解析任何属性前必须校验并还原原 2 字节，防止跨扇区长文件名乱码。
4. **多硬链接与 8.3 短名**：跳过纯 DOS 命名空间（`namespace == 2`），保留全部 POSIX (`0`) / Win32 (`1`) / Win32&DOS (`3`) `$FILE_NAME` 属性，同时归并 `base_file_record != 0` 的扩展记录。
5. **权威元数据来源**：文件大小取自未命名 `$DATA (0x80)`（驻留 `value_len` 或非驻留 `lowest_vcn == 0` 的 `real_size`），修改/创建时间取自 `$STANDARD_INFORMATION (0x10)`，规避 `$FILE_NAME` 内字段延迟更新问题。

## 3. SoA 内存布局与性能预算

200 万文件仅占用 ~110 MB（实测 100 万文件 **53.76 MiB / 56.4 B/条**）：

- **绝不冗余存全路径**：只存 basename 与 `parent_id: u32`，全路径仅在 Virtual ListView 渲染可见 ~50 行或执行 `path:` 过滤时按需回溯拼装。
- **4 MiB 分块 UTF-8 名称池（`NameArena`）**：`NameLoc(u32)` 高 10 位块号 + 低 22 位块内偏移，最大支持 4 GiB 名称池。
- **8 字节热表（`HotEntry`）**：`name_loc: u32` + `meta_pack: u32`（`name_len 10b` + `is_dir / is_ascii / has_cased_unicode / deleted / hidden / system / readonly / reparse` + `volume_id 8b`）。
- **零分配拼音快路径**：90%+ 纯 ASCII 文件名通过 `FLAG_IS_ASCII` 1 个比特位直接跳过，仅对含中文的非 ASCII 文件名运行多音字/首字母/全拼匹配。
- **预排序 + 原地目录改名**：索引按 `(is_dir DESC, name_ci ASC)` 预排序，命中 30 万条结果排序成本 0 ms；目录改名原地更新节点，所有子孙 `parent_id` 天然 O(1) 生效。

## 4. 权限分离与原生 Win32 GUI

- `everything-svc.exe` 以 `LocalSystem` Windows 服务常驻，通过 SDDL (`D:(A;;GRGW;;;AU)(A;;GRGW;;;SY)(A;;GRGW;;;BA)`) 开放 Named Pipe 给普通登录用户。
- `rust-everything.exe` 与 `es.exe` 以**普通用户权限**运行，免 UAC 弹窗、不受 UIPI 限制，完整支持拖拽结果至资源管理器/第三方软件（`DoDragDrop` + `IDropSource`）、原生右键菜单（`IContextMenu`）、系统小图标缓存（`SHGetFileInfoW`）、PerMonitorV2 高 DPI、Windows 11 暗黑模式与全局热键（`Ctrl+Alt+F`）。
