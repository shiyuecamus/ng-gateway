pub trait ConnectionTrait {
    fn read(&self) -> u64;
}

pub struct DatabaseConnection(pub u64);

impl ConnectionTrait for DatabaseConnection {
    fn read(&self) -> u64 {
        self.0
    }
}

pub struct SelectStatement(pub u64);
