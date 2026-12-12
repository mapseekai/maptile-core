//! Tests for `PostgresTableSource` — require `DATABASE_URL`.

#[path = "../../common/mod.rs"]
mod common;
#[path = "../../common/traces.rs"]
mod traces;

use maptile_core::sources::postgres::{
    PoolSettings, PostgresPool, PostgresTableConfig, PostgresTableSource,
};
use maptile_core::sources::{TileCoord, TileSource};
use std::sync::Arc;

async fn make_pool(dsn: &str) -> Arc<PostgresPool> {
    Arc::new(
        PostgresPool::connect(dsn, PoolSettings::default())
            .await
            .expect("connect"),
    )
}

async fn create_simple_table(dsn: &str, schema: &str, table: &str) {
    let (client, conn) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
        .await
        .expect("connect for setup");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute(&format!(
            r#"
            CREATE TABLE "{schema}"."{table}" (
                id bigserial PRIMARY KEY,
                name text,
                geom geometry(Point, 4326)
            );
            INSERT INTO "{schema}"."{table}" (name, geom)
            VALUES
                ('a', ST_SetSRID(ST_MakePoint(0, 0), 4326)),
                ('b', ST_SetSRID(ST_MakePoint(1, 1), 4326));
            CREATE INDEX ON "{schema}"."{table}" USING gist (geom);
            "#
        ))
        .await
        .expect("create table");
}

fn cfg_for(schema: &str, table: &str) -> PostgresTableConfig {
    PostgresTableConfig::new("t", schema, table)
}

#[tokio::test]
async fn batch_matches_individual_tiles_including_empty_and_duplicate_coordinates() {
    use tracing::Instrument;
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    for srid in [4326, 3857] {
        let guard = common::postgres::SchemaGuard::create(&dsn).await;
        create_simple_table(&dsn, &guard.name, "batch").await;
        let pool = make_pool(&dsn).await;
        if srid == 3857 {
            pool.get().await.unwrap().batch_execute(&format!(
            "ALTER TABLE \"{}\".batch ALTER COLUMN geom TYPE geometry(Point,3857) USING ST_Transform(geom,3857)", guard.name
        )).await.unwrap();
        }
        let source = PostgresTableSource::open(pool, cfg_for(&guard.name, "batch"))
            .await
            .unwrap();
        let coords = [
            TileCoord {
                z: 14,
                x: 8192,
                y: 8192,
            },
            TileCoord {
                z: 14,
                x: 8200,
                y: 8180,
            },
            TileCoord {
                z: 14,
                x: 8237,
                y: 8146,
            },
            TileCoord {
                z: 14,
                x: 8192,
                y: 8192,
            },
            TileCoord { z: 0, x: 0, y: 0 },
            TileCoord { z: 14, x: 0, y: 0 },
        ];
        let traces = traces::Traces::default();
        let _subscriber = traces.subscribe();
        let batch = source
            .read_tile_batch(&coords, None)
            .instrument(tracing::info_span!("batch"))
            .await
            .unwrap();
        assert_eq!(
            traces.count(&["batch", "postgres.acquire"], &[("batch", "true")]),
            1
        );
        assert_eq!(
            traces.count(
                &["batch", "postgres.query"],
                &[("source_id", "t"), ("tiles", "6")]
            ),
            1
        );
        assert_eq!(batch.len(), coords.len());
        assert!(batch[1].data.is_empty());
        assert!(!batch[0].data.is_empty());
        let slots = maptile_core::control::TileDriver::read_batch(&source, &coords, None)
            .instrument(tracing::info_span!("slots"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            traces.count(
                &["slots", "postgres.query"],
                &[("source_id", "t"), ("tiles", "6")]
            ),
            1
        );
        assert_eq!(slots.len(), batch.len());
        for (slot, tile) in slots.iter().zip(&batch) {
            assert_eq!(slot.as_ref().unwrap().data, tile.data);
        }
        let outside = source.read_tile_batch(&coords[4..], None).await.unwrap();
        assert_eq!(outside.len(), 2);
        assert!(outside.iter().all(|tile| tile.data.is_empty()));
        for (coord, actual) in coords.into_iter().zip(batch) {
            let single = source.get_tile(coord, None).await.unwrap();
            let expected =
                maptile_core::transport::decode(&single.data, single.info.encoding).unwrap();
            assert_eq!(actual.data, expected);
            assert_eq!(
                actual.info.encoding,
                maptile_core::sources::TileEncoding::Uncompressed
            );
        }
    }
}

#[tokio::test]
async fn query_span_includes_failed_statement_preparation() {
    use maptile_core::error::MaptileError;
    use tokio_postgres::error::SqlState;
    use tracing::Instrument;

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "original").await;
    let pool = make_pool(&dsn).await;
    let mut cfg = cfg_for(&guard.name, "original");
    cfg.minzoom = Some(0);
    let source = PostgresTableSource::open(pool.clone(), cfg).await.unwrap();
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "ALTER TABLE \"{}\".original RENAME TO moved",
            guard.name
        ))
        .await
        .unwrap();

    let traces = traces::Traces::default();
    let _subscriber = traces.subscribe();
    let coord = TileCoord { z: 0, x: 0, y: 0 };
    let single = source
        .get_tile(coord, None)
        .instrument(tracing::info_span!("single"))
        .await
        .unwrap_err();
    let batch = source
        .read_tile_batch(&[coord], None)
        .instrument(tracing::info_span!("batch"))
        .await
        .unwrap_err();
    for error in [single, batch] {
        let MaptileError::Backend(cause) = error else {
            panic!("expected a statement preparation error: {error:?}");
        };
        let cause = cause.downcast_ref::<tokio_postgres::Error>().unwrap();
        assert_eq!(cause.code(), Some(&SqlState::UNDEFINED_TABLE));
    }
    for (parent, field) in [("single", ("z", "0")), ("batch", ("tiles", "1"))] {
        assert_eq!(
            traces.count(&[parent, "postgres.query"], &[("source_id", "t"), field]),
            1,
            "{traces:#?}"
        );
    }
}

