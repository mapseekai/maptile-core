# 架构与生命周期

`maptile-core` 将数据源访问、瓦片缓存、样式处理与地图渲染拆分为独立模块。应用负责构造并管理数据源、目录与渲染池的生命周期，以及鉴权、HTTP 路由、表示协商、ETag 计算和对外公开地址。

公共模块声明见 [`src/lib.rs`](../src/lib.rs)，常用导出见 [`src/prelude.rs`](../src/prelude.rs)。

## 模块职责

| 领域 | 源码入口 |
| --- | --- |
| 驱动协议与请求校验 | [`TileDriver` 与描述符](../src/control/driver.rs)、[`TileSource`](../src/sources/driver.rs)、[请求校验](../src/sources/request.rs) |
| 版本化目录与组合 | [目录发布](../src/control/catalog.rs)、[MVT 组合](../src/control/composition/mod.rs)、[生命周期](../src/control/lifecycle.rs) |
| 读取管线与导出 | [`TileStack`](../src/service/mod.rs)、[`CatalogService`](../src/service/engine.rs)、[导出会话](../src/service/export.rs) |
| 缓存与请求合并 | [`TileCache`](../src/cache/tile_cache.rs)、[在途去重](../src/cache/flights.rs) |
| 坐标、文件标识与编解码 | [核心类型与瓦片数学](../src/core/mod.rs)、[文件标识与 HTTP Range](../src/io/mod.rs)、[传输编解码](../src/transport.rs) |
| 数据源后端 | [DuckDB 几何源](../src/sources/duckdb/mod.rs)、[栅格源](../src/sources/raster/mod.rs)、[PostgreSQL](../src/sources/postgres/mod.rs)、[归档源](../src/sources/mod.rs) |
| 发现与文件监控 | [`discovery`](../src/discovery.rs)、[`watch`](../src/watch.rs) |
| 过滤、样式与渲染 | [`filter`](../src/filter.rs)、[`styles`](../src/styles/mod.rs)、[`raster`](../src/raster/mod.rs)、[`render`](../src/render/mod.rs) |
| HTTP / WMTS 适配参考 | [HTTP 示例](../examples/archive_http.rs)、[WMTS 模块](../examples/archive_http/wmts.rs) |

应用通过 `CatalogSnapshot::descriptors()` 在同一代目录中枚举普通源与组合源，并在对外返回 TileJSON 时注入绝对瓦片 URL。

## 瓦片读取管线

单次读取绑定当前 `CatalogSnapshot`、源描述符及组合成员。`TileStack` 先校验 XYZ 坐标、源能力和请求预算，再按注册顺序进入 `TileLayer` 并按逆序返回；无自定义层时直接进入 `CatalogService`。自定义层短路或改写后的瓦片仍需通过 16 MiB 上限校验；透传规范结果时复用已有校验状态。

- **Raster Style 能力校验**：`TileQuery::style` 与 `style_hash` 仅适用于声明 `raster_style` 能力的驱动（COG、固定镶嵌、STAC、PostGIS OutDB）。目录在进入应用层或查询缓存前拒绝能力不匹配的请求并返回 `Unsupported`。自定义驱动通过 `SourceDescriptor.capabilities` 声明，自定义 `TileSource` 通过 `supports_raster_style()` 声明；组合源仅当所有成员均支持样式时才接受样式查询。
- **读取结果语义**：`TileOutcome::NoTile` 表示无瓦片，`Present` 表示完整瓦片（含合法零字节 MVT），`Partial` 表示组合源部分降级（可携带部分瓦片或为空）。HTTP 服务对 `Partial` 必须发送 `Cache-Control: no-store`，禁止生成强 ETag，且条件请求不得返回 304。
- **批量读取与一致导出**：`read_batch` 保持输入顺序与空位，`BatchPage.consumed` 指示本次已处理坐标数。`begin_export` 锁定跨页快照（仅限声明支持一致导出的源）；`read_export_page` 游标校验源修订与请求身份，调用方须保持坐标序列与层配置一致，并逐次重新鉴权。临时组合 ID 对逗号分隔的各成员去除首尾空白后按序拼接（例如 `a,b` 与 ` a, b ` 共享描述符、缓存、在途任务和游标）。
- **导出与在线缓存隔离**：一致导出逐瓦片读取时可命中在线缓存（并刷新频率与 TTI），但仅当同时有在线请求等待同一坐标时才将回源结果写入在线缓存，避免批量冷导出驱逐在线热点。单瓦片读取与 `read_batch` 回退路径正常回填在线缓存。

