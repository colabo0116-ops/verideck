//! 로컬 OpenAI 호환 서버 엔드포인트 루프백 가드.
use crate::util::Res;

/// 검증된 로컬 OpenAI 호환 서버 접속 주소.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEndpoint {
    pub host: String,
    pub port: u16,
    pub base_path: String,
    pub is_loopback: bool,
}

impl LocalEndpoint {
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn display_url(&self) -> String {
        format!("http://{}{}", self.host_header(), self.base_path)
    }
}

/// 로컬 모델 엔드포인트 URL을 검증한다. `allow_remote == false`이면 루프백(127.0.0.1, ::1, localhost)만 허용한다.
pub fn check_local_endpoint(url: &str, allow_remote: bool) -> Res<LocalEndpoint> {
    if url.is_empty() || url.bytes().any(|b| b <= 0x20 || b == 0x7f) || url.contains(['?', '#', '@']) {
        return Err("로컬 엔드포인트 URL 형식이 잘못됐습니다 (예: http://127.0.0.1:1234/v1)".into());
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return Err("로컬 엔드포인트는 http:// 주소만 지원합니다 (예: http://127.0.0.1:1234/v1)".into());
    };
    let (authority, raw_path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("로컬 엔드포인트에 호스트가 없습니다".into());
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((h, tail)) = after_open.split_once(']') else {
            return Err("IPv6 주소 대괄호가 닫히지 않았습니다".into());
        };
        if h.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("IPv6 주소 형식이 잘못됐습니다: [{h}]"));
        }
        let port = match tail {
            "" => 80u16,
            t => t.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).filter(|&p| p > 0).ok_or_else(|| format!("포트 번호가 잘못됐습니다: {authority}"))?,
        };
        (h.to_string(), port)
    } else {
        if authority.contains(['[', ']']) {
            return Err("로컬 엔드포인트 호스트 형식이 잘못됐습니다".into());
        }
        let (h, port) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port = p.parse::<u16>().ok().filter(|&n| n > 0).ok_or_else(|| format!("포트 번호가 잘못됐습니다: {authority}"))?;
                (h, port)
            }
            None => (authority, 80u16),
        };
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')) {
            return Err(format!("로컬 엔드포인트 호스트 형식이 잘못됐습니다: {h}"));
        }
        (h.to_string(), port)
    };
    let base_path = raw_path.trim_end_matches('/').to_string();
    if base_path.contains("..") || base_path.contains("//") {
        return Err(format!("로컬 엔드포인트 경로가 잘못됐습니다: {raw_path}"));
    }
    let is_loopback = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !is_loopback && !allow_remote {
        return Err(format!(
            "로컬 모델 엔드포인트({host})는 기본적으로 루프백(127.0.0.1, ::1, localhost)만 허용합니다. 원격 서버를 쓰려면 team.toml의 [providers.local]에 allow_remote = true를 명시하세요"
        ));
    }
    Ok(LocalEndpoint { host, port, base_path, is_loopback })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_endpoint_guard_enforces_loopback_by_default() {
        let ep1 = check_local_endpoint("http://127.0.0.1:1234/v1/", false).unwrap();
        assert_eq!((ep1.host.as_str(), ep1.port, ep1.base_path.as_str(), ep1.is_loopback), ("127.0.0.1", 1234, "/v1", true));
        let ep2 = check_local_endpoint("http://[::1]:11434/v1", false).unwrap();
        assert_eq!((ep2.host.as_str(), ep2.port, ep2.base_path.as_str(), ep2.is_loopback), ("::1", 11434, "/v1", true));
        let ep3 = check_local_endpoint("http://localhost:1234", false).unwrap();
        assert_eq!((ep3.host.as_str(), ep3.port, ep3.base_path.as_str(), ep3.is_loopback), ("localhost", 1234, "", true));

        assert!(check_local_endpoint("http://192.168.0.10:1234/v1", false).unwrap_err().contains("루프백"));
        assert!(check_local_endpoint("http://example.com:1234/v1", false).is_err());
        let rem = check_local_endpoint("http://100.64.0.1:1234/v1", true).unwrap();
        assert!(!rem.is_loopback && rem.port == 1234);

        for bad in [
            "https://127.0.0.1:1234/v1",
            "http://user:pass@127.0.0.1:1234/v1",
            "http://127.0.0.1:1234/v1?x=1",
            "http://127.0.0.1:1234/v1#frag",
            "http://127.0.0.1:1234/v1\r\nX-Inject: 1",
            "http://127.0.0.1:0/v1",
            "",
        ] {
            assert!(check_local_endpoint(bad, true).is_err(), "{bad}");
        }
    }
}
