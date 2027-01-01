#![cfg(not(target_family = "wasm"))]

use rsql_core::{OsKeystore, SecretStore};

#[test]
fn test_os_keystore_profile_isolation() {
    // Initialize keyring v1 first so its one-time platform setup cannot replace the mock.
    // This integration test has its own process and never writes to the platform store.
    let status = keyring::v1::Entry::store_status();
    keyring_core::set_default_store(keyring_core::mock::Store::new().expect("mock keyring"));
    let store = OsKeystore::with_service("rsql-test");
    if status.is_err() {
        assert!(store.set_secret("one", "value").is_err());
        assert!(store.get_secret("one").is_err());
        assert!(store.delete_secret("one").is_err());
        return;
    }
    store.set_secret("one", "value").expect("store");
    assert_eq!(
        store.get_secret("one").expect("read").as_deref(),
        Some("value")
    );
    assert_eq!(store.get_secret("two").expect("other profile"), None);
    store.delete_secret("one").expect("delete");
    assert_eq!(store.get_secret("one").expect("after deletion"), None);
    store.delete_secret("one").expect("idempotent delete");
}
