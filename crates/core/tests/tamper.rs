mod common;

use common::*;
use fsc_core::*;

fn three_chunks() -> Vec<u8> {
    seal(&random_bytes(3 * CHUNK as usize), "v.bin")
}

fn expect_open_auth(blob: Vec<u8>, what: &str) {
    let src = MemSource::new(blob);
    match Container::open(&src, &test_root()) {
        Err(Error::Auth(_)) => {}
        Err(e) => panic!("{what}：应当是认证失败，实际是 {e}"),
        Ok(_) => panic!("{what}：应当失败，却成功打开了"),
    }
}

fn expect_chunk_auth(blob: Vec<u8>, index: u64, what: &str) {
    let (c, src) = open(blob);
    let mut buf = Vec::new();
    match c.read_chunk(&src, index, &mut buf) {
        Err(Error::Auth(_)) => {}
        Err(e) => panic!("{what}：应当是认证失败，实际是 {e}"),
        Ok(_) => panic!("{what}：应当失败，却解密成功"),
    }
}

#[test]
fn flip_chunk_count_field() {
    let mut b = three_chunks();
    b[20] ^= 0x01;
    expect_open_auth(b, "改块数");
}

#[test]
fn flip_salt_byte() {
    let mut b = three_chunks();
    b[30] ^= 0x80;
    expect_open_auth(b, "改文件盐");
}

#[test]
fn flip_wrapped_dek_byte() {
    let mut b = three_chunks();
    b[FIXED_LEN + 20] ^= 0x01;
    expect_open_auth(b, "改包裹密钥");
}

#[test]
fn flip_chunk_ciphertext() {
    let mut b = three_chunks();
    b[(DATA_OFFSET + 10) as usize] ^= 0x01;
    expect_chunk_auth(b, 0, "改数据块密文");
}

#[test]
fn flip_chunk_tag() {
    let mut b = three_chunks();
    b[(DATA_OFFSET + CHUNK as u64) as usize] ^= 0x01;
    expect_chunk_auth(b, 0, "改数据块标签");
}

#[test]
fn flip_last_chunk_tag() {
    let mut b = three_chunks();
    let last = DATA_OFFSET + 2 * (CHUNK as u64 + TAG_LEN as u64) + CHUNK as u64 + 5;
    b[last as usize] ^= 0x01;
    expect_chunk_auth(b, 2, "改末块标签");
}

#[test]
fn truncate_last_chunk() {
    let b = three_chunks();
    let cut = b.len() - (CHUNK as usize + TAG_LEN);
    expect_open_auth(b[..cut].to_vec(), "截掉末块");
}

#[test]
fn truncate_mid_chunk() {
    let b = three_chunks();
    let cut = b.len() - 100;
    // v2 头 108 字节之外没有元数据块：截在末块中间时容器仍能打开（块数推导一致），
    // 但末块的密文/标签对不上，读该块时认证失败。
    expect_chunk_auth(b[..cut].to_vec(), 2, "截断在块中间");
}

#[test]
fn swap_two_chunks() {
    let mut b = three_chunks();
    let size = CHUNK as usize + TAG_LEN;
    let start = DATA_OFFSET as usize;
    let first = b[start..start + size].to_vec();
    let second = b[start + size..start + 2 * size].to_vec();
    b[start..start + size].copy_from_slice(&second);
    b[start + size..start + 2 * size].copy_from_slice(&first);
    expect_chunk_auth(b, 0, "交换两块");
}

#[test]
fn replace_chunk_with_other_file_chunk() {
    let mut b = three_chunks();
    let other = seal(&random_bytes(3 * CHUNK as usize), "w.bin");
    let size = CHUNK as usize + TAG_LEN;
    let start = DATA_OFFSET as usize;
    b[start..start + size].copy_from_slice(&other[start..start + size]);
    expect_chunk_auth(b, 0, "换成另一个文件的块");
}

#[test]
fn swap_meta_between_files() {
    let mut b = three_chunks();
    let other = seal(&random_bytes(3 * CHUNK as usize), "x.bin");
    // v2 里头部（固定头 + 包裹密钥）自洽：换成另一个文件的头部后容器仍能打开（解出的是对方的 DEK），
    // 但数据块是用本文件的 DEK 加密的，读块时认证失败。
    let range = 0..HEADER_LEN;
    b[range.clone()].copy_from_slice(&other[range]);
    expect_chunk_auth(b, 0, "换成另一个文件的头部（盐/密钥）");
}

#[test]
fn wrong_root_key() {
    let src = MemSource::new(three_chunks());
    let other = RootKey::from_bytes([0x11; 32]);
    match Container::open(&src, &other) {
        Err(Error::Auth(_)) => {}
        Err(e) => panic!("应当是认证失败，实际是 {e}"),
        Ok(_) => panic!("错误根密钥却成功打开了"),
    }
}
