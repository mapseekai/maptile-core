# 文档索引

按接入任务查找对应文档；首次接入建议先看 [快速开始](getting-started.md) 和 [功能开关](features.md)。

## 使用指南

| 目标 | 文档 | 覆盖内容 |
| --- | --- | --- |
| 跑通最小示例 | [快速开始](getting-started.md) | 打开 PMTiles、发布目录、读取响应、运行回环 HTTP 与 WMTS 示例 |
| 选择 Cargo features | [功能开关](features.md) | 默认能力、全部可选 feature 及依赖隔离 |
| 接入瓦片源与数据库 | [数据源与查询](sources.md) | PMTiles、MBTiles、PostGIS、CQL2 过滤、固定镶嵌、MVT 组合与数据更新 |
| 矢量文件动态切片 | [GeoParquet 与 FlatGeobuf](geoparquet.md) | DuckDB 扩展准备、本地/远程读取、资源预算、格式导入与预编码 Parquet |
| 样式与图像渲染 | [地图与栅格渲染](rendering.md) | 样式存储与 URL 重写、MapLibre Native 出图、COG/STAC/OutDB 与 WMTS |
| 理解内部机制 | [架构与生命周期](architecture.md) | 模块入口、读取管线、缓存键、并发预算、目录发布与 tracing/metrics |
| 本地构建与测试 | [开发与构建](development.md) | 工具链、原生依赖、测试命令、PostGIS 验证与 MapLibre Native 编译 |
| 复现性能基线 | [性能基准与压测](benchmarks.md) | 缓存冷暖读、导出隔离、组合解码、WKB→MVT、原生渲染与 PostGIS 竞争基准 |
| 升级旧版本 | [从 0.3 迁移](migration-0.3.md) | `SourceManager` 等 0.3 接口到 `CatalogService` / `TileStack` 的迁移对照 |

## API 参考

运行 Rustdoc 查看完整类型、字段和方法签名（按需附加 `--features`）：

```sh
cargo doc --locked --no-deps --open
cargo doc --locked --no-deps --features pmtiles,postgres,duckdb --open
```

常用类型导出清单见 [`src/prelude.rs`](../src/prelude.rs)。核心入口包括 [`TileStack`](../src/service/mod.rs)、[`CatalogService`](../src/service/engine.rs)、[`TileDriver`](../src/control/driver.rs)、[`TileCache`](../src/cache/tile_cache.rs) 和 [`render`](../src/render/mod.rs)。

## 项目记录

- [版本变更](CHANGELOG.md)：各版本变更与破坏性调整。
- [第三方声明](third-party-notices.md)：上游代码归属、许可证及分发义务。
