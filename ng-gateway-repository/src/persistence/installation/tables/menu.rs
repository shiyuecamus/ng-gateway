use super::{
    super::catalog::{
        DataSeederTrait, InitContext, NGInitializer, SeedableInitializerTrait, SeedableTrait,
    },
    pk_auto,
};
use crate::persistence::{
    integer_enum::{MenuType, Status},
    menu::{ActiveModel, Entity as MenuEntity},
};
use ng_gateway_domain::DEFAULT_ROOT_TREE_ID;
use ng_gateway_macros::SeedableInitializer;
use sea_orm::{
    sea_query::*, DatabaseBackend, DbErr, DeriveIden, DeriveIntoActiveModel, IntoActiveModel,
};

#[derive(DeriveIden, SeedableInitializer)]
#[seedable(meta(
    model = MenuSeed,
    order = super::INIT_MENU_ORDER,
    create_table = create_menu_table,
    create_indexes = create_menu_indexes,
    seed_data = get_menu_seed_data,
))]
pub enum Menu {
    Table,
    Id,
    Name,
    ParentId,
    Type,
    Path,
    Component,
    Sort,
    Title,
    Icon,
    AffixTab,
    KeepAlive,

    #[sea_orm(iden = "hide_in_menu")]
    Hidden,
    #[sea_orm(iden = "hide_children_in_menu")]
    ChildrenHidden,
    Status,
    CreatedAt,
    UpdatedAt,
}
fn create_menu_table(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Menu::Table)
        .col(pk_auto(Menu::Id))
        .col(
            ColumnDef::new(Menu::Name)
                .string_len(128)
                .not_null()
                .comment("名称"),
        )
        .col(
            ColumnDef::new(Menu::ParentId)
                .integer()
                .not_null()
                .comment("父菜单ID"),
        )
        .col(
            ColumnDef::new(Menu::Type)
                .small_integer()
                .not_null()
                .default(MenuType::Menu)
                .comment("菜单类型-0:目录 1:菜单"),
        )
        .col(
            ColumnDef::new(Menu::Path)
                .string_len(255)
                .not_null()
                .comment("路由地址"),
        )
        .col(
            ColumnDef::new(Menu::Component)
                .string_len(255)
                .not_null()
                .comment("组件路径"),
        )
        .col(
            ColumnDef::new(Menu::Sort)
                .integer()
                .default(0)
                .comment("排序"),
        )
        .col(
            ColumnDef::new(Menu::Title)
                .string_len(255)
                .not_null()
                .comment("标题"),
        )
        .col(ColumnDef::new(Menu::Icon).string_len(255).comment("图标"))
        .col(
            ColumnDef::new(Menu::AffixTab)
                .boolean()
                .default(false)
                .not_null()
                .comment("是否固定标签"),
        )
        .col(
            ColumnDef::new(Menu::KeepAlive)
                .boolean()
                .default(false)
                .not_null()
                .comment("是否缓存"),
        )
        .col(
            ColumnDef::new(Menu::Hidden)
                .boolean()
                .default(false)
                .not_null()
                .comment("是否隐藏"),
        )
        .col(
            ColumnDef::new(Menu::ChildrenHidden)
                .boolean()
                .default(false)
                .not_null()
                .comment("是否隐藏子菜单"),
        )
        .col(
            ColumnDef::new(Menu::Status)
                .small_integer()
                .not_null()
                .default(Status::Enabled)
                .comment("状态-0:启用 1:禁用"),
        )
        .col(
            ColumnDef::new(Menu::CreatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("创建时间"),
        )
        .col(
            ColumnDef::new(Menu::UpdatedAt)
                .timestamp()
                .default(Expr::current_timestamp())
                .comment("更新时间"),
        )
        .to_owned()
}

fn create_menu_indexes(_: DatabaseBackend) -> Option<Vec<IndexCreateStatement>> {
    Some(vec![Index::create()
        .name("idx_menu_parent")
        .table(Menu::Table)
        .col(Menu::ParentId)
        .col(Menu::Sort)
        .to_owned()])
}

