# 性能基准与压测

本仓库提供针对瓦片读取缓存、导出隔离、多源 MVT 组合、WKB 编码、原生渲染与 PostGIS 连接竞争的可复现基准。所有基准数值仅代表对应工作负载与主机环境下的参考基线，生产容量评估需使用真实数据和目标并发重测。

## HTTP PMTiles 冷暖缓存

基准程序 [`examples/catalog_stack_benchmark.rs`](../examples/catalog_stack_benchmark.rs) 生成包含 64 张 256×256 RGBA PNG 瓦片（z=3、约 4.75 MB）的 PMTiles 归档，通过本机回环 HTTP/1.1 端点按 Range 提供服务，再经 16 MiB `TileCache` 与 `TileStack` 串行读取全部 64 个坐标。计时区间外逐张解码 PNG 并校验尺寸、编码与像素。

复现命令（macOS 使用 `/usr/bin/time -l` 查看峰值 RSS 字节数；Linux 改用 `/usr/bin/time -v`）：

```sh
cargo build --release --locked --features pmtiles --example catalog_stack_benchmark
for trial in 1 2 3 4 5; do
  /usr/bin/time -l ./target/release/examples/catalog_stack_benchmark cold
  /usr/bin/time -l ./target/release/examples/catalog_stack_benchmark warm
done
```

参考基线（macOS 15.6.1 arm64，10 核 / 16 GiB RAM，5 轮交替中位数）：

| 模式 | 单轮 p95 中位数 | HTTP Range 请求数 | Range 响应体字节 | 峰值 RSS 中位数 |
| --- | ---: | ---: | ---: | ---: |
| Cold（冷缓存） | 264.25 µs | 64 | 4,736,936 | 26.82 MB |
| Warm（已预热） | 8.58 µs | 0 | 0 | 27.33 MB |

该测试仅覆盖本机内存回环串行读取，不包含远端网络延迟、TLS 握手与高并发内存竞争。

## 导出期间的在线缓存隔离

压测程序 [`examples/export_cache_pressure.rs`](../examples/export_cache_pressure.rs) 验证大规模跨页导出（`begin_export` / `read_export_page`）不会驱逐在线热缓存：配置 1 MiB 缓存并预热 112 张约 8 KiB 的瓦片，期间以 1 ms 间隔发起 1,536 次在线请求（1,152 次命中 16 张热点瓦片，384 次覆盖其余 96 张），同时运行 8 个并发导出会话读取 8,192 张独立冷瓦片（模拟 2 ms 后端延迟）。

复现命令：

```sh
cargo run --release --locked --example export_cache_pressure -- control
cargo run --release --locked --example export_cache_pressure -- export
```

一致导出仅复用在线缓存命中、不向在线缓存写入纯导出 miss。在 5 轮 release 压测中，导出期间 384 次次热在线请求的后端回源次数中位数为 0（p95 约 0.026 ms），导出结束后的首批 112 次在线读取回源次数中位数为 0，单导出 worker（1,024 张瓦片）耗时约 3.42 s。独立无节流热命中探针（每进程 90,000 次读取 16 个预热键，10 进程中位数）p95 为 625 ns。

## 多成员 MVT 组合解码

压测程序 [`examples/composite_decode_pressure.rs`](../examples/composite_decode_pressure.rs) 在禁用瓦片缓存的 `TileStack` 上测量多成员组合耗时与内存开销。每个成员提供独立 MVT 图层（2,400 条带属性线要素），每组用例预热后测量 96 个坐标，计时区间外校验输出字节与成员读取次数。

复现命令：

```sh
cargo run --release --locked --example composite_decode_pressure -- 96 2400 both
```

参考基线（10 核 arm64 Mac，Rust 1.98.1，6 进程 p95 中位数）：

| 编码 | 成员数 | 并发请求 | p95 中位数 (ms) |
| --- | ---: | ---: | ---: |
| Gzip | 1 | 1 / 8 | 1.03 / 2.21 |
| Gzip | 4 | 1 / 8 | 2.43 / 11.68 |
| Gzip | 8 | 1 / 8 | 2.30 / 14.44 |
| Raw | 1 | 1 / 8 | 0.52 / 2.27 |
| Raw | 4 | 1 / 8 | 0.66 / 6.39 |
| Raw | 8 | 1 / 8 | 1.20 / 13.92 |

