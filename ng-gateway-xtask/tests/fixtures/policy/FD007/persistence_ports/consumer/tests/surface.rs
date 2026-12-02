use fixture_repository::{
    from_connection, from_opaque, from_parameter, from_where, public_node, query, ConnectionTrait,
    Repository,
};
use fixture_store::DatabaseConnection;

struct GatewayNode(u64);

impl ConnectionTrait for GatewayNode {
    fn current_node(&self) -> u64 {
        self.0
    }
}

#[test]
fn external_caller_sees_boundaries() {
    let connection = DatabaseConnection(7);
    assert_eq!(from_connection(&connection), 7);
    assert_eq!(from_parameter(&connection), 7);
    assert_eq!(from_where(&connection), 7);
    assert_eq!(from_opaque(&connection), 7);
    assert_eq!(query().0, 11);
    assert_eq!(Repository::new(5).value(), 5);
    assert_eq!(public_node(&GatewayNode(3)), 3);
}
