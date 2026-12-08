use anyhow::Result as AnyhowResult;
use async_trait::async_trait;
use path_attributes::independent_tests;
use path_owner::{
    backend::{Builder, Packet},
    safe_builder,
};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    time::Duration,
};
use tokio::{runtime::Builder as TokioRuntimeBuilder, time};

pub trait Projection {
    type Item;
    fn value() -> Self::Item;
}

pub fn retained<T: Projection>() -> T::Item {
    <T as Projection>::value()
}

pub trait Collection<T: Projection> {
    fn first(values: Vec<T::Item>) -> Option<T::Item> {
        values.into_iter().next()
    }
}

pub struct Factory<T>(pub T);

impl<T> Factory<T>
where
    T: Projection,
    T::Item: Copy,
{
    pub fn load(&self) -> T::Item {
        T::value()
    }

    pub fn initial(&self) -> T::Item
    where
        T::Item: Default,
    {
        T::Item::default()
    }
}

#[async_trait]
pub trait AsyncProjection<T: Projection> {
    async fn fetch(&self) -> T::Item {
        let value: T::Item = T::value();
        value
    }
}

#[async_trait]
impl<T> AsyncProjection<T> for Factory<T>
where
    T: Projection + Sync,
    T::Item: Copy,
{
}

pub struct Field {
    pub builder: Builder,
}

#[independent_tests]
pub struct RetainedItem;

pub fn standard(input: StdResult<u8>) -> AnyhowResult<Result<u8, StdErrorKind>> {
    Ok(input.map_err(|error| error.kind()))
}

pub fn sqlite() -> Builder {
    let _runtime = TokioRuntimeBuilder::new_current_thread().enable_all();
    safe_builder!()
}

pub async fn selected() {
    tokio::select! {
        _ = time::sleep(Duration::ZERO) => { let _ = Vec::<Builder>::new(); }
    };
}

type CounterPacket = Packet<u16>;

pub fn record_through_alias() -> Option<u16> {
    record_input!(CounterPacket::Receipt)
}

#[cfg(test)]
mod tests {
    use super::{record_through_alias, sqlite, AsyncProjection, Collection, Factory, Projection};
    use anyhow::Result as AnyhowResult;
    use std::io::ErrorKind as StdErrorKind;
    use tokio::runtime::Builder;

    struct Number;

    impl Projection for Number {
        type Item = u16;

        fn value() -> Self::Item {
            42
        }
    }

    impl Collection<Number> for Factory<Number> {}

    #[test]
    fn exported_macro_retains_its_defining_crate() {
        let _ = sqlite();
    }

    #[test]
    fn projections_keep_their_owning_trait_and_impl_bindings() {
        assert_eq!(Factory(Number).load(), 42);
        assert_eq!(Factory(Number).initial(), 0);
        assert_eq!(Factory::<Number>::first(vec![7, 11]), Some(7));
    }

    #[test]
    fn attributed_projections_use_compiled_generic_bindings() -> AnyhowResult<()> {
        let runtime = Builder::new_current_thread().build()?;
        assert_eq!(runtime.block_on(Factory(Number).fetch()), 42);
        Ok(())
    }

    #[test]
    fn nested_record_uses_alias() {
        assert_eq!(record_through_alias(), Some(17));
    }

    #[tokio::test]
    async fn attributed_macro_uses_short_variant() {
        let cause = StdErrorKind::TimedOut;
        assert!(matches!(cause, StdErrorKind::TimedOut));
    }
}
