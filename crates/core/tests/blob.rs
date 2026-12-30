use fsc_core::{open_blob, seal_blob, RootKey};

fn root() -> RootKey {
    RootKey::from_bytes([7u8; 32])
}

#[test]
fn blob_roundtrip() {
    let key = root();
    let blob = seal_blob(&key, b"https://dav.example", b"hunter2");
    assert_eq!(open_blob(&key, b"https://dav.example", &blob).unwrap(), b"hunter2");
}

#[test]
fn blob_empty_plaintext() {
    let key = root();
    let blob = seal_blob(&key, b"aad", b"");
    assert_eq!(open_blob(&key, b"aad", &blob).unwrap(), b"");
}

#[test]
fn blob_rejects_other_aad() {
    let key = root();
    let blob = seal_blob(&key, b"https://a.example", b"hunter2");
    assert!(open_blob(&key, b"https://b.example", &blob).is_err());
}

#[test]
fn blob_rejects_other_key() {
    let blob = seal_blob(&root(), b"aad", b"hunter2");
    let other = RootKey::from_bytes([8u8; 32]);
    assert!(open_blob(&other, b"aad", &blob).is_err());
}

#[test]
fn blob_rejects_tamper_and_truncation() {
    let key = root();
    let blob = seal_blob(&key, b"aad", b"hunter2");
    let mut flipped = blob.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    assert!(open_blob(&key, b"aad", &flipped).is_err());
    assert!(open_blob(&key, b"aad", &blob[..blob.len() - 1]).is_err());
    assert!(open_blob(&key, b"aad", &blob[..8]).is_err());
}

#[test]
fn blob_nonce_is_random() {
    let key = root();
    let a = seal_blob(&key, b"aad", b"hunter2");
    let b = seal_blob(&key, b"aad", b"hunter2");
    assert_ne!(a, b);
    assert_eq!(a.len(), b.len());
}
