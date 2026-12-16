//! A separate peer invocation is legal. Linking it directly or through another tool is not.
use std::{env, error::Error, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "direct")]
    assert_eq!(network::reply(), 9);
    #[cfg(feature = "transitive")]
    assert_eq!(adapter::sample(), 5);
    let peer = env::args_os().nth(1).ok_or("No compiled peer")?;
    let result = Command::new(peer).output()?;
    if !result.status.success() || result.stdout != b"independent reply\n" {
        return Err("Unexpected peer response".into());
    }
    Ok(())
}
