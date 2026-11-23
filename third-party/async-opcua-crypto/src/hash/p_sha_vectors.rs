//! Independent OpenSSL3.6.2 TLS1-PRF vectors for native P_SHA output boundaries.
//! Source binding: roadmap/evidence/2026-10-16-c2-byte-ownership/crypto-kdf-independent-vectors.json.

use super::*;

#[test]
fn native_key_material_matches_independent_openssl_vectors() -> Result<(), Error> {
    let secret = std::array::from_fn::<_, 32, _>(|index| index as u8);
    let seed = std::array::from_fn::<_, 32, _>(|index| (index + 128) as u8);
    for (sha256,length,expected) in [
        (false, 1, "2f"),
        (false, 19, "2f738c0d36c86c17dc1c0c4578d6a194847b81"),
        (false, 20, "2f738c0d36c86c17dc1c0c4578d6a194847b8170"),
        (false, 21, "2f738c0d36c86c17dc1c0c4578d6a194847b817095"),
        (false, 31, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac"),
        (false, 32, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c"),
        (false, 33, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65"),
        (false, 48, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65c6792491c962f86e5e0e6a721bbe08"),
        (false, 64, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65c6792491c962f86e5e0e6a721bbe089fac625f1bb675de6f7505e6f9f876d1"),
        (false, 72, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65c6792491c962f86e5e0e6a721bbe089fac625f1bb675de6f7505e6f9f876d13931c23e12b6613d"),
        (false, 80, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65c6792491c962f86e5e0e6a721bbe089fac625f1bb675de6f7505e6f9f876d13931c23e12b6613dd43fadcc1375c823"),
        (false, 100, "2f738c0d36c86c17dc1c0c4578d6a194847b817095b34c840403604f0947ac4c65c6792491c962f86e5e0e6a721bbe089fac625f1bb675de6f7505e6f9f876d13931c23e12b6613dd43fadcc1375c823f58f8c6da49a65203111950d77012d63be553d33"),
        (true, 1, "a3"),
        (true, 19, "a32cfbeae0a5afe142dadbecb94195a2685c99"),
        (true, 20, "a32cfbeae0a5afe142dadbecb94195a2685c9954"),
        (true, 21, "a32cfbeae0a5afe142dadbecb94195a2685c99541c"),
        (true, 31, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648"),
        (true, 32, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ff"),
        (true, 33, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7"),
        (true, 48, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7689712d1babf38c6352b86e5c0881a"),
        (true, 64, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7689712d1babf38c6352b86e5c0881a52af7b418d551caa289df8cf84278e70"),
        (true, 72, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7689712d1babf38c6352b86e5c0881a52af7b418d551caa289df8cf84278e708081af129e631f1a"),
        (true, 80, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7689712d1babf38c6352b86e5c0881a52af7b418d551caa289df8cf84278e708081af129e631f1a8c56f073c2d50ce8"),
        (true, 100, "a32cfbeae0a5afe142dadbecb94195a2685c99541cf5b71e9efd592a4b3648ffe7689712d1babf38c6352b86e5c0881a52af7b418d551caa289df8cf84278e708081af129e631f1a8c56f073c2d50ce839e702680071d42d965bce6a7038cc8ad5d32596"),
    ] {
        let mut actual=[0u8;100];
        if sha256 {p_sha256(&secret,&seed,&mut actual[..length])?;}else{p_sha1(&secret,&seed,&mut actual[..length])?;}
        assert_eq!(&actual[..length],crate::from_hex(expected).as_slice());
    }
    let mut empty = [];
    p_sha1(&secret, &seed, &mut empty)?;
    p_sha256(&secret, &seed, &mut empty)?;
    Ok(())
}
