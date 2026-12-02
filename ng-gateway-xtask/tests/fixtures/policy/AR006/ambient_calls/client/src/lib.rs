mod isolated { pub fn get_db_connection() -> u32 { 2 } }
pub fn legacy() -> u32 { renamed::get_db_connection() }
pub fn scoped() -> u32 { isolated::get_db_connection() }
