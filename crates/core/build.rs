// 生成内置根密钥的混淆块，写到 OUT_DIR 供运行期还原。
// 密钥来源依次是：环境变量 FSC_BUILTIN_KEY、项目根目录的 builtin-key.txt。
// 两者都没有时报错停下，绝不静默生成：换一把根密钥会让所有旧密文永远打不开。
// 确实要启用新密钥时，显式设置 FSC_BUILTIN_KEY_GENERATE=1。源码里不存明文密钥。
use std::path::{Path, PathBuf};

include!("src/mask.rs");

const KEY_FILE: &str = "builtin-key.txt";

fn main() {
    println!("cargo:rerun-if-env-changed=FSC_BUILTIN_KEY");
    println!("cargo:rerun-if-env-changed=FSC_BUILTIN_KEY_GENERATE");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let key_path = manifest.join("..").join("..").join(KEY_FILE);
    println!("cargo:rerun-if-changed={}", key_path.display());

    let key = load_key(&key_path);
    let blob = obfuscate(&key);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("builtin_key.bin");
    std::fs::write(&out, blob).expect("写入内置密钥失败");
}

fn load_key(path: &Path) -> [u8; 32] {
    if let Ok(hex) = std::env::var("FSC_BUILTIN_KEY") {
        return parse_hex(hex.trim())
            .unwrap_or_else(|| panic!("FSC_BUILTIN_KEY 必须是 64 个十六进制字符"));
    }
    if let Ok(text) = std::fs::read_to_string(path) {
        return parse_hex(text.trim())
            .unwrap_or_else(|| panic!("{} 的内容不是 64 位十六进制", path.display()));
    }
    // 只有显式要求时才生成：默认缺文件就停下，免得换台机器编译出另一把密钥。
    if std::env::var("FSC_BUILTIN_KEY_GENERATE").is_ok_and(|value| value != "0") {
        return generate(path);
    }
    panic!(
        "找不到内置根密钥：{}\n\
         这份文件决定已加密的文件能不能解开，缺了它不能继续编译。\n\
         三条路选一条：\n\
         a) 从备份恢复这个文件（backup 压缩包里带一份）；\n\
         b) 设置环境变量 FSC_BUILTIN_KEY=<64 位十六进制>；\n\
         c) 确实要启用一把全新的密钥（旧密文将全部打不开）：设 FSC_BUILTIN_KEY_GENERATE=1 后重编。",
        path.display()
    );
}

fn generate(path: &Path) -> [u8; 32] {
    use rand::RngCore;
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    std::fs::write(path, format!("{}\n", to_hex(&key))).expect("写入密钥文件失败");
    println!("cargo:warning=已生成新的内置根密钥，写入 {}", path.display());
    println!("cargo:warning=请妥善保管这个文件：丢失后用它加密的文件将无法打开。");
    println!("cargo:warning=在此之前用它加密过的文件，现在都已经打不开了。");
    key
}

fn parse_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(key)
}

fn to_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// 其余位置填随机噪声，密钥字节分散存放并逐字节异或掩码。
fn obfuscate(key: &[u8; 32]) -> Vec<u8> {
    use rand::RngCore;
    let mut blob = vec![0u8; 64];
    rand::thread_rng().fill_bytes(&mut blob);
    for i in 0..32 {
        let mask = key_mask(i / 8);
        blob[key_slot(i)] = key[i] ^ mask[i % 8];
    }
    blob
}