#[tokio::test]
async fn batch_coordinates_are_not_shadowed_by_source_identifiers() {
    use maptile_core::{
        filter::parse_cql2,
        sources::{TileQuery, mvt},
    };
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    for (table, coordinate_columns) in [
        ("batch_coords", false),
        ("batch_coords", true),
        ("batch_tiles", false),
        ("source_features", false),
        ("tile", false),
        ("Mixed source", false),
    ] {
        let guard = common::postgres::SchemaGuard::create(&dsn).await;
        create_simple_table(&dsn, &guard.name, table).await;
        let pool = make_pool(&dsn).await;
        if coordinate_columns {
            pool.get()
                .await
                .unwrap()
                .batch_execute(&format!(
                    "ALTER TABLE \"{}\".\"{table}\" ADD COLUMN z int DEFAULT 0, \
                 ADD COLUMN x int DEFAULT 0, ADD COLUMN y int DEFAULT 0, \
                 ADD COLUMN enabled boolean DEFAULT false",
                    guard.name
                ))
                .await
                .unwrap();
        }
        if table == "Mixed source" {
            pool.get()
                .await
                .unwrap()
                .batch_execute(&format!(
                    "ALTER TABLE \"{}\".\"{table}\" RENAME COLUMN geom TO batch_coords",
                    guard.name
                ))
                .await
                .unwrap();
        }
        let mut config = cfg_for(&guard.name, table);
        let property = if table == "tile" {
            pool.get()
                .await
                .unwrap()
                .batch_execute(&format!(
                    "ALTER TABLE \"{}\".\"{table}\" RENAME COLUMN name TO tile",
                    guard.name
                ))
                .await
                .unwrap();
            "tile"
        } else {
            "name"
        };
        config.properties = Some(vec![property.into()]);
        config.id_column = Some("id".into());
        let source = PostgresTableSource::open(pool, config)
            .await
            .unwrap()
            .with_allowed_columns(std::collections::HashSet::from([property.into()]));
        let coords = [
            TileCoord {
                z: 8,
                x: 128,
                y: 127,
            },
            TileCoord {
                z: 8,
                x: 255,
                y: 255,
            },
            TileCoord {
                z: 8,
                x: 128,
                y: 127,
            },
        ];
        let filter = parse_cql2(&format!("{property} = 'a'")).unwrap();
        let query = TileQuery {
            filter: Some(&filter),
            ..TileQuery::default()
        };
        for query in [None, Some(&query)] {
            let mut expected = Vec::new();
            for &coord in &coords {
                let tile = source.get_tile(coord, query).await.unwrap();
                expected
                    .push(maptile_core::transport::decode(&tile.data, tile.info.encoding).unwrap());
            }
            assert!(
                !expected[0].is_empty(),
                "single tile must contain data for {table}"
            );
            let actual = source.read_tile_batch(&coords, query).await.unwrap();
            assert_eq!(actual.len(), coords.len());
            for (tile, expected) in actual.iter().zip(expected) {
                assert_eq!(tile.data.as_ref(), expected, "source table {table}");
            }
            let decoded = mvt::decode(&actual[0].data).unwrap();
            assert_eq!(decoded.layers[0].name, table);
            assert_eq!(decoded.layers[0].keys, [property]);
            assert!(
                decoded.layers[0]
                    .features
                    .iter()
                    .all(|feature| feature.id.is_some())
            );
        }
    }
}

#[tokio::test]
async fn batch_byte_budget_resumes_on_the_same_pool_connection() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "large_batch").await;
    let pool = Arc::new(
        PostgresPool::connect(
            &dsn,
            PoolSettings {
                max_size: 1,
                ..PoolSettings::default()
            },
        )
        .await
        .unwrap(),
    );
    pool.get().await.unwrap().batch_execute(&format!(
        "ALTER TABLE \"{s}\".large_batch ADD COLUMN payload text; \
         UPDATE \"{s}\".large_batch SET payload=repeat('x', 5*1024*1024); \
         CREATE SEQUENCE \"{s}\".batch_reads; \
         CREATE VIEW \"{s}\".counted_batch AS \
         SELECT id, name, geom, left(payload || nextval('{s}.batch_reads')::text, length(payload)) AS payload \
         FROM \"{s}\".large_batch", s=guard.name
    )).await.unwrap();
    let source = PostgresTableSource::open(pool.clone(), cfg_for(&guard.name, "counted_batch"))
        .await
        .unwrap();
    pool.get()
        .await
        .unwrap()
        .query_one(
            &format!("SELECT setval('{}.batch_reads', 1, false)", guard.name),
            &[],
        )
        .await
        .unwrap();
    let coords = [TileCoord {
        z: 14,
        x: 8192,
        y: 8192,
    }; 3];
    let first = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(first.len(), 2);
    let rendered: i64 = pool
        .get()
        .await
        .unwrap()
        .query_one(
            &format!("SELECT last_value FROM \"{}\".batch_reads", guard.name),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        rendered, 2,
        "the byte budget must also stop SQL from rendering the suffix"
    );
    let rest = source
        .read_tile_batch(&coords[first.len()..], None)
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].data, first[0].data);
    let rendered: i64 = pool
        .get()
        .await
        .unwrap()
        .query_one(
            &format!("SELECT last_value FROM \"{}\".batch_reads", guard.name),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(rendered, 3, "resuming must compute each coordinate once");
}

