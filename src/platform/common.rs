//! 3-OS(macOS · Linux · Windows 11) 플랫폼 백엔드가 공유하는 순수 파싱·검증 로직.
//! 모든 OS에서 항상 컴파일되고 단위 테스트로 검증된다.
#![allow(dead_code)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Linux `/proc/<pid>/stat`에서 프로세스 시작 시각(`starttime`, 필드 22 = `)` 뒤 20번째 토큰)을 추출한다.
/// 프로세스 이름(`comm`)에 공백이나 괄호가 포함돼도 마지막 `')'`를 기준으로 파싱해 안전하다.
pub fn parse_proc_stat_starttime(stat_content: &str) -> Option<u64> {
    parse_proc_stat_ppid_and_starttime(stat_content).map(|(_, st)| st)
}

/// Linux `/proc/<pid>/stat`에서 `(ppid, starttime)`을 추출한다.
pub fn parse_proc_stat_ppid_and_starttime(stat_content: &str) -> Option<(i32, u64)> {
    let rparen = stat_content.rfind(')')?;
    let after = stat_content.get(rparen + 1..)?.trim_start();
    // `)` 바로 다음 필드가 index 0 (`state`), index 1이 `ppid`, index 19가 `starttime`(전체 22번째 필드).
    let mut fields = after.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<i32>().ok()?;
    let starttime = fields.nth(17)?.parse::<u64>().ok()?;
    Some((ppid, starttime))
}

fn is_loopback_proc_hex(hex_ip: &str, is_v6: bool) -> bool {
    if !is_v6 {
        return hex_ip.eq_ignore_ascii_case("0100007F");
    }
    hex_ip.eq_ignore_ascii_case("00000000000000000000000001000000") || hex_ip.eq_ignore_ascii_case("0000000000000000FFFF00000100007F")
}

/// Linux `/proc/net/tcp` · `/proc/net/tcp6` 내용을 검사해 `port` 리스너가 모두 루프백이며
/// 이 격리 소켓 집합(`member_inodes`)에 속하는지 확인한다. `0.0.0.0` / `::` 또는 외부 PID는 즉시 거부한다.
pub fn check_proc_net_listeners(tcp4: &str, tcp6: &str, port: u16, member_inodes: &HashSet<u64>) -> bool {
    let mut found = false;
    for (table, is_v6) in [(tcp4, false), (tcp6, true)] {
        for line in table.lines().skip(1) {
            let cols: Vec<&str> = line.split_ascii_whitespace().collect();
            if cols.len() <= 9 {
                continue;
            }
            // state "0A" == TCP_LISTEN
            if !cols[3].eq_ignore_ascii_case("0A") {
                continue;
            }
            let Some((hex_ip, hex_port)) = cols[1].split_once(':') else { continue };
            let Ok(listen_port) = u16::from_str_radix(hex_port, 16) else { continue };
            if listen_port != port {
                continue;
            }
            if !is_loopback_proc_hex(hex_ip, is_v6) {
                return false;
            }
            let Ok(inode) = cols[9].parse::<u64>() else { return false };
            if inode == 0 || !member_inodes.contains(&inode) {
                return false;
            }
            found = true;
        }
    }
    found
}

/// Windows `GetExtendedTcpTable` 등에서 얻은 `(ip, port, owning_pid)` 목록을 검증한다.
pub fn check_ip_port_listeners(rows: &[(&str, u16, u32)], port: u16, member_pids: &[u32]) -> bool {
    let mut found = false;
    for &(ip, listen_port, pid) in rows {
        if listen_port != port {
            continue;
        }
        if ip != "127.0.0.1" && ip != "::1" {
            return false;
        }
        if pid == 0 || !member_pids.contains(&pid) {
            return false;
        }
        found = true;
    }
    found
}

/// Windows verbatim 경로(`\\?\C:\...`, `\\?\UNC\server\share\...`) 접두사를 표준 경로로 정규화한다.
pub fn strip_win_verbatim(p: &str) -> String {
    if let Some(unc) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        p.to_string()
    }
}

fn is_win_or_posix_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    Path::new(s).is_absolute() || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || s.starts_with(r"\\")
}

