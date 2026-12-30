// 内置根密钥的混淆参数。构建脚本与运行期共用同一份实现。

/// 第 record 段密钥字节的掩码，由固定种子经 SplitMix64 派生。
pub fn key_mask(record: usize) -> [u8; 8] {
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ ((record as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
    let mut out = [0u8; 8];
    for b in out.iter_mut() {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *b = (z ^ (z >> 31)) as u8;
    }
    out
}

/// 密钥第 i 个字节在混淆块里的位置。步长 7 与 64 互质，所以这是 0..64 上的双射。
pub fn key_slot(i: usize) -> usize {
    (i * 7 + 3) % 64
}
