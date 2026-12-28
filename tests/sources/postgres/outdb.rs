//! OutDB integration tests share the PostgreSQL function test target and fixtures.

use super::common;
use maptile_core::{
    cache::CacheZoomRange,
    error::MaptileError,
    raster::style::EffectiveStyle,
    sources::{
        TileCoord, TileFormat, TileQuery, TileSource,
        postgres::{
            PoolSettings, PostgresOutDbRasterConfig, PostgresOutDbRasterSource, PostgresPool,
        },
    },
};
use std::{error::Error, sync::Arc};

#[tokio::test]
async fn outdb_preserves_sqlstate_without_displaying_database_details() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    let pool = Arc::new(
        PostgresPool::connect(&dsn, PoolSettings::default())
            .await
            .unwrap(),
    );
    let schema = pg_escape::quote_identifier(&guard.name);
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "CREATE FUNCTION {schema}.fail_outdb(integer,integer,integer,geometry,jsonb)
         RETURNS TABLE(filepath text) LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'private outdb detail' USING ERRCODE = '22023'; END;
         $$"
        ))
        .await
        .unwrap();
    let config = serde_json::from_value(serde_json::json!({
        "id": "fail_outdb", "schema": guard.name
    }))
    .unwrap();
    let source = PostgresOutDbRasterSource::new(pool, &config).await.unwrap();
    let style = EffectiveStyle::from_raster_style(
        raster_style::Style::from_value(serde_json::json!({
            "version": "3.0", "renderer": {"type": "gray", "bidx": [1]}
        }))
        .unwrap(),
    )
    .unwrap();
    let error = source
        .get_tile_with_params(0, 0, 0, None, &style)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), maptile_core::error::ErrorKind::Backend);
    let cause = std::iter::successors(error.source(), |&e| e.source())
        .find_map(|e| e.downcast_ref::<tokio_postgres::Error>())
        .expect("the database error must remain in the source chain");
    assert_eq!(cause.code().unwrap().code(), "22023");
    assert_eq!(
        cause.as_db_error().unwrap().message(),
        "private outdb detail"
    );
    assert!(error.to_string().contains("execute"));
    for rendered in [error.to_string(), format!("{error:?}")] {
        assert!(!rendered.contains("private outdb detail"));
        assert!(!rendered.contains(&guard.name));
    }

    // Reading even the first coordinate would raise SQLSTATE 22023.
    let coords = [
        TileCoord { z: 0, x: 0, y: 0 },
        TileCoord { z: 0, x: 1, y: 0 },
    ];
    let query = TileQuery {
        style: Some(&style),
        ..Default::default()
    };
    assert!(matches!(
        source.read_tile_batch(&coords, Some(&query)).await,
        Err(MaptileError::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn quoted_schema_and_function_render_real_raster() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create_named(
        &dsn,
        format!("{}\"schema", common::postgres::unique_schema()),
    )
    .await;
    let pool = Arc::new(
        PostgresPool::connect(&dsn, PoolSettings::default())
            .await
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.tif");
    let extent = 20_037_508.342_789_244;
    let mut dataset = gdal::DriverManager::get_driver_by_name("GTiff")
        .unwrap()
        .create_with_band_type::<u8, _>(&path, 64, 64, 3)
        .unwrap();
    dataset
        .set_geo_transform(&[
            -extent,
            2.0 * extent / 64.0,
            0.0,
            extent,
            0.0,
            -2.0 * extent / 64.0,
        ])
        .unwrap();
    dataset
        .set_spatial_ref(&gdal::spatial_ref::SpatialRef::from_epsg(3857).unwrap())
        .unwrap();
    for (i, value) in [50.0, 100.0, 150.0].into_iter().enumerate() {
        dataset
            .rasterband(i + 1)
            .unwrap()
            .fill(value, None)
            .unwrap();
    }
    dataset.flush_cache().unwrap();
    drop(dataset);
    let name = "raster\"function";
    let schema = pg_escape::quote_identifier(&guard.name);
    let function = pg_escape::quote_identifier(name);
    let filepath = pg_escape::quote_literal(path.to_str().unwrap());
    pool.get().await.unwrap().batch_execute(&format!(r#"
        CREATE FUNCTION {schema}.{function}(z integer,x integer,y integer,bounds geometry,params jsonb)
        RETURNS TABLE(filepath text) LANGUAGE sql AS $$
        SELECT {filepath}::text WHERE z=0 AND x=0 AND y=0 AND ST_XMin(bounds)<0 AND params='{{}}'::jsonb
        UNION ALL SELECT {filepath}::text FROM generate_series(1, 2) WHERE z=0 AND x=0 AND y=0 AND params='{{"mosaic":true}}'::jsonb
        UNION ALL SELECT repeat('x', 16385) WHERE z=1 AND x=0 AND y=0
        UNION ALL SELECT {filepath}::text FROM generate_series(1, 65) WHERE z=1 AND x=1 AND y=0;
        $$;
    "#)).await.unwrap();
    let config: PostgresOutDbRasterConfig = serde_json::from_value(serde_json::json!({
        "id":"quoted-outdb","schema":guard.name,"function":name
    }))
    .unwrap();
    let source = PostgresOutDbRasterSource::new(pool.clone(), &config)
        .await
        .unwrap();
    assert!(source.cache_zoom().is_disabled());
    let mut config = config;
    config.cache_zoom = Some(CacheZoomRange::disabled());
    let explicitly_disabled = PostgresOutDbRasterSource::new(pool.clone(), &config)
        .await
        .unwrap();
    assert!(explicitly_disabled.cache_zoom().is_disabled());
    for range in [
        CacheZoomRange::default(),
        CacheZoomRange::new(Some(4), Some(14)),
    ] {
        config.cache_zoom = Some(range);
        let error = PostgresOutDbRasterSource::new(pool.clone(), &config)
            .await
            .unwrap_err();
        assert!(
            matches!(error, MaptileError::Config(message) if message.contains("Remove cache_zoom"))
        );
    }
    pool.get()
        .await
        .unwrap()
        .prepare(source.tile_query())
        .await
        .expect("quoted names prepare");
    let style=EffectiveStyle::from_raster_style(raster_style::Style::from_value(serde_json::json!({
        "extensions":["https://mapseekai.github.io/raster-style/extensions/raster/tile/v1.0.0/schema.json"],
        "version":"3.0","renderer":{"type":"rgb","bidx":[1,2,3]},
        "raster:tile":{"format":"png","tilesize":64}
    })).unwrap()).unwrap();
    let coord = TileCoord { z: 0, x: 0, y: 0 };
    let query = TileQuery {
        style: Some(&style),
        ..Default::default()
    };
    let tile = source.get_tile(coord, Some(&query)).await.unwrap();
    let mosaic = source
        .get_tile_with_params(0, 0, 0, Some(serde_json::json!({"mosaic": true})), &style)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        [&tile, &mosaic].map(|tile| {
            let format = image::guess_format(&tile.data).unwrap();
            let image = image::load_from_memory(&tile.data).unwrap().to_rgba8();
            (
                format,
                tile.info.format,
                image.dimensions(),
                image.get_pixel(32, 32).0,
            )
        }),
        [(
            image::ImageFormat::Png,
            TileFormat::Png,
            (64, 64),
            [50, 100, 150, 255]
        ); 2]
    );
    let batch = source
        .read_tile_batch(&[coord], Some(&query))
        .await
        .unwrap();
    assert_eq!(batch[0].data, tile.data);
    assert_eq!(batch[0].info.format, tile.info.format);
    let missing = TileCoord { z: 1, x: 0, y: 1 };
    let slots = source
        .read_tile_batch_slots(&[missing, coord, missing], Some(&query))
        .await
        .unwrap();
    assert!(matches!(
        slots.as_slice(),
        [None, Some(present), None] if present.data == tile.data
    ));
    for x in [0, 1] {
        assert!(matches!(
            source
                .get_tile(TileCoord { z: 1, x, y: 0 }, Some(&query))
                .await,
            Err(maptile_core::error::MaptileError::Resource(_))
        ));
    }
    common::postgres::assert_invalid_tile_requests(&source, Some(&style)).await;
    for coord in [
        TileCoord {
            z: 31,
            x: 1 << 31,
            y: 0,
        },
        TileCoord { z: 1, x: 10, y: 10 },
    ] {
        let error = source
            .get_tile_with_params(coord.z, coord.x, coord.y, None, &style)
            .await
            .unwrap_err();
        assert!(
            matches!(error, maptile_core::error::MaptileError::InvalidRequest(_)),
            "{error:?}"
        );
    }
}
