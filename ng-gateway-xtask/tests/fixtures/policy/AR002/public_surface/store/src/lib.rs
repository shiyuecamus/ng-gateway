pub struct Row;

pub trait Cursor {
    type Row;

    fn next(&mut self) -> Option<Self::Row>;
}
