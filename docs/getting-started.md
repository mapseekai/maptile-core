# 快速开始

使用仓库内置的 PMTiles 合成样例跑通 `LocalPmtilesSource`、`CatalogService` 与 `TileStack` 的完整链路。示例代码见 [`examples/read_pmtiles.rs`](../examples/read_pmtiles.rs)，样例说明见 [测试样例](../tests/fixtures/README.md)。

## 1. 准备环境

需要 Rust 1.98.1、Git 与本机 C/C++ 编译工具。克隆仓库后，`rust-toolchain.toml` 会自动选择对应工具链：

```sh
git clone https://github.com/mapseekai/maptile-core.git
cd maptile-core
rustup show active-toolchain
```

可选后端的原生依赖见 [开发与构建](development.md)。

## 2. 运行读取示例

```sh
cargo run --locked --features pmtiles --example read_pmtiles
```

示例读取 `tests/fixtures/sample.pmtiles` 的 `0/0/0`，输出：

```text
sample 0/0/0: 14 bytes (Mvt, Uncompressed)
```

这 14 字节为合成载荷 `test-tile-data`，仅用于验证读取与缓存链路。

## 3. 调用链路

示例按以下顺序执行：

1. 用 `TileCache::new` 和 `CatalogService::new` 初始化带缓存的目录服务。
2. 用 `LocalPmtilesSource::open(config).await?` 打开归档。
3. 用 `update.put` 与 `catalog.publish` 原子发布目录快照。
4. 用 `TileStack::builder(catalog).build()` 构建读取栈。
5. 用 `stack.read(ReadTarget::new("sample", "cli").at(coord)).await` 读取瓦片。

`ReadTarget` 中的 `scope` 用于隔离规范缓存。生产服务须先鉴权，再按授权可见范围设定 `scope`。目录快照与生命周期语义见 [架构与生命周期](architecture.md)。

## 4. 接入自有 PMTiles

在 `Cargo.toml` 中声明依赖（本地联调可改用 `path = "../maptile-core"`）：

```toml
[dependencies]
maptile-core = { version = "0.7.1", features = ["pmtiles"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

参考 [README 中的最小示例](../README.md#在项目中使用)，将 `PmtilesConfig.path` 指向目标归档并替换存在的瓦片坐标：

- `PmtilesConfig.id` 是目录内的源标识，查询与替换共用该 ID。
- `serve_as: None` 沿用归档声明的格式；格式转码见 [格式与压缩编码](sources.md#格式与压缩编码)。
- 注册前调用 `source.tilejson()` 读取元数据；发布后通过 `catalog.catalog().snapshot().describe(id)` 获取描述符。库内 TileJSON 不包含对外瓦片 URL。

### 从经纬度计算瓦片坐标

从 0.7.1 起，若缩放级别来自请求，可用 `try_tile_index` 计算单点所在瓦片，或用 `try_bbox_to_xyz` 计算覆盖范围。两者只检查缩放级别，超过 `MAX_TILE_ZOOM`（30）时返回 `MaptileError::Config`。

```rust
use maptile_core::prelude::{MaptileResult, try_bbox_to_xyz, try_tile_index};

fn main() -> MaptileResult<()> {
    let z = 1;
    assert_eq!(try_tile_index(0.0, 0.0, z)?, (1, 1));
    assert_eq!(try_bbox_to_xyz(-1.0, -1.0, 1.0, 1.0, z)?, (0, 0, 1, 1));
    Ok(())
}
```

原有的 `tile_index` 和 `bbox_to_xyz` 保留 z=31 的计算结果。传入 z≥32 时，无论是否启用溢出检查，两个函数都会 panic。

## 5. 处理瓦片结果与 HTTP 适配

`stack.read` 返回 `TileOutcome`：

- `NoTile`：该坐标无瓦片。
- `Present(TileResponse)`：完整瓦片。
- `Partial { tile, failures }`：组合源部分降级，可能携带部分瓦片或为空。

`TileResponse` 字段：

| 字段 | 含义 | 用途 |
| --- | --- | --- |
| `data` | `Bytes` 原始载荷 | 返回客户端、落盘或传入解码器 |
| `info.format` | 瓦片格式 | 决定 `Content-Type` 或后续解析路径 |
| `info.encoding` | 压缩编码 | 设置 `Content-Encoding` 或传入 `transport::decode` |
| `last_modified` | 可选修改时间 | 辅助应用层缓存验证 |

按响应编码解压载荷：

```rust
use maptile_core::prelude::*;

fn decoded_bytes(tile: &TileResponse) -> MaptileResult<Bytes> {
    maptile_core::transport::decode(&tile.data, tile.info.encoding)
}
```

### 运行 HTTP 与 WMTS 示例

[`examples/archive_http.rs`](../examples/archive_http.rs) 演示内容协商、基于最终字节计算强 ETag、处理 `If-None-Match`（对 `Partial` 返回 `Cache-Control: no-store` 且不返回 304），以及发布 `/tilejson.json` 与 `/wmts.xml`：

```sh
cargo run --locked --features pmtiles --example archive_http -- http://127.0.0.1:3000
```

第一个参数为可信公开 origin，可选第二个参数指定其他 PMTiles 文件路径。示例固定监听 `127.0.0.1:3000`，WMTS 生成细节见 [生成 WMTS 元数据](rendering.md#生成-wmts-元数据)。

## 下一步

- 接入 MBTiles、PostGIS、CQL2 或 MVT 组合：[数据源与查询](sources.md)
- 从 GeoParquet / FlatGeobuf 动态切片：[GeoParquet 与 FlatGeobuf](geoparquet.md)
- 样式管理、mln-rs 出图与 COG/STAC：[地图与栅格渲染](rendering.md)
- 选择 Cargo features 与配置构建环境：[功能开关](features.md) · [开发与构建](development.md)
