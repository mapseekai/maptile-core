# 版本变更

记录各版本的主要变更与破坏性迁移说明。现行 API 与 feature 组合见 [README](../README.md)。

## 0.7.1 — 2026-12-29

- 新增 `try_tile_index` 和 `try_bbox_to_xyz`。缩放级别超过 30 时返回 `MaptileError::Config`。原函数保留 z=31 的结果，z≥32 时在调试和发布构建中都会 panic。处理外部请求时建议使用[带校验的入口](getting-started.md#从经纬度计算瓦片坐标)。
- 本地快照检查和矢量文件导入保留底层 I/O 错误，调用方可以区分文件变更、权限不足和超时。PostGIS OutDB 也保留数据库和重投影错误的来源。
- OutDB 渲染同一瓦片的多个资产时只准备一次样式。Raster Style 的错误消息会标明已知字段位置，保留原有错误分类。
- 简化组合瓦片读取和归档 TileJSON 规范化，保留部分成功结果及原有元数据格式。补充 [HTTP PMTiles 对强 ETag 和范围请求的要求](sources.md#pmtiles)。
- `ExportSession` 的调试输出只显示目录代次。丢弃 `TileStackBuilder` 或 `build()` 的返回值时，编译器会发出警告。

## 0.7.0 — 2026-12-25

- `render` 升至 `mln-rs 0.0.28`。自定义资源提供器需改用 `ResourceResponse::ok`、`no_content` 或 `error` 构造响应，通过 `Resource.prior` 读取旧缓存信息。见[迁移说明](development.md#原生渲染构建)。
- MLT 转码升至 `mlt-core 0.30.0`，WMTS 示例升至 `quick-xml 0.43`。

## 0.6.0 — 2026-12-16

### 升级说明

- 渲染后端升至 `mln-rs 0.0.26`。自定义 provider 通过 `ResourceResponse.caching` 设置到期时间和重新验证策略，通过 `ResourceError::new` 构造错误。`render` 重导出 `Resource`、`Timestamp` 和 `ResourceCaching`。见[渲染迁移说明](development.md#原生渲染构建)。
- MBTiles 工具升至 `mbtiles 0.23`，与渲染器的 SQLite 缓存统一使用 `rusqlite 0.40`。带哈希的归档覆盖了工具写入和数据源读取的往返测试。
- PMTiles 升至 `0.28.1`，本地、HTTP 和对象存储后端使用 64 位读取偏移。MLT 升至 `0.28.1`，Arrow 和 Parquet 升至 `60`。
- PostgreSQL 连接池升至 `deadpool-postgres 0.15`，rustls 改用 `aws-lc-rs`。COG 读取和 MVT 组合分别升至 `async-geotiff 0.14.2` 和 `composite-mvt 0.4.2`。

## 0.5.0 — 2026-12-13

### 升级说明

- `render` 改用 `mln-rs 0.0.21`，移除随库分发的 Rust/C++ 绑定与构建脚本。同步渲染器与渲染池沿用原有出图入口。使用旧全局文件源的应用需把回调适配成实例级 provider，通过 `ResourceRequest` 应答和取消请求。同步渲染器新增 `close()` 以等待并检查原生清理结果。原生渲染期限到期返回可重试的 `MaptileError::Deadline`。见[渲染迁移](development.md#原生渲染构建)。
- DuckDB Rust 升至 `1.20001.0`，使用 DuckDB 2.0.1 官方共享库及同版本签名扩展。部署时随应用提供共享库，并为新引擎重新安装 Spatial / HTTPFS。见[扩展准备](geoparquet.md#准备-duckdb-扩展)。
- CQL2 使用 Martin 发布的兼容包。显式标注过滤表达式或重复图层策略时，可使用本库重导出的 `prelude::Cql2Expr`、`control::DuplicateLayer`。COG 升至 `async-geotiff 0.14.1`，需要 PROJ 9.9，调用方仍可通过 `new_shared_block_cache()` 在多个数据源间共享缓存。

### 修复

- 渲染池切换倍率时会重新请求对应的 `{ratio}` 栅格瓦片。请求取消后，工作线程会保留关联资源，直至原生清理完成。
- 样式中的数据源只按 URL 路径匹配，忽略查询串和片段中的同名路径（MAP-460）。
- `TileSource` 默认批读会区分缺失瓦片与合法的零字节瓦片。仅覆写 `read_tile_batch` 的驱动仍沿用原有批读。详见[自定义数据源与内容版本](sources.md#自定义数据源与内容版本)（MAP-457）。
- 远程 COG 首次范围请求遇到 HTTP 408 或 504 时返回可重试的超时错误，其他 5xx 返回服务不可用（MAP-302）。
- PostGIS 估算表范围失败时会记录告警并继续注册。空表正常返回空范围时不会触发告警（MAP-258）。
- DuckDB 瓦片过滤表达式超过节点上限时返回不可重试的 `ResourceLimit`，避免调用方重复提交同一个超限请求（MAP-462）。

## 0.4.0 — 2026-12-01

### 破坏性变更

- **版本化目录与瓦片读取栈**：引入 `CatalogService` 与 `TileStack` 提供原子目录发布、中间件层与跨页一致导出；移除 `SourceManager`、源/样式 `Catalog` 聚合、`close_source` / `mark_unavailable_if_current` / `recover_unavailable` 及逐源 `get_tile_with_etag` / `TileEtagResponse`。详见 [从 0.3 迁移](migration-0.3.md)。
- **严格 MVT 组合**：以 `CompositeDeclaration` 取代 `CompositeSource`、`LazyCompositeSource`、`sources::mvt::merge` 与 `parse_composite_id_list`。发布期校验环、重复叶子与深度上限；临时逗号组合自动去除成员首尾空白。详见 [组合多个 MVT 源](sources.md#组合多个-mvt-源)。
- **数据源版本与缓存所有权**：`TileSource::content_version()` 成为必填方法，移除 `clone_source` 与向下转型用的 `Any` 超特征。`CatalogService` 统一管理瓦片缓存，移除 PostgreSQL 表源与函数源的 `with_cache` / `set_cache` / `cache`；`PostgresFunctionSource::open` 拒绝非禁用的 `cache_zoom` 并返回 `MaptileError::Config`。详见 [自定义数据源与内容版本](sources.md#自定义数据源与内容版本) 与 [缓存身份与预算](architecture.md#缓存身份与预算)。
- **所有权精简**：`PostgresTableSource::with_allowed_columns` 改为直接接收 `HashSet<String>`；`TileCacheKey::new` 改为直接接收字符串字面量或 `SourceId`。
- **栅格样式**：`EffectiveStyle` 改用 `tile_size()` 和 `format()` 读取瓦片边长与输出格式。要更改这些值，请更新样式文档中的 `raster:tile` 并重新构造样式。
- **样式与 WMTS**：`rewrite_style_for_native` 改为接收 `&CatalogSnapshot`；样式列表改用 `styles::snapshot`。WMTS XML 生成移出核心库，参考实现见 [`examples/archive_http/wmts.rs`](../examples/archive_http/wmts.rs)。
- **移除内置字体与精灵图**：本地字体/精灵图存储、发现与生成器移出核心库；样式与渲染继续支持外部 glyph/sprite URL。
- **远程 GeoParquet 版本强制**：以 `open_immutable_http`、`open_immutable_s3`、`open_http_at_etag` 取代回环 HTTP 服务、`open_http_with_client` 与 `open_object_store`；未限定版本的 `open_http`、`open_http_with_headers`、`open_s3` 返回 `Unsupported`。详见 [固定远程对象版本](geoparquet.md#固定远程对象版本)。
- **配置与错误类型调整**：
  - `PoolSettings` 新增 `batch_concurrency`（默认 `2`），批量 SQL 并发额度由进程全局改为按池隔离。
  - 渲染队列入队超时由 `Render` 改为 `CapacityExhausted`；本地样式存储新增 `StyleNotFound` 与 `StyleFile { id, path, source }`（16 MiB 上限触发 `PayloadTooLarge`）。
  - `RenderFormat::from_str` 与 `ResamplingMethod::from_str` 分别返回具名错误 `ParseRenderFormatError` 与 `ParseResamplingMethodError`；`StaticTargetError` 标记 `#[non_exhaustive]`。
  - 直接调用 `TileSource` 默认栅格覆盖与像元查询方法返回 `InvalidRequest`；`TileStack` 对能力不匹配返回 `Unsupported`。
  - 移除未使用的 `EffectiveStyle::style_hash`、`canonical_style_hash`、`canonical_style_hash_from_parts`、`FilterHash`、`canonical_filter_hash`、`RasterImage::from_gdal_buffers`、`raster_from_rgba` 与 `ahash` 依赖。

### 新增

- **本地矢量源**：通过 DuckDB 读取本地 GeoParquet 与 FlatGeobuf 并生成矢量瓦片，支持离线将 FlatGeobuf 转换为 GeoParquet。详见 [GeoParquet 与 FlatGeobuf](geoparquet.md)。
- **PMTiles 共享叶目录缓存**：支持跨多个 PMTiles 源注入共享 `PmtDirectoryCache`，见 [PMTiles 与 MBTiles](sources.md#pmtiles-与-mbtiles)。
- **MLT 转码**：新增带并发上限的异步 MLT 转码。
- **并发额度配置入口**：新增一次性进程级配置 `transport::configure_blocking_concurrency`、`sources::configure_request_concurrency`（`agtiff`）与 `sources::raster_coverage::configure_concurrency`（`agtiff`）；主要公开类型补齐 `Debug` 与 `#[must_use]`。
- **链路追踪**：在线读取与后端执行接入结构化 `tracing` span，见 [错误与观测](architecture.md#错误与观测)。

### 改进与修复

- **驱动生命周期**：单瓦片在线读取和导出会话只固定目标所需的条目，无关数据源可以独立退役。修复撤销与关闭时驱动析构或停止回调重入导致的死锁。
- **栅格切片与覆盖**：PostGIS OutDB 的单资产与多资产路径均按 Raster Style 确定瓦片尺寸与输出格式。原生渲染入口拒绝零尺寸请求，COG 覆盖查询在读取前校验输入。
- **WKB→MVT 与 geozero 0.15**：改用 `geozero 0.15`（`prost 0.14`）编码 MVT 与计算 `wkb_bbox`，支持 EWKB、3D 与 `GeometryCollection`；调用前增加无分配结构预检（16 MiB 上限、最多 64 层嵌套），拦截截断、尾随字节、虚假计数与空环下溢。回归测试见 [`tests/wkb_mvt.rs`](../tests/wkb_mvt.rs)，基准见 [`benches/wkb_mvt_compare.rs`](../benches/wkb_mvt_compare.rs)。
- **PostgreSQL TLS 与输入边界**：显式使用 rustls `ring` provider；TCP `prefer` 真实尝试 TLS 且证书校验失败不降级。PostgreSQL 表/函数/OutDB 与 DuckDB 统一拒绝非法 XYZ 与非有限 `bbox`；OutDB 与函数源统一标识符转义，支持合法双引号名称；表源普通、批量与过滤路径均保留 MVT buffer 内合法边界要素。
- **固定镶嵌与文件身份**：`MosaicSource` 先按成员 WGS84 范围正面积相交筛选候选再应用 64 资产限制，并将归一化范围纳入内容版本。FlatGeobuf Unix 版本纳入完整 `FileStamp`；MBTiles 相对路径在打开时固定为绝对别名路径。
- **DuckDB 取消与编码预算**：DuckDB/GeoParquet 中断句柄由局部 guard 加锁串行管理并在连接释放前解绑；远程打开取消联动 DuckDB interrupt。`to_png_async` / `to_jpeg_async` / `to_webp_async` 接入共享阻塞任务额度；PNG/WebP 对 1/3/4 波段保留 mask 透明度。
- **样式、Watcher 与发现校验**：本地样式读取限制 16 MiB 并通过非阻塞句柄校验拒绝目录与 FIFO，`rewrite_urls` 将 `?`/`&` 后缀合并至 `#fragment` 前。`SourceWatcher` 增加 300 ms 窗口尾沿补发与队列上限。源发现保留底层 I/O 错误，`SourceCatalog::reconcile` 拒绝重复源 ID 或工厂 ID 不匹配。

## 0.3.0 — 2026-05-05

破坏性升级；除 `CacheZoomRange` 弃用别名外无兼容垫片。

### 破坏性变更

| API | 变更与迁移 |
| --- | --- |
| `MaptileError` | 尾部 `Box` 错误改为 `Arc` 以支持 `Clone`；`Filter` 改为 `From<FilterError>`；`MaptileError` 与 `FilterError` 标记 `#[non_exhaustive]` |
| `TileCache::new` | 返回值由 `Self` 改为 `MaptileResult<Self>`，检查容量乘法溢出 |
| `PostgresTableSource` | `Drop` 不再创建 Tokio runtime；需要清理服务端函数时显式调用 `close(self).await` |
| `CacheZoomRange::is_empty` | 重命名为 `is_unbounded`（0.3.0 保留弃用别名） |

### 新增与改进

- `tiles_per_axis` / `MAX_ZOOM` 支持至 30 级（`prelude` 导出为 `MAX_TILE_ZOOM`）并做溢出检查。
- 新增 `scan_async` 及栅格编解码 `spawn_blocking` 异步包装；`CQL2` JSON 解析前校验最大嵌套深度 32；SQL 生成校验列白名单；`SourceWatcher` 使用有界通道与毒化锁恢复；RGBA 尺寸计算使用 `checked_mul`；GeoParquet 归档内存载入上限 4M 行。
- 属性去重改用强类型 `TagValueKey`；线/环坐标即时投影；连续栅格数组使用 `chunks_exact_mut`；OutDB 在 `spawn_blocking` 前释放全局数据集缓存锁。

## 0.2.0 — 2026-05-04

对齐 `martin-core` 0.5.3 的缓存与指标接口（破坏性变更，无兼容垫片）：

- `TileCache::new(max_size_mb, ttl_seconds)` 改为 `TileCache::new(max_size_mb, expiry: Option<Duration>, idle_timeout: Option<Duration>)`。
- 默认 ETag 由 SHA-1 hex 改为 `xxh3_128` + base64-url。
- `TileCache` 新增 `get_or_insert`（合并并发 miss）、`invalidate_source`（按源失效）与 `run_pending_tasks`。
- `metrics` feature 暴露 `maptile_cache_requests_total` 与 `maptile_tile_cache_requests_total` Prometheus 计数器。

## 0.1.0

初始版本。