调优要点：

- 单个组合请求在解压与释放压缩缓冲后即释放编解码锁，多个成员可并行校验图层；并行校验会使 MVT 解析器的临时堆分配叠加（8 成员热读时单次请求活跃堆峰值约 3.14 MiB gzip / 4.73 MiB raw，高于 `CompositeLimits::max_work_bytes` 统计的瓦片载荷预留）。
- 内存受限场景可将 `CompositeLimits::max_concurrency` 设为 `1`，串行执行成员读取与图层校验。

## Criterion 微基准

| 基准目标 | 覆盖内容 | 运行命令 |
| --- | --- | --- |
| [`benches/wkb_mvt_compare.rs`](../benches/wkb_mvt_compare.rs) | 1,000 点要素、1,000×50 顶点多边形的 WKB→MVT 编码 | `cargo bench --locked --bench wkb_mvt_compare` |
| [`benches/render_native.rs`](../benches/render_native.rs) | 原生渲染器冷轮换、同样式热渲染、混合尺寸及 2 worker / 4 job 并发池 | `cargo bench --locked --features render-bench --bench render_native` |

`render_native` 需要完整原生渲染环境，CI 或独立目录构建方式见 [开发与构建](development.md#原生渲染构建)。

## PostGIS 连接竞争微基准

[`tests/sources/postgres/table.rs`](../tests/sources/postgres/table.rs) 中的 `registration_under_tile_load` 使用 16 条连接、12 次并发打开同一空间表，以及 8 路共 1,600 次瓦片读取，观察源注册与冷启动时的连接竞争：

```sh
DATABASE_URL="postgres://..." cargo test --locked --features postgres --test postgres_table \
  registration_under_tile_load -- --ignored --nocapture
```

## PMTiles 负缓存评估结论

**结论：暂不为 PMTiles 默认引入 `NoTile` 负缓存，优先将内存预算分配给叶目录缓存（`PmtDirectoryCache`），并在前端样式中为瓦片源配置准确的 `sources.<id>.bounds`。**

使用公开底图访问序列（174 秒内合并同秒同键后 9,761 次读取，9,275 次 `NoTile`，含 1,368 次同坐标复访）回放稀疏 PMTiles 矢量归档（z0–21，21,400 个非空瓦片）的 5 轮中位数结果：

| 叶目录配置 | 负缓存 | 驱动读取 | HTTP Range | Range 响应体字节 |
| --- | --- | ---: | ---: | ---: |
| 默认 16 MiB | 关闭 | 9,527 | 258 | 194,196 |
| 默认 16 MiB | 30 s / 120 s | 8,663 / 8,312 | 258 / 258 | 194,196 / 194,196 |
| 128 KiB | 关闭 | 9,527 | 802 | 5,937,750 |
| 128 KiB | 30 s / 120 s（1 MiB 预算） | 8,663 / 8,312 | 758 / 731 | 5,486,806 / 5,214,182 |
| 128 KiB + 1 MiB | 关闭 | 9,527 | 258 | 194,196 |

- **默认叶目录已拦截网络开销**：16 MiB 叶目录下，9,275 次 `NoTile` 仅触发 6 次 HTTP Range；负缓存跳过的驱动调用已在内存目录判定，HTTP 请求数与流量无变化。
- **受限内存下叶目录收益更高**：叶目录收紧至 128 KiB 时，从正缓存划出的同一份 1 MiB 预算加给叶目录可减少 544 次 Range（约 5.48 MiB），而加给 120 s 负缓存仅减少 71 次 Range（约 707 KiB）。
- **客户端边界裁剪更直接**：MapLibre GL JS 对照测试中，配置瓦片源的 `bounds` 可消除越界空请求（24/24 有数据）；省略 `bounds` 时多出 12 次 `NoTile`（共 36 次请求）。
