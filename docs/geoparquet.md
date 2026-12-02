# GeoParquet 与 FlatGeobuf

启用 `duckdb`（别名 `geoparquet` / `local-vector`）后，通过 DuckDB Spatial 从几何文件按需生成未压缩 MVT；预编码的 Parquet 瓦片归档使用独立的 `parquet-archive` feature。两类入口均输出 Web Mercator XYZ 瓦片。

| 数据形态 | 入口 |
| --- | --- |
| 本地 GeoParquet | `GeoParquetSource::open` |
| 不可变 HTTP(S) GeoParquet | `open_immutable_http` / `open_immutable_http_with_headers` |
| 强 ETag 固定的 HTTP(S) GeoParquet | `open_http_at_etag` |
| 不可变 S3 GeoParquet | `open_immutable_s3` / `open_immutable_s3_with_provider` |
| 本地 FlatGeobuf | `FlatGeobufSource::open` |
| 本地预编码 Parquet 瓦片归档 | `ParquetArchiveSource::open` |

GeoParquet 与 FlatGeobuf 共用 DuckDB 连接池与切片管线：核心实现见 [几何列与 CRS 解析](../src/sources/duckdb/geometry/resolver.rs)、[范围计算](../src/sources/duckdb/geometry/bounds.rs) 与 [瓦片 SQL](../src/sources/duckdb/geometry/tile_sql.rs)。预编码归档实现见 [Arrow 读取器](../src/sources/parquet_archive.rs)。

## 准备 DuckDB 扩展

[Cargo.lock](../Cargo.lock) 锁定 `duckdb 1.20001.0`，对应内置 Parquet 的 DuckDB 2.0.1 官方共享库。几何源需要与版本和平台匹配的签名 **Spatial** 扩展；直接读取不可变 HTTP/S3 对象还需 **HTTPFS** 扩展。数据源仅加载已安装的扩展，不自动联网下载。

在受支持的平台上，Cargo 构建时获取精确版本的官方共享库。离线构建可用 `DUCKDB_LIB_DIR` 指向已经解压的 DuckDB 2.0.1 库目录。独立分发二进制时，把对应的 `libduckdb.dylib`、`libduckdb.so` 或 `duckdb.dll` 安装到应用的动态加载路径。此库与签名 Spatial 使用相同的发行构建，也适用于普通 Rust Debug 配置。

使用运行服务的同一系统账户检查或安装扩展：

```sh
cargo run --locked --features duckdb --example geoparquet_extensions -- --check
# 首次部署时将 --check 改为 --install
```

## 读取本地几何数据

异步应用中通过 `control::open_blocking` 打开本地源，以便目录在关闭时等待后台打开操作退出：

```rust
use maptile_core::control::open_blocking;
use maptile_core::sources::{GeoParquetSource, GeoParquetSourceConfig, TileCoord, TileSource};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let source = open_blocking(|| {
        GeoParquetSource::open(GeoParquetSourceConfig {
            id: "places".into(),
            path: "/data/places.parquet".into(),
            layer_name: "places".into(),
            id_column: Some("id".into()),
            ..Default::default()
        })
    })
    .await?;

    let result = source.get_tile(TileCoord { z: 2, x: 2, y: 1 }, None).await;
    source.close().await?;
    println!("{} bytes of MVT", result?.data.len());
    Ok(())
}
```

FlatGeobuf 使用相同接口：通过 `FlatGeobufSourceConfig` 指定路径和图层名，调用 `FlatGeobufSource::open`（会校验驱动、图层数、几何列数与 CRS）。如需将 FlatGeobuf 离线转换为 GeoParquet，调用 `import_to_geoparquet(input, output, options)`；转换完成后原子落盘，目标路径必须不存在。在线切片与转换入口均不接受 GeoJSON 或 ZIP Shapefile，须在上游预处理。

```sh
cargo run --locked --features duckdb --example local_vector -- fgb places.fgb
cargo run --locked --features duckdb --example local_vector -- import places.fgb places.parquet
```

### CRS、属性与空间过滤

| 配置项 | 行为 |
| --- | --- |
| `geometry_column` | 默认使用 GeoParquet 元数据中的主几何列；可显式指定其他几何列 |
| `srid` | 显式 EPSG 编码；GeoParquet 缺省 CRS 为 `OGC:CRS84`，若元数据 CRS 为 `null` 则必须显式指定 |
| `layer_name` | 默认 `data` |
| `id_column` | 整数属性列作为 MVT 要素 ID；当前 Spatial 路径仅保留 `0..=i64::MAX`，其余值省略 ID |
| `properties` | 默认导出所有可编码标量列；指定白名单时打开阶段校验列名 |
| `extent` / `buffer` | 默认 `4096` / `64`（按 MVT 坐标单位计算） |
| `bounds_mode` | 默认 `Skip`；`Quick` 最多扫描 4,096 行，必要时在同一超时内回退全表扫描；`Calc` 直接全表扫描；超时后保留未知范围 |
| `trust_covering` | 默认关闭；确认上游正确写入 covering 且为标准 CRS 坐标时，可对 EPSG:4326 / 3857 启用空间剪枝 |

