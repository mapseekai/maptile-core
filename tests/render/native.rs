#![cfg(feature = "render")]

//! Host-native integration coverage for the MapLibre renderer and worker pool.

use std::collections::HashSet;
use std::io::Cursor;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::future::join_all;
use image::{DynamicImage, GenericImageView, ImageFormat};
use maptile_core::error::MaptileError;
use maptile_core::render::{
    GeoPoint, MapLibreRenderer, MarkerOverlay, OverlayItem, PoolConfig, RenderFormat,
    RenderRequest, RenderRequestError, RendererPool, ResourceError, ResourceErrorReason,
    ResourceKind, ResourceProvider, ResourceRequest, ResourceResponse, StaticTarget,
};
use maptile_core::wkb_mvt::{WkbFeature, encode_features_to_mvt};

const STYLE: &str = include_str!("../../testdata/render-style.json");
const MAX_CONCURRENT: usize = 2;
const DIRECT_RENDER_CHILD: &str = "MAPTILE_DIRECT_RENDER_LIFETIME_CHILD";
const MANAGED_FIXTURE_HOST: &str = "https://managed-fixtures.mapseek.test";
const MANAGED_RENDER_STYLE: &str = r##"{
  "version": 8,
  "sources": {
    "managed_raster": {
      "type": "raster",
      "tiles": ["https://managed-fixtures.mapseek.test/raster/{z}/{x}/{y}.png"],
      "tileSize": 256,
      "minzoom": 0,
      "maxzoom": 0
    },
    "managed_vector": {
      "type": "vector",
      "tiles": ["https://managed-fixtures.mapseek.test/vector/{z}/{x}/{y}.pbf"],
      "minzoom": 0,
      "maxzoom": 0
    }
  },
  "layers": [
    {"id": "background", "type": "background", "paint": {"background-color": "#102030"}},
    {"id": "raster", "type": "raster", "source": "managed_raster", "paint": {"raster-opacity": 1.0}},
    {
      "id": "managed-point",
      "type": "circle",
      "source": "managed_vector",
      "source-layer": "managed_points",
      "paint": {"circle-radius": 24, "circle-color": "#0055ff", "circle-opacity": 1.0}
    }
  ]
}"##;

fn fixture_provider() -> impl ResourceProvider {
    let vector = Arc::new(managed_vector_tile().to_vec());
    let raster = Arc::new(managed_raster_tile());

    move |request: ResourceRequest| {
        assert_eq!(request.resource().kind, ResourceKind::Tile);
        let url = &request.resource().url;
        assert!(url.starts_with(MANAGED_FIXTURE_HOST));
        let tile = if url.contains("/vector/") {
            Arc::clone(&vector)
        } else {
            assert!(url.contains("/raster/"));
            Arc::clone(&raster)
        };
        request
            .respond(ResourceResponse {
                data: Some(tile),
                ..ResourceResponse::default()
            })
            .unwrap();
    }
}

fn pool(max_concurrent: usize) -> RendererPool {
    RendererPool::new(PoolConfig {
        max_concurrent,
        default_size: (64, 48),
        queue_depth_per_worker: 4,
    })
    .expect("native renderer pool should initialize")
}

fn request(
    style_json: impl Into<String>,
    width: u32,
    height: u32,
    scale: u8,
    format: RenderFormat,
) -> RenderRequest {
    let mut request = RenderRequest::for_tile(style_json, 0, 0, 0, scale, format);
    request.width = width;
    request.height = height;
    request
}

fn decode(bytes: &[u8]) -> DynamicImage {
    image::load_from_memory(bytes).expect("renderer output should decode")
}

fn managed_vector_tile() -> Bytes {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "kind".to_string(),
        serde_json::Value::String("managed".into()),
    );
    let mut wkb = Vec::with_capacity(21);
    wkb.push(1);
    wkb.extend_from_slice(&1u32.to_le_bytes());
    wkb.extend_from_slice(&0.0f64.to_le_bytes());
    wkb.extend_from_slice(&0.0f64.to_le_bytes());
    encode_features_to_mvt(
        "managed_points",
        [WkbFeature {
            id: Some(1),
            wkb: Bytes::from(wkb),
            properties,
        }],
        (-180.0, -85.051_128_78, 180.0, 85.051_128_78),
        4096,
    )
    .expect("managed vector fixture should encode")
}

