# 系统架构

kikoeru-neo 是一个单进程服务。它同时负责 HTTP API、前端页面、媒体流和后台任务，没有消息队列，也没有额外的 worker 进程。这样部署最简单，单用户的负载也完全够用。

## 组件

```text
浏览器（Svelte PWA + Vidstack）
        │  REST / 媒体流（Range）/ 任务快照
        ▼
┌───────────────── kikoeru-neo ─────────────────┐
│ http        路由、认证、Range、前端页面      │
│ library     作品、轨道、标签的查询与修改      │
│ storage     存储后端：local、openlist、webdav │
│ scanner     发现作品、同步轨道、抓元数据      │
│ media       ffprobe、转码、缓存               │
│ tasks       后台任务调度器                    │
│ db          SQLx、迁移、写操作串行化          │
└──────┬─────────────┬─────────────┬───────────┘
       ▼             ▼             ▼
    数据库      数据目录        ffmpeg 子进程
              （封面、缓存）
       外部：OpenList（含 115）、WebDAV、DLsite（及可选 asmr.one、hvdb）
```

后端代码按职责拆成根目录 Cargo workspace 里的 10 个 crate：`neo-core`（公开 DTO、模型类型、数据库行类型、`text` 校验、迁移脚本和跨后端数据库复制）、`neo-db`（统一数据库分发入口 `Db`/`Tx` 以及 `queries/` 下的共享业务 SQL）、`neo-db-sqlite` 与 `neo-db-postgres`（各自用 `#[path]` 编译 `queries/` 并维护独立的 `.sqlx/` 离线元数据）、`neo-storage`、`neo-scanner`、`neo-media`、`neo-server`（二进制、HTTP 路由、任务调度、自动扫描、备份与旧库导入，以及桌面嵌入入口 `embed`）、`neo-typegen`（基于 `ts-rs` 导出前端 TypeScript 类型），以及 `webdav-client`。Tauri 桌面外壳位于独立的 Cargo workspace `desktop/src-tauri/`，避免 WebKitGTK 依赖进入服务器构建。和 OpenList 通信的 `openlist-client` 在单独的公开仓库 `chinrw/openlist-client` 里，按固定提交依赖，见[存储后端](storage.md)。

模块之间的复用边界保持收敛：公开 DTO 和共享数据模型由 `neo-core` 定义，存储接口及 `Source`、`RemoteFile` 等类型由 `neo-storage` 定义。`neo-storage` 在 `lib.rs` 中统一实现 `LocalStorage` 异步包装与 `Storage` trait，平台差异收敛到 `local.rs`（Unix）和 `local_windows.rs`（Windows），OpenList 与 WebDAV 也共用远端路径检查和文件打开辅助逻辑。`neo-scanner` 通过 `metadata/proxy.rs` 里的共享 `PacedClient` 统一各元数据来源的限速、重试、热更新代理和响应字节上限。前端在 `web/src/lib/stores/optimistic.svelte.ts` 中提供共享的 `OptimisticStore` 基类，由收藏和评价 store 继承，按会话隔离乐观更新并按单调完成计数与列表响应对账，播放器则通过 `MediaHost` 隔离 Vidstack。播放和扫描只依赖 trait 与 `neo-db`，各模块可用假实现单独测试。

## 请求是怎么走的

**浏览资料库**：前端请求 `GET /api/works`，后端在单个只读事务快照内完成分页查询与总数统计（第 1 页结果不足一整页时跳过 `COUNT(*)`），返回作品列表，其中包括当前用户的收藏、评分和播放进度。封面通过 `/api/works/{id}/cover` 单独加载，URL 里带 `cover_version`。浏览器缓存封面，每次显示时带着媒体 cookie 或媒体 token 确认，封面没换就只回 304。

**播放一轨**：

1. 前端调用 `POST /api/tracks/{id}/prepare`，带上浏览器能播的格式。
2. 原格式能播，后端立即返回 `stream` 的地址。需要转码时，返回已有缓存的地址，或者创建一个转码任务并返回任务 ID，前端轮询到完成后再拿地址。
3. 播放器请求这个地址。`stream` 先获取 `lock_root_changes()` 核对媒体库 `source_version` 并取得对应存储后端，再按 `access` 结果直接以 Range 返回本地文件，或者代理转发 OpenList 和 WebDAV 的远端字节流。浏览器从不直接访问网盘或 WebDAV 上游。

详细规则见 [API 设计](api.md)、[存储后端](storage.md)和[媒体处理与播放](media.md)。

**扫描**：管理员在设置页点“扫描”，后端创建一个扫描任务并立即返回任务 ID，定时自动扫描和本地目录监听也共用同一入队路径。设置页读 `GET /api/tasks/{id}/events` 的事件流显示进度，事件流连续断开或者被代理挡住时改为轮询 `GET /api/tasks/{id}`，见[接口合同](contract.md)。扫描在调度器里运行，不阻塞 HTTP 请求。

## 后台任务

所有后台任务都由进程内的调度器（`neo-server::tasks::Scheduler`）持有。HTTP 请求只能创建任务或查询任务，不直接拥有任务，所以浏览器断开不影响任务继续运行。任务的状态和转换规则见[数据模型](data-model.md)的“后台任务”。

调度器按三条通道控制并发，防止资源受限的服务器耗尽内存和磁盘：重任务通道（`Lane::Heavy`，转码）按 `media.heavy_jobs` 和 `media.queue_limit` 限流。轻任务通道（`Lane::Light`，后台探测、元数据刷新和响度波形分析）使用有界工作池 `LightQueue`（最多 `media.light_jobs` 个 worker），待执行任务以紧凑结构体保存在队列中，支持批量入队（`submit_batch`），并通过 RAII 守卫在 worker 异常退出时回收槽位并按需补起替代 worker，避免大规模扫描派生数千个空闲 Tokio 任务。扫描通道（`Lane::Scan`）通过可重排队列 `ScanQueue` 串行运行，入队和启动恢复期间持有 `scan_admission` 读锁，任务快照接口借此同步对账，保证排队中的扫描不会返回空的 `queue_position`。相关配置参数见[配置与持久状态](config.md)。

停服（`serve::stop`）时先关闭媒体库修改准入（`close_root_edits`）和封面/元数据写入准入（`CoverDirs::close_writers`，内部由 `WriterGate` 跟踪在途写入），同时通知调度器关闭并停止自动扫描与目录监听。待 HTTP 连接排空或关闭超时后，清理流程在关闭预算内依次等待调度器任务退出、在途媒体库修改完成、所有在途封面/元数据写入通过 `WriterGate` 全部落盘或回滚，再关闭数据库连接池并释放 `serve.lock`。

## 数据和文件

数据目录的结构、哪些文件要备份，见[配置与持久状态](config.md)。数据库的连接池和事务规则见[数据模型](data-model.md)的“SQLite 设置”。
