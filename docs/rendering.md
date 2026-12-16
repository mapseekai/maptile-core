# 地图与栅格渲染

`maptile-core` 提供两类图像渲染能力：通过 mln-rs 按 MapLibre 样式合成矢量/栅格地图图片，以及通过 Raster Style 渲染 COG、STAC 与 PostGIS OutDB 遥感影像瓦片。核心模块位于 [`src/render`](../src/render/mod.rs)、[`src/styles`](../src/styles/mod.rs) 与 [`src/raster/style`](../src/raster/style/mod.rs)。

## 能力与 Feature 对应

| 用途 | 公共接口 | Feature |
| --- | --- | --- |
| 样式读取与 URL 重写 | `LocalStyleStore`、`StyleStore`、`rewrite_urls`、`rewrite_style_for_native` | 默认 |
| 视口解析与渲染请求 | `RenderRequest`、`RenderCamera`、`StaticTarget` | 默认 |
| mln-rs 出图与覆盖物 | `RendererPool`、`MapLibreRenderer`、`OverlayItem` | `render` |
| 单幅 COG 切片与点查 | `AsyncCogSource` | `agtiff` |
| 固定成员栅格镶嵌 | `MosaicSource` | `agtiff` |
| STAC 检索与动态镶嵌 | `StacSource` | `stac` |
| PostGIS OutDB 影像读取 | `PostgresOutDbRasterSource` | `postgres,raster` |

