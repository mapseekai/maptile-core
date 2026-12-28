use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, Once},
};

use tracing::{
    Id,
    field::{Field, Visit},
    span::{Attributes, Record},
};
use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

#[derive(Debug, Default)]
struct Fields(BTreeMap<&'static str, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

#[derive(Debug)]
struct Trace {
    path: Vec<&'static str>,
    fields: Fields,
}

#[derive(Clone, Debug, Default)]
pub struct Traces(Arc<Mutex<Vec<Trace>>>);

impl Traces {
    pub fn subscribe(&self) -> tracing::subscriber::DefaultGuard {
        // Parallel tests may register a callsite before the scoped subscriber sees it.
        static DEFAULT: Once = Once::new();
        DEFAULT.call_once(|| {
            let _ = tracing::subscriber::set_global_default(
                tracing::subscriber::NoSubscriber::default(),
            );
        });
        tracing::subscriber::set_default(Registry::default().with(self.clone()))
    }

    pub fn count(&self, path: &[&str], fields: &[(&str, &str)]) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|trace| {
                trace.path.ends_with(path)
                    && fields.iter().all(|(key, value)| {
                        trace
                            .fields
                            .0
                            .get(key)
                            .is_some_and(|actual| actual == value)
                    })
            })
            .count()
    }
}

impl Layer<Registry> for Traces {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, Registry>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(Trace {
            path: vec![event.metadata().name()],
            fields,
        });
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, Registry>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        ctx.span(id).unwrap().extensions_mut().insert(fields);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, Registry>) {
        let span = ctx.span(id).unwrap();
        values.record(span.extensions_mut().get_mut::<Fields>().unwrap());
    }

    fn on_close(&self, id: Id, ctx: Context<'_, Registry>) {
        let span = ctx.span(&id).unwrap();
        let path = span
            .scope()
            .from_root()
            .map(|ancestor| ancestor.name())
            .collect();
        let fields = span.extensions_mut().remove::<Fields>().unwrap();
        self.0.lock().unwrap().push(Trace { path, fields });
    }
}