fn managed_raster_tile() -> Vec<u8> {
    let mut rgba = image::RgbaImage::new(256, 256);
    for (x, y, pixel) in rgba.enumerate_pixels_mut() {
        *pixel = if x < 128 && y < 128 {
            image::Rgba([250, 204, 21, 255])
        } else if x >= 128 && y < 128 {
            image::Rgba([34, 197, 94, 255])
        } else if x < 128 {
            image::Rgba([239, 68, 68, 255])
        } else {
            image::Rgba([14, 165, 233, 255])
        };
    }
    fixture_png(rgba)
}

fn fixture_png(rgba: image::RgbaImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut out, ImageFormat::Png)
        .expect("managed raster fixture should encode as PNG");
    out.into_inner()
}

fn assert_visible_png(bytes: &[u8], dimensions: (u32, u32)) -> image::RgbaImage {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(image::guess_format(bytes).unwrap(), ImageFormat::Png);
    let decoded = decode(bytes).to_rgba8();
    assert_eq!(decoded.dimensions(), dimensions);
    let colors: HashSet<_> = decoded.pixels().map(|pixel| pixel.0).collect();
    assert!(
        colors.len() >= 2,
        "rendered PNG should contain visible non-uniform RGBA pixels"
    );
    decoded
}

#[test]
fn direct_renderer_rejects_zero_dimensions_and_remains_usable() {
    let mut renderer = MapLibreRenderer::new(64, 48, 1.0).unwrap();
    let zero_dimension = RenderRequestError::ZeroDimension.to_string();

    let zero_width = request(STYLE, 0, 48, 1, RenderFormat::Png);
    assert!(matches!(
        renderer.render_rgba(&zero_width),
        Err(MaptileError::Render(message)) if message == zero_dimension
    ));
    let zero_height = request(STYLE, 64, 0, 1, RenderFormat::Png);
    assert!(matches!(
        renderer.render(&zero_height),
        Err(MaptileError::Render(message)) if message == zero_dimension
    ));

    let valid = request(STYLE, 48, 32, 1, RenderFormat::Png);
    let rendered = renderer.render(&valid).unwrap();
    assert_eq!(decode(&rendered.bytes).dimensions(), (48, 32));
    renderer.close().unwrap();
}

