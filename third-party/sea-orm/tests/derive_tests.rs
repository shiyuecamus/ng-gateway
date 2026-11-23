use sea_orm::{
    ConnectionTrait, DbBackend, DbErr, FromQueryResult, MockDatabase, Statement, TryGetable,
};
use std::collections::BTreeMap;

#[derive(FromQueryResult)]
struct SimpleTest {
    _foo: i32,
    _bar: String,
}

#[derive(FromQueryResult)]
struct GenericTest<T: TryGetable> {
    _foo: i32,
    _bar: T,
}

#[derive(FromQueryResult)]
struct DoubleGenericTest<T: TryGetable, F: TryGetable> {
    _foo: T,
    _bar: F,
}

#[derive(FromQueryResult)]
struct BoundsGenericTest<T: TryGetable + Copy + Clone + 'static> {
    _foo: T,
}

#[derive(FromQueryResult)]
struct WhereGenericTest<T>
where
    T: TryGetable + Copy + Clone + 'static,
{
    _foo: T,
}

#[derive(FromQueryResult)]
struct AlreadySpecifiedBoundsGenericTest<T: TryGetable> {
    _foo: T,
}

#[derive(FromQueryResult)]
struct MixedGenericTest<T: TryGetable + Clone, F>
where
    F: TryGetable + Copy + Clone + 'static,
{
    _foo: T,
    _bar: F,
}

trait MyTrait {
    type Item: TryGetable;
}

#[derive(FromQueryResult)]
struct TraitAssociateTypeTest<T>
where
    T: MyTrait,
{
    _foo: T::Item,
}

#[derive(FromQueryResult)]
struct FromQueryAttributeTests {
    #[sea_orm(skip)]
    _foo: i32,
    _bar: String,
}

#[derive(FromQueryResult)]
struct FromQueryResultNested {
    #[sea_orm(nested)]
    _test: SimpleTest,
}

/// Selects a concrete associated decoder for the original generic fixture.
struct IntegerField;

impl MyTrait for IntegerField {
    type Item = i32;
}

/// Exercise the original generic, skipped, and nested derive shapes through row decoding.
#[smol_potat::test]
async fn query_derives_decode_original_generic_and_nested_shapes() -> Result<(), DbErr> {
    let text_row = BTreeMap::from([
        ("_foo".to_owned(), 7.into()),
        ("_bar".to_owned(), "fixture".into()),
    ]);
    let numeric_row = BTreeMap::from([
        ("_foo".to_owned(), 7.into()),
        ("_bar".to_owned(), 11.into()),
    ]);
    let db = MockDatabase::new(DbBackend::Postgres)
        .append_query_results([[text_row], [numeric_row]])
        .into_connection();
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT fixture",
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("expected the text fixture row".to_owned()))?;

    let simple = SimpleTest::from_query_result(&row, "")?;
    assert_eq!(simple._foo, 7);
    assert_eq!(simple._bar, "fixture");
    let generic = GenericTest::<String>::from_query_result(&row, "")?;
    assert_eq!(generic._foo, 7);
    assert_eq!(generic._bar, "fixture");
    let double = DoubleGenericTest::<i32, String>::from_query_result(&row, "")?;
    assert_eq!(double._foo, 7);
    assert_eq!(double._bar, "fixture");
    assert_eq!(
        BoundsGenericTest::<i32>::from_query_result(&row, "")?._foo,
        7
    );
    assert_eq!(
        WhereGenericTest::<i32>::from_query_result(&row, "")?._foo,
        7
    );
    assert_eq!(
        AlreadySpecifiedBoundsGenericTest::<i32>::from_query_result(&row, "")?._foo,
        7
    );
    assert_eq!(
        TraitAssociateTypeTest::<IntegerField>::from_query_result(&row, "")?._foo,
        7
    );
    let skipped = FromQueryAttributeTests::from_query_result(&row, "")?;
    assert_eq!(skipped._foo, 0);
    assert_eq!(skipped._bar, "fixture");
    let nested = FromQueryResultNested::from_query_result(&row, "")?;
    assert_eq!(nested._test._foo, 7);
    assert_eq!(nested._test._bar, "fixture");

    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT numeric fixture",
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("expected the numeric fixture row".to_owned()))?;
    let mixed = MixedGenericTest::<i32, i32>::from_query_result(&row, "")?;
    assert_eq!(mixed._foo, 7);
    assert_eq!(mixed._bar, 11);
    Ok(())
}