原生渲染编译环境见 [原生渲染构建](development.md#原生渲染构建)。

## 从样式生成地图图片

以下示例加载仓库内的 [`testdata/render-style.json`](../testdata/render-style.json)，经 `RendererPool` 渲染 `0/0/0` 并输出 `render.png`（512×512 PNG）。可将代码保存为 `examples/render_map.rs`：

```rust
use maptile_core::render::{
    PoolConfig, RenderFormat, RenderRequest, RendererPool,
};
use maptile_core::styles::{LocalStyleStore, StyleStore};
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let store = LocalStyleStore::new([(
        "preview",
        PathBuf::from("testdata/render-style.json"),
    )])?;
    let style = store.get("preview").await?;
    let pool = RendererPool::new(PoolConfig {
        max_concurrent: 2,
        ..PoolConfig::default()
    })?;

    let request = RenderRequest::for_tile(
        style.value.to_string(),
        0,
        0,
        0,
        1,
        RenderFormat::Png,
    );
    let image = pool.render(request).await?;
    tokio::fs::write("render.png", &image.bytes).await?;
    println!("{} x {} {}", image.width, image.height, image.format.content_type());
    Ok(())
}
```

在 `Cargo.toml` 声明示例目标后运行：

```toml
[[example]]
name = "render_map"
required-features = ["render"]
```

```sh
cargo run --locked --features render --example render_map
```

服务可复用一个 `RendererPool`。使用默认加载器时，瓦片、字体和精灵图的 URL 需要能从渲染进程访问。应用自行提供这些资源时，使用 `RendererPool::with_resource_provider`，或同步入口 `MapLibreRenderer::with_resource_provider`。回调对托管请求调用 `respond`，可通过 `on_cancel` 取消后台读取。内置加载器会接手 `serves` 返回 `false` 或显式调用 `pass_through` 的请求。需要限制网络访问时，回调应接管所有网络请求，并给拒绝的 URL 返回错误。示例见[资源与像素测试](../tests/render/native.rs)。

**本地资源权限。** `mln-rs 0.0.26` 直接用内置加载器处理文件、资产、MBTiles 和 PMTiles 地址。旧全局文件源对这些资源的拦截能力无法迁入网络回调。样式及它引用的 TileJSON 应来自可信来源。需要渲染第三方提供的样式时，在受限的独立进程中限制文件访问和网络出口。`isolate_native_state` 隔离的是资源缓存与地图状态。

## 样式与资源地址

`LocalStyleStore::new` 接收样式 ID 到 JSON 文件路径的映射；`get(id).await` 读取并解析样式，`list().await` 返回按字母排序的 ID 列表。自定义存储后端可实现 `StyleStore` trait。

调用 `styles::snapshot(&store, base_url, query_string).await` 生成 `StyleInfo` 列表（`base_url` 非空时填充 `<base>/styles/<id>/style.json` 及查询后缀）。源码见 [`src/styles/catalog.rs`](../src/styles/catalog.rs)。

### 校验边界与错误类型

- **文件类型**：路径须指向普通文件（允许指向普通文件的符号链接）。构造与读取均会校验，读取校验针对已打开句柄，Unix 下使用非阻塞打开避免 FIFO 挂起。目录与 FIFO 返回带上下文的文件错误。
- **大小上限**：单个本地样式文件上限 **16 MiB（16,777,216 字节，含边界）**。读取最多拉取上限 + 1 字节即中止，防止检查后文件增长导致无界读取。超限文件需精简或改用自定义 `StyleStore`。

| 失败场景 | `MaptileError` 变体 |
| --- | --- |
| 请求未注册 ID | `StyleNotFound(id)` |
| 文件检查或读取失败 | `StyleFile { id, path, source }`，`source` 为 `Io(err)` |
| JSON 语法错误 | `StyleFile { id, path, source }`，`source` 为 `Json(err)` |
| 超过 16 MiB | `StyleFile { id, path, source }`，`source` 为 `PayloadTooLarge { limit: 16777216 }` |

`styles::snapshot` 同样传播 `StyleFile` 错误。对外返回错误时须隐藏内部文件路径。

### URL 重写与原生样式适配

`rewrite_urls(&style, base_url, query_string)` 将 `sources[*].url`、`sources[*].tiles[*]`、`glyphs` 与字符串形式 `sprite` 中以 `/` 开头的相对路径补全为绝对 URL：

- `query_string` 以 `?` 或 `&` 开头时，按各资源原有查询串合并并置于 `#fragment` 之前（如 `/data/a.json?v=1#meta` + `?key=abc` → `<base>/data/a.json?v=1&key=abc#meta`）。已有完整 URL 保持不变，瓦片与字体占位符原样保留。
- 传入空串或单独的 `?`/`&` 仅补齐域名；参数值须由调用方预先做 URL 编码（如 `#` 编码为 `%23`）。不以 `?`/`&` 开头的后缀（如 `.json`）直接追加在资源字符串末尾。

调用 `rewrite_style_for_native(&style.value, base_url, &snapshot)` 在单代 `CatalogSnapshot` 中将样式内已注册的 `/data/<id>` 或 `/data/<id>.json` 转为对应格式的瓦片 URL 模板，并用目录描述符补齐缺省的 `minzoom`、`maxzoom`、`bounds` 与 `attribution`。实现见 [`src/styles/store.rs`](../src/styles/store.rs)。

## 相机与覆盖物

瓦片渲染使用 `RenderRequest::for_tile`；静态图可直接设置 `RenderCamera`，或先将字符串解析为 `StaticTarget` 后调用 `render::static_map::build_request`（实现见 [`src/render/static_map.rs`](../src/render/static_map.rs)）：

| 输入格式 | 含义 | 解析类型 |
| --- | --- | --- |
| `116.4,39.9,12` | 经度、纬度、缩放级别 | `StaticTarget::Center` |
| `116.4,39.9,12@45,30` | 中心点、缩放、方位角、俯仰角 | `StaticTarget::Center` |
| `116.2,39.7,116.6,40.1` | 西、南、东、北边界（自动估算 0–22 级缩放） | `StaticTarget::BoundingBox` |
| `auto` | 根据覆盖物边界适配视口 | 需应用先算边界再构造 `BoundingBox` |

使用 `auto` 适配覆盖物时的调用顺序：

1. `expand_overlays` 将覆盖物展开为路径与标记列表。
2. `calculate_bounds(&paths, &markers)` 计算地理边界，应用按需添加留白或提供默认视口。
3. 以 `StaticTarget::BoundingBox` 构造 `RenderRequest`，再填入 `request.overlay_items`。

`render` feature 支持路径、标记与 GeoJSON 覆盖物（先渲染底图再叠加绘制，实现见 [`src/render/overlay.rs`](../src/render/overlay.rs)）。解析规则：缺失闭括号的路径/标记返回 `None`，无效颜色回退默认色，`decode_polyline` 遇非法字符、截断或溢出时返回此前完整解码的前缀点列。

## 输出限制、并发与栅格编码

`RenderFormat` 支持 `Png`、`Jpeg` 与 `Webp`。`RenderedImage` 返回编码字节、实际宽高与 `content_type()`。

| 约束项 | 规则 | 源码 |
| --- | --- | --- |
| `for_tile` 逻辑尺寸 | `RenderRequest::TILE_SIZE`（`512`） | [`render/types.rs`](../src/render/types.rs) |
| 静态图 `width` / `height` | 必须大于 0 | [`render/types.rs`](../src/render/types.rs) |
| `scale` | 整数 `1..=4` | [`render/types.rs`](../src/render/types.rs) |
| 单边输出像素上限 | `width * scale <= 4096` 且 `height * scale <= 4096` | [`render/types.rs`](../src/render/types.rs) |
| 相机数值 | 所有字段必须为有限浮点数 | `RenderRequest::validate` |

`RendererPool` 并发配置（[`src/render/pool.rs`](../src/render/pool.rs)）：

| `PoolConfig` 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `max_concurrent` | `4` | 持久渲染线程数；传 `0` 返回 `MaptileError::Config` |
| `default_size` | `(512, 512)` | 渲染器初始画布尺寸 |
| `queue_depth_per_worker` | `4` | 单线程队列配额（总队列容量 = `max_concurrent * queue_depth_per_worker`） |

`pool.render(req)` 默认最多等 100 ms 入队，`try_render_with_timeout(req, dur)` 可调整这个时长。入队超时返回 `CapacityExhausted`，队列关闭或工作线程异常断开返回 `Render`。原生渲染的 60 秒期限和 `render_until` 设置的调用方期限到期均返回可重试的 `MaptileError::Deadline`。同步入口会等待原生清理完成，这段等待可能超过渲染期限。

同一工作线程在倍率变化时重建地图，以便重新选择 `{ratio}` 瓦片，同时复用原有 GPU 设备。需要按请求隔离原生上下文时，由可信应用设置 `request.isolate_native_state = true`。同步调用方在同一个线程创建和使用 `MapLibreRenderer`，并可调用 `close(self)` 释放当前地图和渲染目标。渲染池会在失败重置和工作线程退出时执行相同的清理。

### 独立栅格图像编码

启用 `raster` 后，[`raster::encode`](../src/raster/encode.rs) 提供同步与异步编码接口：

- 异步入口 `to_png_async`、`to_jpeg_async`、`to_webp_async` 共享 `transport::configure_blocking_concurrency` 额度；已在阻塞池内执行的任务应直接调用同步入口。
- 透明度规则：1/3/4 波段 PNG 与 WebP 均将无效 mask 像元编码为透明（全有效单波段/三波段 PNG 保持灰度/RGB，四波段叠加自身 alpha 与 mask）；JPEG 输出 RGB 并忽略 mask 与 alpha。
- 维度校验：所有同步与异步编码入口均要求 `mask.shape() == [height, width]`（含全有效 mask 与 JPEG），不匹配返回 `MaptileError::Render`。直接调用 `rgba_from_raster` 时由调用方保证该前置条件，违反时在 Debug 与 Release 下均会 panic。

## COG 栅格切片

启用 `agtiff` 后，使用 `AsyncCogSource::open(AsyncCogSourceConfig)` 打开单幅 COG；`CogObjectSource` 支持本地绝对路径、HTTP(S) URL 或注入的 `Arc<dyn ObjectStore>` + 对象键。

每次切片请求先用 `RasterStyle::from_json` / `from_value` 解析样式，再经 `EffectiveStyle::from_raster_style` 构造传入 `TileQuery.style`。用 `style.tile_size()` 读取瓦片边长（像素），用 `style.format()` 读取文档声明的输出格式。更改边长或格式时，更新文档的 `raster:tile` 并重新构造样式。

适配器经 `async-geotiff` 渲染并输出 PNG 或无损 WebP（选择 WebP 时须在 `raster:tile` 中声明 `"lossless": true`）。实现见 [`src/raster/agtiff_style.rs`](../src/raster/agtiff_style.rs) 与 [`src/sources/raster/cog.rs`](../src/sources/raster/cog.rs)。

接入要点：

- 为 `content_id` 提供非空版本标识（如版本化 URI 或内容指纹）；影像更新时使用新 `content_id` 重新打开并发布，隔离块缓存与瓦片缓存。
- 调用 `new_shared_block_cache()` 创建共享 `Arc<BlockCache>` 并注入各源的 `block_cache`（传 `None` 时各源独立分配默认缓存）。
- 运行时需提供与 `proj` 匹配的 PROJ 坐标数据目录。

## STAC、固定镶嵌与 OutDB

三类源均接受 `TileQuery.style` 传入的 Raster Style：

| 数据源 | Feature | 组织方式与关键配置 |
| --- | --- | --- |
| `StacSource` | `stac`（含 `agtiff`） | 按瓦片范围检索 STAC Item 并镶嵌 COG；`open` 每次实时搜索，`open_with_search_cache` 在容量与 TTL 内复用搜索结果；渲染结果绕过共享瓦片缓存；可用 `list_assets_for_tile` 调试候选资产 |
| `MosaicSource` | `agtiff` | 基于固定有序的 `MosaicMember` 列表镶嵌；支持 `First` / `Highest` / `Lowest` / `Mean` / `Median`（经 `TileQuery.pixel_selection` 指定）；`First` 在像元被有效值填满后短路，NoData 由后续成员填补，全无效像元透明 |
| `PostgresOutDbRasterSource` | `postgres,raster` | 从 PostgreSQL 查询外部栅格路径并由 GDAL 读取渲染；可通过 `with_dataset_cache` 配置 GDAL 数据集缓存容量与 TTL |

关键约束：

- **OutDB 缓存策略**：OutDB 每次请求实时查询资产，始终绕过共享瓦片缓存。配置中省略 `cache_zoom` 或设为 `CacheZoomRange::disabled()`（JSON：`{"minzoom":255,"maxzoom":0}`）；传入启用缓存的 `cache_zoom` 在打开时返回 `MaptileError::Config`。
- **固定镶嵌范围与统计上限**。每瓦片先按成员 WGS84 范围筛选候选。全局统计拉伸使用完整成员集，受 `async-geotiff` 默认 64 个资产的上限约束。详见 [固定栅格镶嵌与成员范围](sources.md#固定栅格镶嵌与成员范围)。

实现见 [`stac.rs`](../src/sources/raster/stac.rs)、[`mosaic.rs`](../src/sources/raster/mosaic.rs) 与 [`outdb.rs`](../src/sources/postgres/outdb.rs)。

## 生成 WMTS 元数据

WMTS 1.0.0 GetCapabilities XML 由应用层生成，完整参考实现与回归测试见 [`examples/archive_http.rs`](../examples/archive_http.rs)、[`examples/archive_http/wmts.rs`](../examples/archive_http/wmts.rs) 与 [`examples/archive_http/wmts_golden.xml`](../examples/archive_http/wmts_golden.xml)。

示例行为：

- 使用配置的可信公开 origin 生成服务与瓦片链接，从目录描述符读取图层 ID、MIME 类型、缩放范围与 WGS84 边界。
- 生成 EPSG:3857 的 `GoogleMapsCompatible` 矩阵集（默认 0–22 级，按归档 `maxzoom` 最高扩展至 30 级）。
- MVT / MLT 使用 `RenderRequest::TILE_SIZE`（512）；PNG / JPEG / WebP 使用打开归档时探测的 `tile_size`，缺少有效尺寸的栅格源返回 HTTP 422。
