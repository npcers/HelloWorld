// WebDAV 的 Multi-Status 应答解析：只取需要的几个属性。
use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DavProp {
    pub href: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub quota_used: Option<u64>,
    pub quota_available: Option<u64>,
}

#[derive(Default)]
struct Capture {
    href: Option<String>,
    size: Option<String>,
    mtime: Option<String>,
    quota_used: Option<String>,
    quota_available: Option<String>,
    is_dir: bool,
}

impl Capture {
    fn into_prop(self) -> DavProp {
        DavProp {
            href: self.href.unwrap_or_default(),
            is_dir: self.is_dir,
            size: self.size.and_then(|s| s.trim().parse().ok()),
            mtime: self
                .mtime
                .and_then(|s| httpdate::parse_http_date(s.trim()).ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64),
            quota_used: self.quota_used.and_then(|s| s.trim().parse().ok()),
            quota_available: self.quota_available.and_then(|s| s.trim().parse().ok()),
        }
    }
}

/// 解析 207 应答里的每个 `<response>`，按标签的本地名匹配，不依赖前缀。
pub fn parse_multistatus(xml: &str) -> Result<Vec<DavProp>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut props = Vec::new();
    let mut current: Option<Capture> = None;
    let mut field: Option<&'static str> = None;
    let mut text = String::new();
    let mut depth = 0usize;
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("解析网盘应答失败：{e}"))?;
        match event {
            Event::Start(e) => {
                depth += 1;
                match local(&e) {
                b"response" => current = Some(Capture::default()),
                b"href" | b"getcontentlength" | b"getlastmodified" | b"quota-used-bytes"
                | b"quota-available-bytes" => {
                    field = Some(match local(&e) {
                        b"href" => "href",
                        b"getcontentlength" => "size",
                        b"getlastmodified" => "mtime",
                        b"quota-used-bytes" => "quota_used",
                        _ => "quota_available",
                    });
                    text.clear();
                }
                b"collection" => {
                    if let Some(capture) = current.as_mut() {
                        capture.is_dir = true;
                    }
                }
                _ => {}
                }
            }
            Event::Empty(e) => {
                if local(&e) == b"collection" {
                    if let Some(capture) = current.as_mut() {
                        capture.is_dir = true;
                    }
                }
            }
            Event::Text(e) => {
                if field.is_some() {
                    let value = e
                        .decode()
                        .map_err(|err| format!("解析网盘应答失败：{err}"))?;
                    if value.contains('&') {
                        let plain = quick_xml::escape::unescape(&value)
                            .map_err(|err| format!("解析网盘应答失败：{err}"))?;
                        text.push_str(&plain);
                    } else {
                        text.push_str(&value);
                    }
                }
            }
            Event::End(e) => {
                depth = depth.saturating_sub(1);
                match e.local_name().as_ref() {
                    b"response" => {
                        if let Some(capture) = current.take() {
                            props.push(capture.into_prop());
                        }
                    }
                    b"href" | b"getcontentlength" | b"getlastmodified" | b"quota-used-bytes"
                    | b"quota-available-bytes" => {
                        if let (Some(name), Some(capture)) = (field.take(), current.as_mut()) {
                            let value = std::mem::take(&mut text);
                            match name {
                                "href" => capture.href = Some(value),
                                "size" => capture.size = Some(value),
                                "mtime" => capture.mtime = Some(value),
                                "quota_used" => capture.quota_used = Some(value),
                                _ => capture.quota_available = Some(value),
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => {
                // 应答被截断时标签没闭合：按残缺处理，不返回半截列表。
                if depth != 0 {
                    return Err("解析网盘应答失败：应答不完整".to_string());
                }
                break;
            }
            _ => {}
        }
    }
    Ok(props)
}

fn local<'a>(e: &'a quick_xml::events::BytesStart<'a>) -> &'a [u8] {
    e.local_name().into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_files_and_dirs() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/dav/box/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/box/abc123</d:href>
    <d:propstat><d:prop>
      <d:resourcetype/>
      <d:getcontentlength>4204</d:getcontentlength>
      <d:getlastmodified>Wed, 21 Oct 2015 07:28:00 GMT</d:getlastmodified>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#;
        let props = parse_multistatus(xml).unwrap();
        assert_eq!(props.len(), 2);
        assert_eq!(props[0].href, "/dav/box/");
        assert!(props[0].is_dir);
        assert_eq!(props[1].href, "/dav/box/abc123");
        assert!(!props[1].is_dir);
        assert_eq!(props[1].size, Some(4204));
        assert_eq!(props[1].mtime, Some(1_445_412_480));
    }

    #[test]
    fn parses_quota_and_missing_props() {
        let xml = r#"<multistatus xmlns="DAV:"><response><href>/dav/</href><propstat><prop>
<quota-used-bytes>10</quota-used-bytes><quota-available-bytes>90</quota-available-bytes>
</prop><status>HTTP/1.1 200 OK</status></propstat>
<propstat><prop><getcontentlength/></prop><status>HTTP/1.1 404 Not Found</status></propstat>
</response></multistatus>"#;
        let props = parse_multistatus(xml).unwrap();
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].quota_used, Some(10));
        assert_eq!(props[0].quota_available, Some(90));
        assert_eq!(props[0].size, None);
        assert!(!props[0].is_dir);
    }

    #[test]
    fn rejects_broken_xml() {
        assert!(parse_multistatus("<multistatus><response>").is_err());
    }
}
