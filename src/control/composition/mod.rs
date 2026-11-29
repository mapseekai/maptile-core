//! Composite MVT source declarations, graph compilation, and execution limits.

mod compile;
mod read;
#[cfg(test)]
#[path = "../../../tests/control/composition.rs"]
mod tests;

use std::sync::Arc;

pub use composite_mvt::DuplicateLayer;
use composite_mvt::MvtComposer;
use tokio::sync::Semaphore;

use super::{SourceDescriptor, lifecycle::SourceSlot};
use crate::error::{MaptileError, MaptileResult};
pub(super) use compile::compile_graph;

/// Policy governing leaf read failures inside a composite source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemberFailurePolicy {
    /// Fail the composite read as soon as any required leaf fails.
    #[default]
    FailFast,
    /// Omit transient member failures and return a partial outcome when possible.
    SkipTransient,
}

/// Declarative composite source linking multiple child MVT sources.
#[derive(Clone, Debug)]
pub struct CompositeDeclaration {
    pub id: Arc<str>,
    pub members: Vec<Arc<str>>,
    pub lazy: bool,
    pub duplicate_layer: DuplicateLayer,
    pub failure_policy: MemberFailurePolicy,
}

/// Depth, leaf-count, concurrency, and memory bounds for composite evaluation.
#[derive(Clone, Copy, Debug)]
pub struct CompositeLimits {
    pub max_depth: usize,
    pub max_leaves: usize,
    /// Maximum concurrent leaf reads in one request, including layer validation.
    pub max_concurrency: usize,
    pub max_compressed_bytes: usize,
    pub max_decoded_bytes: usize,
    /// Maximum total byte reservations for encoded inputs, decoded payloads and composed output.
    /// Decoding rechecks admission before retaining its output. Codec state and temporary
    /// parser allocations use additional memory.
    pub max_work_bytes: usize,
}
impl Default for CompositeLimits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_leaves: 128,
            max_concurrency: 8,
            max_compressed_bytes: 16 * 1024 * 1024,
            max_decoded_bytes: 16 * 1024 * 1024,
            max_work_bytes: 64 * 1024 * 1024,
        }
    }
}

impl CompositeLimits {
    /// Validate that every configured limit is within supported bounds.
    ///
    /// # Errors
    ///
    /// Returns [`MaptileError::Config`] when any bound is zero or exceeds its limit.
    pub fn validate(&self) -> MaptileResult<()> {
        if self.max_depth == 0
            || self.max_depth > 64
            || self.max_leaves == 0
            || self.max_concurrency == 0
            || self.max_concurrency > Semaphore::MAX_PERMITS
            || self.max_decoded_bytes == 0
            || self.max_compressed_bytes == 0
            || self.max_work_bytes == 0
        {
            return Err(MaptileError::Config("invalid composite limits".into()));
        }
        Ok(())
    }
}

#[derive(Clone)]
enum Member {
    Source(Arc<SourceSlot>),
    Composite(Arc<CompiledComposite>),
}
impl Member {
    fn descriptor(&self) -> &SourceDescriptor {
        match self {
            Self::Source(s) => s.descriptor(),
            Self::Composite(c) => c.descriptor(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CompiledComposite {
    descriptor: SourceDescriptor,
    leaves: Box<[Arc<SourceSlot>]>,
    members: Box<[Member]>,
    composer: Option<Arc<MvtComposer>>,
    policy: MemberFailurePolicy,
}
impl CompiledComposite {
    pub(super) fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }
    pub(super) fn leaves(&self) -> &[Arc<SourceSlot>] {
        &self.leaves
    }
}
