use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::{
    integer_enum::Status,
    user::{ActiveModel, Entity as UserEntity},
};
use ng_gateway_domain::authentication;
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{
    prelude::Json, sea_query::*, ActiveValue::Set, DatabaseBackend, DbErr, DeriveIden,
    DeriveIntoActiveModel, IntoActiveModel,
};

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = UserSeed,
    order = super::INIT_USER_ORDER,
    create_table = create_user_table,
    seed_data = get_user_seed_data
))]
pub enum User {
    Table,
    Id,
    Username,
    Password,
    Nickname,
    Avatar,
    Phone,
    Email,
    Status,
    AdditionalInfo,
    CreatedAt,
    UpdatedAt,
}

fn create_user_table(_backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(User::Table)
        .col(pk_auto(User::Id))
        .col(
            ColumnDef::new(User::Username)
                .string_len(128)
                .not_null()
                .comment("用户名"),
        )
        .col(
            ColumnDef::new(User::Password)
                .string_len(255)
                .not_null()
                .comment("密码"),
        )
        .col(
            ColumnDef::new(User::Nickname)
                .string_len(128)
                .not_null()
                .comment("昵称"),
        )
        .col(
            ColumnDef::new(User::Avatar)
                .string_len(255)
                .default("https://qmplusimg.henrongyi.top/gva_header.jpg")
                .comment("头像"),
        )
        .col(
            ColumnDef::new(User::Phone)
                .string_len(128)
                .comment("手机号"),
        )
        .col(ColumnDef::new(User::Email).string_len(255).comment("邮箱"))
        .col(
            ColumnDef::new(User::Status)
                .small_integer()
                .default(Status::Enabled)
                .not_null()
                .comment("状态-0:正常 1:禁用"),
        )
        .col(
            ColumnDef::new(User::AdditionalInfo)
                .json_binary()
                .comment("附加信息"),
        )
        .col(
            ColumnDef::new(User::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("创建时间"),
        )
        .col(
            ColumnDef::new(User::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("更新时间"),
        )
        .to_owned()
}

async fn get_user_seed_data(_: &mut InitContext) -> Result<Option<Vec<UserSeed>>, DbErr> {
    Ok(Some(vec![UserSeed {
        id: 1,
        username: "system_admin".into(),
        password: authentication::UNINITIALIZED_PASSWORD.into(),
        nickname: "System Administrator".into(),
        phone: None,
        email: None,
        ..Default::default()
    }]))
}

#[derive(Clone, Debug, Default, PartialEq, DeriveIntoActiveModel)]
pub(in crate::persistence::installation) struct UserSeed {
    pub id: i32,
    pub username: String,
    pub password: String,
    pub nickname: String,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub additional_info: Option<Json>,
}

impl SeedableTrait for UserSeed {
    type ActiveModel = ActiveModel;
    type Entity = UserEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, DbErr> {
        // SQLite format 2 includes a legacy URL default. Explicit NULL lets the UI
        // own the default picture without changing the installed schema.
        Ok(ActiveModel {
            avatar: Set(None),
            ..self.clone().into_active_model()
        })
    }

    fn retain_seed(rows: Vec<Self>, context: &mut InitContext) {
        context.users = Some(rows);
    }
}
