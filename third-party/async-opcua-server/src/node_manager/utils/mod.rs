/// Original-domain callback allocation and lifecycle authority.
pub(crate) mod callback_registry;
mod operations;
pub(crate) mod result;
mod sync_sampler;

pub use operations::get_namespaces_for_user;
pub(crate) use result::{consume_results, IntoResult};
pub use sync_sampler::SyncSampler;
