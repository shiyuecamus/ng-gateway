use storage::ConnectionTrait as _;

pub fn from_connection(connection: &storage::DatabaseConnection) -> u64 {
    connection.read()
}

pub fn from_parameter<C: storage::ConnectionTrait>(connection: &C) -> u64 {
    connection.read()
}

pub fn from_where<C>(connection: &C) -> u64
where
    C: storage::ConnectionTrait,
{
    connection.read()
}

pub fn from_opaque(connection: &impl storage::ConnectionTrait) -> u64 {
    connection.read()
}

pub fn query() -> storage::SelectStatement {
    storage::SelectStatement(11)
}

pub struct Repository {
    connection: storage::DatabaseConnection,
}

impl Repository {
    pub fn new(value: u64) -> Self {
        Self {
            connection: storage::DatabaseConnection(value),
        }
    }

    pub fn value(&self) -> u64 {
        internal_read(&self.connection)
    }
}

fn internal_read(connection: &storage::DatabaseConnection) -> u64 {
    connection.read()
}

pub trait ConnectionTrait {
    fn current_node(&self) -> u64;
}

pub fn public_node<C: ConnectionTrait>(connection: &C) -> u64 {
    connection.current_node()
}

#[cfg(test)]
pub fn test_read(connection: &storage::DatabaseConnection) -> u64 {
    internal_read(connection)
}