/// 현재 작업 디렉터리(CWD)를 절대 탐색하지 않고 신뢰된 절대 디렉터리 목록에서만 Windows 실행 파일을 찾는다.
pub fn resolve_safe_windows_binary(cmd: &str, search_dirs: &[PathBuf], pathext: &[&str]) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.chars().any(char::is_control) {
        return None;
    }
    let has_sep = cmd.contains('/') || cmd.contains('\\');
    let has_ext = Path::new(cmd).file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains('.'));
    let exts: Vec<&str> = if has_ext { vec![""] } else { pathext.iter().copied().chain([""]).collect() };

    if is_win_or_posix_absolute(cmd) {
        for ext in &exts {
            let cand = PathBuf::from(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    // `.\evil.exe` 등 상대 경로 지정은 CWD 하이재킹 위험이므로 거부한다.
    if has_sep {
        return None;
    }
    for dir in search_dirs {
        let dir_str = dir.to_string_lossy();
        if !is_win_or_posix_absolute(&dir_str) {
            continue;
        }
        for ext in &exts {
            let cand = dir.join(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::fs;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "4210 (my (weird) proc) S 100 4210 4210 0 -1 4194304 12 0 0 0 1 0 0 0 20 0 1 0 987654321 12345 10";
        assert_eq!(parse_proc_stat_ppid_and_starttime(line), Some((100, 987654321)));
        assert_eq!(parse_proc_stat_starttime(line), Some(987654321));
        assert_eq!(parse_proc_stat_starttime("malformed"), None);
    }

    #[test]
    fn proc_net_listeners_accepts_own_loopback_and_rejects_wildcard_or_foreign() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let mine: HashSet<u64> = [55501, 55502].into_iter().collect();

        // 8080 = 0x1F90
        let ok4 = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(check_proc_net_listeners(&ok4, header, 8080, &mine));

        let ok6 = format!(
            "{header}   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(check_proc_net_listeners(header, &ok6, 8080, &mine));

        // 0.0.0.0:8080 거부
        let wild4 = format!("{header}   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55501 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&wild4, header, 8080, &mine));

        // :::8080 거부
        let wild6 = format!(
            "{header}   0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 55502 1 0 0 0 0 0\n"
        );
        assert!(!check_proc_net_listeners(header, &wild6, 8080, &mine));

        // 외부 inode 거부
        let foreign = format!("{header}   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 99999 1 0 0 0 0 0\n");
        assert!(!check_proc_net_listeners(&foreign, header, 8080, &mine));

        // 일치 포트 없음 거부
        assert!(!check_proc_net_listeners(&ok4, header, 9090, &mine));
    }

    #[test]
    fn windows_ip_port_listeners_and_verbatim_paths() {
        assert!(check_ip_port_listeners(&[("127.0.0.1", 8080, 101), ("::1", 8080, 102)], 8080, &[101, 102]));
        assert!(!check_ip_port_listeners(&[("0.0.0.0", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("::", 8080, 101)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[("127.0.0.1", 8080, 999)], 8080, &[101]));
        assert!(!check_ip_port_listeners(&[], 8080, &[101]));

        assert_eq!(strip_win_verbatim(r"\\?\C:\Users\dev\repo"), r"C:\Users\dev\repo");
        assert_eq!(strip_win_verbatim(r"\\?\UNC\srv\share\sub"), r"\\srv\share\sub");
        assert_eq!(strip_win_verbatim(r"C:\plain\path"), r"C:\plain\path");
    }

    #[test]
    fn resolve_safe_windows_binary_blocks_cwd_hijack() {
        let d = TempDir::new("win-bin");
        let trusted = d.join("trusted");
        let rel_dir = PathBuf::from(".");
        fs::create_dir_all(&trusted).unwrap();
        fs::write(trusted.join("git.exe"), b"ok").unwrap();

        // 상대 디렉터리(`.`)만 있으면 찾지 못하고, 절대 디렉터리에서만 `.exe`를 찾는다.
        assert_eq!(resolve_safe_windows_binary("git", std::slice::from_ref(&rel_dir), &[".exe", ".cmd"]), None);
        assert_eq!(resolve_safe_windows_binary(r".\git.exe", std::slice::from_ref(&trusted), &[".exe"]), None);
        assert_eq!(resolve_safe_windows_binary("git", &[rel_dir, trusted.clone()], &[".exe", ".cmd"]), Some(trusted.join("git.exe")));
        assert_eq!(resolve_safe_windows_binary(trusted.join("git.exe").to_str().unwrap(), &[], &[".exe"]), Some(trusted.join("git.exe")));
    }
}
