# mln-rs 渲染迁移与 DuckDB 2.0.1 升级调研

> **调研存档**。以下计划、候选性能指标和试验结果记录了 2026-12-01 的原型。最终方案见 [PR #13](https://github.com/mapseekai/maptile-core/pull/13)。渲染使用 `mln-rs 0.0.21` 与实例级资源回调，DuckDB 使用 `download-lib` 链接 2.0.1 官方共享库。升级时请按[渲染迁移说明](../development.md#原生渲染构建)和 [DuckDB 扩展准备步骤](../geoparquet.md#准备-duckdb-扩展)操作。

调研基线为 `maptile-core` 提交 `30dd8c8b90e9079e0b6571f4098424c04f75c999`。目标是用 crates.io 上的 `mln-rs 0.0.21` 接管 `render`，并单独验证 DuckDB 引擎 `2.0.1`（Rust crate `duckdb 1.20001.0`）。原型测试在临时副本中进行。

先完成 **R1 瓦片组合依赖、R2 SQLite/PROJ、R3 CQL2/MLT**，再做 **R4 渲染切换、R5 发布验证与旧构建清理**。R1、R2、R3 和 **D1 DuckDB** 可并行调查。R4 的 API 迁移、R3 如果更换 CQL2 包身份，以及 R5 的平台矩阵需要维护者评审。合并前分别完成真实出图与真实空间查询，最后在同一进程验证 `render,duckdb`。

## 依赖解析结果

| 门槛 | 复现和选择 |
| --- | --- |
| MVT 读取 | 只把 `maplibre_native` 换成 `mln-rs 0.0.21` 后，Cargo 报 `composite-mvt 0.3.0 → fast-mvt =0.7.2` 和 `mln-rs-engine → fast-mvt ^0.7.3` 冲突。临时把发布包里的两个约束改为 `=0.7.3` 后，解析走到下一处。需要兼容版本的 `composite-mvt` 正式发布。 |
| SQLite | 上述临时修改后，`mln-rs` 和单用 `mln-rs-runtime` 的方案均复现 `links = "sqlite3"` 冲突。两者的原生目标都会启用 SQLite。核心库测试用 `rusqlite 0.37 / libsqlite3-sys 0.35`，渲染端至少要 `rusqlite 0.39 / libsqlite3-sys 0.37`。现有 `async-geotiff → proj 0.31 → proj-sys 0.27` 也把 SQLite 约束在 `<0.36`。`proj 0.32 → proj-sys 0.28` 放宽了约束，但已发布的 `async-geotiff 0.13/0.14` 仍要求 `proj 0.31`。在临时副本让 COG 和核心库都使用 `proj 0.32`、测试使用 `rusqlite 0.39` 后，解析走到下一处。保留 MBTiles，并验证 `sqlx-sqlite` 使用同一份 SQLite。 |
| Earcut | `cql2 → geo 0.33.1` 默认启用 `earcut =0.4.5`，核心库的 `mlt-core 0.22.2` 也显式启用该 feature。渲染器依赖的 `mlt-core 0.24` 需要 `earcut ^0.4.10`。单独采用 Martin 发布的 `martin-vendored-cql2 0.6.2` 仍有冲突，单独钉住 `geo 0.33.0` 也被现有 MLT 约束拒绝。优先争取保留 `cql2` 包身份，同时移除两处旧 Earcut 约束。 |

临时原型同时使用修改过清单的 `composite-mvt 0.3.0`、`async-geotiff 0.13.0`，以及发布版 `proj 0.32.0`、`rusqlite 0.39.0`、`martin-vendored-cql2 0.6.2`、`mlt-core 0.24.0`。`cargo generate-lockfile` 成功，保留了 `mbtiles 0.19.3`，选到 `sqlx-sqlite 0.9.1` 和单一的 `libsqlite3-sys 0.37.0`。在另一个临时副本中换到 DuckDB 2.0.1，再生成一次锁文件也成功。两个原型均只验证依赖解析。

首选发布版 `mln-rs` 的公开入口，关闭默认 GPU features 并按目标选择后端。直接使用 `mln-rs-runtime` 仍需要解决 SQLite 约束。如果 PROJ 9.9 无法覆盖既有构建环境，再评估由上游给原生 Runtime 增加可关闭的 SQLite 支持，并重新验证资源缓存。 [mln-rs 0.0.21 清单](https://github.com/maplibre/mln-rs/blob/ceb8cd82f46dca9a4b487c3fc431a7c9519ff806/Cargo.toml) · [Runtime 清单](https://github.com/maplibre/mln-rs/blob/ceb8cd82f46dca9a4b487c3fc431a7c9519ff806/crates/mln_runtime/Cargo.toml) · [PROJ 0.32](https://docs.rs/crate/proj/0.32.0) · [Martin 对 Earcut 的处理](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/Cargo.toml#L157-L175)

## 从 Martin 借用的实现

Martin 提交 `beffd5de6ff2b4df39134b5abff1203c27e4d705` 锁定了相同的 `mln-rs 0.0.21` 和 DuckDB `2.0.1`。它以一个共享的 `Runtime` 管理地图和资源加载，每个渲染线程持有一个 `Device`。 [Martin 锁文件](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/Cargo.lock)

1. 在 worker 中创建 `Map`，设置逻辑尺寸、像素比与渲染模式，使用 `Driver::CoreWorker` 将 session 接到 offscreen target。
2. 等待同一个 map 的 style 完成或失败事件。按上游语义接受大于等于 style 命令提交代次的事件，丢弃先前请求的旧事件。提交相机变更，触发 still image，等待 frame 并读取 GPU 纹理。
3. 把 GPU 数据转为非预乘 RGBA，交由现有代码画覆盖物和编码。按 session、map、runtime 的生命周期释放资源，确保取消后迟到的事件无法命中下一次请求。

沿用现有 bounded queue、同步直出 API 和每个 worker 的复用方式。采用 Martin 的 GPU/session 生命周期与事件关联方法。图块继续使用 `RenderRequest::for_tile` 的坐标和逻辑尺寸，快照继续接受经纬度、缩放、倾斜及旋转，分别用 fixture 对照 `MapMode`。使用真实字形、精灵图和栅格/向量瓦片检查运行时资源行为。 [Runtime 与 Device](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/crates/martin-core/src/resources/styles/renderer.rs#L59-L157) · [style 事件代次](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/crates/martin-core/src/resources/styles/renderer.rs#L159-L221) · [offscreen 渲染、读回和释放](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/crates/martin-core/src/resources/styles/renderer.rs#L234-L420) · [池与队列](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/crates/martin-core/src/resources/styles/render_pool.rs#L137-L185)

### 必须保留的行为

| 现有边界 | 切换时的验收 |
| --- | --- |
| [渲染请求](../../src/render/types.rs)、[同步入口](../../src/render/native.rs)、[异步池](../../src/render/pool.rs)、[prelude](../../src/prelude.rs) | 保留 `RenderRequest`、`RenderedImage`、`MapLibreRenderer`、`RendererPool`、`PoolConfig`、`render_rgba`。验证 4096 物理像素上限、1–4 倍像素比、输出尺寸和朝向、PNG/JPEG/WebP、透明和半透明像素、静态相机、图块边界和覆盖物。 |
| 资源回调与隔离 | `render::maplibre_file_source` 暴露的是旧 crate 的全局注册 API。新引擎通过 `Runtime::set_resource_provider` 安装实例级回调，需审核最小的实例级替代入口和迁移示例。确认受管理资源支持取消、明确错误和防止意外网络回退，测试 HTTP 透传仅用于明确允许的资源。两个隔离请求用同一 URL 取不同内容时，需要隔离 Runtime 的资源缓存，清空 Map/session 即可复用的假设必须经用例验证。 |
| 队列与销毁 | 保留默认 100 ms 入队等待及 `CapacityExhausted`、请求截止时间、keepalive 和关闭语义。style 错误、资源超时、取消后应能继续出图。隔离状态需活到后台 Job 实际退出。复用 worker 的真实测试连续出图至少 100 次，覆盖现有第 32 次卡死的历史场景，再移除基于 31 次调用的轮换。 |
| Feature 与后端 | 默认 features 仍为空。macOS `render` 用 Metal，Linux `render` 用 Vulkan，显式 `render-opengl` 用 Linux EGL/OpenGL，并继续拒绝 macOS 的 `render-opengl`。先测真实 GPU/软件渲染对应的支持范围，Windows 渲染单独验证后再声明支持。 |

[mln-rs 资源请求、取消与网络回退](https://github.com/maplibre/mln-rs/blob/ceb8cd82f46dca9a4b487c3fc431a7c9519ff806/crates/mln_runtime/src/resources.rs#L11-L39) · [Runtime 的 provider 安装](https://github.com/maplibre/mln-rs/blob/ceb8cd82f46dca9a4b487c3fc431a7c9519ff806/crates/mln_runtime/src/runtime.rs#L850-L886) · [当前 GPU feature 约定](../features.md)

## 渲染实施顺序

以下性能阈值为计划中的候选门槛。各 PR 先在基线同一机器、后端、fixture、profile 和并发下测三轮，记录中位数与 p95 或峰值 RSS。按相同配置测候选，当相关指标超过基线 20% 时暂缓推进并定位。行为断言始终独立于性能指标。

### R1 更新 MVT 组合依赖

- [ ] 上游 `composite-mvt` 先适配 `fast-mvt 0.7.3` 或共同支持的版本，在本库只更新 [清单和锁文件](../../Cargo.toml)，具备发布包后再推进 R4。
- [ ] **单元** 执行 [组合用例](../../tests/control/composition.rs) 与 [WKB→MVT](../../tests/wkb_mvt.rs) 用例，覆盖同名层、空输入、失败成员和属性。
- [ ] **实测** 用两份本地瓦片经 `CatalogService` 读取合成瓦片，解码后比较基线的 layer、feature ID 和属性。
- [ ] **性能** 用相同两层 MVT 输入比较组合 p95 和峰值 RSS，按上述门槛验收。

### R2 统一 PROJ 与 SQLite

- [ ] 依赖 `async-geotiff` 的 PROJ 兼容包。升级 [Cargo.toml](../../Cargo.toml) 中的 `async-geotiff`、`proj` 与测试用 `rusqlite`，核实 [CI](../../.github/workflows/ci.yml) 的 PROJ 9.9 构建路径，以及 Linux、macOS、Windows 已支持的 COG 组合。优先保留现有 MBTiles 版本。
- [ ] **单元** 用 `cargo tree` 检查 `agtiff,mbtiles` 仅有一个 `libsqlite3-sys`，运行 MBTiles 和 [COG](../../tests/sources/raster/cog.rs) 既有用例。R4 加入 `render` 后再检查一次。
- [ ] **实测** 同一二进制打开本地 MBTiles 和至少一个需要重投影的 COG，核对读取的瓦片、点查位置和像元值与基线一致。
- [ ] **性能** 测同一批 MBTiles 读取、COG 重投影出片的 p95 和峰值 RSS。

### R3 统一 CQL2 与 MLT 的 Earcut 依赖

- [ ] 调整 [清单](../../Cargo.toml)、[过滤接口](../../src/filter.rs) 或 [转码实现](../../src/transcode)，按证据缩小范围。先验证新版 `mlt-core` 的双向行为，争取 CQL2 上游发行支持关闭 Geo 的 Earcut，或使用共同支持的新版 Geo。若采用 Martin 的 CQL2 发布包，[公开的 Cql2Expr](../../src/filter.rs) 将来自另一 crate，须先评审下游兼容性。
- [ ] **单元** 运行 CQL2 文本/JSON、错误、参数绑定与相等性用例，以及带 `mlt` 的属性、几何、坏帧和限额回归。
- [ ] **实测** 带过滤条件读取真实带属性与多边形的瓦片，再对 MVT→MLT→MVT 的 layer、几何、feature ID 和属性做比较。
- [ ] **性能** 测同一组查询解析/编译和双向转码的 p95 与峰值 RSS。

### R4 切换渲染实现与资源入口

- [ ] 依赖 R1、R2、R3。改 [渲染实现](../../src/render/native.rs)、[worker 池](../../src/render/pool.rs)、[公开导出](../../src/render/mod.rs)、[Cargo features](../../Cargo.toml) 及对应测试、文档和运行出图的 CI 命令。状态、尺寸和 GPU 生命周期留在渲染层，沿用现有 overlays、编码和请求验证。书面说明旧 file-source 注册如何迁到实例级 provider，由维护者评审。
- [ ] **单元** 测试 style 事件的 Map 归属、代次下限和迟到事件，以及错误映射、读回尺寸、alpha、取消、队列饱和和 worker 退出。保留 [池测试](../../tests/render/pool.rs) 和 [覆盖物测试](../../tests/render/overlay.rs)。
- [ ] **实测** 在 macOS Metal 与 Linux EGL 运行 [真实图像用例](../../tests/render/native.rs)，对照固定字体、sprite、栅格和向量瓦片的基线图，检查输出，验证托管 URL 错误与隔离。固定平台下相同请求重复输出一致，跨后端按已验证的代表像素和容差对照。
- [ ] **性能** 沿用 [现有 Criterion 基准](../../benches/render_native.rs) 的冷启动、同 style 热出图、混合尺寸与并发池场景，另记录峰值 RSS。当前冷启动依赖 31 次轮换，改为每个冷样本显式新建 renderer/worker，给旧版和新版使用同一采样方式。同步核实 `render-bench` 计数的含义。

### R5 验证打包并清理旧构建入口

- [ ] 依赖 R4，修改 [CI](../../.github/workflows/ci.yml)、[依赖隔离检查](../../scripts/ci/check-feature-dependencies.sh)、[开发/渲染](../development.md)、[feature](../features.md) 和 [第三方归属](../third-party-notices.md)。检查无调用方后清理旧 native 构建脚本和 Cargo 打包规则，保留 `third_party/` 中的许可证与归属声明，记录新引擎的许可证。
- [ ] **单元** 检查依赖树和动态链接。覆盖空 features、`render`、Linux `render-opengl`、`render,agtiff,mbtiles,mlt`、`duckdb`、`render,duckdb`，以及 macOS 对 OpenGL feature 的预期拒绝。
- [ ] **实测** 从 `cargo package` 的解包产物新建外部 consumer，使用注册表依赖，在干净的 macOS 和 Linux 环境出 PNG。验证当前支持的 Linux Vulkan 与 `render-opengl`，记录真实 GPU 与软件后端的差异。打包的演练无需发布。
- [ ] **性能** 比较干净 runner 的依赖构建时间、release 产物大小及 consumer 首帧 p95。平台覆盖和弃用说明评审通过后，另行决定发布。

## D1 单独升级 DuckDB

当前 `duckdb ~1.10506.1` 对应引擎 1.5.6。升级候选为 `duckdb ~1.20001.0`，对应引擎 2.0.1，仍用 `bundled,parquet`。Martin 的 Dev profile 将 `libduckdb-sys` 的 `debug` 设为 `false`。这会影响 bundled C/C++ 编译的 `DEBUG/NDEBUG` 选择，适合定位问题。Cargo 从 workspace 根读取 profile，因此下游需要用默认 profile 实测。 [DuckDB 2.0.1 发布说明](https://github.com/duckdb/duckdb/releases/tag/v2.0.1) · [DuckDB Rust 版本映射](https://docs.rs/crate/duckdb/1.20001.0) · [Martin 的 profile](https://github.com/maplibre/martin/blob/beffd5de6ff2b4df39134b5abff1203c27e4d705/Cargo.toml#L300-L313) · [Cargo Profiles](https://doc.rust-lang.org/cargo/reference/profiles.html)

macOS arm64 临时副本启用该 profile 后，之前触发 allocator abort 的 bbox/CQL2 查询通过。完整 `cargo test --locked --features duckdb --lib -- --test-threads=1` 的首次结果为 **217 通过、13 失败、1 忽略**。单独加载 HTTPFS 逐项试验确认 2.0.1 已不识别 `enable_http_logging`。在临时副本中将其替换为 `enable_logging=false`，同时给生成 FlatGeobuf 的 fixture 显式设置 `geometry_always_xy=true`，在允许 HTTP 回环的环境复测得到 **227 通过、3 失败、1 忽略**。

两项仍停在 FlatGeobuf 与 Parquet 的 `EXPLAIN` 断言。第三项是 HTTP Range 用例，它还直接读取旧日志设置。将该断言迁到 `enable_logging` 后单项重跑，已得到预期瓦片，每条记录的 Range 都小于对象。累计传输了 **3,298,768 字节**，超过对象的 **2,452,809 字节**，违反现有部分读取验收。保留此用例的传输量上限，再区分是重复 Range、预读策略变化，还是剪枝行为变化。 [HTTP Range 用例](../../tests/sources/duckdb/geometry.rs#L615)

- [ ] 依据上游证据处理 Debug abort，验证下游无需全局 profile 覆盖。安装与引擎精确匹配的已签名 Spatial / HTTPFS 扩展，通过 [扩展示例](../../examples/geoparquet_extensions.rs) 与 [文档](../geoparquet.md) 提供独立安装步骤。
- [ ] 用 [remote.rs](../../src/sources/duckdb/remote.rs) 处理 2.0.1 的日志配置，验证诊断中无 URL 凭据；用 HTTP Range、本地 S3 兼容 fixture 和取消用例验证超时、Range/ETag 及拒绝全量回退的原有行为。只在实际需要的 GDAL 会话或调用中设定坐标轴，确认 EPSG:4326 与投影坐标的实值。检查 [连接池](../../src/sources/duckdb/pool.rs)、[查询生成](../../src/sources/duckdb/geometry/tile_sql.rs) 与 [空间用例](../../tests/sources/duckdb/geometry.rs)。用结构化计划、扫描数据量和最终瓦片证明剪枝，避免仅调整文本匹配。
- [ ] **单元** 运行 DuckDB 成组用例，验证矢量导入、坐标、CQL2、统计剪枝、池关闭、取消和重试。
- [ ] **实测** 用默认 Debug / Release 的外部 consumer，分别测试本地 GeoParquet 和受控 HTTP/S3；在 [同进程回归用例](../../tests/sources/duckdb/geometry.rs#L120) 的出图前后读瓦片，并增加出图、查询、再出图的顺序。目标平台至少 macOS Metal、Linux EGL，记录任一未覆盖的平台或外部服务。
- [ ] **性能** 在固定 row-group fixture 比较查询 p95、读取字节数和峰值 RSS。p95/RSS 遵循统一门槛，读放大、额外重试或整对象下载须符合既有 Range/裁剪合约。

本次验证覆盖 Cargo 依赖错误和 macOS 上的 DuckDB 临时试验。新引擎的真实出图、跨平台矩阵、以发布包为依赖的外部 consumer 和性能对照留给上述验收。
