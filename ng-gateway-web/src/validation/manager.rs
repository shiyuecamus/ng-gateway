use super::*;
use crate::ingress::decode::{Decode, Scope};
use ng_gateway_models::web::input::RequestInput;
use std::io;
use tracing::{debug, instrument};

/// Manager for entity validators that handles registration and execution
#[derive(Default)]
pub struct ValidationManager {
    /// Registered validators
    validators: Vec<Arc<dyn EntityValidator>>,
}

impl ValidationManager {
    /// Validate an admitted physical copy while its original typed owner stays live.
    pub(crate) async fn validate_input<T: Decode, M: NGEntity>(
        &self,
        input: &RequestInput<T>,
        operation: Operation,
        convert: impl FnOnce(T) -> WebResult<M>,
    ) -> WebResult<()> {
        let copied = input
            .derive(|| {
                let mut scope = Scope::new(input.origin().allocation_budget());
                let value = input
                    .copy_value(&mut scope)
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                Ok((value, scope.into_credit()))
            })
            .map_err(|_| ng_gateway_error::web::WebError::TooManyRequests)?;
        let result = copied
            .then(|value| async move {
                let model = convert(value)?;
                self.validate(&model, operation).await
            })
            .await;
        result.into_parts().value
    }
    /// Creates a new validation manager
    pub fn new() -> Self {
        Self {
            validators: Vec::new(),
        }
    }

    /// Registers a validator with the manager
    ///
    /// # Arguments
    /// * `validator` - Validator to register
    ///
    /// # Returns
    /// * `&mut Self` - Self reference for method chaining
    pub fn register(&mut self, validator: Arc<dyn EntityValidator>) -> &mut Self {
        self.validators.push(validator);
        self
    }

    /// Executes all applicable validators for the entity
    ///
    /// # Arguments
    /// * `entity` - Entity to validate
    /// * `operation` - Operation to validate
    ///
    /// # Returns
    /// * `WebResult<()>` - Success or validation error
    #[instrument(skip(self, entity))]
    pub async fn validate(&self, entity: &dyn NGEntity, operation: Operation) -> WebResult<()> {
        let entity_type = entity.entity_type();

        debug!("Validating {:?} operation on {:?}", operation, entity_type);

        for validator in &self.validators {
            if validator.is_applicable(&entity_type, &operation) {
                validator.validate(entity, operation).await?;
            }
        }

        Ok(())
    }
}
