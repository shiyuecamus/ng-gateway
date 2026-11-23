use crate::{
    entities::relation::{ActiveModel, Entity as RelationEntity},
    enums::{common::EntityType, relation::RelationType},
    initializer::SeedableTrait,
};
use sea_orm::{DeriveIntoActiveModel, IntoActiveModel};
use serde::Deserialize;
use serde_json::Value as Json;
use validator::Validate;

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct NewRelation {
    pub from_id: i32,
    pub from_type: EntityType,
    pub to_id: i32,
    pub to_type: EntityType,
    pub r#type: RelationType,
    pub additional_info: Option<Json>,
}

impl SeedableTrait for NewRelation {
    type ActiveModel = ActiveModel;
    type Entity = RelationEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, sea_orm::DbErr> {
        Ok(self.clone().into_active_model())
    }
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct UpdateRelation {
    pub from_id: i32,
    pub from_type: EntityType,
    pub to_id: i32,
    pub to_type: EntityType,
    pub r#type: RelationType,
    pub additional_info: Option<Option<Json>>,
}

pub struct RelationQuery {
    pub from_id: Option<i32>,
    pub from_type: Option<EntityType>,
    pub to_id: Option<i32>,
    pub to_type: Option<EntityType>,
}

pub struct RelationDelete {
    pub from_id: Option<i32>,
    pub from_type: Option<EntityType>,
    pub to_id: Option<i32>,
    pub to_type: Option<EntityType>,
    pub r#type: Option<RelationType>,
}
