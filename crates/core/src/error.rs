use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Format(&'static str),
    Auth(&'static str),
    UnexpectedEof,
    MetaTooLarge,
    UnsupportedVersion(u16),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "读写失败：{e}"),
            Error::Format(m) => write!(f, "格式错误：{m}"),
            Error::Auth(m) => write!(f, "认证失败：{m}"),
            Error::UnexpectedEof => write!(f, "数据提前结束"),
            Error::MetaTooLarge => write!(f, "元数据超出容量"),
            Error::UnsupportedVersion(v) => write!(f, "不支持的格式版本：{v}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::UnexpectedEof
        } else {
            Error::Io(e)
        }
    }
}
