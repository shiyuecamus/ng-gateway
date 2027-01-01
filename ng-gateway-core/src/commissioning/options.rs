//! Eligibility is a snapshot for the UI, never authority to start a session.

use super::{target, CommissioningService, Right};
use ng_gateway_domain::{
    domain::commissioning::{task::StationAddress, Authority, Draft},
    error::{auth::AuthError, NGError, NGResult},
    ports::commissioning::Operator,
};
use ng_gateway_sdk::{ingress::SampleIngress, southward::commissioning::Features};
use std::{net::SocketAddr, sync::Arc};

impl CommissioningService {
    pub(super) async fn permitted(
        &self,
        actor: &Operator,
        original: Authority,
        right: Right,
    ) -> NGResult<bool> {
        match self.access(actor, right).await {
            Ok(current)
                if current.policy_revision == original.policy_revision
                    && current.session == original.session =>
            {
                Ok(true)
            }
            Ok(_) => Err(NGError::ConfigurationConflict(
                "account permissions changed during evaluation".into(),
            )),
            Err(NGError::Authentication(AuthError::Forbidden)) => Ok(false),
            Err(cause) => Err(cause),
        }
    }

    /// No socket, discovery lease or secret read is needed to render a draft.
    pub(super) async fn availability(
        &self,
        actor: &Operator,
        access: Authority,
        draft: &Draft,
    ) -> NGResult<(bool, Option<SocketAddr>)> {
        let isolated = self.permitted(actor, access, Right::Isolated).await?;
        let (driver, configuration) = if let Some(id) = draft.channel_id {
            let scope = self
                .store
                .channel_scope(access, draft.version, isolated)
                .await?;
            if Some(scope.desired) != draft.base_revision {
                return Ok((false, None));
            }
            let Some(installed) = self
                .southward
                .runtime
                .index
                .channels
                .get(&id)
                .map(|row| row.value().clone())
            else {
                return Ok((false, None));
            };
            if i64::try_from(installed.configuration_revision).ok() != draft.base_revision {
                return Ok((false, None));
            }
            if scope.enabled {
                let ready = installed.is_enabled()
                    && installed.state.phase.is_connected()
                    && installed.ingress.generation().is_ok()
                    && installed
                        .registration
                        .discovery()?
                        .contains(Features::OBSERVE)
                    && self.permitted(actor, access, Right::Observe).await?;
                return Ok((ready, None));
            }
            if installed.is_enabled() || !installed.state.phase.is_disconnected() {
                return Ok((false, None));
            }
            (scope.driver_id, scope.configuration)
        } else if let Some(channel) = &draft.target.channel {
            (channel.driver_id, Some(channel.driver_config.clone()))
        } else {
            return Ok((false, None));
        };
        if !isolated {
            return Ok((false, None));
        }
        let Some(configuration) = configuration else {
            return Ok((false, None));
        };
        let Some(image) = self
            .southward
            .southward_registry
            .get(&driver)
            .map(|row| Arc::clone(row.value()))
        else {
            return Ok((false, None));
        };
        if image.identity().driver_type != draft.protocol.as_str()
            || !image.discovery()?.contains(Features::CONNECT)
        {
            return Ok((false, None));
        }
        let StationAddress::Literal(endpoint) =
            StationAddress::read(draft.protocol, &configuration)
        else {
            return Ok((false, None));
        };
        let Some(grant) = self
            .limits
            .isolated_targets
            .iter()
            .find(|item| item.endpoint == endpoint && item.protocol == draft.protocol)
        else {
            return Ok((false, None));
        };
        if !grant.matches(&configuration)
            || target::interface(&grant.interface, grant.source_ip).is_err()
        {
            return Ok((false, None));
        }
        match self.store.require_isolation(access, endpoint).await {
            Ok(()) => Ok((false, Some(endpoint))),
            Err(NGError::Authentication(AuthError::Forbidden)) => Ok((false, None)),
            Err(cause) => Err(cause),
        }
    }
}
