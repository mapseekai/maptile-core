# 功能开关

默认 features 为空，仅包含 `TileStack`、目录管理、缓存、CQL2 解析、严格 MVT 组合、样式与渲染请求类型。默认构建不引入 DuckDB、SQLite、PostgreSQL、PROJ、GDAL、原生 zstd 或 mln-rs。完整声明见 [Cargo.toml](../Cargo.toml)。

## Feature 列表

| Feature | 能力 | 引入依赖与说明 |
| --- | --- | --- |
| `pmtiles` | 本地与 HTTP PMTiles v3 读取、归档写入 | 配合 `zstd` 支持 Zstandard 载荷 |
| `mbtiles` | 只读 MBTiles 源及归档维护工具 | SQLite 与 `mbtiles` crate，隐含 `zstd` |
| `postgres` | PostGIS 表源、PostgreSQL 瓦片函数 | `tokio-postgres`、`deadpool-postgres`、`rustls` |
| `cloud` | 对象存储接入（`object_store`） | 与 `pmtiles` 同时启用可读取对象存储 PMTiles |
| `duckdb` | GeoParquet 与本地 FlatGeobuf 动态切片 | DuckDB 2.0.1 官方共享库与同版本 Spatial 扩展，读取不可变 HTTP/S3 对象还需 HTTPFS |
| `geoparquet` / `local-vector` | `duckdb` 的别名 | 见 [GeoParquet 与 FlatGeobuf](geoparquet.md) |
| `parquet-archive` | 预编码瓦片的 Parquet 归档 | Arrow + Parquet，不依赖 DuckDB；瓦片列块须未压缩 |
| `agtiff` | COG 切片、像元点查与固定镶嵌 | `async-geotiff`、`object_store`、`proj`、`reqwest`，不依赖 GDAL |
| `stac` | STAC 检索与动态镶嵌 | 隐含 `agtiff` 与 `reqwest` |
| `raster` | 基于 GDAL 的 GeoTIFF 覆盖导出与栅格编码 | 隐含 `agtiff`；PostGIS OutDB 需同时启用 `postgres,raster` |
| `zstd` | Zstandard 传输编解码 | 原生 `zstd` |
| `mlt` | MVT ↔ MLT 有界转码 | `mlt-core`、`geo-types`；拒绝未知 MLT 帧或混合属性类型 |
| `metrics` | Prometheus 缓存请求计数 | 注册至默认 Prometheus registry |
| `render` | mln-rs 渲染池与覆盖物绘制 | macOS 用 Metal，Windows 用 Direct3D 12，Linux 默认用 Vulkan |
| `render-opengl` | Linux OpenGL 渲染后端 | 隐含 `render`；不支持 macOS |
| `render-bench` | 原生渲染器生命周期计数（仅基准） | 隐含 `render` |

## 常见组合

- **本地 / 对象存储归档**：`pmtiles` 或 `pmtiles,cloud`（可按需附加 `zstd`、`metrics`）。
- **PostGIS 矢量切片**：`postgres`；需要 OutDB 栅格时用 `postgres,raster`。
- **矢量文件切片**：动态切片用 `duckdb`；预编码归档用 `parquet-archive`。
- **COG / STAC 影像服务**：无 GDAL 部署用 `agtiff` 或 `stac`；需要原生 GeoTIFF 覆盖导出时再加 `raster`。
- **静态地图出图**：`render`（Linux 无 Vulkan 环境改用 `render-opengl`），构建方法见 [原生渲染构建](development.md#原生渲染构建)。

## 依赖隔离检查

[CI](../.github/workflows/ci.yml) 在 Linux 与 macOS 上校验最小依赖树、动态链接及 `agtiff` / `stac` 的 GDAL 隔离。本地可执行：

```sh
bash scripts/ci/check-feature-dependencies.sh ""
bash scripts/ci/check-feature-dependencies.sh parquet-archive
bash scripts/ci/check-feature-dependencies.sh agtiff
```
