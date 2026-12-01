use super::RasterOutputFormat;

/// A validated Raster Style document with its canonical JSON for tile cache keys.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectiveStyle {
    raster_style: raster_style::Style,
    raster_json: String,
}

impl EffectiveStyle {
    pub fn from_raster_style(document: raster_style::Style) -> Result<Self, raster_style::Error> {
        document.require_extension_support(&[
            raster_style::TILE_SCHEMA_URL,
            raster_style::MOSAIC_SCHEMA_URL,
        ])?;
        Ok(Self {
            raster_json: document.to_json()?,
            raster_style: document,
        })
    }

    /// Tile edge length in pixels, defaulting to 256.
    #[must_use]
    pub fn tile_size(&self) -> u32 {
        self.raster_style.as_value()["raster:tile"]["tilesize"]
            .as_f64()
            .unwrap_or(256.0) as u32
    }

    /// Output format declared by the document, defaulting to PNG.
    #[must_use]
    pub fn format(&self) -> RasterOutputFormat {
        match self.raster_style.as_value()["raster:tile"]["format"].as_str() {
            Some("jpeg") => RasterOutputFormat::Jpeg,
            Some("webp") => RasterOutputFormat::Webp,
            _ => RasterOutputFormat::Png,
        }
    }

    pub fn raster_style(&self) -> &raster_style::Style {
        &self.raster_style
    }

    pub(crate) fn canonical_bytes(&self) -> Vec<u8> {
        let mut bytes = b"mapseek:raster-style:3.0\0".to_vec();
        bytes.extend_from_slice(self.raster_json.as_bytes());
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_rescale_ranges_before_rendering() {
        let mut value = serde_json::json!({
            "version": "3.0", "renderer": {"type": "gray", "bidx": [1]},
            "stretch": {"method": "linear", "rescale": [[0, 255]]}
        });
        let document = raster_style::Style::from_value(value.clone()).unwrap();
        EffectiveStyle::from_raster_style(document).unwrap();
        for ranges in [
            serde_json::json!([]),
            serde_json::json!([[10, 0]]),
            serde_json::json!([[1, 1]]),
            serde_json::json!([[0, f64::INFINITY]]),
            serde_json::json!([[f64::NAN, 1]]),
        ] {
            value["stretch"]["rescale"] = ranges;
            assert!(raster_style::Style::from_value(value.clone()).is_err());
        }
    }

    #[test]
    fn rejects_invalid_renderer_colors_without_a_transparent_fallback() {
        let mut value = serde_json::json!({
            "version": "3.0", "renderer": {"type": "single_color", "bidx": [1], "color": "#008333"}
        });
        let document = raster_style::Style::from_value(value.clone()).unwrap();
        EffectiveStyle::from_raster_style(document).unwrap();
        for color in ["not-a-color", "#12345", "#zzzzzz"] {
            value["renderer"]["color"] = serde_json::json!(color);
            assert!(raster_style::Style::from_value(value.clone()).is_err());
        }
    }

    #[test]
    fn rejects_incomplete_extensions_and_reads_official_tile_metadata() {
        let unknown = raster_style::Style::from_json(r#"{"version":"3.0","renderer":{"type":"gray","bidx":[1]},"extensions":["https://example.test/unknown/v1/schema.json"],"custom:value":1}"#).unwrap();
        assert!(EffectiveStyle::from_raster_style(unknown).is_err());
        let document = raster_style::Style::from_value(serde_json::json!({
            "version": "3.0", "extensions": [raster_style::TILE_SCHEMA_URL],
            "renderer": {"type": "gray", "bidx": [1]},
            "raster:tile": {"format": "webp", "lossless": true, "tilesize": 512}
        }))
        .unwrap();
        let style = EffectiveStyle::from_raster_style(document).unwrap();
        assert_eq!(style.tile_size(), 512);
        assert_eq!(style.format(), RasterOutputFormat::Webp);
    }

    #[test]
    fn tile_metadata_defaults_apply_to_each_missing_property() {
        use RasterOutputFormat::{Jpeg, Png};

        for (tile, expected) in [
            (None, (256, Png)),
            (Some(serde_json::json!({"format": "jpeg"})), (256, Jpeg)),
            (Some(serde_json::json!({"tilesize": 64})), (64, Png)),
        ] {
            let mut document = serde_json::json!({
                "version": "3.0", "renderer": {"type": "gray", "bidx": [1]}
            });
            if let Some(tile) = tile {
                document["extensions"] = serde_json::json!([raster_style::TILE_SCHEMA_URL]);
                document["raster:tile"] = tile;
            }
            let style = EffectiveStyle::from_raster_style(
                raster_style::Style::from_value(document).unwrap(),
            )
            .unwrap();
            assert_eq!((style.tile_size(), style.format()), expected);
        }
    }
}
