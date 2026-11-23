//! Source verification and reviewed publication through independent host owners.

use super::service::EngineeringService;
use crate::configuration::ConfigurationCoordinator;
use async_trait::async_trait;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::domain::{
    engineering::EngineeringOutput,
    engineering_publication::{
        EngineeringPublication, IedContractRecord, PublicationPreview, PublicationReceipt,
        PublicationRequest, PublishRequest,
    },
};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    authentication::{AuthenticatedPrincipal, AuthenticationAuthority, Permission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
};
use ng_gateway_sdk::engineering::AssetDigest;
use std::sync::Arc;

/// Coordinates the offline compiler and durable topology owner, without a second activation path.
pub(crate) struct PublicationService {
    engineering: Arc<EngineeringService>,
    configuration: Arc<ConfigurationCoordinator>,
    authentication: Arc<dyn AuthenticationAuthority>,
}

impl PublicationService {
    pub(crate) fn new(
        engineering: Arc<EngineeringService>,
        configuration: Arc<ConfigurationCoordinator>,
        authentication: Arc<dyn AuthenticationAuthority>,
    ) -> Arc<Self> {
        Arc::new(Self {
            engineering,
            configuration,
            authentication,
        })
    }
}

#[async_trait]
impl EngineeringPublication for PublicationService {
    async fn current_contract(
        &self,
        channel_id: i32,
    ) -> NGResult<EngineeringOutput<Option<IedContractRecord>>> {
        self.engineering.current_contract(channel_id).await
    }
    async fn preview(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublicationRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<PublicationPreview>>> {
        let proposal = self
            .engineering
            .prepare_publication(digest, request, Arc::clone(&self.configuration))
            .await;
        if let Ok(prepared) = &*proposal {
            if let Some(contract) = prepared.request.acquisition.contract() {
                let bytes = match contract.retained_bytes() {
                    Ok(bytes) => bytes,
                    Err(_) => return proposal.map(|_| Err(NGError::ServiceUnavailable)),
                };
                if proposal.reserve(bytes).is_err() {
                    return proposal.map(|_| Err(NGError::ServiceUnavailable));
                }
            }
        }
        proposal.map(|proposal| proposal.map(|proposal| proposal.preview()))
    }
    async fn publish(
        &self,
        digest: AssetDigest,
        request: RequestInput<PublishRequest>,
        principal: AuthenticatedPrincipal,
    ) -> RequestInput<NGResult<PublicationReceipt>> {
        let expected = request.preview_digest;
        let proposal = self
            .engineering
            .prepare_publication(
                digest,
                request.map(|request| request.proposal),
                Arc::clone(&self.configuration),
            )
            .await;
        let proposal = match proposal.transpose() {
            Ok(proposal) => proposal,
            Err(error) => return error.map(Err),
        };
        let authorized = proposal
            .then(|mut proposal| async move {
                let decision = self
                    .authentication
                    .authorize(
                        principal.user_id,
                        principal.credential_generation,
                        &Permission::Any(vec![
                            Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
                            Permission::Scope("engineering:publish".into()),
                        ]),
                    )
                    .await?;
                proposal.authorize(expected, principal, decision)?;
                Ok::<_, NGError>(proposal)
            })
            .await;
        match authorized.transpose() {
            Ok(proposal) => self.configuration.publish(proposal).await,
            Err(error) => error.map(Err),
        }
    }
}
