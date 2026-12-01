# maptile-core

`maptile-core` 是面向地图瓦片服务与静态地图渲染的 Rust 核心库。应用通过 `CatalogService` 发布版本化数据源目录，经 `TileStack` 统一读取归档、数据库与栅格数据；按需启用 Cargo features 可接入 PostGIS 动态矢量切片、GeoParquet 与 FlatGeobuf 处理、COG/STAC 栅格切片以及 MapLibre Native 渲染。

默认 features 为空，仅包含版本化目录、瓦片读取栈、严格 MVT 组合、CQL2 过滤、字节计权缓存以及样式与渲染请求类型。鉴权、HTTP 路由、表示协商、ETag 计算和公开地址配置由上层应用负责。

## 能力矩阵

| 场景 | 能力 | 文档 |
| --- | --- | --- |
| 瓦片归档 | 本地、HTTP 与对象存储 PMTiles v3；本地 MBTiles；TileJSON 元数据 | [数据源与查询](docs/sources.md) |
| 数据库矢量切片 | PostGIS 表动态生成 MVT、PostgreSQL 瓦片函数、CQL2 属性与空间过滤 | [PostgreSQL 与 PostGIS](docs/sources.md#postgresql-与-postgis) |
| 矢量文件切片 | GeoParquet 与本地 FlatGeobuf 动态切片、格式转换、预编码 Parquet 归档 | [GeoParquet 与 FlatGeobuf](docs/geoparquet.md) |
| 遥感与栅格 | COG 动态切片、波段与色带样式、像元点查、STAC 检索与固定镶嵌 | [地图与栅格渲染](docs/rendering.md) |
| 地图出图 | MapLibre Native 静态图与瓦片渲染、路径/标记叠加、PNG/JPEG/WebP 输出 | [从样式生成地图图片](docs/rendering.md#从样式生成地图图片) |
| 运行治理 | 原子目录快照、多源 MVT 组合、字节预算缓存、目录发现与 Prometheus 指标 | [架构与生命周期](docs/architecture.md) |

## 环境与获取

仓库通过 [rust-toolchain.toml](rust-toolchain.toml) 锁定 Rust 1.98.1，通过 [Cargo.lock](Cargo.lock) 锁定依赖。基础构建需要 Rust 工具链与本机 C/C++ 编译器，可选后端依赖见 [开发与构建](docs/development.md)。

```sh
git clone https://github.com/mapseekai/maptile-core.git
cd maptile-core
rustup show active-toolchain
```

## 快速开始

运行内置的 [PMTiles 读取示例](examples/read_pmtiles.rs)：

```sh
cargo run --locked --features pmtiles --example read_pmtiles
```

示例打开仓库自带的合成归档，发布目录并通过 `TileStack` 读取 `0/0/0`，输出：

```text
sample 0/0/0: 14 bytes (Mvt, Uncompressed)
```

### 在项目中使用

在 `Cargo.toml` 中添加依赖（生产环境建议以 `rev` 固定提交）：

```toml
[dependencies]
maptile-core = { git = "https://github.com/mapseekai/maptile-core.git", features = ["pmtiles"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

最小读取代码：

```rust
use maptile_core::prelude::*;
use maptile_core::sources::pmtiles::{LocalPmtilesSource, PmtilesConfig};
use std::{sync::Arc, time::Duration};

#[tokio::main]
async fn main() -> MaptileResult<()> {
    let cache = TileCache::new(64, Some(Duration::from_secs(3600)), None)?;
    let catalog = Arc::new(CatalogService::new(cache));
    let source = LocalPmtilesSource::open(PmtilesConfig {
        id: "basemap".into(),
        path: "data/basemap.pmtiles".into(),
        serve_as: None,
        description: None,
    })
    .await?;

    let mut update = catalog.catalog().update();
    update.put(Arc::new(source))?;
    catalog.catalog().publish(update)?;

    let stack = TileStack::builder(catalog).build();
    let outcome = stack
        .read(ReadTarget::new("basemap", "public").at(TileCoord { z: 0, x: 0, y: 0 }))
        .await?;
    if let Some(tile) = outcome.tile() {
        println!("{} bytes, {:?}", tile.data.len(), tile.info);
    }
    Ok(())
}
```

`TileOutcome` 区分无瓦片（`NoTile`）、完整瓦片（`Present`）和组合降级（`Partial`）；`TileResponse` 携带实际格式与压缩编码。多租户场景必须先鉴权，再按授权边界传入隔离的 `scope`。完整接入与 HTTP 适配见 [快速开始](docs/getting-started.md) 和 [HTTP 示例](examples/archive_http.rs)。

## 文档导航

完整索引见 [docs/README.md](docs/README.md)：

- [快速开始](docs/getting-started.md)：运行示例、接入自有归档、处理响应与 HTTP 适配。
- [功能开关](docs/features.md)：Cargo features 列表、依赖边界与常用组合。
- [数据源与查询](docs/sources.md)：PMTiles、MBTiles、PostGIS、CQL2、MVT 组合与版本更新。
- [GeoParquet 与 FlatGeobuf](docs/geoparquet.md)：DuckDB 扩展、本地/远程矢量切片、资源预算与预编码 Parquet。
- [地图与栅格渲染](docs/rendering.md)：样式管理、MapLibre Native 出图、COG/STAC/OutDB 与 WMTS 示例。
- [架构与生命周期](docs/architecture.md)：模块职责、读取管线、缓存键、并发额度、目录发布与观测。
- [开发与构建](docs/development.md)：原生依赖、测试矩阵、PostGIS 集成与 MapLibre Native 编译。
- [性能基准与压测](docs/benchmarks.md)：缓存、导出、组合解码、WKB 编码与渲染基准复现方式。
- [从 0.3 迁移](docs/migration-0.3.md)：0.3 旧接口到 `CatalogService` / `TileStack` 的映射表。

## 常规验证与贡献

```sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo doc --locked --no-deps
```

通过 [GitHub Issues](https://github.com/mapseekai/maptile-core/issues) 反馈问题，通过 [GitHub Pull Requests](https://github.com/mapseekai/maptile-core/pulls) 提交 PR。提交 PR 时注明启用的 features、复现步骤与验证命令；修改公共 API 时同步更新示例与文档。开发规范见 [AGENTS.md](AGENTS.md)。

## 许可证

项目自有代码采用 [MIT 许可证](LICENSE)。部分实现参考或改编自 Martin、tileserver-rs 与 MapLibre Native，版权归属及分发要求见 [第三方声明](docs/third-party-notices.md)。版本变更见 [CHANGELOG](docs/CHANGELOG.md)。
