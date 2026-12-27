# 数据源与查询

应用打开具体数据源后发布到 `CatalogService`，再通过 `TileStack` 按源 ID 与 XYZ 坐标读取瓦片。目录接受任意实现 `TileSource` 或 `TileDriver` 的类型。入口见 [`src/service/mod.rs`](../src/service/mod.rs) 与 [`src/service/engine.rs`](../src/service/engine.rs)。

## 数据源一览

| 数据形态 | 入口 | Feature | 准备条件 |
| --- | --- | --- | --- |
| 本地 PMTiles v3 | `LocalPmtilesSource::open` | `pmtiles` | 可读文件路径 |
| HTTP(S) PMTiles v3 | `HttpPmtilesSource::open` | `pmtiles` | 支持 `Range` 和 `If-Match`，返回 `206`、有效的 `Content-Range` 和强 `ETag` |
| 对象存储 PMTiles | `CloudPmtilesSource::open_with_store` | `pmtiles,cloud` | 应用注入 `Arc<dyn ObjectStore>` |
| 本地 MBTiles | `MbtilesSource::open` | `mbtiles` | 可读 SQLite 归档 |
| PostGIS 表 | `PostgresTableSource::open` | `postgres` | PostgreSQL ≥ 11、PostGIS ≥ 3.0 与空间表 |
| PostgreSQL 瓦片函数 | `PostgresFunctionSource::open` | `postgres` | 返回 MVT `bytea` 的 SQL 函数 |
| GeoParquet / FlatGeobuf | `GeoParquetSource` / `FlatGeobufSource` | `duckdb` | 见 [GeoParquet 与 FlatGeobuf](geoparquet.md) |
| 预编码 Parquet 归档 | `ParquetArchiveSource::open` | `parquet-archive` | 含 `z/x/y/tile` 列的未压缩 Parquet 列块 |
| COG / 固定镶嵌 / STAC / OutDB | `AsyncCogSource` / `MosaicSource` / `StacSource` / `PostgresOutDbRasterSource` | `agtiff` / `stac` / `postgres,raster` | 见 [地图与栅格渲染](rendering.md) |

## PMTiles 与 MBTiles

### PMTiles

HTTP 端点必须按请求的字节范围返回原始归档数据，不能对响应体再做压缩。首次读取时，驱动会记录强 `ETag`、归档总长度和重定向后的最终 URL。即使 URL 带有版本号，缺少 `ETag` 或只返回弱标记（如 `W/"v1"`）也会导致打开失败。后续范围请求携带 `If-Match`，以上三项必须保持一致。

本地、HTTP 与对象存储 PMTiles 共用 `PmtilesConfig`。挂载多个归档时，可注入共享叶目录缓存 `PmtDirectoryCache`（克隆即共享同一缓存实例；对象存储源调用 `CloudPmtilesSource::open_with_store_and_cache`）：

```rust
use maptile_core::error::MaptileResult;
use maptile_core::sources::pmtiles::{
    HttpPmtilesSource, LocalPmtilesSource, PmtDirectoryCache, PmtilesConfig,
};

async fn open_archives(local: PmtilesConfig, remote: PmtilesConfig)
    -> MaptileResult<(LocalPmtilesSource, HttpPmtilesSource)>
{
    let directories = PmtDirectoryCache::new(32 * 1024 * 1024);
    let local = LocalPmtilesSource::open_with_cache(local, directories.clone()).await?;
    let remote = HttpPmtilesSource::open_with_cache(remote, directories).await?;
    Ok((local, remote))
}
```

- 默认打开入口为每个 reader 创建 16 MiB 淘汰目标的叶目录缓存。共享缓存按归档版本与字节范围键隔离（对象存储每次打开分配独立版本）。淘汰异步执行，`weighted_size()` 返回最近一次维护后的估计值；根目录、在途解压及活跃句柄占用需另计内存。
- 单次目录/元数据读取与解压预算上限为 **4 MiB**，单张瓦片归档载荷上限为 **16 MiB**（实现见 [`src/sources/pmtiles/reader.rs`](../src/sources/pmtiles/reader.rs)）。
- 写入归档可使用重导出的 `PmTilesWriter` 与 `PmTilesStreamWriter`。

