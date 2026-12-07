pub mod owner {
    pub struct Token;
}

pub use owner::Token as Old;

mod parent {
    pub(crate)
    use super::owner::Token as CrateToken;

    mod nested {
        pub(super) use crate::owner::Token as ParentToken;
        pub(self) use crate::owner::Token as SelfToken;
        pub(in crate::parent) use crate::owner::Token as ScopedToken;

        const _: Option<(ParentToken, SelfToken, ScopedToken)> = None;
    }

    const _: Option<CrateToken> = None;
}