#[tokio::test]
async fn batch_preserves_projected_properties_feature_ids_and_filter_validation() {
    use maptile_core::{
        filter::parse_cql2,
        sources::{TileQuery, mvt},
    };
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "filtered_batch").await;
    let mut config = cfg_for(&guard.name, "filtered_batch");
    config.properties = Some(vec!["name".into()]);
    config.id_column = Some("id".into());
    let source = PostgresTableSource::open(make_pool(&dsn).await, config)
        .await
        .unwrap()
        .with_allowed_columns(std::collections::HashSet::from(["name".into()]));
    let coords = [
        TileCoord {
            z: 8,
            x: 128,
            y: 127,
        },
        TileCoord { z: 0, x: 0, y: 0 },
    ];
    let unfiltered = source.read_tile_batch(&coords, None).await.unwrap();
    assert!(unfiltered[1].data.is_empty());
    let filter = parse_cql2("name = 'a'").unwrap();
    let query = TileQuery {
        filter: Some(&filter),
        ..TileQuery::default()
    };
    let filtered = source.read_tile_batch(&coords, Some(&query)).await.unwrap();
    for (coord, tile) in coords.into_iter().zip(filtered) {
        let single = source.get_tile(coord, Some(&query)).await.unwrap();
        assert_eq!(tile.data, single.data);
        assert_eq!(tile.info, single.info);
        if coord.z == 0 {
            assert!(tile.data.is_empty());
            continue;
        }
        assert_ne!(tile.data, unfiltered[0].data);
        let decoded = mvt::decode(&tile.data).unwrap();
        assert_eq!(decoded.layers[0].keys, ["name"]);
        assert_eq!(decoded.layers[0].features.len(), 1);
        assert_eq!(decoded.layers[0].features[0].id, Some(1));
    }
    let rejected = parse_cql2("secret = 'a'").unwrap();
    let query = TileQuery {
        filter: Some(&rejected),
        ..TileQuery::default()
    };
    assert!(source.read_tile_batch(&coords, Some(&query)).await.is_err());
}

#[tokio::test]
async fn extent_and_explicit_minzoom_apply_to_single_and_batch_sql() {
    use maptile_core::{
        error::MaptileError,
        filter::parse_cql2,
        sources::{TileQuery, mvt},
    };

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "extent").await;
    let pool = make_pool(&dsn).await;
    let mut config = cfg_for(&guard.name, "extent");
    config.extent = 0;
    assert!(matches!(
        PostgresTableSource::open(pool.clone(), config.clone()).await,
        Err(MaptileError::Config(_))
    ));
    config.extent = 1024;
    config.minzoom = Some(1);
    let source = PostgresTableSource::open(pool, config)
        .await
        .unwrap()
        .with_allowed_columns(std::collections::HashSet::from(["name".into()]));
    assert_eq!(source.tilejson().minzoom, Some(1));
    assert!(source.table_info().derived_min_zoom.unwrap() > 1);
    let filter = parse_cql2("name = 'b'").unwrap();
    let query = TileQuery {
        filter: Some(&filter),
        bbox: Some([-1.0, -1.0, 2.0, 2.0]),
        ..Default::default()
    };
    let coords = [
        TileCoord { z: 0, x: 0, y: 0 },
        TileCoord { z: 1, x: 1, y: 0 },
    ];
    let batch = source.read_tile_batch(&coords, Some(&query)).await.unwrap();
    for (coord, batched) in coords.into_iter().zip(batch.iter()) {
        let single = source.get_tile(coord, Some(&query)).await.unwrap();
        assert_eq!(single.data, batched.data);
        assert_eq!(single.info, batched.info);
    }
    assert!(batch[0].data.is_empty());
    let rendered = mvt::decode(&batch[1].data).unwrap();
    assert_eq!(rendered.layers[0].extent, Some(1024));
    assert_eq!(rendered.layers[0].features.len(), 1);
}

#[tokio::test]
async fn large_postgis_tiles_report_output_and_candidate_limits() {
    use maptile_core::{error::MaptileError, transport::MAX_DECODED_TILE_BYTES};

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "limited").await;
    let pool = make_pool(&dsn).await;
    let table = format!("\"{}\".limited", guard.name);
    let conn = pool.get().await.unwrap();
    conn.batch_execute(&format!(
        "UPDATE {table} SET name = repeat('x', 17 * 1024 * 1024) WHERE id = 1"
    ))
    .await
    .unwrap();
    let mut config = cfg_for(&guard.name, "limited");
    config.minzoom = Some(0);
    let source = PostgresTableSource::open(pool, config).await.unwrap();
    let coord = TileCoord { z: 0, x: 0, y: 0 };
    for error in [
        source.get_tile(coord, None).await.unwrap_err(),
        source.read_tile_batch(&[coord], None).await.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            MaptileError::PayloadTooLarge {
                limit: MAX_DECODED_TILE_BYTES
            }
        ));
    }
    conn.batch_execute(&format!(
        "UPDATE {table} SET name = repeat('x', 65 * 1024 * 1024) WHERE id = 1"
    ))
    .await
    .unwrap();
    assert!(matches!(
        source.get_tile(coord, None).await,
        Err(MaptileError::Resource(_))
    ));
    conn.batch_execute(&format!(
        "UPDATE {table} SET name = 'x';
         INSERT INTO {table} (name, geom)
         SELECT 'x', ST_SetSRID(ST_MakePoint(1, 1), 4326)
         FROM generate_series(1, 100000)"
    ))
    .await
    .unwrap();
    for error in [
        source.get_tile(coord, None).await.unwrap_err(),
        source.read_tile_batch(&[coord], None).await.unwrap_err(),
    ] {
        assert!(matches!(error, MaptileError::Resource(_)));
    }
}

#[tokio::test]
async fn geographic_bbox_matches_projected_single_and_batch_tiles() {
    use maptile_core::sources::{TileQuery, mvt};

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let pool = make_pool(&dsn).await;
    let query = TileQuery {
        bbox: Some([0.9, 0.9, 1.1, 1.1]),
        ..TileQuery::default()
    };
    let coord = TileCoord { z: 4, x: 8, y: 7 };
    for srid in [4326, 3857, 32631] {
        let guard = common::postgres::SchemaGuard::create(&dsn).await;
        create_simple_table(&dsn, &guard.name, "bbox").await;
        if srid != 4326 {
            pool.get()
                .await
                .unwrap()
                .batch_execute(&format!(
                    "ALTER TABLE \"{}\".bbox ALTER COLUMN geom TYPE geometry(Point,{srid}) \
                 USING ST_Transform(geom,{srid})",
                    guard.name
                ))
                .await
                .unwrap();
        }
        let mut config = cfg_for(&guard.name, "bbox");
        config.id_column = Some("id".into());
        let source = PostgresTableSource::open(pool.clone(), config)
            .await
            .unwrap();
        let single = source.get_tile(coord, Some(&query)).await.unwrap();
        let batch = source
            .read_tile_batch(&[coord], Some(&query))
            .await
            .unwrap();
        assert_eq!(single.data, batch[0].data, "SRID {srid}");
        let tile = mvt::decode(&single.data).unwrap();
        assert_eq!(tile.layers[0].features.len(), 1, "SRID {srid}");
        assert_eq!(tile.layers[0].features[0].id, Some(2));
    }
}

