//! Raster Style 3.0 documents, shared by all raster sources.

#[cfg(all(feature = "raster", any(feature = "postgres", test)))]
pub(crate) mod pipeline;
pub mod resolve;

pub use raster_style::Style as RasterStyle;
pub use resolve::EffectiveStyle;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RasterOutputFormat {
    Png,
    Webp,
    Jpeg,
}

impl From<RasterOutputFormat> for crate::sources::TileFormat {
    fn from(format: RasterOutputFormat) -> Self {
        match format {
            RasterOutputFormat::Png => Self::Png,
            RasterOutputFormat::Webp => Self::Webp,
            RasterOutputFormat::Jpeg => Self::Jpeg,
        }
    }
}