元数据与扫描得到的范围仅用于 TileJSON 展示。切片查询先按带缓冲的瓦片范围筛选，再以 EPSG:3857 几何相交生成 MVT；FlatGeobuf 与触及反经线的 4326 瓦片缓冲均走精确扫描。

- `TileQuery::bbox` 接收 WGS84 `[west, south, east, north]`。
- `TileQuery::filter` 支持输出列上的标量比较、逻辑组合、`IN`、`LIKE` 与空值判断，过滤值使用 SQL 参数绑定。
- 类型映射：布尔保持原类型，常规整数/浮点映射为 MVT 数值，`DECIMAL` 转为 `f64`（可能损失精度），日期时间与超大整数转为字符串，嵌套列默认跳过；TileJSON `vector_layers` 仅列出实际输出列。

## 固定远程对象版本

| 远程模式 | 入口 | 机制与约束 |
| --- | --- | --- |
| 不可变 URL / 对象版本 | `open_immutable_http(_with_headers)`、`open_immutable_s3(_with_provider)` | DuckDB HTTPFS 按需发起 Range 查询；部署侧负责限制网络出口与重定向 |
| 可变 HTTP URL + 强 ETag | `open_http_at_etag` | 打开时按最多 1 MiB/段发送 `If-Match` 读取并校验 206 ETag、字节范围与总长，落盘至系统临时目录私有快照后由 DuckDB 读取 |

未限定版本的 `open_http`、`open_http_with_headers` 与 `open_s3` 统一返回 `Unsupported`。

`open_http_at_etag` 约束：

- 须传入最终 URL，收到重定向会直接失败；版本不匹配、缺少验证头或返回 404/410/412 时返回 `VersionChanged`。
- 单个源的临时快照磁盘上限为 `query_options.memory_limit_mb` MiB（默认 256 MiB），与 DuckDB 内存配额独立计量；`timeout_ms` 同时覆盖下载与打开阶段。
- 源站后续覆盖或删除文件不影响已打开实例；调用 `close().await` 排空查询后删除临时文件。

认证与撤销：

- `open_immutable_http_with_headers` 与 `open_http_at_etag` 支持传入自定义认证头；`Host`、`Range` 和传输头由客户端托管。
- `open_immutable_s3_with_provider` 按源缓存临时凭据并合并并发刷新；借用连接时若凭据过期且刷新失败则拒绝此次查询。
- 撤销访问权限时，对目录观察快照调用 `catalog.revoke(&snapshot, source_id, deadline).await`，同步阻断该源及其组合源的缓存读取；独立持有源时调用 `start_close()` 后等待 `close().await`。

```sh
cargo run --locked --features duckdb --example geoparquet_remote -- --immutable 'https://example.org/data/revision-1.parquet'
```

## 资源预算与生命周期

`GeoParquetQueryOptions` 同时适用于 GeoParquet 与 FlatGeobuf。源的克隆共享同一连接池，可通过 `pool_status()` 查看准入状态、活跃请求（含排队、建连、回收与中断未退出的任务）、工作额度与 deadpool 连接数。

| 字段 | 默认值 | 范围与说明 |
| --- | --- | --- |
| `pool_size` | `2` | 独立内存 DuckDB 实例数（`1..=32`） |
| `threads` | `2` | 单实例线程数（`1..=64`） |
| `memory_limit_mb` | `256` | 各实例总内存上限（单实例至少 16 MiB）；按 ETag 打开时同时作为临时快照磁盘上限 |
| `timeout_ms` | `10000` | 单次查询排队、建连与执行超时，亦作用于远程打开 |
| `max_features` | `100000` | 单瓦片候选要素上限，超限报错 |
| `max_tile_bytes` | `8 MiB` | 单瓦片输出字节上限，在数据库侧检查 |

进程 RSS 高于 `memory_limit_mb`（还包含扩展、网络与查询缓冲），容量规划需同时计入多源与版本切换期间的并行内存。

本地文件发布后应保持不可变。读取前后校验文件标识，文件被替换或删除时返回 `VersionChanged`，需重新打开源。通过 `with_file_lease` 移交文件租约后，即使调用方取消请求，阻塞 worker 仍持有连接、配额与租约直至完全退出。`start_close()` 停止新准入并触发在途查询中断，`close().await` 等待全部连接与租约释放（可在任意克隆上重复等待）。

## 预编码 Parquet 归档

启用 `parquet-archive` 后调用 `ParquetArchiveSource::open`（不依赖 DuckDB）。Arrow 从 `z`、`x`、`y` 与二进制 `tile` 四列构建只读内存索引，四列对应的 Parquet 列块必须为未压缩格式。通过 `ParquetArchiveSourceConfig::format` 与 `encoding` 声明载荷格式与压缩编码，通过 `memory_limit_mb` 限制索引内存预算、`max_tile_bytes` 限制单瓦片大小。

## 本地验证

```sh
cargo test --locked --features duckdb --lib
cargo test --locked --features parquet-archive --lib sources::parquet_archive
cargo clippy --locked --all-targets --features duckdb,parquet-archive -- -D warnings
```
