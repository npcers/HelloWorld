//! 加密容器格式 v2。
//!
//! 布局：固定头（明文）→ 被根密钥包裹的文件密钥 → 若干独立认证的数据块。
//! 不存储文件名等元数据（由目录级 `.fscindex` 加密索引维护），不填充、无元数据块。

mod builtin;
mod blob;
mod crypto;
mod error;
mod format;
mod io;
mod key;
mod mask;
mod mime;
mod reader;
mod token;
mod writer;

pub use blob::{open_blob, seal_blob};
pub use builtin::builtin_root_key;
pub use error::{Error, Result};
pub use format::{
    export_name, random_name, EntryKind, Header, DATA_OFFSET, DEFAULT_CHUNK_SIZE, FIXED_LEN,
    FORMAT_VERSION, HEADER_LEN, MAX_CHUNK_SIZE, MIN_CHUNK_SIZE, NONCE_LEN, TAG_LEN,
    WRAPPED_DEK_LEN,
};
pub use io::{FileSource, MemSource, ReadAt};
pub use key::{DataKey, RootKey};
pub use mime::guess_mime;
pub use reader::{rewrap_file_in_place, Container};
pub use token::{open_token, read_token_plain, seal_token, token_aad, token_id};
pub use writer::{chunk_count_of, encrypt_stream, sealed_len, EncryptOptions, EncryptStats};
