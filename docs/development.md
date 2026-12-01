# 开发与构建

按目标应用实际启用的 features 准备原生环境并执行对应检查。依赖声明见 [Cargo.toml](../Cargo.toml)，自动化矩阵见 [CI 工作流](../.github/workflows/ci.yml)。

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
| `duckdb` / `geoparquet` / `local-vector` | C/C++ 工具链 | 编译 bundled DuckDB；需要匹配版本的 Spatial 扩展，直接读取不可变 HTTP/S3 对象时还需 HTTPFS |
| `agtiff` / `stac` | PROJ ≥ 9.6.2 与匹配坐标数据目录 | `proj-sys` 探测系统 PROJ，不满足时通过 CMake 从随包源码编译 |
| `raster` | GDAL 3.4–3.12（含头文件）与 PROJ | macOS CI 用 GDAL 3.12，Ubuntu 24.04 用系统发行版 GDAL |
| `render`（macOS） | C/C++、CMake、Ninja、Xcode Command Line Tools | Metal 后端 |
| `render`（Linux） | C/C++、CMake、Ninja、Vulkan 开发与运行库 | 默认 Vulkan 后端 |
| `render-opengl`（Linux） | C/C++、CMake、Ninja、OpenGL 开发与运行库 | OpenGL 后端；不支持 macOS |

**GDAL 版本限制**：GDAL 3.13 变更了字节类型名与栅格 I/O 参数结构，当前 `gdal 0.19` 绑定无法编译。在 macOS 使用 GDAL 3.12 时，须确保 `GDAL_HOME` 与 `PKG_CONFIG_PATH` 指向同一安装，并通过 `pkg-config --modversion gdal` 确认版本。

## 常规检查

```sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
bash scripts/ci/maptile-render-cargo_test.sh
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
| 渲染构建脚本单测 | `bash scripts/ci/maptile-render-cargo_test.sh` | Bash 与 Git |

记录验证结果时，须明确列出启用的 feature 组合与外部环境；缺失外部服务或被 `#[ignore]` 跳过的用例不能计作通过。

## PostgreSQL 集成测试

准备专用 PostGIS 测试库，设置 `DATABASE_URL` 后运行：

```sh
DATABASE_URL="postgres://..." cargo test --locked --features postgres \
  --test postgres_pool --test postgres_table --test postgres_function
```

测试会在目标库中创建临时表与函数，切勿指向生产库。未设置 `DATABASE_URL` 时测试辅助代码会提前返回。连接辅助见 [`tests/common/postgres.rs`](../tests/common/postgres.rs)，PostGIS 连接竞争微基准见 [性能基准与压测](benchmarks.md#postgis-连接竞争微基准)。

## 原生渲染构建

`render` 通过相对路径依赖仓库内的 [`third_party/maplibre-native-rs`](../third_party/maplibre-native-rs/README.md)（包版本 `0.10.0`）。通过 Git 或路径依赖使用本库时，Cargo 会使用包含 RTTI、`NDEBUG` 和头文件缓存修正的绑定。

### 源码构建（默认）

未设置 `MLN_PRECOMPILE`、`MLN_SYSTEM`、`DOCS_RS` 时，构建脚本会拉取 MapLibre Native 固定提交 `a33d3f00fb9dbf9117ce18edd799aa0ca5bcce5b` 及递归子模块，编译启用 RTTI 的核心库与 C++ 桥接。源码缓存落在 Cargo 的 `OUT_DIR/native-source`，不修改 `third_party/`。

```sh
CARGO_BUILD_JOBS=2 cargo test --locked --features render \
  --lib --test render_native -- --test-threads=1
```

下游项目直接引用 `maptile-core`：

```toml
[dependencies]
maptile-core = { path = "../maptile-core", default-features = false, features = ["render"] }
```

注册自定义文件源时使用本库重导出，不要另行依赖 crates.io 的 `maplibre_native`（会导致包身份不一致、全局文件源注册表分离）：

```rust
use maptile_core::render::maplibre_file_source::{FileSource, ResourceRequest, Response};
```

### CI 源码缓存脚本

需要跨目标目录复用 Native 源码缓存时，使用 [`scripts/ci/maptile-render-cargo.sh`](../scripts/ci/maptile-render-cargo.sh)。脚本维护默认位于 `.cache/maplibre-native-src/maplibre-native` 的检出并清理冲突环境变量：

```sh
CARGO_TARGET_DIR=/tmp/maptile-core-native-debug \
  bash scripts/ci/maptile-render-cargo.sh test --locked --features render \
  --test render_native -- --test-threads=1

CARGO_TARGET_DIR=/tmp/maptile-core-native-release \
  bash scripts/ci/maptile-render-cargo.sh test --release --locked --features render \
  --test render_native -- --test-threads=1
```

通过 `MAPTILE_MLN_CHECKOUT` 自定义缓存目录时，路径必须以 `/maplibre-native` 结尾（脚本会重置该目录及子模块）。直接设置 `MLN_LOCAL_REPOSITORY` 时须提供相同命名的完整检出。

### 预编译输入

已有与提交 `a33d3f00fb9dbf9117ce18edd799aa0ca5bcce5b`、目标架构和图形后端匹配的预编译产物时，可显式传入：

```sh
MLN_PRECOMPILE=1 \
MLN_CORE_LIBRARY_PATH=/path/to/libmaplibre-native-core-amalgam.a \
MLN_CORE_LIBRARY_HEADERS_PATH=/path/to/maplibre-native-headers.tar.gz \
CARGO_BUILD_JOBS=2 cargo build --locked --features render
```

约束条件：

- 核心库编译时须启用 `MLN_WITH_RTTI=ON` 且定义 `NDEBUG`（Release 或 RelWithDebInfo）；预编译模式下桥接在 Rust Debug 构建中同样定义 `NDEBUG`。
- 须使用包含原生依赖的 amalgam archive；本机仍需满足系统库链接要求。
- 通过 `MLN_CORE_LIBRARY_PATH` 和 `MLN_CORE_LIBRARY_HEADERS_PATH` 提供 ABI 匹配的预编译输入。两个变量都必须设置。
- 分发含原生渲染器的二进制时，须附带构建生成的 `mbgl-core.license`，详见 [第三方声明](third-party-notices.md)。

## 文档与基准

修改公共 API、feature 或配置语义时同步更新对应文档、Rustdoc 与示例；提交前核对 Markdown 相对链接与代码片段。开发约定见 [AGENTS.md](../AGENTS.md)，性能基准复现方式见 [性能基准与压测](benchmarks.md)。
