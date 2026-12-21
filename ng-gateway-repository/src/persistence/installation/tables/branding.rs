//! Boot schema and seed data for system branding.
//!
//! Branding is inserted as a **single row** (id = 1) during database initialization.

use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::branding::{ActiveModel, Entity};
use ng_gateway_domain::ports::branding::BrandingAssetKind;
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{
    sea_query::*, DatabaseBackend, DbErr, DeriveIden, DeriveIntoActiveModel, IntoActiveModel,
};

/// Default branding title when the system is first initialized.
const DEFAULT_APP_TITLE: &str = "NG Gateway";

/// Default logo MIME type for the seeded branding row.
const DEFAULT_LOGO_MIME: &str = "image/png";

/// Default favicon MIME type for the seeded branding row.
const DEFAULT_FAVICON_MIME: &str = "image/x-icon";

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = BrandingSeed,
    order = super::INIT_SYSTEM_ORDER,
    create_table = create_branding_table,
    seed_data = get_branding_seed_data
))]
pub enum Branding {
    Table,
    Id,
    AppTitle,
    LogoMime,
    LogoBytes,
    FaviconMime,
    FaviconBytes,
    CreatedAt,
    UpdatedAt,
}

fn create_branding_table(_backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Branding::Table)
        .col(pk_auto(Branding::Id))
        .col(
            ColumnDef::new(Branding::AppTitle)
                .string_len(128)
                .not_null()
                .comment("Application title"),
        )
        .col(
            ColumnDef::new(Branding::LogoMime)
                .string_len(128)
                .not_null()
                .comment("Logo MIME type"),
        )
        .col(
            ColumnDef::new(Branding::LogoBytes)
                .binary()
                .not_null()
                .comment("Logo bytes (BLOB)"),
        )
        .col(
            ColumnDef::new(Branding::FaviconMime)
                .string_len(128)
                .not_null()
                .comment("Favicon MIME type"),
        )
        .col(
            ColumnDef::new(Branding::FaviconBytes)
                .binary()
                .not_null()
                .comment("Favicon bytes (BLOB)"),
        )
        .col(
            ColumnDef::new(Branding::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("Created at"),
        )
        .col(
            ColumnDef::new(Branding::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("Updated at"),
        )
        .to_owned()
}

async fn get_branding_seed_data(_: &mut InitContext) -> Result<Option<Vec<BrandingSeed>>, DbErr> {
    // Never search the startup directory or the build host for UI files.
    // A fresh installation inherits the defaults of its admitted UI tree.
    Ok(Some(vec![BrandingSeed {
        id: 1,
        app_title: DEFAULT_APP_TITLE.into(),
        logo_mime: DEFAULT_LOGO_MIME.into(),
        logo_bytes: BrandingAssetKind::Logo.installation_placeholder().to_vec(),
        favicon_mime: DEFAULT_FAVICON_MIME.into(),
        favicon_bytes: BrandingAssetKind::Favicon
            .installation_placeholder()
            .to_vec(),
    }]))
}

/// Seed model for inserting the initial branding row.
///
/// # Notes
/// This struct is used by the database initializer for seeding default data.
#[derive(Clone, Debug, Default, PartialEq, DeriveIntoActiveModel)]
pub(in crate::persistence::installation) struct BrandingSeed {
    /// Primary key.
    pub id: i32,
    /// Default application title.
    pub app_title: String,
    /// Logo MIME type, e.g. `image/png`.
    pub logo_mime: String,
    /// Logo bytes.
    pub logo_bytes: Vec<u8>,
    /// Favicon MIME type, e.g. `image/x-icon`.
    pub favicon_mime: String,
    /// Favicon bytes.
    pub favicon_bytes: Vec<u8>,
}

impl SeedableTrait for BrandingSeed {
    type ActiveModel = ActiveModel;
    type Entity = Entity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, DbErr> {
        Ok(self.clone().into_active_model())
    }
}
