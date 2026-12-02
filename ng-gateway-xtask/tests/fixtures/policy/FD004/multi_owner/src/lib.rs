pub struct Authority {
    pub permits_write: bool,
}

#[derive(Default)]
pub struct Journal {
    committed: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Denied;

impl Journal {
    pub fn commit(&mut self, authority: &Authority, next: u64) -> Result<u64, Denied> {
        if !authority.permits_write {
            return Err(Denied);
        }
        self.committed = next;
        Ok(next)
    }
}

pub fn apply(authority: &Authority, journal: &mut Journal, next: u64) -> Result<u64, Denied> {
    if !authority.permits_write {
        return Err(Denied);
    }
    journal.committed = next;
    Ok(next)
}

pub fn delegated(authority: &Authority, journal: &mut Journal, next: u64) -> Result<u64, Denied> {
    journal.commit(authority, next)
}

pub fn handed_off(authority: &Authority, journal: &mut Journal, next: u64) -> Result<u64, Denied> {
    apply(authority, journal, next)
}

pub fn read_state(journal: &mut Journal, include: bool) -> Option<u64> {
    include.then_some(journal.committed)
}

pub fn scratch(journal: &mut Journal, next: u64) -> u64 {
    let previous = journal.committed;
    let mut journal = Journal { committed: previous };
    journal.committed += next;
    journal.committed
}

#[derive(Debug, PartialEq, Eq)]
pub struct Window {
    pub start: u64,
    pub end: u64,
}

pub fn window(start: u64, end: u64) -> Window {
    Window { start, end }
}

pub fn sum(left: u64, right: u64) -> u64 {
    left + right
}

#[cfg(test)]
mod tests {
    use super::{
        apply, delegated, handed_off, read_state, scratch, sum, window, Authority, Denied, Journal,
        Window,
    };

    #[test]
    fn only_actual_owner_changes() {
        let allowed = Authority { permits_write: true };
        let rejected = Authority { permits_write: false };
        let mut journal = Journal::default();
        assert_eq!(apply(&rejected, &mut journal, 5), Err(Denied));
        assert_eq!(read_state(&mut journal, true), Some(0));
        assert_eq!(apply(&allowed, &mut journal, 7), Ok(7));
        assert_eq!(delegated(&allowed, &mut journal, 11), Ok(11));
        assert_eq!(delegated(&rejected, &mut journal, 13), Err(Denied));
        assert_eq!(handed_off(&rejected, &mut journal, 15), Err(Denied));
        assert_eq!(handed_off(&allowed, &mut journal, 12), Ok(12));
        assert_eq!(scratch(&mut journal, 2), 14);
        assert_eq!(read_state(&mut journal, true), Some(12));
        assert_eq!(window(3, 8), Window { start: 3, end: 8 });
        assert_eq!(sum(3, 8), 11);
    }
}
