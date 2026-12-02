use async_trait::async_trait;
use http::Method;
use ng_gateway_domain::{
    error::{rbac::RBACError, NGResult},
    rbac::{AuthorizationContext, PermRule},
    PermChecker,
};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::RwLock;

/// Shared permission rule handle stored in the registry.
///
/// Using `Arc` (instead of `Box`) allows us to clone the rule pointer and drop the
/// `RwLock` guard before awaiting rule evaluation, preventing deadlocks.
type BoxedPermRule = Arc<dyn PermRule>;

/// Permission checker for API routes
///
/// Manages the registration and evaluation of permission rules for different API endpoints.
#[derive(Default)]
pub struct NGPermChecker {
    rules: Arc<RwLock<HashMap<(String, String), BoxedPermRule>>>,
}

#[async_trait]
impl PermChecker for NGPermChecker {
    /// Registers a permission rule for a specific HTTP method and path
    ///
    /// # Arguments
    /// * `method` - The HTTP method (e.g., "GET", "POST")
    /// * `path` - The API path to protect
    /// * `rule` - The permission rule to apply
    ///
    /// # Returns
    /// * `NGResult<()>` - Ok if registration was successful, or Error if key already exists
    async fn register(
        &self,
        method: Method,
        path: String,
        rule: Box<dyn PermRule>,
    ) -> NGResult<(), RBACError> {
        let key = (method.as_str().to_string(), path);
        let mut rules = self.rules.write().await;

        // Check for duplicate key
        if rules.contains_key(&key) {
            return Err(RBACError::RuleExists {
                method: key.0.clone(),
                path: key.1.clone(),
            });
        }

        rules.insert(key, Arc::from(rule));
        Ok(())
    }

    /// Checks if a request passes the registered permission rules
    ///
    /// # Arguments
    /// * `method` - The HTTP method (e.g., "GET", "POST")
    /// * `path` - The API path to protect
    /// * `claims` - The claims of the user
    ///
    /// # Returns
    /// * `NGResult<bool>` - True if permission is granted, False otherwise
    async fn check(
        &self,
        method: &str,
        path: &str,
        claims: AuthorizationContext,
    ) -> NGResult<bool, RBACError> {
        let key = (method.to_string(), path.to_string());

        // IMPORTANT: never hold `RwLock` guards across `.await`.
        let rule = self.rules.read().await.get(&key).map(Arc::clone);
        if let Some(rule) = rule {
            return rule.check(method, path, claims).await;
        }

        // Every protected route must explicitly register its authorization.
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_domain::rbac::BasePermRule;
    use std::{future::Future, pin::Pin};

    fn refuse(
        _: &str,
        _: &str,
        _: AuthorizationContext,
    ) -> Pin<Box<dyn Future<Output = NGResult<bool, RBACError>> + Send>> {
        Box::pin(async { Ok(false) })
    }

    #[tokio::test]
    async fn object_registration_rejects_duplicates() -> NGResult<(), RBACError> {
        let registry = Arc::new(NGPermChecker::default());
        let checker: &dyn PermChecker = registry.as_ref();
        let path = "/fixture";
        let rule = || Box::new(BasePermRule::new(refuse));
        checker.register(Method::GET, path.into(), rule()).await?;
        assert!(matches!(
            checker.register(Method::GET, path.into(), rule()).await,
            Err(RBACError::RuleExists { method, path: duplicate })
                if method == "GET" && duplicate == path
        ));
        checker.register(Method::POST, path.into(), rule()).await?;
        assert_eq!(registry.rules.read().await.len(), 2);
        Ok(())
    }
}
