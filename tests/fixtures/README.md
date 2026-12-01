# 瓦片测试样例

本目录存放用于回归测试的合成瓦片与栅格文件。

| 文件 | 用途 | 维护方式 |
| --- | --- | --- |
| `sample.pmtiles` | 在 `0/0/0` 存储 14 字节载荷 `test-tile-data`（声明为 MVT），用于验证 PMTiles 读取与缓存接入 | 由 `tests/sources/pmtiles/local.rs::ensure_fixture()` 生成 |
| `sample.mbtiles` | 静态 MBTiles 归档样例 | `tests/sources/mbtiles.rs::fixture()` 在单测中独立生成临时 PNG 归档 |
| `cog_uint8_rgba.tif` | 验证栅格源 Alpha 输入检查 | 保留原件 |
| `cog_uint8_rgb.tif` | 验证 RGB COG 读取 | 从 `cog_uint8_rgba.tif` 去除 Alpha 波段生成 |

重新生成 `cog_uint8_rgb.tif`（在本目录执行）：

```sh
gdal_translate -of COG -b 1 -b 2 -b 3 -mask none cog_uint8_rgba.tif cog_uint8_rgb.tif
```

`sample.pmtiles` 同时用于 [快速开始](../../docs/getting-started.md) 中的 CLI 与 HTTP 示例。
