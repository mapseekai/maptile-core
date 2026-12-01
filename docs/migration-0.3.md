# 从 0.3 迁移

将 0.3 应用升级到 0.4 时，请迁移到基于 `CatalogService` 与 `TileStack` 的版本化目录模型。以下覆盖 Cargo features、API 替换、读取组合与 HTTP 适配变更。

## 1. 显式启用后端 Features

默认 features 为空，归档与数据库后端均已移至可选 feature：

- 归档与数据库：按需启用 `pmtiles`、`mbtiles`、`postgres`；对象存储 PMTiles 需要 `pmtiles,cloud`。
- 矢量文件：本地 GeoParquet / FlatGeobuf 使用 `duckdb`（兼容别名 `geoparquet` / `local-vector`）；预编码 Parquet 瓦片使用 `parquet-archive`。不再提供在线 GeoJSON 与 ZIP Shapefile 切片或导入，需在上游转为 GeoParquet 或 FlatGeobuf。
- 栅格：COG 与固定镶嵌使用 `agtiff`，STAC 使用 `stac`，PostGIS OutDB 使用 `postgres,raster`。

完整开关说明见 [功能开关](features.md) 与 [GeoParquet 与 FlatGeobuf](geoparquet.md)。

## 2. API 对照表

| 0.3 接口 | 现行替换方式 |
| --- | --- |
| `SourceManager::with_cache` / `register` / `get_tile` | `CatalogService::new(cache)`，经 `catalog.catalog().update()` 的 `put` 与 `publish` 发布源，经 `TileStack::read` 读取 |
| `SourceManager::get` / `snapshot_tilejson` | `SourceCatalog::snapshot()` 获取快照，调用 `describe(id)` 或 `descriptors()` |
| `SourceManager::snapshot_catalog` / `Catalog` | 源列表用 `CatalogSnapshot::descriptors()`（如需稳定顺序由应用按 ID 排序）；样式列表用 `styles::snapshot` |
| `SourceManager::reload_from_discovery` / `ReloadDelta` | `SourceCatalog::reconcile` 提交带预期代次的发现清单 |
| `close_source` / `mark_unavailable_if_current` / `recover_unavailable` | 常规下线用 `CatalogUpdate::remove` + `publish`；紧急撤销用观察快照调用 `revoke`；恢复时重新打开源并发布 |
| `CompositeSource` / `LazyCompositeSource` / `sources::mvt::merge` | 在目录更新中发布 `CompositeDeclaration`，按需配置 `lazy` 与 `DuplicateLayer` |
| `parse_composite_id_list` | 将逗号分隔 ID 直接传入 `ReadTarget`；空成员（如 `roads,,water`）返回 `InvalidRequest` |
| `TileSource` 默认 `content_version` / `clone_source` | 实现必填的 `content_version()` 返回固定修订；同实例重复发布用 `Arc::clone`；替换时独立打开新实例 |
| `get_tile_with_etag` / `TileEtagResponse` | 经 `TileStack::read` 读取，在 HTTP 层完成表示协商、ETag 计算与 `If-None-Match` |
| `rewrite_style_for_native` 的管理器参数 | 改为传入 `&CatalogSnapshot` |
| `WmtsService` / `WmtsLayer` / `build_capabilities` | 移至应用层实现，参考 [`examples/archive_http/wmts.rs`](../examples/archive_http/wmts.rs) |
| `PostgresTableSource::with_allowed_columns` | 直接传入 `HashSet<String>`，不再包装 `Arc` |
| `TileCacheKey::new` | 直接传入字符串字面量或 `SourceId` |
| `EffectiveStyle` 的 `tile_size` / `format` 字段 | 调用 `tile_size()` 和 `format()` 读取。更新样式文档中的 `raster:tile` 并重新构造样式以修改这些值 |

## 3. 读取管线与组合调整

- **统一工厂返回类型**：多后端工厂统一返回 `Arc<dyn TileDriver>`，交给 `CatalogUpdate::put` 后发布。
- **中间件与可见范围**：将原自定义拦截逻辑迁至 `TileLayer`。鉴权、可见范围与条件请求留在应用层，不同授权范围必须使用不同的 `ReadTarget::scope`。
- **Raster Style 能力声明**：支持逐请求 Raster Style 的自定义驱动需声明 `SourceCapabilities::raster_style`（或实现 `TileSource::supports_raster_style()`）；仅向声明该能力的源传递 `style` 与 `style_hash`。
- **区分三种读取结果**：按 `TileOutcome::NoTile`、`Present`、`Partial` 分别处理。合法零字节 MVT 属于 `Present`；`Partial` 禁止写入规范缓存，HTTP 层须返回 `Cache-Control: no-store`、不发强 ETag、不因 `If-None-Match` 返回 304。
- **组合策略**：按原成员顺序配置 `CompositeDeclaration`。依赖后层覆盖时使用 `DuplicateLayer::KeepLast`。不再支持运行时 `layer_prefix`，需在上游对齐图层名与样式 `source-layer`。临时组合 ID 会自动去除各成员首尾空白，旧版带空白的导出游标须从第一页重建。详见 [组合多个 MVT 源](sources.md#组合多个-mvt-源)。

## 4. 版本发布与 HTTP 适配

- **不可变版本**：使用不可变文件、版本化对象地址或数据库修订打开新源；缺少权威版本时在打开时调用一次 `ContentVersion::new_generation()` 并保存返回值。详见 [自定义数据源与内容版本](sources.md#自定义数据源与内容版本)。
- **目录发现**：仅在确认清单完整时传入 `Inventory::Complete`，部分扫描传 `Partial`，失败保留旧目录。
- **HTTP 与元数据**：基于最终格式、编码和响应字节计算强 ETag 并设置 `Vary: Accept, Accept-Encoding`。对外 TileJSON 须补齐绝对瓦片 URL 与 `vector_layers`；WMTS 使用配置的可信公开 origin。完整参考见 [`examples/archive_http.rs`](../examples/archive_http.rs) 与 [HTTP 示例启动方式](getting-started.md#5-处理瓦片结果与-http-适配)。