#[tokio::test]
async fn cancelled_batch_stops_sql_and_releases_its_pool_slot() {
    use std::time::Duration;
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "batch_cancel").await;
    let (monitor, connection) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    monitor.batch_execute(&format!(
        "CREATE FUNCTION \"{s}\".slow_name(value text) RETURNS text LANGUAGE plpgsql VOLATILE AS \
         $$ BEGIN PERFORM pg_sleep(10); RETURN value; END $$; \
         CREATE VIEW \"{s}\".slow_batch AS SELECT id, \"{s}\".slow_name(name) AS name, geom FROM \"{s}\".batch_cancel", s=guard.name
    )).await.unwrap();
    let pool = Arc::new(
        PostgresPool::connect(
            &dsn,
            PoolSettings {
                max_size: 1,
                ..PoolSettings::default()
            },
        )
        .await
        .unwrap(),
    );
    let mut config = cfg_for(&guard.name, "slow_batch");
    config.bounds = Some([-180.0, -85.0, 180.0, 85.0]);
    let source = Arc::new(
        PostgresTableSource::open(pool.clone(), config)
            .await
            .unwrap(),
    );
    let connection = pool.get().await.unwrap();
    let pid: i32 = connection
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let delayed_cancel = connection.cancel_token();
    drop(connection);
    let read = tokio::spawn(async move {
        source
            .read_tile_batch(
                &[TileCoord {
                    z: 14,
                    x: 8192,
                    y: 8192,
                }; 4],
                None,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let row = monitor.query_one("SELECT COALESCE(bool_or(wait_event='PgSleep'),false) FROM pg_stat_activity WHERE pid=$1", &[&pid]).await.unwrap();
            if row.get::<_,bool>(0) { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("batch SQL must reach the blocking function");
    read.abort();
    assert!(read.await.unwrap_err().is_cancelled());
    let resumed = tokio::time::timeout(Duration::from_millis(750), async {
        pool.get()
            .await
            .unwrap()
            .query_one("SELECT 1::int4", &[])
            .await
            .unwrap()
            .get::<_, i32>(0)
    })
    .await;
    let stopped = tokio::time::timeout(Duration::from_millis(750), async {
        loop {
            let row = monitor
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE pid=$1 AND state='active'",
                    &[&pid],
                )
                .await
                .unwrap();
            if row.get::<_, i64>(0) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    monitor
        .query_one("SELECT pg_cancel_backend($1)", &[&pid])
        .await
        .unwrap();
    assert_eq!(
        resumed.unwrap(),
        1,
        "cancelled batch retained a busy connection"
    );
    assert!(
        stopped.is_ok(),
        "cancelled batch SQL kept running on PostgreSQL"
    );
    let next = pool.get().await.unwrap();
    let new_pid: i32 = next
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    assert_ne!(
        pid, new_pid,
        "an interrupted backend must not return to the pool"
    );
    let query = next.query_one("SELECT pg_sleep(0.2), 1::int4", &[]);
    let replay = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let row = monitor.query_one("SELECT COALESCE(bool_or(wait_event='PgSleep'),false) FROM pg_stat_activity WHERE pid=$1", &[&new_pid]).await.unwrap();
                if row.get::<_,bool>(0) { break; }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("replacement query must be running before replaying the old cancel");
        delayed_cancel
            .cancel_query(tokio_postgres::NoTls)
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(query, replay);
    assert_eq!(
        result
            .expect("delayed cancellation affected a replacement query")
            .get::<_, i32>(1),
        1
    );
}

#[tokio::test]
async fn empty_table_keeps_extent_absent_and_serves_an_empty_tile() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "empty").await;
    let pool = make_pool(&dsn).await;
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!("TRUNCATE TABLE \"{}\".empty", guard.name))
        .await
        .unwrap();
    let source = PostgresTableSource::open(pool, cfg_for(&guard.name, "empty"))
        .await
        .unwrap();
    assert!(source.tilejson().bounds.is_none());
    assert!(source.tilejson().center.is_none());
    assert!(source.table_info().bounds.is_none());
    let tile = source
        .get_tile(TileCoord { z: 0, x: 0, y: 0 }, None)
        .await
        .unwrap();
    assert!(tile.data.is_empty());
}

#[tokio::test]
async fn bounds_estimation_warns_only_on_sql_failure() {
    use std::{collections::BTreeMap, fmt::Debug, sync::mpsc};
    use tracing::{Dispatch, Event, Level, field::Field, instrument::WithSubscriber};
    use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

    struct TableWarnings(mpsc::Sender<BTreeMap<&'static str, String>>);

    impl Layer<Registry> for TableWarnings {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
            let meta = event.metadata();
            if meta.target() == "maptile_core::sources::postgres::table"
                && *meta.level() == Level::WARN
            {
                let mut fields = BTreeMap::new();
                event.record(&mut |field: &Field, value: &dyn Debug| {
                    fields.insert(field.name(), format!("{value:?}"));
                });
                self.0.send(fields).unwrap();
            }
        }
    }

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    let pool = make_pool(&dsn).await;
    let table = format!(r#""{}".missing_srid"#, guard.name);
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "CREATE TABLE {table} (geom geometry(Point, 990001));
             CREATE INDEX ON {table} USING gist (geom);"
        ))
        .await
        .unwrap();

    let (sender, warnings) = mpsc::channel();
    let subscriber = Dispatch::new(Registry::default().with(TableWarnings(sender)));
    let open =
        |cfg| PostgresTableSource::open(pool.clone(), cfg).with_subscriber(subscriber.clone());
    let mut cfg = cfg_for(&guard.name, "missing_srid");

    let empty = open(cfg.clone()).await.unwrap();
    assert_eq!(empty.table_info().bounds, None);
    assert_eq!(empty.table_info().derived_min_zoom, None);
    assert!(warnings.try_recv().is_err(), "empty extent should be quiet");

    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "INSERT INTO {table} VALUES (ST_SetSRID(ST_MakePoint(0, 0), 990001))"
        ))
        .await
        .unwrap();

    let failed = open(cfg.clone()).await.unwrap();
    assert_eq!(failed.table_info().bounds, None);
    assert_eq!(failed.table_info().derived_min_zoom, None);
    assert_eq!(failed.tilejson().minzoom, Some(0));
    assert_eq!(
        warnings
            .try_recv()
            .expect("failed extent must log a warning"),
        BTreeMap::from([
            (
                "message",
                "failed to estimate PostGIS table bounds".to_owned()
            ),
            ("schema", format!("{:?}", guard.name)),
            ("table", format!("{:?}", "missing_srid")),
            ("geometry_column", format!("{:?}", "geom")),
            ("sqlstate", format!("{:?}", "XX000")),
        ])
    );
    assert!(warnings.try_recv().is_err(), "expected one warning");

    let bounds = [0.0, 0.0, 1.0, 1.0];
    cfg.bounds = Some(bounds);
    let explicit = open(cfg).await.unwrap();
    assert_eq!(explicit.table_info().bounds, Some(bounds));
    assert_eq!(explicit.table_info().derived_min_zoom, Some(3));
    assert!(
        warnings.try_recv().is_err(),
        "explicit bounds skip estimation"
    );
}

