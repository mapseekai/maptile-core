//! Prometheus metrics primitives. Behind cargo feature `metrics`.
//!
//! Exposes two `IntCounterVec`s following martin-core's metric topology
//! but in the `maptile_*` namespace:
//!
//! - [`CACHE_REQUESTS_TOTAL`]: lookups for caches keyed without a zoom
//!   dimension (such as style lookups), labeled by `cache` and `result`.
//! - [`TILE_CACHE_REQUESTS_TOTAL`]: lookups for caches keyed by tile
//!   coordinates, with a `zoom` label. Counts each online [`crate::service::TileStack`]
//!   cache lookup and each successful [`crate::cache::TileCache::get_or_insert`] call.
//!
//! Metrics attempt registration with the default Prometheus registry on first access.
//! If a collector conflicts, the library logs a warning and keeps counting locally.
//! Successfully registered counters are available via `prometheus::default_registry()`.

use std::sync::LazyLock;

use prometheus::{IntCounterVec, Opts};

/// Cache lookups without a zoom dimension.
///
/// Labels:
/// - `cache`: cache identifier (for example `"style"`)
/// - `result`: `"hit"` | `"miss"`
pub static CACHE_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_counter_vec(
        "maptile_cache_requests_total",
        "maptile-core cache lookups, labeled by cache type and hit/miss result",
        &["cache", "result"],
    )
});

/// Cache lookups WITH zoom dimension.
///
/// Labels:
/// - `cache`: cache type (e.g. "tile", "pmtiles_directory")
/// - `result`: "hit" | "miss"
/// - `zoom`: pre-rendered string from [`ZOOM_LABELS`]
pub static TILE_CACHE_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_counter_vec(
        "maptile_tile_cache_requests_total",
        "maptile-core tile-coordinate cache lookups, labeled by cache type, hit/miss result, and zoom",
        &["cache", "result", "zoom"],
    )
});

pub(crate) fn register_counter_vec(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
    let counter = IntCounterVec::new(Opts::new(name, help), labels)
        .expect("built-in Prometheus counter definitions are valid");
    if let Err(error) = prometheus::register(Box::new(counter.clone())) {
        tracing::warn!(metric = name, %error, "Prometheus counter was not registered");
    }
    counter
}

/// Pre-rendered zoom labels indexed by zoom level (0..=30).
/// `with_label_values` requires `&str`, so keeping these as static
/// strings avoids a `format!` per lookup.
pub const ZOOM_LABELS: [&str; 31] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16",
    "17", "18", "19", "20", "21", "22", "23", "24", "25", "26", "27", "28", "29", "30",
];

pub(crate) fn record_tile_cache_lookup(zoom: u8, hit: bool) {
    let result = if hit { "hit" } else { "miss" };
    let zoom = ZOOM_LABELS
        .get(usize::from(zoom))
        .copied()
        .unwrap_or("other");
    TILE_CACHE_REQUESTS_TOTAL
        .with_label_values(&["tile", result, zoom])
        .inc();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_metrics_are_scraped_by_default() {
        CACHE_REQUESTS_TOTAL
            .with_label_values(&["test", "hit"])
            .inc();
        TILE_CACHE_REQUESTS_TOTAL
            .with_label_values(&["test", "hit", "0"])
            .inc();
        let families = prometheus::gather();
        for name in [
            "maptile_cache_requests_total",
            "maptile_tile_cache_requests_total",
        ] {
            assert!(families.iter().any(|family| family.name() == name));
        }
    }

    #[test]
    fn zoom_labels_indexable_up_to_30() {
        assert_eq!(ZOOM_LABELS[0], "0");
        assert_eq!(ZOOM_LABELS[14], "14");
        assert_eq!(ZOOM_LABELS[30], "30");
        assert_eq!(ZOOM_LABELS.len(), 31);
    }
}
