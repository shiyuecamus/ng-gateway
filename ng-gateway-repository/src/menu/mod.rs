use crate::menu::read::MenuSnapshot;
mod read;

use async_trait::async_trait;
use ng_gateway_domain::ports::menu::{MenuReadError, MenuReader, MenuRows, MenuSelection};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use sea_orm::DatabaseConnection;

/// Read the installed menu tree through the host repository.
pub(crate) struct MenuRepository {
    db: DatabaseConnection,
}

impl MenuRepository {
    /// Bind menu reads to the pool owned by this installation.
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

#[async_trait(?Send)]
impl MenuReader for MenuRepository {
    async fn read(
        &self,
        selection: MenuSelection,
        receiving: &Shared<DataLease>,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn MenuRows),
    ) -> Result<(), MenuReadError> {
        let snapshot = match selection {
            MenuSelection::WithStatus(status) => {
                MenuSnapshot::with_status(self.db.clone(), status, receiving).await?
            }
            MenuSelection::Assigned { roles, status } => {
                let snapshot =
                    MenuSnapshot::assigned(self.db.clone(), &roles, status, receiving).await?;
                drop(roles);
                snapshot
            }
        };
        consume(&snapshot);
        Ok(())
    }
}
