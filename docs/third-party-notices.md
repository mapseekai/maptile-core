# 第三方声明

本项目自有代码采用 [MIT 许可证](../LICENSE)。第三方代码与依赖保留各自版权及许可条款，分发构建产物时须遵守对应许可证与随附声明要求。

## Martin

以下实现参考了 [Martin](https://github.com/maplibre/martin)：

| 本项目模块 | 上游参考 | 源码路径 |
| --- | --- | --- |
| PostgreSQL 表源查询模板 | `table_to_query` | [`src/sources/postgres/table/tile_sql.rs`](../src/sources/postgres/table/tile_sql.rs) · [上游源码](https://github.com/maplibre/martin/blob/main/martin/src/config/file/tiles/postgres/resolver/query_tables.rs) |
| 瓦片坐标、格式、编码与 Web Mercator 换算 | `martin-tile-utils` 0.7.8 | [`src/core/tile_types.rs`](../src/core/tile_types.rs) · [`src/core/tile_math.rs`](../src/core/tile_math.rs) |
| 缓存指标结构 | `martin-core` | [`src/metrics.rs`](../src/metrics.rs) |

Martin 采用 MIT / Apache-2.0 双许可，仓库保留其完整许可文本：[MIT](../third_party/martin/LICENSE-MIT) · [Apache-2.0](../third_party/martin/LICENSE-APACHE)。

## tileserver-rs

以下文件包含移植或改编自 [tileserver-rs](https://github.com/vinayakkulkarni/tileserver-rs) 的代码：

| 本项目文件 | 上游来源 |
| --- | --- |
| [`src/render/overlay.rs`](../src/render/overlay.rs)、[`draw.rs`](../src/render/overlay/draw.rs)、[`geojson.rs`](../src/render/overlay/geojson.rs) | `crates/tileserver-rs/src/render/overlay.rs` |
| [`src/transcode/mod.rs`](../src/transcode/mod.rs)、[`src/transcode/mvt_mlt.rs`](../src/transcode/mvt_mlt.rs) | `crates/tileserver-rs/src/transcode.rs` |

此外，[`src/sources/postgres/table/tile_sql.rs`](../src/sources/postgres/table/tile_sql.rs) 的瓦片查询模板、[`src/discovery.rs`](../src/discovery.rs) 的文件发现以及 [`src/headers.rs`](../src/headers.rs) 的缓存响应头均参考了 `tileserver-rs` 的对应实现。

完整 MIT 版权与许可文本保留于 [`third_party/tileserver-rs/LICENSE`](../third_party/tileserver-rs/LICENSE)，分发上述文件及其衍生物时须随附保留。

## mln-rs

`render` 使用 MapLibre 的 Rust 渲染引擎 [mln-rs](https://github.com/maplibre/mln-rs)。它采用 BSD-2-Clause 许可。分发二进制时须附上[版权声明、许可条件与免责声明](../third_party/mln-rs/LICENSE.md)。渲染池的离屏绘制流程也参考了 [Martin 的渲染器](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/crates/martin-core/src/resources/styles/renderer.rs)。

旧版使用的 Rust/C++ 绑定归 Yuri Astrakhan 与 MapLibre contributors 所有。历史许可保留于 [MIT](../third_party/maplibre-native-rs/LICENSE-MIT) 与 [Apache-2.0](../third_party/maplibre-native-rs/LICENSE-APACHE)。

## Cargo 依赖

直接与传递依赖版本记录于 [Cargo.toml](../Cargo.toml) 和 [Cargo.lock](../Cargo.lock)，各组件保留自身许可证。生成对外发布清单时，按实际启用的 feature 与链接产物核对完整许可文本。
