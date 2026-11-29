use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};

use tokio::sync::OnceCell;
use tracing::{Instrument, instrument::WithSubscriber};

use super::{TileCache, TileCacheKey};
use crate::{core::response::TileOutcome, error::MaptileResult, sources::TileResponse};

#[derive(Clone, Eq, Hash, PartialEq)]
struct FlightKey {
    tile: TileCacheKey,
    generation: u64,
}
type FlightTable = Mutex<HashMap<FlightKey, Weak<Flight>>>;
#[derive(Default)]
pub(crate) struct Flights(Arc<FlightTable>);
struct Flight {
    table: Weak<FlightTable>,
    key: FlightKey,
    result: Shared<BoxFuture<'static, MaptileResult<FlightResult>>>,
    cached: OnceCell<()>,
}

#[derive(Clone)]
enum FlightResult {
    Cached(TileResponse),
    Loaded(TileOutcome),
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade()
            && let Ok(mut table) = table.lock()
            && table
                .get(&self.key)
                .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), self))
        {
            table.remove(&self.key);
        }
    }
}

impl Flights {
    pub(crate) async fn get_or_fill(
        &self,
        cache: &TileCache,
        tile: TileCacheKey,
        generation: u64,
        populate_cache: bool,
        load: impl FnOnce() -> BoxFuture<'static, MaptileResult<TileOutcome>>,
    ) -> MaptileResult<TileOutcome> {
        let key = FlightKey {
            tile: tile.clone(),
            generation,
        };
        let parent = tracing::Span::current();
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        let (flight, coalesced) = self.join(key, || {
            let cache = cache.clone();
            let tile = tile.clone();
            let load = load();
            let fill = async move {
                if let Some(hit) = cache.lookup(&tile, populate_cache).await {
                    return Ok(FlightResult::Cached(hit.into_validated().await?));
                }
                load.await.map(FlightResult::Loaded)
            };
            // A later waiter may poll the shared fill after its original caller leaves.
            async move {
                let span = tracing::debug_span!(parent: &parent, "tile.fill");
                fill.instrument(if span.is_disabled() { parent } else { span })
                    .await
            }
            .with_subscriber(subscriber)
            .boxed()
        });
        let wait = tracing::debug_span!(
            "tile.flight",
            source_id = tile.source_id.as_ref(),
            z = tile.z,
            x = tile.x,
            y = tile.y,
            generation,
            coalesced
        );
        match flight.result.clone().instrument(wait).await? {
            FlightResult::Cached(hit) => Ok(TileOutcome::Present(hit)),
            FlightResult::Loaded(outcome) => {
                if populate_cache && let TileOutcome::Present(loaded) = &outcome {
                    // Any online waiter can admit the result, including when export started the read.
                    flight
                        .cached
                        .get_or_init(|| cache.insert_validated(tile, loaded.clone()))
                        .await;
                }
                Ok(outcome)
            }
        }
    }

    fn join(
        &self,
        key: FlightKey,
        fill: impl FnOnce() -> BoxFuture<'static, MaptileResult<FlightResult>>,
    ) -> (Arc<Flight>, bool) {
        let mut table = self.0.lock().expect("flight table mutex poisoned");
        if let Some(active) = table.get(&key).and_then(Weak::upgrade) {
            return (active, true);
        }
        let flight = Arc::new(Flight {
            table: Arc::downgrade(&self.0),
            key: key.clone(),
            result: fill().shared(),
            cached: OnceCell::new(),
        });
        table.insert(key, Arc::downgrade(&flight));
        (flight, false)
    }
}