#[tokio::test]
async fn point_table_keeps_its_exact_degenerate_extent() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "point").await;
    let pool = make_pool(&dsn).await;
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "DELETE FROM \"{}\".point WHERE name='b'",
            guard.name
        ))
        .await
        .unwrap();
    let source = PostgresTableSource::open(pool, cfg_for(&guard.name, "point"))
        .await
        .unwrap();
    let bounds = source.tilejson().bounds.unwrap();
    assert_eq!(
        [bounds.left, bounds.bottom, bounds.right, bounds.top],
        [0.0; 4]
    );
}

#[tokio::test]
async fn shutdown_waits_for_cancelled_table_discovery_sql() {
    use common::postgres::{CANCELLATION_WATCHDOG, CancellationGate};
    use maptile_core::{
        cache::{ContentVersion, TileCache},
        control::{CatalogService, DiscoveredDataset, Inventory, TileDriver},
        error::MaptileError,
    };
    use tokio::time::{Instant, timeout};

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let schema = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &schema.name, "input").await;
    let monitor_pool = make_pool(&dsn).await;
    let monitor = monitor_pool.get().await.unwrap();
    let mut gate_owner = monitor_pool.get().await.unwrap();
    let mut gate = CancellationGate::start(&monitor, &dsn).await;
    let pool = make_pool(&gate.dsn).await;
    monitor
        .batch_execute(&format!(
            r#"
            CREATE FUNCTION "{s}".hold_bounds(value geometry) RETURNS geometry LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM pg_advisory_xact_lock({lock_key}, 1);
                RETURN value;
            END $$;
            CREATE VIEW "{s}".discovery AS
                SELECT "{s}".hold_bounds(geom)::geometry(Point,4326) AS geom
                FROM "{s}".input LIMIT 1;
            "#,
            s = schema.name,
            lock_key = gate.lock_key,
        ))
        .await
        .unwrap();
    let config = cfg_for(&schema.name, "discovery");
    let service = Arc::new(CatalogService::new(TileCache::new(4, None, None).unwrap()));
    let locks = gate.hold(&mut gate_owner).await;
    let reconcile = tokio::spawn({
        let service = service.clone();
        async move {
            let inventory = [DiscoveredDataset {
                id: config.id.clone().into(),
                dataset: "postgis:discovery".into(),
                revision: ContentVersion::from_input(b"test"),
            }];
            service
                .catalog()
                .reconcile(0, "postgis", Inventory::Complete(&inventory), |_| {
                    let (pool, config) = (pool.clone(), config.clone());
                    async move {
                        Ok(Arc::new(PostgresTableSource::open(pool, config).await?)
                            as Arc<dyn TileDriver>)
                    }
                })
                .await
        }
    });
    let pid = gate.wait_for_query().await;
    reconcile.abort();
    assert!(
        timeout(CANCELLATION_WATCHDOG, reconcile)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    let release = gate.pause_cancellation(pid).await;
    let mut drain = Box::pin(
        service
            .catalog()
            .shutdown(Instant::now() + CANCELLATION_WATCHDOG),
    );
    assert!(futures_util::poll!(drain.as_mut()).is_pending());
    assert!(matches!(
        service.catalog().shutdown(Instant::now()).await,
        Err(MaptileError::Deadline),
    ));
    release.send(()).unwrap();
    drain.await.unwrap();
    gate.assert_inactive(pid).await;
    locks.commit().await.unwrap();
}

#[tokio::test]
async fn opening_source_leaves_busy_connections_to_tile_queries() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let pool = Arc::new(
        PostgresPool::connect(
            &dsn,
            PoolSettings {
                max_size: 2,
                ..PoolSettings::default()
            },
        )
        .await
        .unwrap(),
    );
    let busy = pool.get().await.unwrap();
    let source = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        PostgresTableSource::open(pool.clone(), cfg_for(&g.name, "t")),
    )
    .await
    .expect("source registration waited for a busy query connection")
    .unwrap();
    let coord = TileCoord {
        z: 8,
        x: 128,
        y: 127,
    };
    let first = source.get_tile(coord, None).await.unwrap();
    assert!(!first.data.is_empty());
    assert_eq!(first.data, source.get_tile(coord, None).await.unwrap().data);
    assert_eq!(
        busy.query_one("SELECT 1::int4", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        1
    );
}

