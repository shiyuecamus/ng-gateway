pub mod domain {
    use database as backing;

    pub struct Public {
        pub nested: Option<Vec<backing::Row>>,
        private: Option<backing::Row>,
    }

    impl Public {
        pub fn public_rows(&self) -> &[backing::Row] {
            self.nested.as_deref().unwrap_or(&[])
        }

        pub fn has_private_row(&self) -> bool {
            self.private.is_some()
        }
    }

    pub enum Read {
        Storage { row: backing::Row },
        Number(u64),
    }

    pub type Rows = [Option<backing::Row>; 2];

    pub trait Projection {
        fn next_cursor(&self) -> impl backing::Cursor<Row = backing::Row>;
    }

    pub fn plain_id(id: u64) -> u64 {
        id
    }
}

mod hidden {
    pub struct Private {
        pub row: database::Row,
    }

    impl Private {
        pub fn row(&self) -> &database::Row {
            &self.row
        }
    }
}
