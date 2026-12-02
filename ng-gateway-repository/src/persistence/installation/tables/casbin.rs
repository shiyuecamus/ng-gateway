use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::casbin::{ActiveModel, Entity as CasbinEntity};
use ng_gateway_domain::{enums::common::EntityType, rbac::SYSTEM_ADMIN_ROLE_CODE};
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{
    sea_query::*, DatabaseBackend, DbErr, DeriveIden, DeriveIntoActiveModel, IntoActiveModel,
};

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = CasbinSeed,
    order = super::INIT_CASBIN_ORDER,
    create_table = create_casbin_rule_table,
    seed_data = casbin_rule_seeds
))]
pub enum Casbin {
    Table,
    Id,
    Ptype,
    V0,
    V1,
    V2,
    V3,
    V4,
    V5,
}

fn create_casbin_rule_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Casbin::Table)
        .col(pk_auto(Casbin::Id))
        .col(ColumnDef::new(Casbin::Ptype).string())
        .col(ColumnDef::new(Casbin::V0).string())
        .col(ColumnDef::new(Casbin::V1).string())
        .col(ColumnDef::new(Casbin::V2).string())
        .col(ColumnDef::new(Casbin::V3).string())
        .col(ColumnDef::new(Casbin::V4).string())
        .col(ColumnDef::new(Casbin::V5).string())
        .to_owned()
}

async fn casbin_rule_seeds(ctx: &mut InitContext) -> Result<Option<Vec<CasbinSeed>>, DbErr> {
    let roles = ctx.roles()?;

    let system_admin_role = roles
        .iter()
        .find(|r| r.code == SYSTEM_ADMIN_ROLE_CODE)
        .ok_or_else(|| DbErr::Custom("boot administrator role is missing".into()))?;

    let mut rules = Vec::new();

    for entity_type in EntityType::all() {
        let entity_name = entity_type.to_string();
        for operation in entity_type.operations() {
            rules.push(CasbinSeed {
                ptype: Some("p".to_string()),
                v0: Some(system_admin_role.code.clone()),
                v1: Some(entity_name.clone()),
                v2: Some(operation.to_string()),
                v3: Some("resource".to_string()),
                ..Default::default()
            });
        }
    }
    Ok(Some(rules))
}

#[derive(Clone, Debug, Default, PartialEq, DeriveIntoActiveModel)]
pub(in crate::persistence::installation) struct CasbinSeed {
    pub ptype: Option<String>,
    pub v0: Option<String>,
    pub v1: Option<String>,
    pub v2: Option<String>,
    pub v3: Option<String>,
    pub v4: Option<String>,
    pub v5: Option<String>,
}

impl SeedableTrait for CasbinSeed {
    type ActiveModel = ActiveModel;
    type Entity = CasbinEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, sea_orm::DbErr> {
        Ok(self.clone().into_active_model())
    }
}
