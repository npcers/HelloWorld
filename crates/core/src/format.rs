use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// 密文容器格式 v2：固定头（48B）+ 根密钥包裹的 DEK（60B）+ 独立认证的数据块。
/// 文件名等元数据不再写在容器里，由目录级加密索引 `.fscindex` 统一维护。
pub const MAGIC: [u8; 4] = [0x9E, 0x37, 0x79, 0xB9];
pub const FORMAT_VERSION: u16 = 2;
pub const FIXED_LEN: usize = 48;
pub const WRAPPED_DEK_LEN: usize = 60;
pub const HEADER_LEN: usize = FIXED_LEN + WRAPPED_DEK_LEN;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const DATA_OFFSET: u64 = HEADER_LEN as u64;
pub const DEFAULT_CHUNK_SIZE: u32 = 1024 * 1024;
pub const MIN_CHUNK_SIZE: u32 = 4 * 1024;
pub const MAX_CHUNK_SIZE: u32 = 64 * 1024 * 1024;
pub const MAX_NAME_BYTES: usize = 255;

#[derive(Debug, Clone)]
pub struct Header {
    pub version: u16,
    pub chunk_size: u32,
    pub chunk_count: u64,
    pub salt: [u8; 16],
}

impl Header {
    pub fn encode(&self) -> [u8; FIXED_LEN] {
        let mut out = [0u8; FIXED_LEN];
        out[0..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        // 6..8 flags 保留为 0
        out[8..12].copy_from_slice(&self.chunk_size.to_le_bytes());
        // 12..16 保留为 0
        out[16..24].copy_from_slice(&self.chunk_count.to_le_bytes());
        out[24..40].copy_from_slice(&self.salt);
        // 40..48 保留为 0
        out
    }

    pub fn decode(b: &[u8; FIXED_LEN]) -> Result<Self> {
        if b[0..4] != MAGIC {
            return Err(Error::Format("magic"));
        }
        let version = u16::from_le_bytes([b[4], b[5]]);
        if version != FORMAT_VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        if b[6..8] != [0, 0] || b[12..16] != [0, 0, 0, 0] || b[40..48] != [0; 8] {
            return Err(Error::Format("reserved"));
        }
        let chunk_size = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) {
            return Err(Error::Format("chunk size"));
        }
        let chunk_count = u64::from_le_bytes(b[16..24].try_into().expect("固定长度"));
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&b[24..40]);
        Ok(Self {
            version,
            chunk_size,
            chunk_count,
            salt,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Dir,
}

/// 把元数据里的原始名变成一个能落到本机磁盘上的名字。
/// 逐条替换 Windows 不接受的部分，替换后仍然可能撞上保留设备名，那就加下划线。
/// 返回的名字一定能被 `File::create` 接受（长度不超过 255 字节）。
pub fn export_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '/' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    // 结尾的点和空格会被 Windows 悄悄吃掉，导致导出后名字与元数据对不上。
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    if out.is_empty() || out == "." || out == ".." {
        out.push('_');
    }
    if is_reserved_device(&out) {
        out.insert(0, '_');
    }
    // 按字节截断到 255（保留字符边界）。
    while out.len() > MAX_NAME_BYTES {
        out.pop();
    }
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    out
}

/// Windows 保留设备名：主名（第一个点之前）不分大小写等于这些就不合法。
fn is_reserved_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    // COM1-COM9 与 LPT1-LPT9 是保留名；COM0/LPT0 不是。
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            if rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9') {
                return true;
            }
        }
    }
    false
}

/// 随机密文文件名：128 bit 随机数的十六进制，无扩展名。
pub fn random_name() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_name_replaces_what_windows_rejects() {
        assert_eq!(export_name("普通.txt"), "普通.txt");
        assert_eq!(export_name("a:b?c*d.txt"), "a_b_c_d.txt");
        assert_eq!(export_name("引号\"尖<括>竖|.txt"), "引号_尖_括_竖_.txt");
        assert_eq!(export_name("换行\n制表\t.txt"), "换行_制表_.txt");
        assert_eq!(export_name("尾部有点..."), "尾部有点");
        assert_eq!(export_name("尾部有空格   "), "尾部有空格");
        assert_eq!(export_name(""), "_");
        assert_eq!(export_name("."), "_");
        assert_eq!(export_name(".."), "_");
        assert_eq!(export_name("/"), "_");
    }

    #[test]
    fn export_name_escapes_reserved_devices() {
        for name in ["CON", "con", "NUL", "nul.txt", "AUX", "PRN", "COM1", "com9.dat", "LPT1"] {
            let fixed = export_name(name);
            assert!(fixed.starts_with('_'), "{name} → {fixed}");
            assert!(!is_reserved_device(&fixed));
        }
        // 不是保留名的相近写法原样保留。
        for name in ["CONSOLE", "COM10", "COM0", "LPT0.txt", "条件"] {
            assert_eq!(export_name(name), name);
        }
    }

    #[test]
    fn export_name_keeps_names_within_limits() {
        let long = "字".repeat(200);
        assert!(export_name(&long).len() <= MAX_NAME_BYTES);
        // 超出后截断，不能留下结尾的半个字符或结尾的点。
        let dotted = format!("{}.", "a".repeat(300));
        let fixed = export_name(&dotted);
        assert!(fixed.len() <= MAX_NAME_BYTES);
        assert!(!fixed.ends_with('.'));
    }

    #[test]
    fn header_roundtrip_and_rejects_old_version() {
        let h = Header {
            version: FORMAT_VERSION,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunk_count: 3,
            salt: [7u8; 16],
        };
        let encoded = h.encode();
        let decoded = Header::decode(&encoded).unwrap();
        assert_eq!(decoded.chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(decoded.chunk_count, 3);
        let mut old = encoded;
        old[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(Header::decode(&old).is_err());
    }
}
