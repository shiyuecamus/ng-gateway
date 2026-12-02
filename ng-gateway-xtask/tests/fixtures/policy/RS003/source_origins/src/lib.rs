mod reused;

#[cfg(test)]
mod test_helpers;

pub fn value() -> usize {
    reused::value()
}

#[cfg(not(test))]
mod generated_imports {
    macro_rules! use_numbers {
        () => {
            use self::numbers::*;
        };
    }

    mod numbers {
        pub(super) const LIMIT: usize = 7;
    }

    use_numbers!();
    const _: [(); LIMIT] = [(); 7];
}
