//! Menu projections borrowed from the original installed storage owner.

use crate::{
    enums::{common::Status, menu::MenuType},
    error::storage::StorageError,
};
use async_trait::async_trait;
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};

/// Select all menus by status or the menus assigned to a specific set of roles.
pub enum MenuSelection {
    /// Read every menu with the selected status in storage sort order.
    WithStatus(Status),
    /// Read the menus assigned to these roles with the selected status.
    Assigned {
        /// Role IDs already admitted by the caller's receiving owner.
        roles: Vec<i32>,
        /// Status of the selected menus.
        status: Status,
    },
}

/// Retain the original storage cause and distinguish receiving exhaustion.
#[derive(Debug, thiserror::Error)]
pub enum MenuReadError {
    /// Original query, acquisition or native field failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The receiving domain or a fallible backing allocation refused growth.
    #[error("menu receiving capacity exhausted")]
    Capacity,
}

/// A fully decoded menu row. Text borrows from the retained source row.
pub struct MenuFields<'a> {
    /// Menu identity.
    pub id: i32,
    /// Stored parent identity, including parents absent from the selection.
    pub parent_id: i32,
    /// Required menu name borrowed from storage.
    pub name: &'a str,
    /// Menu type decoded from the stored value.
    pub r#type: MenuType,
    /// Optional route path.
    pub path: Option<&'a str>,
    /// Optional route component.
    pub component: Option<&'a str>,
    /// Optional ordering value.
    pub sort: Option<i32>,
    /// Optional display title.
    pub title: Option<&'a str>,
    /// Optional display icon.
    pub icon: Option<&'a str>,
    /// Whether the page has a fixed tab.
    pub affix_tab: bool,
    /// Whether the component should stay mounted.
    pub keep_alive: bool,
    /// Whether the menu is hidden.
    pub hide_in_menu: bool,
    /// Whether child menus are hidden.
    pub hide_children_in_menu: bool,
}

/// Read from a paid storage snapshot in its original result order.
pub trait MenuRows {
    /// Resolve one row, preserving the native column error and erasing the row's implementation type.
    fn fields_at(&self, index: usize) -> Option<Result<MenuFields<'_>, MenuReadError>>;
}

/// Authoritative menu reads from an installed repository.
#[async_trait(?Send)]
pub trait MenuReader: Send + Sync {
    /// Deliver the snapshot once after the complete query succeeds.
    async fn read(
        &self,
        selection: MenuSelection,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn MenuRows),
    ) -> Result<(), MenuReadError>;
}