async fn get_menu_seed_data(_: &mut InitContext) -> Result<Option<Vec<MenuSeed>>, DbErr> {
    Ok(Some(vec![
        MenuSeed {
            id: 1,
            name: "首页".into(),
            parent_id: DEFAULT_ROOT_TREE_ID,
            r#type: MenuType::Menu,
            path: Some("/home".into()),
            component: "/dashboard/analytics/index".into(),
            sort: Some(1),
            title: "page.home.title".into(),
            icon: Some("ic:baseline-home".into()),
            affix_tab: true,
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 2,
            name: "系统".into(),
            parent_id: DEFAULT_ROOT_TREE_ID,
            r#type: MenuType::Directory,
            path: Some("/system".into()),
            component: "BasicLayout".into(),
            sort: Some(2),
            title: "page.system.title".into(),
            icon: Some("mdi:cogs".into()),
            ..Default::default()
        },
        MenuSeed {
            id: 3,
            name: "用户".into(),
            parent_id: 2,
            r#type: MenuType::Menu,
            path: Some("/system/user".into()),
            component: "/system/user/index".into(),
            sort: Some(4),
            title: "page.system.user.title".into(),
            icon: Some("ic:outline-person".into()),
            keep_alive: true,
            ..Default::default()
        },
        // MenuSeed {
        //     id: 4,
        //     name: "角色".into(),
        //     parent_id: 2,
        //     r#type: MenuType::Menu,
        //     path: Some("/system/role".into()),
        //     component: "/system/role/index".into(),
        //     sort: Some(5),
        //     title: "page.system.role.title".into(),
        //     icon: Some("mdi:account-circle-outline".into()),
        //     keep_alive: true,
        //     ..Default::default()
        // },
        // MenuSeed {
        //     id: 5,
        //     name: "菜单".into(),
        //     parent_id: 2,
        //     r#type: MenuType::Menu,
        //     path: Some("/system/menu".into()),
        //     component: "/system/menu/index".into(),
        //     sort: Some(6),
        //     title: "page.system.menu.title".into(),
        //     icon: Some("mdi:view-list-outline".into()),
        //     keep_alive: true,
        //     ..Default::default()
        // },
        MenuSeed {
            id: 6,
            name: "北向".into(),
            parent_id: DEFAULT_ROOT_TREE_ID,
            r#type: MenuType::Directory,
            path: Some("/northward".into()),
            component: "BasicLayout".into(),
            sort: Some(7),
            title: "page.northward.title".into(),
            icon: Some("mdi:cloud-upload".into()),
            ..Default::default()
        },
        MenuSeed {
            id: 7,
            name: "插件".into(),
            parent_id: 6,
            r#type: MenuType::Menu,
            path: Some("/northward/plugin".into()),
            component: "/northward/plugin/index".into(),
            sort: Some(1),
            title: "page.northward.plugin.title".into(),
            icon: Some("mdi:puzzle".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 8,
            name: "应用".into(),
            parent_id: 6,
            r#type: MenuType::Menu,
            path: Some("/northward/app".into()),
            component: "/northward/app/index".into(),
            sort: Some(2),
            title: "page.northward.app.title".into(),
            icon: Some("mdi:application".into()),
            keep_alive: true,
            ..Default::default()
        },
        // Observability pages are hidden entries (navigated from list/detail actions).
        MenuSeed {
            id: 17,
            name: "应用监控".into(),
            // Mount under Northward BasicLayout to ensure a valid router-view parent.
            parent_id: 6,
            r#type: MenuType::Menu,
            path: Some("/northward/app/:id/observability".into()),
            component: "/northward/app/modules/widgets/observability".into(),
            sort: Some(99),
            title: "page.northward.app.observability.title".into(),
            icon: Some("mdi:chart-bell-curve".into()),
            hide_in_menu: true,
            keep_alive: false,
            ..Default::default()
        },
        MenuSeed {
            id: 9,
            name: "南向".into(),
            parent_id: DEFAULT_ROOT_TREE_ID,
            r#type: MenuType::Menu,
            path: Some("/southward".into()),
            component: "BasicLayout".into(),
            sort: Some(7),
            title: "page.southward.title".into(),
            icon: Some("mdi:chip".into()),
            ..Default::default()
        },
        MenuSeed {
            id: 21,
            name: "设备接入".into(),
            parent_id: 9,
            r#type: MenuType::Menu,
            path: Some("/southward/commissioning".into()),
            component: "/southward/commissioning/index".into(),
            sort: Some(1),
            title: "page.commissioning.title".into(),
            icon: Some("mdi:lan-connect".into()),
            keep_alive: false,
            ..Default::default()
        },
        MenuSeed {
            id: 10,
            name: "通道".into(),
            parent_id: 9,
            r#type: MenuType::Menu,
            path: Some("/southward/channel".into()),
            component: "/southward/channel/index".into(),
            sort: Some(2),
            title: "page.southward.channel.title".into(),
            icon: Some("mdi:radio-tower".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 16,
            name: "通道监控".into(),
            // Mount under Southward BasicLayout to ensure a valid router-view parent.
            parent_id: 9,
            r#type: MenuType::Menu,
            path: Some("/southward/channel/:id/observability".into()),
            component: "/southward/channel/modules/widgets/observability".into(),
            sort: Some(99),
            title: "page.southward.channel.observability.title".into(),
            icon: Some("mdi:chart-line".into()),
            hide_in_menu: true,
            keep_alive: false,
            ..Default::default()
        },
        MenuSeed {
            id: 11,
            name: "驱动".into(),
            parent_id: 9,
            r#type: MenuType::Menu,
            path: Some("/southward/driver".into()),
            component: "/southward/driver/index".into(),
            sort: Some(3),
            title: "page.southward.driver.title".into(),
            icon: Some("mdi:power-plug".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 12,
            name: "运维".into(),
            parent_id: DEFAULT_ROOT_TREE_ID,
            r#type: MenuType::Menu,
            path: Some("/maintenance".into()),
            component: "BasicLayout".into(),
            sort: Some(7),
            title: "page.maintenance.title".into(),
            icon: Some("mdi:wrench".into()),
            ..Default::default()
        },
        MenuSeed {
            id: 13,
            name: "监控".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/monitor".into()),
            component: "/maintenance/monitor/index".into(),
            sort: Some(2),
            title: "page.maintenance.monitor.title".into(),
            icon: Some("mdi:monitor".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 14,
            name: "设备操作".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/device-operations".into()),
            component: "/maintenance/device-operations/index".into(),
            sort: Some(3),
            title: "page.maintenance.deviceOperations.title".into(),
            icon: Some("mdi:gesture-tap-button".into()),
            keep_alive: false,
            ..Default::default()
        },
        MenuSeed {
            id: 15,
            name: "品牌".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/branding".into()),
            component: "/maintenance/branding/index".into(),
            sort: Some(5),
            title: "page.maintenance.branding.title".into(),
            icon: Some("mdi:palette".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 18,
            name: "网络调试".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/net-debug".into()),
            component: "/maintenance/net-debug/index".into(),
            sort: Some(4),
            title: "page.maintenance.netDebug.title".into(),
            icon: Some("mdi:lan-connect".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 19,
            name: "网络配置".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/network".into()),
            component: "/maintenance/network/index".into(),
            sort: Some(1),
            title: "page.maintenance.network.title".into(),
            icon: Some("mdi:ethernet".into()),
            keep_alive: true,
            ..Default::default()
        },
        MenuSeed {
            id: 20,
            name: "资源配额".into(),
            parent_id: 12,
            r#type: MenuType::Menu,
            path: Some("/maintenance/resource-quotas".into()),
            component: "/maintenance/resource-quotas/index".into(),
            sort: Some(6),
            title: "page.maintenance.resourceQuotas.title".into(),
            icon: Some("mdi:gauge".into()),
            ..Default::default()
        },
    ]))
}

#[derive(Clone, Debug, Default, PartialEq, DeriveIntoActiveModel)]
pub(in crate::persistence::installation) struct MenuSeed {
    pub id: i32,
    pub name: String,
    pub parent_id: i32,
    pub r#type: MenuType,
    pub path: Option<String>,
    pub component: String,
    pub sort: Option<i32>,
    pub title: String,
    pub icon: Option<String>,
    pub affix_tab: bool,
    pub keep_alive: bool,
    pub hide_in_menu: bool,
    pub hide_children_in_menu: bool,
}

impl SeedableTrait for MenuSeed {
    type ActiveModel = ActiveModel;
    type Entity = MenuEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, DbErr> {
        Ok(self.clone().into_active_model())
    }

    fn retain_seed(rows: Vec<Self>, context: &mut InitContext) {
        context.menus = Some(rows);
    }
}
