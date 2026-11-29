use maptile_core::sources::TileCoord;
use pmtiles::{Compression, PmTilesWriter, TileId, TileType};

pub fn leaf_archive(first_id: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = PmTilesWriter::new(TileType::Mvt)
        .tile_compression(Compression::None)
        .internal_compression(Compression::None)
        .metadata(r#"{"name":"leaves","vector_layers":[{"id":"leaves","fields":{}}]}"#)
        .create(std::io::Cursor::new(&mut bytes))
        .unwrap();
    for row in 0u64..5_000 {
        writer
            .add_tile(
                TileId::new(first_id + row).unwrap().into(),
                &row.to_le_bytes(),
            )
            .unwrap();
    }
    writer.finalize().unwrap();
    assert_ne!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 0);
    bytes
}

pub fn coord(id: u64) -> TileCoord {
    let coord: pmtiles::TileCoord = TileId::new(id).unwrap().into();
    TileCoord {
        z: coord.z(),
        x: coord.x(),
        y: coord.y(),
    }
}
