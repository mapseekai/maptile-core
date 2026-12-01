# maptile-core 开发约定

`maptile-core` 是 Rust library crate。功能矩阵与原生依赖见 [README.md](README.md)，GeoParquet 生命周期与安全边界见 [docs/geoparquet.md](docs/geoparquet.md)。

- 保持空的默认 features，不将业务身份、配置解析或 HTTP 路由引入核心库。
- Rust 源文件和模块使用 `snake_case`。已有源码对应同名测试文件；同一模块的用例集中在一个文件，不按场景拆分重复测试文件。
- 改动公共 API 时同步更新示例、测试与文档；不用全局配置掩盖构建问题。
- 提交前运行 `cargo fmt --all --check`、相关 `cargo test --locked`、`cargo clippy --locked --all-targets -- -D warnings` 及 `git diff --check`。
- GeoParquet 测试需要版本匹配的 Spatial/HTTPFS 扩展；缺失外部服务或默认 `#[ignore]` 的测试不得计作通过。macOS 不支持 `render-opengl`，禁止使用 `--all-features`。
- 保留 `LICENSE`、`third_party/` 与源文件中的第三方归属声明；未经明确授权不得变更许可证或发布至 crates.io。
