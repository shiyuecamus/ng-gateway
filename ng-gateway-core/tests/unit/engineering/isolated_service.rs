//! Construct the regular service over the caller's private installation.
use super::EngineeringService;
use crate::{
    configuration::{publication::PreparedPublication, ConfigurationCoordinator},
    request_input_fixture,
};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::{
        engineering::{BrowsePage, BrowseRequest, MappingPreview, MappingRequest},
        engineering_goose::{SourcePlan, SourceRequest},
        engineering_publication::PublicationRequest,
    },
    error::{engineering::EngineeringError, NGResult},
    lifecycle::StartupContext,
    ports::{
        engineering::{Engineering, EngineeringOutput},
        engineering_publication::{EngineeringAssetReader, EngineeringCaptureStore},
    },
    settings::EngineeringSettings,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::engineering::AssetDigest;
use std::{
    sync::Arc,
    time::{Duration, Instant as TimeInstant},
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

impl EngineeringService {
    /// Isolated service fixtures have no running process to supply the startup witness.
    pub(crate) async fn new(
        settings: EngineeringSettings,
        asset_reader: Arc<dyn EngineeringAssetReader>,
        capture_store: Arc<dyn EngineeringCaptureStore>,
        runtime: Handle,
        authentication: Arc<dyn AuthenticationAuthority>,
        original: ByteBudget,
    ) -> NGResult<Arc<Self>> {
        let startup = StartupContext {
            deadline: TimeInstant::now() + Duration::from_secs(60),
            cancellation: CancellationToken::new().into(),
        };
        Self::prepare(
            &startup,
            settings,
            asset_reader,
            capture_store,
            runtime,
            authentication,
            original,
        )
        .await
    }

    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn compile_mapping_fixture(
        &self,
        digest: AssetDigest,
        request: MappingRequest,
    ) -> NGResult<EngineeringOutput<MappingPreview>> {
        let input = request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::compile_mapping(self, digest, input)
            .await
            .into_parts()
            .value
    }
    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn browse_fixture(
        &self,
        digest: AssetDigest,
        request: BrowseRequest,
    ) -> NGResult<EngineeringOutput<BrowsePage>> {
        let input = request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::browse(self, digest, input)
            .await
            .into_parts()
            .value
    }

    /// Bind the actual typed receiver to the fixture's existing original process domain.
    pub(crate) async fn plan_goose_source_fixture(
        &self,
        request: SourceRequest,
    ) -> NGResult<EngineeringOutput<SourcePlan>> {
        let input = request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        Engineering::plan_goose_source(self, input)
            .await
            .into_parts()
            .value
    }
    /// Exercise real preparation ownership without constructing a synthetic HTTP transport.
    pub(crate) async fn prepare_publication_fixture(
        &self,
        digest: AssetDigest,
        request: PublicationRequest,
        coordinator: Arc<ConfigurationCoordinator>,
    ) -> NGResult<PreparedPublication> {
        let input = request_input_fixture::input(&self.original, || request)
            .map_err(|_| EngineeringError::Capacity("fixture input"))?;
        self.prepare_publication(digest, input, coordinator)
            .await
            .into_parts()
            .value
    }
}