## 缓存身份与预算

`CatalogService` 的规范缓存键由 schema 版本、源/组合修订、调用方可见范围 `scope`、XYZ、有效样式和镶嵌像元选择组成。带属性过滤、bbox 或自定义参数的请求直接回源。规范缓存仅写入完整的 `Present` 结果，不缓存 `Partial` 与错误；自定义 `TileLayer` 改写的结果不回填规范缓存，HTTP 层须基于最终输出字节计算 ETag。

缓存通过驱动声明的内容修订隔离数据版本。数据或响应相关配置变更时，应用须重新打开具有新修订的源并发布目录，见 [自定义数据源与内容版本](sources.md#自定义数据源与内容版本)。

[HTTP PMTiles](sources.md#pmtiles) 要求 `Range` 请求得到 `206` 响应和强 `ETag`，后续读取通过 `If-Match` 校验同一版本。版本化 URL 也须满足这些条件。对象存储 PMTiles 优先固定对象版本，无法取得版本时使用强 `ETag`。

`TileCache::new` 接收以 MiB 计量的权重上限、TTL 和 TTI（不包含连接池、渲染器等其他内存分配）。通过缓存公开接口写入的压缩瓦片在首次经 `TileStack` 读取时校验负载。缓存命中不主动探测磁盘文件变更；`invalidate_source` 与 `invalidate_all` 异步执行，测试可调用 `run_pending_tasks().await` 等待维护完成。

## 并发额度

| 作用域 | 配置入口 | 默认值 | 行为与约束 |
| --- | --- | --- | --- |
| 栅格请求（COG/Mosaic/STAC 切片、点查、覆盖导出） | `sources::configure_request_concurrency`（`agtiff`） | `64` | 进程级一次性配置；超额返回 `CapacityExhausted`；取消后在途原生工作继续持有名额与租约 |
| 栅格覆盖导出并发 | `sources::raster_coverage::configure_concurrency`（`agtiff`） | `2` | 进程级一次性配置 |
| 共享阻塞任务（编解码、异步栅格编码、CPU 阻塞任务） | `transport::configure_blocking_concurrency` | CPU 并行度，上限 `16` | 首次使用前一次性配置（允许 >16，须在 Tokio 信号量上限内），重复或滞后调用返回 `Config` |
| PostGIS 批量 SQL | `PoolSettings::batch_concurrency` | `2` / 池 | 同池克隆共享，独立 `connect` 池互不共享；不占在线 `get_tile` 额度，但共用连接池容量 |
| mln-rs 渲染 | `PoolConfig::max_concurrent` | `4` | 独立工作线程池与有界队列，入队超时返回 `CapacityExhausted` |

补充约束：

- 取消 COG 点查或覆盖导出会停止等待对象读取。若原生解码或投影可能仍在运行，该 reader 会依据 `async-geotiff` 提供的活跃计数暂时拒绝新请求，直到排空。其他 COG 实例仍可接收请求。
- `raster::encode::to_png_async`、`to_jpeg_async`、`to_webp_async` 共用 `configure_blocking_concurrency` 名额。取消尚未开始的等待不占名额；已开始编码会持有名额至结束。已在阻塞池中的代码应直接调用同步编码函数，避免自死锁。
- 取消等待者不会提前释放仍在运行的阻塞任务或 SQL 清理名额。PostGIS 取消查询后若无法确认后端已停止，该连接池停止新的批量准入（不影响其他池）；运维核实数据库无残留查询后再重建连接池。

## 目录发布与生命周期

1. 调用 `catalog.update()` 基于当前快照编辑（`put` / `remove` / `composite`），再调用 `publish()`。发布前校验组合依赖，成功后原子切换代次；遇到 `VersionChanged` 时从新快照重试。
2. 已开始的读取与导出会话继续使用旧代快照。紧急下线时调用 `revoke(&snapshot, id, deadline)` 排空指定代次中的源。`shutdown` 同时停止发布、新读取并等待所有在途租约排空（超时后可重试调用）。
3. 自动发现流程：扫描前记录 `catalog.snapshot().generation()`，通过 `discovery::scan` / `scan_async` 生成清单后提交给 `SourceCatalog::reconcile`：
   - `Inventory::Complete`：更新所列项，并下线该命名空间中缺失的源（保留 ID 与数据集的绑定，同数据集恢复时可复用原 ID；重新分配该 ID 前须显式 `remove`）。
   - `Inventory::Partial`：仅更新所列项，不删除未列出绑定。
   - `Inventory::Failed` / `Unchanged`：保持当前目录不变。
   - 发现清单出现重复 ID 或工厂返回 ID 不匹配时返回 `Config` 并保持原目录。
4. 在发现工厂中打开本地 GeoParquet、FlatGeobuf、Parquet 归档或同步自定义驱动时，使用 `control::open_blocking`，确保即便发现被取消，目录关闭也会等待阻塞打开任务退出。工厂自建的后台任务由工厂或驱动自行排空。
5. `SourceWatcher` 默认按 300 ms 窗口合并事件并在窗口结束补发尾沿；通道或路径表拥塞时退化为根目录 `Modified(root)` 重扫信号。应用收到变更通知后应重新扫描，不能将 watcher 视为无损事件流。

## 数据库与图像边界约定

- **PostgreSQL TLS**：显式使用 rustls `ring` provider，不依赖也不修改宿主全局 provider。支持 `disable`、`prefer`（TCP 先尝试 TLS，仅服务端不支持时回退，证书错误不降级）与 `require`（校验链与主机名），详见 [TLS 连接](sources.md#tls-连接)。
- **空间输入校验**：PostGIS 表源在普通、批量和过滤路径均按有效 minzoom 短路并保留 MVT buffer 内合法相交要素。PostgreSQL 表/函数/OutDB 与 DuckDB 入口校验合法 XYZ（`z <= 30`、`x,y < 2^z`）与有限 `bbox`，非法输入返回 `InvalidRequest`；有限 `bbox` 按平面包围盒处理，不自动拆分跨日期线范围。
- **图像与样式边界**：PNG/WebP 编码器对 1/3/4 波段无效 mask 像元输出透明，JPEG 忽略 alpha；`rewrite_urls` 将 `?`/`&` 查询后缀合并至每个资源的 `#fragment` 之前，详见 [地图与栅格渲染](rendering.md)。

## 错误与观测

[`MaptileError`](../src/error.rs) 区分源状态、瓦片缺失、配置、过滤与后端错误。应用对外返回错误时须剥离内部连接串与本地文件路径。

- 能力不匹配：`TileStack` 返回 `Unsupported`；直接调用 `TileSource` 默认的覆盖导出或像元点查方法返回 `InvalidRequest`。
- 容量与样式错误：渲染队列入队超时返回 `CapacityExhausted`；未知样式返回 `StyleNotFound`；样式文件 I/O、超 16 MiB 或 JSON 解析错误返回带 `id`、`path` 与底层 `source` 的 `StyleFile`（`styles::snapshot` 同样传播该错误）。

### Tracing

在宿主 `tracing` subscriber 中启用 `maptile_core=debug` 可追踪单瓦片链路：

- `tile.read`：记录 `source_id`、`z`、目录 `generation`、`outcome`（`present` / `no_tile` / `partial` / `error`）及错误时的 `error_kind`（含 `Cancelled` / `Deadline`）。
- `tile.canonical`：记录 `cache_bypass`，实际查表时记录 `cache_hit`。
- `tile.flight` / `tile.fill` / `tile.driver`：定位并发合并等待（`coalesced=true`）与实际回源耗时。
- 后端与 CPU 阶段：`postgres.acquire`、`postgres.query`、`duckdb.admit`、`duckdb.acquire`、`duckdb.query`、`mvt.compose`、`tile.transcode`。应用可在 `TileLayer` 中附加业务 span。

### Metrics

启用 `metrics` 后，`TileStack` 在线请求每次查询规范缓存计一次命中或未命中（导出、绕过缓存及并发合并后的内部复查不计入）。计数器在首次访问时尝试注册到默认 Prometheus registry，由应用暴露抓取端口；注册冲突时记录警告且不影响读取，详见 [`src/metrics.rs`](../src/metrics.rs)。
