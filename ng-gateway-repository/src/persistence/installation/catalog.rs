use super::tables::{menu::MenuSeed, role::RoleSeed, user::UserSeed};
use crate::persistence::installation::tables::{
    action::Action, app::App, app_ext::AppExt, app_sub::AppSub, branding::Branding, casbin::Casbin,
    channel::Channel, credentials::Credentials, device::Device, driver::Driver, menu::Menu,
    plugin::Plugin, point::Point, relation::Relation, role::Role, user::User,
};
use async_trait::async_trait;
use sea_orm::{
    sea_query::{IndexCreateStatement, TableCreateStatement},
    ActiveModelTrait, DatabaseBackend, DatabaseTransaction, DbErr, EntityTrait,
};

#[async_trait]
pub(super) trait NGInitializer: Send + Sync {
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
pub(super) trait SeedableTrait: Sized + Send + Sync + 'static {
    /// The active model type for database insertion
    type ActiveModel: ActiveModelTrait<Entity = Self::Entity> + Send;
    /// The entity type for database operations
    type Entity: EntityTrait;

    /// Convert self into an active model
    fn get_active_model(&self) -> Result<Self::ActiveModel, DbErr>;

    /// Retain sources used by a later table only after the original inserts succeeded.
    fn retain_seed(_rows: Vec<Self>, _context: &mut InitContext) {}
}

/// Trait for database initializers that can seed data
#[async_trait]
pub(super) trait DataSeederTrait<T: SeedableTrait + Clone> {
    /// Get the initial seed data
    async fn get_seed_data(&self, ctx: &mut InitContext) -> Result<Option<Vec<T>>, DbErr>;
}

/// Helper trait that combines NGInitializer and DataSeeder
#[async_trait]
pub(super) trait SeedableInitializerTrait<T: SeedableTrait + Clone>:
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

            T::retain_seed(seed_data, ctx);
        }
        Ok(())
    }
}

pub(super) fn initializers() -> [&'static dyn NGInitializer; 16] {
    let mut initializers: [&dyn NGInitializer; 16] = [
        &Branding::Table,
        &Driver::Table,
        &Role::Table,
        &User::Table,
        &Menu::Table,
        &Relation::Table,
        &Casbin::Table,
        &Credentials::Table,
        &Channel::Table,
        &Device::Table,
        &Point::Table,
        &Action::Table,
        &Plugin::Table,
        &App::Table,
        &AppSub::Table,
        &AppExt::Table,
    ];

    initializers.sort_by_key(|init| init.order());
    initializers
}

/// Seed records that later table initialization reads within the same transaction.
#[derive(Default)]
pub(super) struct InitContext {
    pub(super) roles: Option<Vec<RoleSeed>>,
    pub(super) users: Option<Vec<UserSeed>>,
    pub(super) menus: Option<Vec<MenuSeed>>,
}

impl InitContext {
    pub(super) fn roles(&self) -> Result<&[RoleSeed], DbErr> {
        self.roles
            .as_deref()
            .ok_or_else(|| DbErr::Custom("boot role seed is missing".into()))
    }

    pub(super) fn users(&self) -> Result<&[UserSeed], DbErr> {
        self.users
            .as_deref()
            .ok_or_else(|| DbErr::Custom("boot user seed is missing".into()))
    }

    pub(super) fn menus(&self) -> Result<&[MenuSeed], DbErr> {
        self.menus
            .as_deref()
            .ok_or_else(|| DbErr::Custom("boot menu seed is missing".into()))
    }
}
