# 开发与构建

按目标应用实际启用的 features 准备原生环境并执行对应检查。依赖声明见 [Cargo.toml](../Cargo.toml)，自动化矩阵见 [CI 工作流](../.github/workflows/ci.yml)。

## 发布到 crates.io

更新 `Cargo.toml`、`Cargo.lock` 和变更记录后，先将提交推送到 `main`。确认该提交的 CI 通过后，再为它推送与包版本一致的 `vX.Y.Z` 标签。推送标签会触发[发布工作流](https://github.com/mapseekai/maptile-core/actions/workflows/publish.yml)。

工作流检查标签版本和提交是否已进入 `main`，运行默认测试并预演打包。只有上传步骤使用仓库的 Actions Secret `CARGO_REGISTRY_TOKEN`。若上传中断，先检查 [crates.io 版本列表](https://crates.io/crates/maptile-core/versions)，确认版本尚未发布后再重跑工作流。

## 工具链与原生依赖

仓库通过 [rust-toolchain.toml](../rust-toolchain.toml) 锁定 Rust 1.98.1（2024 edition），依赖版本由 [Cargo.lock](../Cargo.lock) 锁定。

```sh
rustup show active-toolchain
rustc --version
cargo --version
```

各 feature 组合的本机要求：

| Feature 组合 | 原生依赖 | 说明 |
| --- | --- | --- |
| 默认 | Rust、平台链接器、C 编译器 | 目录、读取栈、缓存、CQL2、样式与渲染请求类型 |
| `duckdb` / `geoparquet` / `local-vector` | DuckDB 2.0.1 共享库 | Cargo 可下载对应平台的官方构建，空间查询需要同版本 Spatial，远程对象读取还需 HTTPFS |
| `agtiff` / `stac` | PROJ ≥ 9.9.0 与匹配坐标数据目录 | `proj-sys` 探测系统 PROJ，不满足时通过 CMake 从随包源码编译 |
| `raster` | GDAL 3.4–3.12（含头文件）与 PROJ | macOS CI 用 GDAL 3.12，Ubuntu 24.04 用系统发行版 GDAL |
| `render`（macOS） | Xcode Command Line Tools 与支持 Metal 的设备 | 离屏 Metal 后端 |
| `render`（Linux） | 平台编译工具、Vulkan loader 与驱动 | 默认 Vulkan 后端 |
| `render-opengl`（Linux） | 平台编译工具与 EGL/OpenGL ES 驱动 | Linux 离屏 OpenGL 后端 |
| `render`（Windows） | Direct3D 12 设备与 DirectX Shader Compiler（DXC） | 离屏 D3D12 后端，运行时编译着色器 |

**GDAL 版本限制**：GDAL 3.13 变更了字节类型名与栅格 I/O 参数结构，当前 `gdal 0.19` 绑定无法编译。在 macOS 使用 GDAL 3.12 时，须确保 `GDAL_HOME` 与 `PKG_CONFIG_PATH` 指向同一安装，并通过 `pkg-config --modversion gdal` 确认版本。

## 常规检查

```sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
git diff --check
```

测试组织规则：

- 公共 API 集成测试放在 `tests/` 下对应文件。
- 访问模块私有实现的成组用例同样放在 `tests/` 下，与源码路径同名，并由源码模块通过 `#[cfg(test)] #[path = "..."]` 引入；运行此类用例需指定 `--lib` 与对应 feature，例如 `cargo test --locked --features postgres --lib sources::postgres::table`。
- Rustdoc 输出位于 `target/doc/maptile_core/index.html`，加 `--open` 可本地浏览。

## 按 Feature 验证

| 目标 | 命令 | 前置条件 |
| --- | --- | --- |
| 归档、对象存储、指标与 MLT | `cargo test --locked --features pmtiles,mbtiles,cloud,metrics,mlt` | 无外部服务依赖 |
| GeoParquet 与本地矢量 | `cargo test --locked --features duckdb --lib` | 已安装匹配版本的 Spatial / HTTPFS 扩展（见 [GeoParquet](geoparquet.md#准备-duckdb-扩展)） |
| 预编码 Parquet 归档 | `cargo test --locked --features parquet-archive --lib sources::parquet_archive` | 无 |
| GDAL 与 STAC 编译检查 | `cargo check --locked --all-targets --features raster,stac` | GDAL 3.4–3.12 与 PROJ |
| 样式出图与矢量查询 | `cargo test --locked --features render,duckdb --lib --test render_native` | Metal 或 Vulkan 设备、DuckDB 扩展 |

记录验证结果时，须明确列出启用的 feature 组合与外部环境；缺失外部服务或被 `#[ignore]` 跳过的用例不能计作通过。

## PostgreSQL 集成测试

准备专用 PostGIS 测试库，设置 `DATABASE_URL` 后运行：

```sh
DATABASE_URL="postgres://..." cargo test --locked --features postgres \
  --test postgres_pool --test postgres_table --test postgres_function
```

测试会在目标库中创建临时表与函数，切勿指向生产库。未设置 `DATABASE_URL` 时测试辅助代码会提前返回。连接辅助见 [`tests/common/postgres.rs`](../tests/common/postgres.rs)，PostGIS 连接竞争微基准见 [性能基准与压测](benchmarks.md#postgis-连接竞争微基准)。

## 原生渲染构建

`render` 使用 crates.io 上的 `mln-rs 0.0.28`。macOS 使用 Metal，Windows 使用 Direct3D 12，Linux 默认使用 Vulkan。Linux 也可以显式选择 EGL/OpenGL，在无显示器的环境中使用 Mesa 软件渲染。

渲染器的 SQLite 缓存与 `mbtiles://` 加载需要 `rusqlite 0.40`。与渲染器一起使用 MBTiles 工具时，库选择兼容的 `mbtiles 0.23.0`。`mbtiles 0.24` 需要 `rusqlite 0.42` 或更高版本。

分发 Windows 应用时，将匹配进程架构的 `dxcompiler.dll` 放在可执行文件旁。DXC 1.8.2502 起可自行签名，使用更早版本时还需放入配套的 `dxil.dll`。[微软 DXC 发行包](https://github.com/microsoft/DirectXShaderCompiler/releases)

```sh
cargo test --locked --features render --test render_native
# Linux EGL / Mesa
EGL_PLATFORM=surfaceless LIBGL_ALWAYS_SOFTWARE=1 \
  cargo test --locked --features render-opengl --test render_native
```

在下游应用中同时启用渲染和矢量文件切片：

```toml
[dependencies]
maptile-core = { path = "../maptile-core", features = ["render", "duckdb"] }
```

下游回调可从 `maptile_core::render` 导入 `Resource`、`Timestamp` 和 `ResourceCaching`。响应的新鲜度通过 `ResourceResponse.caching` 设置，其中包含 `expires` 和 `must_revalidate`。从 `mln-rs 0.0.26` 迁移时，将响应的 `data`、`no_content` 和 `error` 字段初始化分别改为 `ResourceResponse::ok(data)`、`ResourceResponse::no_content()` 和 `ResourceResponse::error(ResourceError::new(reason, message))`。请求中的旧缓存信息现在由 `Resource.prior` 提供。

旧版 `render::maplibre_file_source` 在全局注册同步或 Tokio 回调。新版在创建 `RendererPool` 或 `MapLibreRenderer` 时通过 `with_resource_provider` 传入实例级 provider。回调接收一个 `maptile_core::render::ResourceRequest`，通过 `request.respond(response)` 交付结果。迁移异步读取时，先用 `on_cancel` 注册取消通知，再在应用的 Tokio runtime 上调度旧回调的读取逻辑。取消时丢弃读取 future，完成时提交响应。如果旧读取器自行启动了独立任务，取消时还应调用该任务的 `abort()`。[可编译的 Tokio 适配示例](../src/render/pool.rs) · [本地文件与归档的权限边界](rendering.md#从样式生成地图图片)

## 文档与基准

修改公共 API、feature 或配置语义时同步更新对应文档、Rustdoc 与示例；提交前核对 Markdown 相对链接与代码片段。开发约定见 [AGENTS.md](../AGENTS.md)，性能基准复现方式见 [性能基准与压测](benchmarks.md)。