#[tokio::test]
#[ignore = "manual PostgreSQL registration/tiles performance comparison"]
async fn registration_under_tile_load() {
    use std::time::{Duration, Instant};
    let dsn = common::postgres::pg_dsn().expect("DATABASE_URL required for performance comparison");
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let started = Instant::now();
    let pool = Arc::new(
        PostgresPool::connect(
            &dsn,
            PoolSettings {
                max_size: 16,
                pre_warm: true,
                ..PoolSettings::default()
            },
        )
        .await
        .unwrap(),
    );
    let connect_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let source = Arc::new(
        PostgresTableSource::open(pool.clone(), cfg_for(&g.name, "t"))
            .await
            .unwrap(),
    );
    let initial_open_ms = started.elapsed().as_secs_f64() * 1000.0;
    let coord = TileCoord {
        z: 8,
        x: 128,
        y: 127,
    };
    let started = Instant::now();
    assert!(!source.get_tile(coord, None).await.unwrap().data.is_empty());
    let first_tile_ms = started.elapsed().as_secs_f64() * 1000.0;
    futures_util::future::try_join_all((0..16).map(|_| source.get_tile(coord, None)))
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(9));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let source = source.clone();
        let barrier = barrier.clone();
        workers.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut latencies = Vec::new();
            for _ in 0..200 {
                let started = Instant::now();
                assert!(!source.get_tile(coord, None).await.unwrap().data.is_empty());
                latencies.push(started.elapsed().as_secs_f64() * 1000.0);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            latencies
        }));
    }
    barrier.wait().await;
    let started = Instant::now();
    futures_util::future::try_join_all(
        (0..12).map(|_| PostgresTableSource::open(pool.clone(), cfg_for(&g.name, "t"))),
    )
    .await
    .unwrap();
    let registration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut latencies = Vec::new();
    for worker in workers {
        latencies.extend(worker.await.unwrap());
    }
    latencies.sort_by(f64::total_cmp);
    println!(
        "PERF {}",
        serde_json::json!({
            "pool_size":16,"registrations":12,"workers":8,"tile_requests":latencies.len(),
            "connect_ms":connect_ms,"initial_open_ms":initial_open_ms,"first_tile_ms":first_tile_ms,
            "ready_first_tile_ms":connect_ms+initial_open_ms+first_tile_ms,"registration_ms":registration_ms,
            "tile_p50_ms":latencies[latencies.len()/2],
            "tile_p95_ms":latencies[latencies.len()*95/100],
            "tile_p99_ms":latencies[latencies.len()*99/100],
            "tile_max_ms":latencies.last()
        })
    );
}

#[tokio::test]
async fn edited_revision_bypasses_old_tiles_and_rediscovers_fields() {
    use maptile_core::{
        cache::TileCache,
        control::CatalogService,
        service::{ReadTarget, TileStack},
        sources::mvt,
    };

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let pool = make_pool(&dsn).await;
    let old = PostgresTableSource::open(pool.clone(), cfg_for(&g.name, "t"))
        .await
        .unwrap()
        .with_edit_revision(Some("before".into()));
    let engine = Arc::new(CatalogService::new(TileCache::new(1, None, None).unwrap()));
    let stack = TileStack::builder(engine.clone()).build();
    let mut update = engine.catalog().update();
    update.put(Arc::new(old)).unwrap();
    engine.catalog().publish(update).unwrap();
    let old_snapshot = engine.catalog().snapshot();
    let old_revision = old_snapshot.describe("t").unwrap().revision;
    let request = ReadTarget::new("t", "public").at(TileCoord {
        z: 8,
        x: 128,
        y: 127,
    });
    let before = stack.read(request).await.unwrap();
    let before = before.tile().unwrap();
    let conn = pool.get().await.unwrap();
    conn.batch_execute(&format!(
        "ALTER TABLE \"{schema}\".t ADD COLUMN extra text;
         UPDATE \"{schema}\".t SET extra='new';
         ALTER TABLE \"{schema}\".t DROP COLUMN name",
        schema = g.name,
    ))
    .await
    .unwrap();
    drop(conn);
    let cached = stack.read(request).await.unwrap();
    assert_eq!(cached.tile().unwrap().data, before.data);

    let fresh = PostgresTableSource::open(pool, cfg_for(&g.name, "t"))
        .await
        .unwrap()
        .with_edit_revision(Some("after".into()));
    let mut update = engine.catalog().update();
    update.put(Arc::new(fresh)).unwrap();
    engine.catalog().publish(update).unwrap();
    let new_snapshot = engine.catalog().snapshot();
    let descriptor = new_snapshot.describe("t").unwrap();
    assert_ne!(descriptor.revision, old_revision);
    assert_eq!(
        descriptor.tilejson.other.get("mapseek_revision"),
        Some(&serde_json::json!("after"))
    );
    let fields = &descriptor.tilejson.vector_layers.as_ref().unwrap()[0].fields;
    assert!(fields.contains_key("extra"));
    assert!(!fields.contains_key("name"));
    let after = stack.read(request).await.unwrap();
    let after = after.tile().unwrap();
    assert_ne!(before.data, after.data);
    let tile = mvt::decode(&after.data).unwrap();
    let layer = &tile.layers[0];
    assert!(layer.keys.iter().any(|key| key == "extra"));
    assert!(!layer.keys.iter().any(|key| key == "name"));
    assert!(
        layer
            .values
            .iter()
            .any(|value| value.string_value.as_deref() == Some("new"))
    );
}