#[test]
fn direct_renderer_completes_100_native_renders() {
    if std::env::var_os(DIRECT_RENDER_CHILD).is_some() {
        let request = request(STYLE, 64, 48, 1, RenderFormat::Png);
        let mut renderer = MapLibreRenderer::new(64, 48, 1.0).unwrap();
        for invocation in 1..=100 {
            let (rgba, width, height) = renderer.render_rgba(&request).unwrap();
            assert_eq!((width, height), (64, 48), "invocation {invocation}");
            assert_eq!(rgba.len(), 64 * 48 * 4, "invocation {invocation}");
        }
        return;
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "direct_renderer_completes_100_native_renders",
            "--nocapture",
        ])
        .env(DIRECT_RENDER_CHILD, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("direct-render regression child should start");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(
                status.success(),
                "direct-render regression child failed: {status}"
            );
            break;
        }
        if Instant::now() >= deadline {
            child
                .kill()
                .expect("hung direct-render child should be killable");
            let _ = child.wait();
            panic!("direct renderer did not complete 100 calls within 30 seconds");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn renders_non_uniform_pixels_at_requested_dimensions_and_repeats_png_exactly() {
    let pool = pool(1);
    let request = request(STYLE, 64, 48, 1, RenderFormat::Png);

    let first = pool.render(request.clone()).await.unwrap();
    assert_eq!((first.width, first.height), (64, 48));
    let _decoded = assert_visible_png(&first.bytes, (64, 48));

    let second = pool.render(request).await.unwrap();
    assert_eq!(first.bytes, second.bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renders_managed_vector_and_raster_fixture_pixels_as_png_tile() {
    let pool = RendererPool::with_resource_provider(
        PoolConfig {
            max_concurrent: 1,
            ..PoolConfig::default()
        },
        fixture_provider(),
    )
    .unwrap();
    let world = RenderRequest::for_tile(MANAGED_RENDER_STYLE, 0, 0, 0, 1, RenderFormat::Png);
    let rendered = pool.render(world).await.unwrap();

    assert_eq!(rendered.format, RenderFormat::Png);
    assert_eq!((rendered.width, rendered.height), (512, 512));
    let rgba = assert_visible_png(&rendered.bytes, (512, 512));
    for ((x, y), expected) in [
        ((256, 256), [0, 85, 255, 255]),
        ((64, 64), [250, 204, 21, 255]),
        ((448, 64), [34, 197, 94, 255]),
        ((64, 448), [239, 68, 68, 255]),
        ((448, 448), [14, 165, 233, 255]),
    ] {
        assert_pixel_near(rgba.get_pixel(x, y).0, expected);
    }

    let north_east = RenderRequest::for_tile(MANAGED_RENDER_STYLE, 1, 1, 0, 2, RenderFormat::Png);
    let tile = pool.render(north_east).await.unwrap();
    let rgba = decode(&tile.bytes).to_rgba8();
    assert_eq!(rgba.dimensions(), (1024, 1024));
    for (x, y) in [(16, 16), (1007, 16), (64, 959)] {
        assert_pixel_near(rgba.get_pixel(x, y).0, [34, 197, 94, 255]);
    }
    // The point at (0°, 0°) overlaps the southwest corner of this tile.
    assert_pixel_near(rgba.get_pixel(16, 1007).0, [0, 85, 255, 255]);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_worker_completes_100_native_renders() {
    let pool = pool(1);
    let request = request(STYLE, 64, 48, 1, RenderFormat::Png);

    for invocation in 1..=100 {
        let rendered = pool
            .render_until(
                request.clone(),
                Duration::from_millis(100),
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap_or_else(|error| panic!("render invocation {invocation} failed: {error}"));
        assert_eq!((rendered.width, rendered.height), (64, 48));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_pool_reuses_dynamic_sizes_scales_and_styles() {
    let pool = pool(1);
    let alternate_style = STYLE.replace("#102030", "#304050");
    let first_style = pool
        .render(request(STYLE, 48, 40, 1, RenderFormat::Png))
        .await
        .unwrap();
    let second_style = pool
        .render(request(&alternate_style, 48, 40, 1, RenderFormat::Png))
        .await
        .unwrap();
    assert_ne!(first_style.bytes, second_style.bytes);

    for (index, scale) in (1..=4).enumerate() {
        let (width, height) = if index % 2 == 0 { (32, 32) } else { (96, 48) };
        let style = if index % 2 == 0 {
            STYLE.to_owned()
        } else {
            alternate_style.clone()
        };
        let rendered = pool
            .render(request(style, width, height, scale, RenderFormat::Png))
            .await
            .unwrap();

        let physical_size = (width * u32::from(scale), height * u32::from(scale));
        assert_eq!((rendered.width, rendered.height), physical_size);
        assert_eq!(decode(&rendered.bytes).dimensions(), physical_size);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_jobs_keep_styles_and_failures_with_their_requests() {
    let pool = pool(MAX_CONCURRENT);
    let alternate_style = STYLE.replace("#102030", "#304050");
    let styles = [STYLE, "{not valid json", &alternate_style, STYLE];
    let jobs = styles.into_iter().enumerate().map(|(index, style)| {
        pool.render(request(style, 40 + index as u32, 36, 1, RenderFormat::Png))
    });

    let results = join_all(jobs).await;
    assert_eq!(results.len(), 2 * MAX_CONCURRENT);
    for (index, result) in results.into_iter().enumerate() {
        if index == 1 {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("style load failed")
            );
            continue;
        }
        let rendered = result.unwrap();
        assert_eq!((rendered.width, rendered.height), (40 + index as u32, 36));
        let expected = if index == 2 {
            [48, 64, 80, 255]
        } else {
            [16, 32, 48, 255]
        };
        assert_pixel_near(
            decode(&rendered.bytes).to_rgba8().get_pixel(0, 0).0,
            expected,
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_png_jpeg_and_webp_metadata_without_lossy_byte_assumptions() {
    let pool = pool(1);
    for (format, expected) in [
        (RenderFormat::Png, ImageFormat::Png),
        (RenderFormat::Jpeg, ImageFormat::Jpeg),
        (RenderFormat::Webp, ImageFormat::WebP),
    ] {
        let rendered = pool
            .render(request(STYLE, 52, 44, 1, format))
            .await
            .unwrap();
        assert_eq!(rendered.format, format);
        assert_eq!((rendered.width, rendered.height), (52, 44));
        assert_eq!(image::guess_format(&rendered.bytes).unwrap(), expected);
        if format == RenderFormat::Png {
            let _decoded = assert_visible_png(&rendered.bytes, (52, 44));
        } else {
            assert_eq!(decode(&rendered.bytes).dimensions(), (52, 44));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlay_changes_output() {
    let pool = pool(1);
    let base = request(STYLE, 64, 48, 1, RenderFormat::Png);
    let without_overlay = pool.render(base.clone()).await.unwrap();

    let mut with_overlay_request = base.clone();
    with_overlay_request.overlay_items = Some(vec![OverlayItem::Marker(MarkerOverlay {
        position: GeoPoint { lon: 0.0, lat: 0.0 },
        color: image::Rgba([0, 255, 0, 255]),
        size: 28.0,
    })]);
    let with_overlay = pool.render(with_overlay_request).await.unwrap();
    let base = decode(&without_overlay.bytes).to_rgba8();
    let composite = decode(&with_overlay.bytes).to_rgba8();
    assert_ne!(base.get_pixel(32, 24), composite.get_pixel(32, 24));
    assert_eq!(composite.get_pixel(32, 24).0, [0, 255, 0, 255]);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_style_does_not_poison_worker() {
    let pool = pool(1);
    let base = request(STYLE, 64, 48, 1, RenderFormat::Png);
    let baseline = pool.render(base.clone()).await.unwrap();

    let invalid = pool
        .render(request("{not valid json", 64, 48, 1, RenderFormat::Png))
        .await
        .unwrap_err();
    assert!(
        invalid.to_string().contains("style load failed"),
        "unexpected invalid-style error: {invalid}"
    );

    let recovered = pool.render(base).await.unwrap();
    assert_eq!(recovered.bytes, baseline.bytes);
    assert_eq!((baseline.width, baseline.height), (64, 48));
    assert_eq!((recovered.width, recovered.height), (64, 48));
    let _decoded = assert_visible_png(&recovered.bytes, (64, 48));
}

const RASTER_STYLE: &str = r##"{
  "version": 8,
  "sources": {"raster": {
    "type": "raster",
    "tiles": ["https://managed-fixtures.mapseek.test/raster/{z}/{x}/{y}.png"],
    "tileSize": 256,
    "minzoom": 0,
    "maxzoom": 0
  }},
  "layers": [{"id": "raster", "type": "raster", "source": "raster"}]
}"##;

#[tokio::test]
async fn pool_fetches_raster_tiles_for_each_pixel_ratio() {
    let style = RASTER_STYLE.replace("{y}.png", "{y}{ratio}.png");
    let red = [255, 0, 0, 255];
    let blue = [0, 0, 255, 255];
    let png = |size, color| {
        Arc::new(fixture_png(image::RgbaImage::from_pixel(
            size,
            size,
            image::Rgba(color),
        )))
    };
    let normal = png(256, red);
    let retina = png(512, blue);

    for scales in [[1, 2], [2, 1]] {
        let (requests, urls) = std::sync::mpsc::channel();
        let (normal, retina) = (normal.clone(), retina.clone());
        let pool = RendererPool::with_resource_provider(
            PoolConfig {
                max_concurrent: 1,
                ..PoolConfig::default()
            },
            move |request: ResourceRequest| {
                let url = &request.resource().url;
                let tile = if url.ends_with("@2x.png") {
                    &retina
                } else {
                    &normal
                };
                requests.send(url.clone()).unwrap();
                request
                    .respond(ResourceResponse {
                        data: Some(tile.clone()),
                        ..ResourceResponse::default()
                    })
                    .unwrap();
            },
        )
        .unwrap();
        for scale in scales {
            let tile = RenderRequest::for_tile(&style, 0, 0, 0, scale, RenderFormat::Png);
            let image = decode(&pool.render(tile).await.unwrap().bytes).to_rgba8();
            let size = 512 * u32::from(scale);
            let (suffix, color) = if scale == 1 { ("", red) } else { ("@2x", blue) };
            assert_eq!(image.dimensions(), (size, size));
            assert_eq!(image.get_pixel(size / 2, size / 2).0, color);
            assert_eq!(
                urls.try_recv().unwrap(),
                format!("{MANAGED_FIXTURE_HOST}/raster/0/0/0{suffix}.png")
            );
        }
    }
}

const SEMITRANSPARENT_STYLE: &str = r##"{
  "version": 8,
  "sources": {},
  "layers": [{"id":"wash","type":"background","paint":{
    "background-color": "#c86432", "background-opacity": 0.5
  }}]
}"##;

fn assert_pixel_near(actual: [u8; 4], expected: [u8; 4]) {
    assert!(
        actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 2),
        "actual {actual:?}, expected {expected:?}",
    );
}

#[test]
fn direct_readback_has_straight_alpha_and_enforces_physical_extent() {
    let mut renderer = MapLibreRenderer::new(64, 48, 4.0).unwrap();
    assert_eq!(renderer.pixel_ratio(), 4.0);

    let translucent = request(SEMITRANSPARENT_STYLE, 64, 48, 1, RenderFormat::Png);
    let (rgba, width, height) = renderer.render_rgba(&translucent).unwrap();
    assert_eq!((width, height), (256, 192));
    assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| {
        pixel
            .iter()
            .zip([200, 100, 50, 128])
            .all(|(a, e)| a.abs_diff(e) <= 2)
    }));

    let transparent = SEMITRANSPARENT_STYLE.replace("0.5", "0.0");
    let max_width = request(&transparent, 1024, 8, 1, RenderFormat::Png);
    let (rgba, width, height) = renderer.render_rgba(&max_width).unwrap();
    assert_eq!((width, height), (4096, 32));
    assert!(rgba.iter().all(|&value| value == 0));

    let oversized = request(&transparent, 1025, 8, 1, RenderFormat::Png);
    assert!(matches!(
        renderer.render_rgba(&oversized),
        Err(MaptileError::Render(message)) if message.contains("exceeds maximum dimension")
    ));
    let mut direct = MapLibreRenderer::new(32, 16, 1.0).unwrap();
    let request = request(&transparent, 2000, 8, 4, RenderFormat::Png);
    let (_, width, height) = direct.render_rgba(&request).unwrap();
    assert_eq!((width, height), (2000, 8));
    let png = direct.render(&request).unwrap();
    assert_eq!((png.width, png.height), (2000, 8));
}

#[test]
fn static_camera_honors_bearing_and_pitch() {
    let mut renderer = MapLibreRenderer::new(192, 192, 1.0).unwrap();
    let snapshot = |bearing, pitch| {
        StaticTarget::Center {
            lon: -20.0,
            lat: 0.0,
            zoom: 1.0,
            bearing,
            pitch,
        }
        .into_request(STYLE, 192, 192, 1, RenderFormat::Png)
        .unwrap()
    };
    let mut point = |bearing, pitch| {
        let rendered = renderer.render(&snapshot(bearing, pitch)).unwrap();
        let rgba = decode(&rendered.bytes).to_rgba8();
        let (x, y, count) = rgba
            .enumerate_pixels()
            .filter(|(_, _, pixel)| pixel.0 == [255, 85, 0, 255])
            .fold((0, 0, 0), |(sum_x, sum_y, count), (x, y, _)| {
                (sum_x + x, sum_y + y, count + 1)
            });
        assert!(count > 10, "camera should show the point");
        (x / count, y / count, count)
    };
    let east = point(0.0, 0.0);
    let north = point(90.0, 0.0);
    let pitched = point(90.0, 45.0);
    assert!(east.0 > 140 && (93..=98).contains(&east.1), "east {east:?}");
    assert!(
        (93..=98).contains(&north.0) && north.1 < 50,
        "north {north:?}"
    );
    assert_ne!(pitched, north);
}

#[tokio::test]
async fn isolated_pool_jobs_use_fresh_resources_at_the_same_url() {
    let first = [180, 30, 50, 255];
    let second = [20, 70, 180, 255];
    let first_tile = Arc::new(fixture_png(image::RgbaImage::from_pixel(
        256,
        256,
        image::Rgba(first),
    )));
    let second_tile = Arc::new(fixture_png(image::RgbaImage::from_pixel(
        256,
        256,
        image::Rgba(second),
    )));
    let use_second = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let pool = RendererPool::with_resource_provider(
        PoolConfig {
            max_concurrent: 1,
            ..PoolConfig::default()
        },
        {
            let use_second = use_second.clone();
            let calls = calls.clone();
            move |request: ResourceRequest| {
                assert!(request.resource().prior_data.is_none());
                calls.fetch_add(1, Ordering::Relaxed);
                let data = if use_second.load(Ordering::Relaxed) {
                    &second_tile
                } else {
                    &first_tile
                };
                request
                    .respond(ResourceResponse {
                        data: Some(data.clone()),
                        ..ResourceResponse::default()
                    })
                    .unwrap();
            }
        },
    )
    .unwrap();

    let mut raster = request(RASTER_STYLE, 64, 48, 1, RenderFormat::Png);
    raster.isolate_native_state = true;
    let image = pool.render(raster.clone()).await.unwrap();
    assert_pixel_near(decode(&image.bytes).to_rgba8().get_pixel(32, 24).0, first);
    let first_calls = calls.load(Ordering::Relaxed);
    assert!(first_calls > 0);

    use_second.store(true, Ordering::Relaxed);
    let image = pool.render(raster).await.unwrap();
    assert_pixel_near(decode(&image.bytes).to_rgba8().get_pixel(32, 24).0, second);
    assert!(calls.load(Ordering::Relaxed) > first_calls);
}

#[test]
fn direct_providers_are_instance_scoped_and_return_errors() {
    let color = [100, 30, 150, 255];
    let tile = Arc::new(fixture_png(image::RgbaImage::from_pixel(
        256,
        256,
        image::Rgba(color),
    )));
    let mut failure =
        MapLibreRenderer::with_resource_provider(64, 48, 1.0, |request: ResourceRequest| {
            request
                .respond(ResourceResponse {
                    error: Some(Box::new(ResourceError::new(
                        ResourceErrorReason::Other,
                        "managed fixture refused",
                    ))),
                    ..ResourceResponse::default()
                })
                .unwrap();
        })
        .unwrap();
    let mut success =
        MapLibreRenderer::with_resource_provider(64, 48, 1.0, move |request: ResourceRequest| {
            request
                .respond(ResourceResponse {
                    data: Some(tile.clone()),
                    ..ResourceResponse::default()
                })
                .unwrap();
        })
        .unwrap();

    let mut raster = request(RASTER_STYLE, 64, 48, 1, RenderFormat::Png);
    raster.isolate_native_state = true;
    let error = failure.render(&raster).unwrap_err();
    assert!(
        error.to_string().contains("managed fixture refused"),
        "{error}"
    );
    let rendered = success.render(&raster).unwrap();
    assert_pixel_near(
        decode(&rendered.bytes).to_rgba8().get_pixel(32, 24).0,
        color,
    );

    let recovered = failure
        .render(&request(STYLE, 64, 48, 1, RenderFormat::Png))
        .unwrap();
    assert_visible_png(&recovered.bytes, (64, 48));
}

#[tokio::test]
async fn caller_deadline_cancels_provider_and_worker_remains_usable() {
    let (held_tx, mut held_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, mut cancel_rx) = tokio::sync::mpsc::unbounded_channel();
    let pool = Arc::new(
        RendererPool::with_resource_provider(
            PoolConfig {
                max_concurrent: 1,
                ..PoolConfig::default()
            },
            move |request: ResourceRequest| {
                let cancel_tx = cancel_tx.clone();
                request
                    .on_cancel(move || {
                        let _ = cancel_tx.send(());
                    })
                    .unwrap();
                held_tx.send(request).unwrap();
            },
        )
        .unwrap(),
    );
    let mut raster = request(RASTER_STYLE, 64, 48, 1, RenderFormat::Png);
    raster.isolate_native_state = true;
    let render_pool = pool.clone();
    let caller_timeout = Duration::from_secs(30);
    let pending = tokio::spawn(async move {
        render_pool
            .render_until(
                raster,
                Duration::from_millis(100),
                tokio::time::Instant::now() + caller_timeout,
            )
            .await
    });
    let held = tokio::time::timeout(Duration::from_secs(15), held_rx.recv())
        .await
        .expect("the provider must receive a request before the caller deadline")
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(caller_timeout).await;
    tokio::time::resume();
    assert!(matches!(
        pending.await.unwrap(),
        Err(MaptileError::Deadline)
    ));
    tokio::time::timeout(Duration::from_secs(3), cancel_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(held.is_cancelled());
    assert!(held.respond(ResourceResponse::default()).is_err());

    let ready = request(STYLE, 64, 48, 1, RenderFormat::Png);
    let rendered = tokio::time::timeout(Duration::from_secs(3), pool.render(ready))
        .await
        .unwrap()
        .unwrap();
    assert_visible_png(&rendered.bytes, (64, 48));
}

#[tokio::test]
async fn cancelled_jobs_retain_their_keepalive_through_native_cleanup() {
    let (hold, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (cancel, mut cleanup) = tokio::sync::mpsc::unbounded_channel();
    let pool = Arc::new(
        RendererPool::with_resource_provider(
            PoolConfig {
                max_concurrent: 1,
                ..PoolConfig::default()
            },
            move |request: ResourceRequest| {
                let cancel = cancel.clone();
                request
                    .on_cancel(move || {
                        let (resume, paused) = std::sync::mpsc::channel::<()>();
                        if cancel.send(resume).is_ok() {
                            let _ = paused.recv_timeout(Duration::from_secs(10));
                        }
                    })
                    .unwrap();
                hold.send(request).unwrap();
            },
        )
        .unwrap(),
    );

    for isolated in [false, true] {
        let lease = Arc::new(());
        let observed = Arc::downgrade(&lease);
        let mut raster = request(RASTER_STYLE, 64, 48, 1, RenderFormat::Png);
        raster.isolate_native_state = isolated;
        let worker = pool.clone();
        let pending = tokio::spawn(async move {
            worker
                .try_render_with_timeout_and_keepalive(
                    raster,
                    Duration::from_millis(100),
                    Some(Box::new(lease)),
                )
                .await
        });
        let held = tokio::time::timeout(Duration::from_secs(5), requests.recv())
            .await
            .unwrap()
            .unwrap();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let resume = tokio::time::timeout(Duration::from_secs(5), cleanup.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(observed.upgrade().is_some());
        resume.send(()).unwrap();

        let next = pool.render(request(STYLE, 64, 48, 1, RenderFormat::Png));
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap();
        assert!(held.is_cancelled());
        assert!(observed.upgrade().is_none());
    }
}

const SYMBOL_STYLE: &str = r##"{
  "version": 8,
  "sprite": "https://managed-fixtures.mapseek.test/sprite",
  "glyphs": "https://managed-fixtures.mapseek.test/glyphs/{fontstack}/{range}.pbf",
  "sources": {
    "fixture": {
      "type": "geojson",
      "data": {"type": "FeatureCollection", "features": [
        {"type": "Feature", "properties": {"label": false}, "geometry": {"type": "Point", "coordinates": [-16.0, 0.0]}},
        {"type": "Feature", "properties": {"label": true}, "geometry": {"type": "Point", "coordinates": [16.0, 0.0]}}
      ]}
    }
  },
  "layers": [
    {"id": "pin", "type": "symbol", "source": "fixture",
     "filter": ["==", ["get", "label"], false],
     "layout": {"icon-image": "pin", "icon-allow-overlap": true}},
    {"id": "label", "type": "symbol", "source": "fixture",
     "filter": ["==", ["get", "label"], true],
     "layout": {"text-field": "A", "text-font": ["Fixture"], "text-size": 24, "text-allow-overlap": true},
     "paint": {"text-color": "#00aa00"}}
  ]
}"##;

fn glyph_fixture() -> Vec<u8> {
    use prost::Message;

    #[derive(Message)]
    struct Glyphs {
        #[prost(message, optional, tag = "1")]
        stack: Option<FontStack>,
    }

    #[derive(Message)]
    struct FontStack {
        #[prost(bytes, tag = "1")]
        name: Vec<u8>,
        #[prost(bytes, tag = "2")]
        range: Vec<u8>,
        #[prost(message, optional, tag = "3")]
        glyph: Option<Glyph>,
    }

    #[derive(Message)]
    struct Glyph {
        #[prost(uint32, required, tag = "1")]
        id: u32,
        #[prost(bytes, tag = "2")]
        bitmap: Vec<u8>,
        #[prost(uint32, required, tag = "3")]
        width: u32,
        #[prost(uint32, required, tag = "4")]
        height: u32,
        #[prost(sint32, required, tag = "5")]
        left: i32,
        #[prost(sint32, required, tag = "6")]
        top: i32,
        #[prost(uint32, required, tag = "7")]
        advance: u32,
    }

    let mut bitmap = vec![0; 14 * 14];
    for row in &mut bitmap.as_chunks_mut::<14>().0[3..11] {
        row[3..11].fill(255);
    }
    Glyphs {
        stack: Some(FontStack {
            name: b"Fixture".to_vec(),
            range: b"0-255".to_vec(),
            glyph: Some(Glyph {
                id: u32::from(b'A'),
                bitmap,
                width: 8,
                height: 8,
                left: 0,
                top: 8,
                advance: 9,
            }),
        }),
    }
    .encode_to_vec()
}

#[tokio::test]
async fn renders_provider_glyphs_and_retina_sprite_pixels() {
    let glyphs = Arc::new(glyph_fixture());
    let sprite = Arc::new(fixture_png(image::RgbaImage::from_pixel(
        16,
        16,
        image::Rgba([230, 30, 40, 255]),
    )));
    let descriptor =
        Arc::new(br#"{"pin":{"width":16,"height":16,"x":0,"y":0,"pixelRatio":2}}"#.to_vec());
    let pool = RendererPool::with_resource_provider(
        PoolConfig {
            max_concurrent: 1,
            ..PoolConfig::default()
        },
        move |request: ResourceRequest| {
            let resource = request.resource();
            let data = match resource.kind {
                ResourceKind::Glyphs => {
                    assert!(resource.url.ends_with("/glyphs/Fixture/0-255.pbf"));
                    glyphs.clone()
                }
                ResourceKind::SpriteImage => {
                    assert!(resource.url.ends_with("/sprite@2x.png"));
                    sprite.clone()
                }
                ResourceKind::SpriteJSON => {
                    assert!(resource.url.ends_with("/sprite@2x.json"));
                    descriptor.clone()
                }
                kind => panic!("unexpected symbol resource {kind:?}"),
            };
            request
                .respond(ResourceResponse {
                    data: Some(data),
                    ..ResourceResponse::default()
                })
                .unwrap();
        },
    )
    .unwrap();
    let rendered = pool
        .render(request(SYMBOL_STYLE, 128, 64, 2, RenderFormat::Png))
        .await
        .unwrap();
    let rgba = decode(&rendered.bytes).to_rgba8();
    assert_eq!(rgba.dimensions(), (256, 128));
    let sprite_pixels = rgba
        .enumerate_pixels()
        .filter(|(x, _, p)| *x < 128 && p.0 == [230, 30, 40, 255])
        .count();
    let glyph_pixels = rgba
        .enumerate_pixels()
        .filter(|(x, _, p)| *x > 128 && p.0 == [0, 170, 0, 255])
        .count();
    assert!(
        sprite_pixels > 30,
        "expected sprite pixels, found {sprite_pixels}"
    );
    assert!(
        glyph_pixels > 30,
        "expected glyph pixels, found {glyph_pixels}"
    );
}

#[tokio::test]
async fn provider_can_allow_native_http_for_a_specific_resource() {
    use axum::{Router, routing::get};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{host}/raster/0/0/0.png");
    let style = RASTER_STYLE.replace(MANAGED_FIXTURE_HOST, &host);
    let color = [32, 120, 208, 255];
    let tile = Bytes::from(fixture_png(image::RgbaImage::from_pixel(
        256,
        256,
        image::Rgba(color),
    )));
    let server = tokio::spawn(async move {
        let router = Router::new().route(
            "/raster/0/0/0.png",
            get(move || async move { ([("content-type", "image/png")], tile) }),
        );
        axum::serve(listener, router).await.unwrap();
    });

    let pool = RendererPool::with_resource_provider(
        PoolConfig {
            max_concurrent: 1,
            ..PoolConfig::default()
        },
        move |request: ResourceRequest| {
            assert_eq!(request.resource().url, url);
            request.pass_through().unwrap();
        },
    )
    .unwrap();
    let rendered = pool
        .render_until(
            request(style, 64, 48, 1, RenderFormat::Png),
            Duration::from_millis(100),
            tokio::time::Instant::now() + Duration::from_secs(6),
        )
        .await
        .unwrap();
    assert_pixel_near(
        decode(&rendered.bytes).to_rgba8().get_pixel(32, 24).0,
        color,
    );
    server.abort();
}
