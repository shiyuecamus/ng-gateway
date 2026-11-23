use crate::idens;
use async_trait::async_trait;
use ng_gateway_error::{init::InitContextError, NGError, NGResult};
use sea_orm::{
    sea_query::{IndexCreateStatement, TableCreateStatement},
    ActiveModelTrait, DatabaseBackend, DatabaseTransaction, DbErr, EntityTrait,
};
use std::{any::Any, collections::HashMap};

#[async_trait]
pub trait NGInitializer: Send + Sync {
    fn order(&self) -> i32;

    fn name(&self) -> &str;

    fn has_update_col(&self) -> bool;

    fn to_create_table_stmt(&self, backend: DatabaseBackend) -> TableCreateStatement;

    fn to_create_indexes_stmt(&self, backend: DatabaseBackend)
        -> Option<Vec<IndexCreateStatement>>;

    async fn seeding_data(
        &self,
        transaction: &DatabaseTransaction,
        ctx: &mut InitContext,
    ) -> Result<(), DbErr>;
}

/// Trait for types that can be seeded into the database
pub trait SeedableTrait: Send + Sync + 'static {
    /// The active model type for database insertion
    type ActiveModel: ActiveModelTrait<Entity = Self::Entity> + Send;
    /// The entity type for database operations
    type Entity: EntityTrait;

    /// Convert self into an active model
    fn get_active_model(&self) -> Result<Self::ActiveModel, DbErr>;
}

/// Trait for database initializers that can seed data
#[async_trait]
pub trait DataSeederTrait<T: SeedableTrait + Clone> {
    /// Get the initial seed data
    async fn get_seed_data(&self, ctx: &mut InitContext) -> Result<Option<Vec<T>>, DbErr>;
}

/// Helper trait that combines NGInitializer and DataSeeder
#[async_trait]
pub trait SeedableInitializerTrait<T: SeedableTrait + Clone>:
    NGInitializer + DataSeederTrait<T>
{
    /// Default implementation for seeding data
    async fn seed_data(
        &self,
        transaction: &DatabaseTransaction,
        ctx: &mut InitContext,
    ) -> Result<(), DbErr> {
        if let Some(seed_data) = self.get_seed_data(ctx).await? {
            // Skip when there is no data to seed to avoid empty INSERTs
            if seed_data.is_empty() {
                return Ok(());
            }

            let active_models: Vec<T::ActiveModel> = seed_data
                .iter()
                .map(SeedableTrait::get_active_model)
                .collect::<Result<_, _>>()?;

            T::Entity::insert_many(active_models)
                .exec(transaction)
                .await?;

            ctx.set(self.name(), seed_data);
        }
        Ok(())
    }
}

pub fn initializers() -> Vec<Box<dyn NGInitializer>> {
    let mut initializers: Vec<Box<dyn NGInitializer>> = vec![
        Box::new(idens::branding::Branding::Table),
        Box::new(idens::driver::Driver::Table),
        Box::new(idens::role::Role::Table),
        Box::new(idens::user::User::Table),
        Box::new(idens::menu::Menu::Table),
        Box::new(idens::relation::Relation::Table),
        Box::new(idens::casbin::Casbin::Table),
        Box::new(idens::credentials::Credentials::Table),
        Box::new(idens::channel::Channel::Table),
        Box::new(idens::device::Device::Table),
        Box::new(idens::point::Point::Table),
        Box::new(idens::action::Action::Table),
        Box::new(idens::plugin::Plugin::Table),
        Box::new(idens::app::App::Table),
        Box::new(idens::app_sub::AppSub::Table),
        Box::new(idens::app_ext::AppExt::Table),
    ];

    initializers.sort_by_key(|init| init.order());
    initializers
}

/// A context for storing initialization data between different initializers
///
/// This struct provides a type-safe way to store and retrieve vectors of initialization data
/// that can be shared between different initialization steps
pub struct InitContext {
    /// Internal storage using type-erased vectors of data
    data: HashMap<String, Vec<Box<dyn Any + Send + Sync>>>,
}

impl InitContext {
    /// Creates a new empty initialization context
    pub fn new() -> Self {
        Self {
            data: HashMap::new(),
        }
    }

    /// Stores a vector of initialization data under the specified key
    ///
    /// # Arguments
    /// * `key` - The key under which to store the data
    /// * `values` - A vector of values to store
    pub fn set<T: 'static + Send + Sync>(&mut self, key: &str, values: Vec<T>) {
        let boxed_values: Vec<Box<dyn Any + Send + Sync>> = values
            .into_iter()
            .map(|v| Box::new(v) as Box<dyn Any + Send + Sync>)
            .collect();
        self.data.insert(key.into(), boxed_values);
    }

    /// Retrieves a vector of previously stored data for the specified key and type
    ///
    /// # Arguments
    /// * `key` - The key to lookup
    ///
    /// # Returns
    /// * `Result<Vec<&T>, InitContextError>` - A vector of references to the stored data if found and all elements match the expected type
    pub fn get<T: 'static>(&self, key: &str) -> NGResult<Vec<&T>> {
        let values =
            self.data
                .get(key)
                .ok_or(NGError::InitContextError(InitContextError::KeyNotFound(
                    key.into(),
                )))?;

        values
            .iter()
            .map(|value| {
                value.downcast_ref::<T>().ok_or(NGError::InitContextError(
                    InitContextError::TypeMismatch(key.into()),
                ))
            })
            .collect()
    }
}

impl Default for InitContext {
    fn default() -> Self {
        Self::new()
    }
}