#[tokio::test]
async fn catalog_composites_merge_live_postgis_layers() {
    use maptile_core::{
        cache::TileCache,
        control::{CatalogService, CompositeDeclaration, DuplicateLayer, MemberFailurePolicy},
        service::{ReadTarget, TileStack},
        sources::mvt,
    };
    use std::collections::BTreeMap;

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let schema = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &schema.name, "roads").await;
    create_simple_table(&dsn, &schema.name, "buildings").await;
    let pool = make_pool(&dsn).await;
    let roads = PostgresTableSource::open(
        pool.clone(),
        PostgresTableConfig::new("roads", &schema.name, "roads"),
    )
    .await
    .unwrap();
    let buildings = PostgresTableSource::open(
        pool,
        PostgresTableConfig::new("buildings", &schema.name, "buildings"),
    )
    .await
    .unwrap();
    let engine = Arc::new(CatalogService::new(TileCache::new(4, None, None).unwrap()));
    let stack = TileStack::builder(engine.clone()).build();
    let lazy = CompositeDeclaration {
        id: "lazy".into(),
        members: vec!["roads".into(), "buildings".into()],
        lazy: true,
        duplicate_layer: DuplicateLayer::Error,
        failure_policy: MemberFailurePolicy::FailFast,
    };
    let mut update = engine.catalog().update();
    update.put(Arc::new(roads)).unwrap();
    update.composite(lazy.clone()).unwrap();
    engine.catalog().publish(update).unwrap();

    let coord = TileCoord {
        z: 8,
        x: 128,
        y: 127,
    };
    let read_layers = |id: &'static str| {
        let stack = &stack;
        async move {
            let result = stack
                .read(ReadTarget::new(id, "public").at(coord))
                .await
                .unwrap();
            mvt::decode(&result.tile().unwrap().data)
                .unwrap()
                .layers
                .into_iter()
                .map(|layer| (layer.name, layer.features.len()))
                .collect::<BTreeMap<_, _>>()
        }
    };
    assert_eq!(
        read_layers("lazy").await,
        BTreeMap::from([("roads".to_owned(), 2)])
    );

    let mut update = engine.catalog().update();
    update.put(Arc::new(buildings)).unwrap();
    update
        .composite(CompositeDeclaration {
            id: "eager".into(),
            lazy: false,
            ..lazy
        })
        .unwrap();
    engine.catalog().publish(update).unwrap();
    let expected = BTreeMap::from([("roads".to_owned(), 2), ("buildings".to_owned(), 2)]);
    assert_eq!(read_layers("lazy").await, expected);
    assert_eq!(read_layers("eager").await, expected);
}

#[tokio::test]
async fn versionless_table_reads_committed_edits_without_republishing() {
    use maptile_core::{
        cache::{CacheZoomRange, TileCache},
        control::CatalogService,
        service::{ReadTarget, TileStack},
    };

    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "live").await;
    let pool = make_pool(&dsn).await;
    let mut config = cfg_for(&guard.name, "live");
    config.cache_zoom = Some(CacheZoomRange::default());
    let source = Arc::new(
        PostgresTableSource::open(pool.clone(), config)
            .await
            .unwrap(),
    );
    let engine = Arc::new(CatalogService::new(TileCache::new(4, None, None).unwrap()));
    let mut update = engine.catalog().update();
    update.put(source.clone()).unwrap();
    engine.catalog().publish(update).unwrap();
    let stack = TileStack::builder(engine).build();
    let request = ReadTarget::new("t", "public").at(TileCoord {
        z: 8,
        x: 128,
        y: 127,
    });
    let original = stack
        .read(request)
        .await
        .unwrap()
        .tile()
        .unwrap()
        .data
        .clone();

    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "UPDATE \"{}\".live SET name = 'edited'",
            guard.name
        ))
        .await
        .unwrap();
    let updated = stack.read(request).await.unwrap();
    let updated = &updated.tile().unwrap().data;
    assert_ne!(*updated, original);
    assert_eq!(
        *updated,
        source.get_tile(request.coord, None).await.unwrap().data
    );
}

#[tokio::test]
async fn projection_and_coverage_hints_partition_the_same_edit_revision() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "t").await;
    let pool = make_pool(&dsn).await;
    let mut cfg = cfg_for(&guard.name, "t");
    cfg.properties = Some(vec!["name".into()]);
    let all = PostgresTableSource::open(pool.clone(), cfg.clone())
        .await
        .unwrap()
        .with_edit_revision(Some("same-revision".into()));
    cfg.properties = Some(Vec::new());
    let projected = PostgresTableSource::open(pool.clone(), cfg.clone())
        .await
        .unwrap()
        .with_edit_revision(Some("same-revision".into()));
    assert_ne!(all.content_version(), projected.content_version());
    cfg.bounds = Some([-180.0, -85.0, 180.0, 85.0]);
    let coverage = PostgresTableSource::open(pool, cfg)
        .await
        .unwrap()
        .with_edit_revision(Some("same-revision".into()));
    assert_ne!(coverage.content_version(), projected.content_version());
}

#[tokio::test]
async fn auto_discovers_geometry_column_and_srid() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "t"))
        .await
        .unwrap();
    let info = src.table_info();
    assert_eq!(info.geometry_column, "geom");
    assert_eq!(info.srid, 4326);
    assert!(info.has_spatial_index);
}

#[tokio::test]
async fn auto_discovers_properties_excluding_geometry() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "t"))
        .await
        .unwrap();
    let info = src.table_info();
    assert!(info.properties.contains(&"id".to_string()));
    assert!(info.properties.contains(&"name".to_string()));
    assert!(!info.properties.contains(&"geom".to_string()));
}

#[tokio::test]
async fn open_fails_when_no_geometry_column() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    let (client, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute(&format!(r#"CREATE TABLE "{}"."plain" (id int)"#, g.name))
        .await
        .unwrap();
    let res = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "plain")).await;
    assert!(matches!(
        res,
        Err(maptile_core::error::MaptileError::Config(_))
    ));
}

#[tokio::test]
async fn open_fails_when_multiple_geometry_columns_unspecified() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    let (client, conn) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute(&format!(
            r#"CREATE TABLE "{}"."dual" (
                 id int,
                 g1 geometry(Point, 4326),
                 g2 geometry(Point, 4326)
               )"#,
            g.name
        ))
        .await
        .unwrap();
    let res = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "dual")).await;
    assert!(matches!(
        res,
        Err(maptile_core::error::MaptileError::Config(_))
    ));
}

// installs_tile_function_in_function_schema test removed —
// PostgresTableSource no longer creates plpgsql tile functions
// (spec D5/D6 inline filter cutover).