### MBTiles

`MbtilesSource::open(MbtilesConfig)` 托管 SQLite 连接池、元数据读取与 TMS/XYZ 行号转换，调用方统一传入 XYZ 坐标：

```rust
use maptile_core::prelude::*;
use maptile_core::sources::mbtiles::{MbtilesConfig, MbtilesSource};
use std::sync::Arc;

async fn register_mbtiles(catalog: &CatalogService) -> MaptileResult<()> {
    let source = MbtilesSource::open(MbtilesConfig {
        id: "basemap".into(),
        path: "data/basemap.mbtiles".into(),
        serve_as: None,
        description: Some("基础地图".into()),
    })
    .await?;
    let mut update = catalog.catalog().update();
    update.put(Arc::new(source))?;
    catalog.catalog().publish(update)?;
    Ok(())
}
```

- 相对路径在打开时归一化为绝对别名路径，后续切换进程工作目录不影响已打开源或其克隆。
- 每次读取在借用连接前、后及查询后检查主库、WAL 与 symlink 别名；文件被替换、symlink 切换或提交新 WAL 后拒绝继续读取，须重新打开并发布新源。
- 归档复制、补丁、校验与层级维护工具见 `sources::mbtiles::tools`。

### 原生栅格归档尺寸探测

打开栅格归档（PNG/JPEG/WebP）时，库将瓦片像素尺寸归一化写入 TileJSON 的 `tile_size` 字段；若归档元数据未声明尺寸，则抽样读取一张瓦片探测。HTTP 适配器可据此生成匹配的 WMTS 矩阵，见 [`src/sources/archive_inspection.rs`](../src/sources/archive_inspection.rs) 与 [生成 WMTS 元数据](rendering.md#生成-wmts-元数据)。

## PostgreSQL 与 PostGIS

### 空间表源

[`PostgresPool`](../src/sources/postgres/pool.rs) 建连时校验数据库版本（最低 PostgreSQL 11、PostGIS 3.0）。`PostgresTableSource::open` 探测几何列、SRID、属性列与边界并按瓦片动态生成 MVT：

```rust
use maptile_core::prelude::*;
use maptile_core::sources::postgres::{
    PoolSettings, PostgresPool, PostgresTableConfig, PostgresTableSource,
};
use std::{collections::HashSet, sync::Arc};

async fn open_roads(dsn: &str) -> MaptileResult<Arc<CatalogService>> {
    let pool = Arc::new(PostgresPool::connect(dsn, PoolSettings::default()).await?);
    let mut config = PostgresTableConfig::new("roads", "public", "roads");
    config.geometry_column = Some("geom".into());
    config.id_column = Some("id".into());
    config.properties = Some(vec!["name".into(), "class".into()]);

    let allowed: HashSet<String> = ["name", "class"].into_iter().map(String::from).collect();
    let source = PostgresTableSource::open(pool, config)
        .await?
        .with_allowed_columns(allowed);

    let catalog = Arc::new(CatalogService::new(TileCache::new(64, None, None)?));
    let mut update = catalog.catalog().update();
    update.put(Arc::new(source))?;
    catalog.catalog().publish(update)?;
    Ok(catalog)
}
```

- `properties` 控制输出属性，`with_allowed_columns` 声明 CQL2 可过滤的字段白名单。
- 默认 `extent = 4096`，默认 `minzoom` 由数据范围推导（可配置覆盖）；普通、过滤与批量路径均按有效 `minzoom` 短路并保留 MVT buffer 内的合法边界要素。
- 通过 `with_edit_revision(Some(...))` 提供持久数据修订后，经 `TileStack` 读取的表源可按 `cache_zoom` 缓存（数据变更时须更新修订并重新发布）；无修订表源、函数源、OutDB 及包含它们的组合源均绕过规范缓存。
- 会话默认 `work_mem=4MB`、`statement_timeout=30s`，可通过 DSN 的 `options` 参数调整。

### 属性与空间范围查询

[`filter`](../src/filter.rs) 支持 CQL2 文本与 JSON（比较、`AND`/`OR`/`NOT`、`IN`、`LIKE`、空值检查）。`TileQuery.bbox` 接收 WGS84 `[west, south, east, north]`：

```rust
use maptile_core::filter::parse_cql2;
use maptile_core::prelude::*;

async fn read_primary_roads(stack: &TileStack) -> MaptileResult<TileOutcome> {
    let filter = parse_cql2("class = 'primary'")?;
    let query = TileQuery {
        filter: Some(&filter),
        bbox: Some([115.4, 39.4, 117.6, 41.1]),
        ..TileQuery::default()
    };
    let mut target = ReadTarget::new("roads", "public");
    target.query = Some(&query);
    stack.read(target.at(TileCoord { z: 10, x: 843, y: 388 })).await
}
```

输入校验与语义：

- PostgreSQL 表/函数/OutDB 在单张与批量入口均校验 `z <= 30`、`x,y < 2^z` 及 `bbox` 四分量有限，非法输入直接返回 `MaptileError::InvalidRequest`。
- 表源通过 `geom && ST_MakeEnvelope(w, s, e, n, 4326)` 执行平面包围盒筛选，不自动将 `west > east` 拆分为跨日期线两段；函数源将 `bbox` 按原序拼为逗号分隔串传入四参数函数；OutDB 不支持 `bbox` 筛选，经 `TileStack` 传入时返回 `Unsupported`。
- 普通查询在单连接上通过 `prepare_typed_cached` 复用预编译语句，过滤查询按请求准备语句。

### 瓦片函数源

`PostgresFunctionSource` 支持三种返回 MVT `bytea` 的签名（实现见 [`src/sources/postgres/function.rs`](../src/sources/postgres/function.rs)）：

- `fn(z integer, x integer, y integer)`
- `fn(z integer, x integer, y integer, query json)`
- `fn(z integer, x integer, y integer, query jsonb)`

四参数形式透传 URL 查询参数与 CQL2 JSON。函数源不支持共享瓦片缓存，打开时若传入非禁用的 `cache_zoom` 会返回 `MaptileError::Config`。

### TLS 连接

驱动支持 `sslmode=disable`、`prefer`（默认）与 `require`，不接受 `verify-ca` / `verify-full`：

- `disable`：明文连接。
- `prefer`：TCP 先尝试 TLS，仅服务端明确不支持 TLS 时回退明文；证书校验失败不会降级。Unix socket 支持 `disable`/`prefer`（无 TLS）。
- `require`：强制 TLS，校验可信证书链与主机名。

TLS 显式使用 rustls `aws-lc-rs` provider，无需宿主安装全局 provider。根证书通过 `rustls-native-certs` 从系统信任库或启动前设置的 `SSL_CERT_FILE` / `SSL_CERT_DIR` 加载（私有 CA 可由此注入）。根证书在创建 `PostgresPool` 时加载一次并被所有克隆与取消连接复用；更新 CA 文件后须重建连接池。

### 连接池配置

| `PoolSettings` 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `max_size` | `16` | 连接池最大连接数 |
| `batch_concurrency` | `2` | 单池批量查询并发上限（含取消清理任务）；须为正数且不超过 Tokio 信号量上限 |
| `wait_timeout_ms` | `5000` | 获取空闲连接超时 |
| `create_timeout_ms` | `5000` | 建连超时 |
| `recycle_timeout_ms` | `5000` | 回收检测超时 |
| `pre_warm` | `false` | `true` 时启动阶段并发预建最多 `max_size` 条连接 |

建连初始化自动设置 `jit=off` 并保留 DSN 其他启动参数。克隆 `PostgresPool` 共享 `batch_concurrency`，独立调用 `connect` 得到的池互不共享。批量取消后若无法确认数据库后端退出，受影响池停止新的批量准入，详见 [并发额度](architecture.md#并发额度)。

## 固定栅格镶嵌与成员范围

`MosaicSource`（feature `agtiff`）基于固定有序的 `MosaicMember` 列表生成栅格瓦片（实现见 [`src/sources/raster/mosaic.rs`](../src/sources/raster/mosaic.rs)）：

- **成员范围**：每个成员的 `bbox_wgs84` 始终为 WGS84 `[west, south, east, north]`，不受 `MosaicSourceConfig::srid` 影响（配置中的 `bounds` 与 `srid` 仅控制对外 TileJSON 合并范围）。
- **每瓦片筛选**：请求将瓦片范围转为 WGS84，按正面积相交筛选成员并保持原顺序，再套用上游每瓦片 64 资产限制；仅边界相切不入选。WebMercatorQuad 与 WorldCrs84Quad 的首列西界和末列东界固定为精确的 `-180°` 与 `+180°`。
- **显式合并范围校验**：`bounds` 四分量须有限且 `south <= north`，否则打开返回 `MaptileError::Config`。未指定或非正 `srid` 按 WGS84 校验纬度 `[-90, 90]`；正数非 4326 的 `srid` 先经 PROJ 投影再校验。展开经度（如 `190..200`）归一化到 `[-180, 180]`，跨日期线或覆盖整圈时合并为 `[-180, 180]`，满足 TileJSON 3.0 坐标域。
- **跨日期线与未知范围**：成员跨日期线可用 `west > east` 或递增展开经度（如 `175..185`）。未知范围用 `[0.0; 4]`；非有限、倒置纬度、越界纬度或退化 bbox 保守匹配所有瓦片并计入 64 资产上限，因此应尽量提供准确成员范围。
- **全局统计限制**。需要全局统计拉伸的样式会读取完整成员集，受 `async-geotiff` 默认 64 个资产的上限约束。瓦片范围外的损坏成员也会导致统计失败。
- **导出与版本**：跨页一致导出使用 `MosaicSource::open_immutable`（调用方保证成员不可变且顺序固定）。内容版本包含成员身份与归一化范围；成员像素变更时应用仍须更新其 `source_id` / 内容身份。

## FlatGeobuf 文件版本

FlatGeobuf 在 Unix 上将完整 `FileStamp`（设备号、inode、ctime、大小、mtime）纳入内容版本，同大小同 mtime 的新 inode 替换后也会隔离缓存；Windows 纳入卷号、文件 ID 与变更时间；其他平台每次打开分配新代次（克隆共享版本）。更新磁盘文件后须重新打开并发布新源，热缓存命中不自动检测磁盘变更。详见 [读取本地几何数据](geoparquet.md#读取本地几何数据)。

## 组合多个 MVT 源

通过目录更新发布 `CompositeDeclaration`（编译实现见 [`src/control/composition/compile.rs`](../src/control/composition/compile.rs)）：

```rust
use maptile_core::prelude::*;

fn register_city_layers(catalog: &CatalogService) -> MaptileResult<()> {
    let mut update = catalog.catalog().update();
    update.composite(CompositeDeclaration {
        id: "city".into(),
        members: vec!["roads".into(), "buildings".into()],
        lazy: false,
        duplicate_layer: DuplicateLayer::Error,
        failure_policy: MemberFailurePolicy::FailFast,
    })?;
    catalog.catalog().publish(update)?;
    Ok(())
}
```

准入与策略规则：

- **MVT 合规契约**：组合成员须为 MVT 且完整声明图层名。外部未信任归档可独立读取，但仅当生产端能保证所有坐标 MVT 合规且图层声明完整时，才通过 `put_trusted_mvt` 注册进目录供组合使用。
- **发布期校验**：拒绝缺失成员（`lazy: false` 时）、环依赖、重复叶子和超出深度上限的声明；`lazy: true` 允许部分成员暂缺（全缺失则组合不可用），但仍参与环检查。
- **重名图层**：默认 `DuplicateLayer::Error` 报错；`KeepFirst` / `KeepLast` 按单张瓦片实际出现的同名层裁决。组合不做运行时 `layer_prefix` 改写，须在上游对齐图层名与样式 `source-layer`。
- **故障降级**：默认 `FailFast` 遇错即返错；`SkipTransient` 跳过暂时不可用成员并返回 `TileOutcome::Partial`（全员故障仍报错；无效输入、能力不匹配、取消及超限不降级）。
- **内存与并发预算**：成员共享单次请求的 `CompositeLimits::max_work_bytes`（覆盖压缩输入、解码载荷与组合输出预留）。成员解压并校验预算后释放压缩缓冲再进入图层验证；并行验证会叠加 MVT 解析器临时堆占用，内存紧张时可调低 `CompositeLimits::max_concurrency`（设为 `1` 即串行）。
- **临时组合**：请求逗号分隔的源 ID 列表（如 `roads,buildings`）时，在当前快照内即时编译，不写入全局目录；附加过滤或查询参数须获全部成员支持。

## 格式与压缩编码

`TileResponse.info.format` 与 `info.encoding` 标明实际格式和传输编码：

- [`src/transport.rs`](../src/transport.rs) 提供 gzip、zlib、brotli、zstd（需 `zstd` feature）的同步与异步编解码。
- 启用 `mlt` 后，[`src/transcode/mod.rs`](../src/transcode/mod.rs) 提供 MVT ↔ MLT 转换。Tokio 环境建议先 `transport::decode_async` 解压，再调用 `transcode::transcode_async`；同步入口 `transcode_with_gzip` 自动识别 gzip/zstd/zlib（brotli 需先显式 `transport::decode`）。
- 同步与异步转码入口均限制未压缩输入与输出不超过 **16 MiB**（超限返回 `PayloadTooLarge`，MLT 解码内存超限返回 `Resource`）；同格式异步透传检查大小后直接返回原 `Bytes`。

## 自定义数据源与内容版本

自定义驱动实现 `TileDriver`（经 `descriptor()` 声明 ID、TileJSON、格式、能力、缓存级别与修订），或实现 `TileSource`（由必填方法 `content_version()` 提供修订）。源码见 [`src/control/driver.rs`](../src/control/driver.rs) 与 [`src/sources/driver.rs`](../src/sources/driver.rs)。

声明 `native_batch()` 的 `TileSource` 通过 `read_tile_batch_slots` 按输入顺序返回已处理的坐标前缀。默认实现将 `TileNotFound` 保留为 `None`，合法的零字节 MVT 返回 `Some(tile)`。两者都占一个位置。直接调用 `read_tile_batch` 时，缺失位置仍用空瓦片填充。

只覆写 `read_tile_batch` 的驱动会继续使用原有批读，返回的每一项都视为存在。若后端能区分缺失和空瓦片，请覆写 `read_tile_batch_slots`，在填空前保留缺失位置。示例见 [PostgreSQL 函数源](../src/sources/postgres/function.rs)。

- 优先用文件指纹、不可变对象版本或数据库修订号作为 `ContentVersion`；无权威版本时在打开阶段调用一次 `ContentVersion::new_generation()` 并保存返回值。
- 向目录重复发布同一实例时复用原 `Arc`；克隆仅用于共享同一版本与关闭状态的直接读取。数据或影响输出的配置变更时，独立打开新实例再发布，旧实例退役后由目录负责关闭。

## 数据更新与关闭

1. 准备带明确版本标识的新文件、对象或数据库修订。
2. 打开并校验新源，经 `catalog.update()` + `put` + `publish` 原子切换代次。
3. 等待旧代请求与导出会话排空后再删除底层旧文件；紧急撤销时调用 `catalog.revoke` 并等待排空。

批量发现与对账流程见 [目录发布与生命周期](architecture.md#目录发布与生命周期)。
