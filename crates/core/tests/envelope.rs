mod common;

use std::fs;

use common::*;
use fsc_core::*;

#[test]
fn rewrap_only_changes_wrapped_dek() {
    let data = random_bytes(3 * CHUNK as usize);
    let blob = seal(&data, "e.bin");
    let (c, _) = open(blob.clone());
    let new_root = RootKey::from_bytes([0x99; 32]);
    let head = c.rewrapped_header(&new_root);

    let mut new_blob = blob.clone();
    new_blob[FIXED_LEN..HEADER_LEN].copy_from_slice(&head[FIXED_LEN..]);
    assert_eq!(&new_blob[..FIXED_LEN], &blob[..FIXED_LEN]);
    assert_eq!(&new_blob[HEADER_LEN..], &blob[HEADER_LEN..]);

    let src = MemSource::new(new_blob.clone());
    assert!(matches!(
        Container::open(&src, &test_root()),
        Err(Error::Auth(_))
    ));

    let src = MemSource::new(new_blob);
    let c2 = Container::open(&src, &new_root).unwrap();
    let mut out = Vec::new();
    c2.decrypt_to(&src, &mut out).unwrap();
    assert_eq!(out, data);
}

#[test]
fn rewrap_file_in_place_works() {
    let dir = std::env::temp_dir().join(format!(
        "fsc-rewrap-{}-{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("container");
    let data = random_bytes(2 * CHUNK as usize);
    fs::write(&path, seal(&data, "f.bin")).unwrap();

    let new_root = RootKey::from_bytes([0x77; 32]);
    rewrap_file_in_place(&path, &test_root(), &new_root).unwrap();

    let src = FileSource::open(&path).unwrap();
    assert!(matches!(
        Container::open(&src, &test_root()),
        Err(Error::Auth(_))
    ));
    let c = Container::open(&src, &new_root).unwrap();
    let mut out = Vec::new();
    c.decrypt_to(&src, &mut out).unwrap();
    assert_eq!(out, data);

    fs::remove_dir_all(&dir).unwrap();
}