#[tokio::test]
async fn serves_basic_tile() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "t"))
        .await
        .unwrap();
    // Use a zoom above the advertised derived minimum for this small dataset.
    let resp = src
        .get_tile(
            TileCoord {
                z: 8,
                x: 128,
                y: 127,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!resp.data.is_empty());
}

#[tokio::test]
async fn supports_filter_but_rejects_generic_url_query() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "t"))
        .await
        .unwrap();
    assert!(!src.supports_url_query());
    assert!(src.supports_filter());
}

#[tokio::test]
async fn bounds_override_takes_precedence_over_auto() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let mut cfg = cfg_for(&g.name, "t");
    cfg.bounds = Some([-180.0, -85.0, 180.0, 85.0]);
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg)
        .await
        .unwrap();
    let bounds = src.tilejson().bounds.expect("bounds in tilejson");
    assert_eq!(bounds.left, -180.0);
    assert_eq!(bounds.right, 180.0);
}

// drop_function_on_close test removed — PostgresTableSource no longer
// installs a per-source plpgsql tile function (spec D5/D6 single-shot
// cutover to inline filter SQL).

#[tokio::test]
async fn cloned_table_source_serves_same_tile_and_revision() {
    let dsn = match common::postgres::pg_dsn() {
        Some(d) => d,
        None => return,
    };
    let g = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &g.name, "t").await;
    let src = PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&g.name, "t"))
        .await
        .unwrap();
    // Use a zoom above the advertised derived minimum for this small dataset.
    let cloned = src.clone();
    let r1 = src
        .get_tile(
            TileCoord {
                z: 8,
                x: 128,
                y: 127,
            },
            None,
        )
        .await
        .unwrap();
    let r2 = cloned
        .get_tile(
            TileCoord {
                z: 8,
                x: 128,
                y: 127,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!r1.data.is_empty());
    assert_eq!(r1.data, r2.data);
    assert_eq!(src.content_version(), cloned.content_version());
}

#[tokio::test]
async fn buffered_boundary_point_survives_single_batch_and_filtered_reads() {
    use maptile_core::{
        filter::parse_cql2,
        sources::{TileQuery, mvt},
    };
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let pool = make_pool(&dsn).await;
    let xyz = TileCoord {
        z: 8,
        x: 127,
        y: 127,
    };
    let filter = parse_cql2("id = 1").unwrap();
    for srid in [4326, 3857] {
        let guard = common::postgres::SchemaGuard::create(&dsn).await;
        pool.get().await.unwrap().batch_execute(&format!(r#"
            CREATE TABLE "{}".edge (id int, geom geometry(Point,{srid}));
            INSERT INTO "{}".edge VALUES (1, ST_Transform(ST_SetSRID(ST_MakePoint(0.001,0.1),4326),{srid}));
        "#,guard.name,guard.name)).await.unwrap();
        let config = cfg_for(&guard.name, "edge");
        let source = PostgresTableSource::open(pool.clone(), config.clone())
            .await
            .unwrap()
            .with_allowed_columns(std::collections::HashSet::from(["id".into()]));
        assert_eq!(source.table_info().derived_min_zoom, Some(0));
        for query in [
            None,
            Some(TileQuery {
                filter: Some(&filter),
                ..Default::default()
            }),
            Some(TileQuery {
                bbox: Some([-1.0, -1.0, 1.0, 1.0]),
                ..Default::default()
            }),
        ] {
            let single = source.get_tile(xyz, query.as_ref()).await.unwrap();
            let bytes =
                maptile_core::transport::decode(&single.data, single.info.encoding).unwrap();
            let tile = mvt::decode(&bytes).unwrap();
            assert_eq!(tile.layers.len(), 1, "SRID {srid}, query {query:?}");
            assert_eq!(tile.layers[0].features.len(), 1);
            let batch = source
                .read_tile_batch(&[xyz, xyz], query.as_ref())
                .await
                .unwrap();
            assert_eq!(batch.len(), 2);
            assert!(batch.iter().all(|tile| tile.data == bytes));
        }
        let mut small = config;
        small.bounds = Some([0.001, 0.1, 0.002, 0.101]);
        let source = PostgresTableSource::open(pool.clone(), small)
            .await
            .unwrap();
        assert!(source.tilejson().minzoom.unwrap() > xyz.z);
        assert!(source.get_tile(xyz, None).await.unwrap().data.is_empty());
        assert!(
            source.read_tile_batch(&[xyz], None).await.unwrap()[0]
                .data
                .is_empty()
        );
    }
}

#[tokio::test]
async fn invalid_requests_are_rejected_before_table_sql_or_zoom_shortcuts() {
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "validation").await;
    let source =
        PostgresTableSource::open(make_pool(&dsn).await, cfg_for(&guard.name, "validation"))
            .await
            .unwrap();
    common::postgres::assert_invalid_tile_requests(&source, None).await;
}

#[tokio::test]
async fn finite_reversed_bbox_retains_postgis_envelope_semantics() {
    use maptile_core::sources::{TileQuery, mvt};
    let Some(dsn) = common::postgres::pg_dsn() else {
        return;
    };
    let guard = common::postgres::SchemaGuard::create(&dsn).await;
    create_simple_table(&dsn, &guard.name, "envelope").await;
    let mut config = cfg_for(&guard.name, "envelope");
    config.minzoom = Some(0);
    let source = PostgresTableSource::open(make_pool(&dsn).await, config)
        .await
        .unwrap();
    let xyz = TileCoord { z: 0, x: 0, y: 0 };
    let query = TileQuery {
        bbox: Some([170.0, -10.0, -170.0, 10.0]),
        ..Default::default()
    };
    let single = source.get_tile(xyz, Some(&query)).await.unwrap();
    assert_eq!(
        mvt::decode(&single.data).unwrap().layers[0].features.len(),
        2
    );
    let batch = source.read_tile_batch(&[xyz], Some(&query)).await.unwrap();
    assert_eq!(batch[0].data, single.data);
}
